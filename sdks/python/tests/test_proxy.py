import importlib.util
import select
import socket
import struct
import sys
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch


# Import this standard-library module without loading the SDK's browser dependencies.
spec = importlib.util.spec_from_file_location(
    "shardx_proxy_under_test", Path(__file__).resolve().parents[1] / "shardx" / "proxy.py",
)
proxy = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = proxy
spec.loader.exec_module(proxy)

TARGETS = [(b"stun.l.google.com", 19302), (b"stun1.l.google.com", 19302), (b"stun.cloudflare.com", 3478)]
ASSOCIATE = bytes.fromhex("05030001000000000000")
STUN_REQUEST = bytes.fromhex("000100002112a442")
IPV4 = bytes.fromhex("000000017f0000010d96")
IPV6 = bytes.fromhex("00000004000000000000000000000000000000010d96")
DOMAIN = bytes.fromhex("0000000301780d96")
MAPPED_V4 = bytes.fromhex("00200008000112347f000001")
MAPPED_V6 = bytes.fromhex("000100140002123400000000000000000000000000000001")


def read_exact(tcp, length):
    data = bytearray()
    while len(data) < length:
        chunk = tcp.recv(length - len(data))
        if not chunk:
            raise AssertionError(f"TCP closed before {length} bytes arrived")
        data.extend(chunk)
    return bytes(data)


def stun_reply(txn, wrapper=IPV4, attrs=MAPPED_V4, tail=b""):
    return wrapper + struct.pack("!HH", 0x0101, len(attrs)) + b"\x21\x12\xa4\x42" + txn + attrs + tail


class MockProxy:
    def __init__(self, test, stack, host="127.0.0.1", user_info=""):
        self.test = test
        self.stack = stack
        self.host = host
        self.family = socket.AF_INET6 if ":" in host else socket.AF_INET
        self.listener = stack.enter_context(socket.socket(self.family, socket.SOCK_STREAM))
        self.listener.bind((host, 0))
        self.listener.listen()
        self.listener.settimeout(2)
        address = f"[{host}]" if self.family == socket.AF_INET6 else host
        self.entry = proxy.parse_proxy(f"socks5://{user_info}{address}:{self.listener.getsockname()[1]}")
        self.runner = stack.enter_context(ThreadPoolExecutor(max_workers=1))

    def start(self, timeout):
        return self.runner.submit(proxy.probe_udp, self.entry, timeout)

    def accept(self, method=0, previous=None):
        if previous is not None:
            ready, _, _ = select.select([previous, self.listener], [], [], 2)
            self.test.assertNotIn(previous, ready, "first control became readable before second connection")
            self.test.assertIn(self.listener, ready, "second connection never arrived")
        tcp, _ = self.listener.accept()
        tcp = self.stack.enter_context(tcp)
        tcp.settimeout(2)
        greeting = b"\x05\x02\x00\x02" if method == 2 else b"\x05\x01\x00"
        self.test.assertEqual(read_exact(tcp, len(greeting)), greeting)
        return tcp

    def associate(self, index, unspecified=False, auth=False, previous=None, advertised=None, selected=None):
        method = 2 if auth else 0
        tcp = self.accept(method, previous)
        chosen = method if selected is None else selected
        tcp.sendall(bytes([5, chosen]))
        if auth and chosen == 2:
            self.test.assertEqual(read_exact(tcp, 11), b"\x01\x04user\x04pass")
            tcp.sendall(b"\x01\x00")
        self.test.assertEqual(read_exact(tcp, 10), ASSOCIATE)
        udp = self.stack.enter_context(socket.socket(self.family, socket.SOCK_DGRAM))
        udp.bind((self.host, 0))
        udp.settimeout(2)
        if advertised is not None:
            address = advertised
        elif unspecified:
            address = bytes(16 if self.family == socket.AF_INET6 else 4)
        else:
            address = socket.inet_pton(self.family, self.host)
        tcp.sendall(bytes([5, 0, 0, 4 if len(address) == 16 else 1]))
        tcp.sendall(address + struct.pack("!H", udp.getsockname()[1]))
        controls = [tcp] if previous is None else [previous, tcp]
        ready, _, _ = select.select([udp, *controls], [], [], 2)
        self.test.assertEqual(ready, [udp], "expected a UDP request with all TCP controls still idle")
        request, peer = udp.recvfrom(512)
        host, port = TARGETS[index]
        self.test.assertEqual(request[:5], bytes([0, 0, 0, 3, len(host)]))
        self.test.assertEqual(request[5:5 + len(host)], host)
        self.test.assertEqual(request[5 + len(host):7 + len(host)], struct.pack("!H", port))
        stun = request[7 + len(host):]
        self.test.assertEqual(stun[:8], STUN_REQUEST)
        self.test.assertEqual(len(stun), 20)
        return tcp, udp, peer, stun[8:]

    def expect_no_more_connections(self):
        self.test.assertFalse(select.select([self.listener], [], [], 0.03)[0])

    def expect_udp_closed(self, peer):
        with socket.socket(self.family, socket.SOCK_DGRAM) as udp:
            udp.bind(peer)


