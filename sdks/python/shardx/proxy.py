"""Proxy URL parsing + SOCKS5 UDP_ASSOCIATE probe.

The probe mirrors what the launcher does before deciding whether to
enable QUIC and which WebRTC policy to apply:

Each target gets its own TCP control connection and UDP association.
Staggered attempts share a deadline, and a validated STUN response from
any active association returns the probe duration in milliseconds.

Anything short of a full round-trip → return None → caller falls
back to "no UDP available" (disable QUIC, force tcp_only WebRTC).
"""
from __future__ import annotations

import ipaddress
import queue
import secrets
import select
import socket
import struct
import threading
import time
from dataclasses import dataclass
from typing import Optional
from urllib.parse import quote, unquote, urlparse


_STUN_TARGETS: tuple[tuple[str, int], ...] = (
    ("stun.l.google.com", 19302),
    ("stun1.l.google.com", 19302),
    ("stun.cloudflare.com", 3478),
)
_STUN_MAGIC = b"\x21\x12\xa4\x42"
_ASSOCIATE_REQUEST = b"\x05\x03\x00\x01" + bytes(6)


@dataclass(frozen=True)
class ParsedProxy:
    scheme: str          # "socks5" | "http" | "https"
    host: str
    port: int
    username: Optional[str]
    password: Optional[str]

    @property
    def is_socks5(self) -> bool:
        return self.scheme == "socks5"

    def to_arg(self) -> str:
        """Format as ShardX engine's `--proxy-server` argument.  Includes
        URL-encoded `user:pass@` when present — the ShardX fork honours
        inline credentials in `--proxy-server` (stock Chromium does not)
        so this is the only mechanism the SDK needs to authenticate
        SOCKS5 / HTTP-proxy traffic.  Mirrors the launcher's Rust
        `ProxyEntry::to_proxy_server_arg` exactly.
        """
        host_port = f"{self.host}:{self.port}"
        if self.username or self.password:
            u = quote((self.username or ""), safe="")
            p = quote((self.password or ""), safe="")
            return f"{self.scheme}://{u}:{p}@{host_port}"
        return f"{self.scheme}://{host_port}"


def parse_proxy(url: str) -> ParsedProxy:
    """Accept `socks5://user:pass@host:port`, `http://host:port`, etc."""
    u = urlparse(url)
    scheme = (u.scheme or "socks5").lower()
    if scheme not in ("socks5", "http", "https"):
        raise ValueError(f"Unsupported proxy scheme: {scheme}")
    if not u.hostname or not u.port:
        raise ValueError(f"Proxy URL must include host and port: {url}")
    return ParsedProxy(
        scheme=scheme,
        host=u.hostname,
        port=u.port,
        username=unquote(u.username) if u.username else None,
        password=unquote(u.password) if u.password else None,
    )


def probe_udp(proxy: ParsedProxy, timeout: float = 6.0) -> Optional[float]:
    """Return total SOCKS5 UDP probe time (ms), or None if unavailable."""
    started = time.monotonic()
    if not proxy.is_socks5 or not 0 < timeout <= threading.TIMEOUT_MAX:
        return None
    deadline = started + timeout
    try:
        user = (proxy.username or "").encode()
        password = (proxy.password or "").encode()
    except UnicodeError:
        return None
    if len(user) > 255 or len(password) > 255 or (not user and password):
        return None
    auth = b""
    if user:
        auth = bytes([1, len(user)]) + user + bytes([len(password)]) + password
    host = proxy.host
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    if not 0 < proxy.port <= 65535:
        return None

    try:
        addresses = _resolve_proxy(host, proxy.port, deadline)
        if addresses:
            stagger = min(1.5, timeout / len(_STUN_TARGETS))
            return _probe_sessions(addresses, auth, started, deadline, stagger)
    except (OSError, UnicodeError):
        pass
    return None


class _ProbeStopped(Exception):
    """Another session finished the probe."""


class _WaitExpired(Exception):
    """A socket wait reached its deadline."""


class _ProtocolRejected(Exception):
    """The proxy returned an invalid or rejecting SOCKS5 reply."""


def _resolve_proxy(host, port, deadline):
    try:
        return socket.getaddrinfo(host, port, type=socket.SOCK_STREAM, flags=socket.AI_NUMERICHOST)
    except socket.gaierror:
        pass

    # The OS resolver is blocking and cannot be cancelled. It owns no session
    # sockets and may finish in the background if DNS outlasts the probe.
    result = queue.Queue()

    def resolve():
        try:
            result.put(socket.getaddrinfo(host, port, type=socket.SOCK_STREAM))
        except (OSError, UnicodeError):
            result.put(None)

    worker = threading.Thread(target=resolve, daemon=True)
    worker.start()
    try:
        addresses = result.get(timeout=max(0, deadline - time.monotonic()))
    except queue.Empty:
        return None
    worker.join()
    return addresses


def _probe_sessions(addresses, auth, started, deadline, stagger):
    outcomes = queue.Queue()
    targets = list(_STUN_TARGETS)
    target_index = 0
    next_start = time.monotonic()
    sessions = {}
    next_session_id = 0
    concurrent_allowed = True
    has_associated = False
    cutover = None

    def start_session(target):
        nonlocal next_session_id
        session_id = next_session_id
        next_session_id += 1
        cancel, wake = socket.socketpair()

        def run():
            try:
                status, received = _probe_target(addresses, auth, target, deadline, cancel)
            finally:
                cancel.close()
            outcomes.put((session_id, status, received))

        thread = threading.Thread(target=run)
        thread.start()
        sessions[session_id] = (wake, thread)

    def finish_session(session_id):
        wake, thread = sessions.pop(session_id)
        thread.join()
        wake.close()

    def cancel_all_sessions():
        for session_id in list(sessions):
            wake, thread = sessions.pop(session_id)
            wake.close()
            thread.join()

    def arm_cutover(now):
        nonlocal cutover
        if cutover is not None or concurrent_allowed or not sessions:
            return
        remaining_targets = len(targets) - target_index
        if remaining_targets <= 0:
            return
        remaining_budget = max(0.0, deadline - now)
        cutover = now + min(stagger, remaining_budget / (remaining_targets + 1))

    try:
        while True:
            session_id = None
            try:
                session_id, status, received = outcomes.get_nowait()
            except queue.Empty:
                pass

            if session_id is None:
                now = time.monotonic()
                if now >= deadline:
                    return None
                if cutover is not None and now >= cutover:
                    cutover = None
                    if not concurrent_allowed and sessions and target_index < len(targets):
                        # The remaining budget cannot all go to a silent serial session.
                        cancel_all_sessions()
                        next_start = time.monotonic()
                        continue
                can_start = (
                    target_index < len(targets)
                    and (concurrent_allowed or not sessions)
                    and now >= next_start
                )
                if can_start:
                    if not sessions:
                        cutover = None
                    target = targets[target_index]
                    target_index += 1
                    start_session(target)
                    next_start = now + stagger
                    if not concurrent_allowed and target_index < len(targets):
                        arm_cutover(now)
                    continue
                if not sessions and target_index >= len(targets):
                    return None
                wait_until = deadline
                if target_index < len(targets) and (concurrent_allowed or not sessions):
                    wait_until = min(wait_until, next_start)
                if cutover is not None:
                    wait_until = min(wait_until, cutover)
                try:
                    session_id, status, received = outcomes.get(
                        timeout=max(0.0, wait_until - time.monotonic())
                    )
                except queue.Empty:
                    continue

            if session_id not in sessions:
                continue
            finish_session(session_id)
            if status == "success":
                return (received - started) * 1000.0
            if status == "protocol":
                return None
            if status == "transport":
                if not sessions and not has_associated:
                    return None
                if sessions:
                    # A proxy may limit concurrent connections. Continue one at a time.
                    concurrent_allowed = False
                    arm_cutover(time.monotonic())
                elif not concurrent_allowed:
                    next_start = time.monotonic()
            if status == "target":
                has_associated = True
                next_start = time.monotonic()
            if not sessions:
                cutover = None
    finally:
        cancel_all_sessions()


def _wait(deadline, cancel, readers=(), writer=None, connecting=False):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise _WaitExpired
    writable = [] if writer is None else [writer]
    ready, written, failed = select.select(
        [cancel, *readers], writable, writable if connecting else [], remaining,
    )
    if cancel in ready:
        raise _ProbeStopped
    if not (ready or written or failed) or time.monotonic() >= deadline:
        raise _WaitExpired
    return ready


def _connect(addresses, deadline, cancel):
    for index, (family, kind, protocol, _, address) in enumerate(addresses):
        now = time.monotonic()
        if now >= deadline:
            raise _WaitExpired
        if select.select([cancel], [], [], 0)[0]:
            raise _ProbeStopped
        # An unresponsive address must leave part of the deadline for the rest.
        remaining_addresses = len(addresses) - index
        connect_deadline = min(deadline, now + (deadline - now) / remaining_addresses)
        try:
            tcp = socket.socket(family, kind, protocol)
        except OSError:
            continue
        try:
            tcp.setblocking(False)
            try:
                tcp.connect(address)
            except BlockingIOError:
                _wait(connect_deadline, cancel, writer=tcp, connecting=True)
                if tcp.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR):
                    raise OSError("SOCKS5 connect failed")
        except (OSError, _WaitExpired):
            tcp.close()
            continue
        except _ProbeStopped:
            tcp.close()
            raise
        return tcp
    if time.monotonic() >= deadline:
        raise _WaitExpired
    raise OSError("SOCKS5 connect failed")