class ProbeUdpTests(unittest.TestCase):
    def test_independent_relays_and_late_reply(self):
        for reply_from_first in (False, True):
            with self.subTest(reply_from_first=reply_from_first), ExitStack() as stack:
                mock = MockProxy(self, stack)
                future = mock.start(1.2)
                first = mock.associate(0, unspecified=True)
                self.assertFalse(select.select([first[0]], [], [], 0)[0])
                second = mock.associate(1, previous=first[0])
                self.assertFalse(select.select([first[0], second[0]], [], [], 0)[0])
                self.assertNotEqual(first[2], second[2])
                self.assertNotEqual(first[3], second[3])
                _, udp, peer, txn = first if reply_from_first else second
                udp.sendto(stun_reply(txn), peer)
                elapsed = future.result(timeout=2)
                self.assertIsNotNone(elapsed)
                self.assertGreaterEqual(elapsed, 380)
                self.assertLess(elapsed, 1200)
                self.assertEqual(first[0].recv(1), b"")
                self.assertEqual(second[0].recv(1), b"")
                mock.expect_udp_closed(first[2])
                mock.expect_udp_closed(second[2])
                mock.expect_no_more_connections()

    def _probe_after_second_connection_drops(self, reply_from_first):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            future = mock.start(0.9)
            first, udp, peer, txn = mock.associate(0)
            self.assertEqual(select.select([first, mock.listener], [], [], 2)[0], [mock.listener])
            second, _ = mock.listener.accept()
            second.close()

            # Wait inside the serial cutover window without a third connection or EOF on the first.
            self.assertFalse(select.select([first, mock.listener], [], [], 0.12)[0])
            if not reply_from_first:
                first.shutdown(socket.SHUT_WR)
                winner, udp, winner_peer, txn = mock.associate(2)
            else:
                winner, winner_peer = first, peer
            udp.sendto(stun_reply(txn), winner_peer)
            self.assertIsNotNone(future.result(timeout=2))
            self.assertEqual(first.recv(1), b"")
            mock.expect_udp_closed(peer)
            if not reply_from_first:
                self.assertEqual(winner.recv(1), b"")
                mock.expect_udp_closed(winner_peer)

    def test_second_connection_dropped_before_reply_preserves_first_association(self):
        self._probe_after_second_connection_drops(reply_from_first=True)

    def test_serial_fallback_resumes_after_first_association_closes(self):
        self._probe_after_second_connection_drops(reply_from_first=False)

    def test_serial_cutover_releases_silent_first_session_for_third_target(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            started = time.monotonic()
            future = mock.start(0.9)
            first, _, first_peer, _ = mock.associate(0)
            second, _ = mock.listener.accept()
            second.close()
            self.assertEqual(first.recv(1), b"")
            self.assertLess(time.monotonic() - started, 0.9)
            mock.expect_udp_closed(first_peer)
            third, udp, third_peer, txn = mock.associate(2)
            udp.sendto(stun_reply(txn), third_peer)
            self.assertIsNotNone(future.result(timeout=2))
            self.assertEqual(third.recv(1), b"")
            mock.expect_udp_closed(third_peer)
            mock.expect_no_more_connections()

    def test_credentials_select_no_auth_and_skip_subnegotiation(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack, user_info="user:pass@")
            future = mock.start(1.2)
            _, udp, peer, txn = mock.associate(0, auth=True, selected=0)
            udp.sendto(stun_reply(txn), peer)
            self.assertIsNotNone(future.result(timeout=2))
            mock.expect_no_more_connections()

    def test_credentials_unsupported_method_short_circuits(self):
        for hello in (b"\x05\xff", b"\x05\x01", b"\x04\x00"):
            with self.subTest(hello=hello), ExitStack() as stack:
                mock = MockProxy(self, stack, user_info="user:pass@")
                started = time.monotonic()
                future = mock.start(1.5)
                tcp = mock.accept(2)
                tcp.sendall(hello)
                self.assertIsNone(future.result(timeout=2))
                self.assertLess(time.monotonic() - started, 0.5)
                self.assertEqual(tcp.recv(1), b"")
                mock.expect_no_more_connections()

    def test_first_connection_dropped_before_reply_does_not_retry(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            started = time.monotonic()
            future = mock.start(1.2)
            mock.accept().close()
            self.assertIsNone(future.result(timeout=2))
            self.assertLess(time.monotonic() - started, 0.4)
            mock.expect_no_more_connections()

    def test_second_association_refusal_closes_the_first_association(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            started = time.monotonic()
            future = mock.start(1.2)
            first, _, peer, _ = mock.associate(0)
            second = mock.accept(previous=first)
            second.sendall(b"\x05\x00")
            self.assertEqual(read_exact(second, 10), ASSOCIATE)
            second.sendall(b"\x05\x07\x00\x01")
            self.assertIsNone(future.result(timeout=2))
            self.assertLess(time.monotonic() - started, 0.8)
            self.assertEqual(first.recv(1), b"")
            self.assertEqual(second.recv(1), b"")
            mock.expect_udp_closed(peer)
            mock.expect_no_more_connections()

    def test_blackholed_ipv6_candidate_leaves_time_for_ipv4(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            addresses = [
                (socket.AF_INET6, socket.SOCK_STREAM, 0, "", ("::1", mock.entry.port, 0, 0)),
                (socket.AF_INET, socket.SOCK_STREAM, 0, "", (mock.host, mock.entry.port)),
            ]
            native_connect = socket.socket.connect
            native_select = select.select
            candidates = []

            def connect(sock, address):
                if sock.type == socket.SOCK_STREAM and address in (addr[-1] for addr in addresses):
                    candidates.append(sock)
                    if sock.family == socket.AF_INET6:
                        raise BlockingIOError
                return native_connect(sock, address)

            def wait(readers, writers, errors, timeout):
                if writers and writers[0] is candidates[0]:
                    # Model a TCP SYN with no reply; the cancellation socket still works.
                    ready, _, _ = native_select(readers, [], [], timeout)
                    return ready, [], []
                return native_select(readers, writers, errors, timeout)

            with patch.object(proxy, "_resolve_proxy", return_value=addresses), \
                    patch.object(proxy, "_STUN_TARGETS", proxy._STUN_TARGETS[:1]), \
                    patch.object(socket.socket, "connect", connect), patch.object(select, "select", wait):
                future = mock.start(0.8)
                tcp, udp, peer, txn = mock.associate(0)
                udp.sendto(stun_reply(txn), peer)
                elapsed = future.result(timeout=2)
                self.assertIsNotNone(elapsed)
                self.assertGreaterEqual(elapsed, 350)
                self.assertLess(elapsed, 800)
                self.assertEqual([sock.family for sock in candidates], [socket.AF_INET6, socket.AF_INET])
                self.assertTrue(all(sock.fileno() == -1 for sock in candidates))
                self.assertEqual(tcp.recv(1), b"")

    def test_ipv4_mapped_ipv6_relay_uses_native_ipv4_socket(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            native_connect = socket.socket.connect
            udp_families = []

            def connect(sock, address):
                if sock.type == socket.SOCK_DGRAM:
                    udp_families.append(sock.family)
                return native_connect(sock, address)

            with patch.object(socket.socket, "connect", connect):
                future = mock.start(1.2)
                advertised = socket.inet_pton(socket.AF_INET6, "::ffff:127.0.0.1")
                tcp, udp, peer, txn = mock.associate(0, advertised=advertised)
                udp.sendto(stun_reply(txn), peer)
                self.assertIsNotNone(future.result(timeout=2))
                self.assertEqual(udp_families, [socket.AF_INET])
                self.assertEqual(tcp.recv(1), b"")
                mock.expect_udp_closed(peer)

    def test_malformed_replies_then_valid_or_timeout(self):
        for recover in (False, True):
            with self.subTest(recover=recover), ExitStack() as stack:
                mock = MockProxy(self, stack)
                future = mock.start(0.6)
                tcp, udp, peer, txn = mock.associate(0)
                invalid_txn = bytes([txn[0] ^ 1]) + txn[1:]
                fragmented = bytearray(stun_reply(txn))
                fragmented[2] = 1
                for reply in (stun_reply(invalid_txn), stun_reply(txn, attrs=b""),
                              stun_reply(txn, tail=bytes(4)), fragmented,
                              stun_reply(txn, attrs=bytes.fromhex("00200008")),
                              stun_reply(txn, attrs=bytes.fromhex("0001000400010000"))):
                    udp.sendto(reply, peer)
                if recover:
                    udp.sendto(stun_reply(txn, wrapper=DOMAIN), peer)
                    self.assertIsNotNone(future.result(timeout=2))
                else:
                    second, *_ = mock.associate(1, previous=tcp)
                    third, *_ = mock.associate(2, previous=second)
                    self.assertIsNone(future.result(timeout=2))
                    self.assertEqual(second.recv(1), b"")
                    self.assertEqual(third.recv(1), b"")
                self.assertEqual(tcp.recv(1), b"")
                mock.expect_no_more_connections()

    def test_proxy_rejections_short_circuit(self):
        for hello, auth, associate in (
            (b"\x04\x00", None, None), (b"\x05\x02", None, None),
            (b"\x05\x02", b"\x01\x01", None), (b"\x05\x02", b"\x02\x00", None),
            (b"\x05\x00", None, b"\x05\x07\x00\x01"),
            (b"\x05\x00", None, b"\x04\x00\x00\x01"),
            (b"\x05\x00", None, b"\x05\x00\x00\x03"),
        ):
            with self.subTest(hello=hello, auth=auth, associate=associate), ExitStack() as stack:
                mock = MockProxy(self, stack, user_info="a:b@" if auth else "")
                started = time.monotonic()
                future = mock.start(1.5)
                tcp = mock.accept(2 if auth else 0)
                tcp.sendall(hello)
                if auth:
                    self.assertEqual(read_exact(tcp, 5), b"\x01\x01a\x01b")
                    tcp.sendall(auth)
                if associate:
                    self.assertEqual(read_exact(tcp, 10), ASSOCIATE)
                    tcp.sendall(associate)
                self.assertIsNone(future.result(timeout=2))
                self.assertLess(time.monotonic() - started, 0.5)
                self.assertEqual(tcp.recv(1), b"")
                mock.expect_no_more_connections()

    def test_target_failures_bypass_stagger(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            started = time.monotonic()
            future = mock.start(1.5)
            for _ in TARGETS:
                tcp = mock.accept()
                tcp.sendall(b"\x05\x00")
                self.assertEqual(read_exact(tcp, 10), ASSOCIATE)
                tcp.sendall(b"\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00")
                self.assertEqual(tcp.recv(1), b"")
            self.assertIsNone(future.result(timeout=2))
            self.assertLess(time.monotonic() - started, 0.5)

    def test_ipv6_authenticated_association(self):
        for unspecified in (False, True):
            with self.subTest(unspecified=unspecified), ExitStack() as stack:
                mock = MockProxy(self, stack, host="::1", user_info="user:pass@")
                future = mock.start(1.2)
                tcp, udp, peer, txn = mock.associate(0, unspecified=unspecified, auth=True)
                udp.sendto(stun_reply(txn, wrapper=IPV6, attrs=MAPPED_V6), peer)
                self.assertIsNotNone(future.result(timeout=2))
                self.assertEqual(tcp.recv(1), b"")

    def test_single_deadline_releases_udp_and_stalled_handshakes(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            started = time.monotonic()
            future = mock.start(0.45)
            first, _, peer, _ = mock.associate(0)
            second = mock.accept()
            second.sendall(b"\x05")
            third = mock.accept()
            self.assertIsNone(future.result(timeout=2))
            self.assertGreaterEqual(time.monotonic() - started, 0.42)
            self.assertLess(time.monotonic() - started, 0.70)
            for tcp in (first, second, third):
                self.assertEqual(tcp.recv(1), b"")
            mock.expect_udp_closed(peer)

    def test_no_connections_for_invalid_inputs(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            entry = mock.entry
            for candidate, timeout in (
                (replace(entry, scheme="http"), 0.9), (entry, 0), (entry, -1), (entry, float("nan")),
                (replace(entry, password="pass"), 0.9), (replace(entry, username="é" * 128), 0.9),
                (replace(entry, username="user", password="x" * 256), 0.9),
            ):
                self.assertIsNone(proxy.probe_udp(candidate, timeout))
            mock.expect_no_more_connections()

    def test_deadline_includes_proxy_dns_without_starting_connections(self):
        with ExitStack() as stack:
            mock = MockProxy(self, stack)
            resolver = []
            release = threading.Event()
            addresses = socket.getaddrinfo(mock.host, mock.entry.port, type=socket.SOCK_STREAM)

            def slow_lookup(host, port, *, type, flags=0):
                if flags == socket.AI_NUMERICHOST:
                    raise socket.gaierror(socket.EAI_NONAME)
                resolver.append(threading.current_thread())
                release.wait(2)
                return addresses

            try:
                with patch.object(proxy.socket, "getaddrinfo", side_effect=slow_lookup):
                    started = time.monotonic()
                    self.assertIsNone(proxy.probe_udp(replace(mock.entry, host="proxy.invalid"), 0.15))
                    self.assertLess(time.monotonic() - started, 0.4)
                    self.assertEqual(len(resolver), 1)
            finally:
                release.set()
                for thread in resolver:
                    thread.join(timeout=2)
                    self.assertFalse(thread.is_alive())
            mock.expect_no_more_connections()