def _associate(tcp, auth, deadline, cancel):
    def send(data):
        while data:
            _wait(deadline, cancel, writer=tcp)
            size = tcp.send(data)
            if not size:
                raise OSError("SOCKS5 control connection closed")
            data = data[size:]

    def read(length):
        data = bytearray()
        while len(data) < length:
            _wait(deadline, cancel, readers=(tcp,))
            chunk = tcp.recv(length - len(data))
            if not chunk:
                raise OSError("SOCKS5 control connection closed")
            data.extend(chunk)
        return data

    if auth:
        send(b"\x05\x02\x00\x02")
        selected = read(2)
        if selected == b"\x05\x00":
            pass
        elif selected == b"\x05\x02":
            send(auth)
            if read(2) != b"\x01\x00":
                raise _ProtocolRejected("SOCKS5 auth failed")
        elif selected[:1] != b"\x05":
            raise _ProtocolRejected("not SOCKS5")
        else:
            raise _ProtocolRejected("SOCKS5 authentication method rejected")
    else:
        send(b"\x05\x01\x00")
        if read(2) != b"\x05\x00":
            raise _ProtocolRejected("SOCKS5 authentication method rejected")
    send(_ASSOCIATE_REQUEST)
    header = read(4)
    if header[:3] != b"\x05\x00\x00":
        raise _ProtocolRejected("invalid or refused SOCKS5 UDP_ASSOCIATE")
    if header[3] == 1:
        family, size = socket.AF_INET, 4
    elif header[3] == 4:
        family, size = socket.AF_INET6, 16
    else:
        raise _ProtocolRejected("unsupported SOCKS5 UDP relay address type")
    address = read(size)
    port, = struct.unpack("!H", read(2))
    if not any(address):
        peer = tcp.getpeername()
        family, relay = tcp.family, (peer[0], port, *peer[2:])
    else:
        relay = (socket.inet_ntop(family, address), port)
    if family == socket.AF_INET6:
        mapped = ipaddress.IPv6Address(relay[0]).ipv4_mapped
        if mapped is not None:
            return socket.AF_INET, (str(mapped), port)
    return family, relay


def _probe_target(addresses, auth, target, deadline, cancel):
    failure = "transport"
    try:
        with _connect(addresses, deadline, cancel) as tcp:
            family, relay = _associate(tcp, auth, deadline, cancel)
            failure = "target"
            domain, port = target
            domain = domain.encode()
            if not (0 < len(domain) <= 255 and 0 < port <= 65535 and relay[1]):
                return failure, None
            txn = secrets.token_bytes(12)
            request = (bytes([0, 0, 0, 3, len(domain)]) + domain + struct.pack("!H", port)
                       + b"\x00\x01\x00\x00" + _STUN_MAGIC + txn)
            with socket.socket(family, socket.SOCK_DGRAM) as udp:
                udp.setblocking(False)
                udp.connect(relay)
                _wait(deadline, cancel, writer=udp)
                udp.send(request)
                while True:
                    if tcp in _wait(deadline, cancel, readers=(tcp, udp)):
                        return failure, None
                    if _valid_stun_reply(udp.recv(65535), txn):
                        received = time.monotonic()
                        if received < deadline:
                            return "success", received
                        raise _WaitExpired
    except (_ProbeStopped, _WaitExpired):
        return "deadline", None
    except _ProtocolRejected:
        return "protocol", None
    except OSError:
        return failure, None


def _valid_stun_reply(packet, txn):
    if len(packet) < 4 or packet[:3] != b"\x00\x00\x00":
        return False
    atyp = packet[3]
    if atyp == 1:
        offset = 10
    elif atyp == 4:
        offset = 22
    elif atyp == 3 and len(packet) >= 5 and packet[4]:
        offset = 7 + packet[4]
    else:
        return False
    stun = packet[offset:]
    if (len(stun) < 20 or stun[:2] != b"\x01\x01"
            or stun[4:8] != _STUN_MAGIC or stun[8:20] != txn):
        return False
    length, = struct.unpack_from("!H", stun, 2)
    if length % 4 or len(stun) != 20 + length:
        return False

    offset = 20
    mapped = False
    while offset < len(stun):
        if len(stun) - offset < 4:
            return False
        kind, size = struct.unpack_from("!HH", stun, offset)
        value = offset + 4
        offset = value + ((size + 3) & ~3)
        if offset > len(stun):
            return False
        if kind in (0x0001, 0x0020):
            if (stun[value + 1:value + 2], size) not in ((b"\x01", 8), (b"\x02", 20)):
                return False
            mapped = True
    return mapped
