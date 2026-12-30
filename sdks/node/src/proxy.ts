// Proxy URL parsing + SOCKS5 UDP_ASSOCIATE probe. Mirrors the launcher's
// pre-launch UDP check that gates whether to enable QUIC and which
// WebRTC policy to apply.
import { isIP, Socket } from "node:net";
import { createSocket, type Socket as DatagramSocket } from "node:dgram";
import { randomBytes } from "node:crypto";

const STUN_TARGETS: ReadonlyArray<readonly [string, number]> = [
  ["stun.l.google.com", 19302],
  ["stun1.l.google.com", 19302],
  ["stun.cloudflare.com", 3478],
];
const STUN_MAGIC = Buffer.from([0x21, 0x12, 0xa4, 0x42]);
const ASSOCIATE_REQUEST = Buffer.from([5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
const IPV4_MAPPED_PREFIX = Buffer.from("00000000000000000000ffff", "hex");

export interface ParsedProxy {
  scheme: "socks5" | "http" | "https";
  host: string;
  port: number;
  username?: string;
  password?: string;
}

export function parseProxy(url: string): ParsedProxy {
  const u = new URL(url);
  const scheme = (u.protocol.replace(":", "") || "socks5").toLowerCase();
  if (scheme !== "socks5" && scheme !== "http" && scheme !== "https") {
    throw new Error(`Unsupported proxy scheme: ${scheme}`);
  }
  if (!u.hostname || !u.port) {
    throw new Error(`Proxy URL must include host and port: ${url}`);
  }
  return {
    scheme: scheme as ParsedProxy["scheme"],
    host: u.hostname,
    port: Number(u.port),
    username: u.username ? decodeURIComponent(u.username) : undefined,
    password: u.password ? decodeURIComponent(u.password) : undefined,
  };
}

/** Format as the ShardX engine's `--proxy-server` argument.  Includes
 *  URL-encoded `user:pass@` when present — the ShardX fork honours
 *  inline credentials in `--proxy-server` (stock Chromium does not)
 *  so this is the only mechanism the SDK needs to authenticate
 *  SOCKS5 / HTTP-proxy traffic.  Mirrors the launcher's Rust
 *  `ProxyEntry::to_proxy_server_arg` exactly. */
export function proxyToArg(p: ParsedProxy): string {
  const hostPort = `${p.host}:${p.port}`;
  if (p.username || p.password) {
    const u = encodeURIComponent(p.username ?? "");
    const pw = encodeURIComponent(p.password ?? "");
    return `${p.scheme}://${u}:${pw}@${hostPort}`;
  }
  return `${p.scheme}://${hostPort}`;
}

/** Return total SOCKS5 UDP probe time (ms), or null if unavailable. */
export async function probeUdp(p: ParsedProxy, timeoutMs = 6000): Promise<number | null> {
  const started = performance.now();
  if (p.scheme !== "socks5" || !Number.isFinite(timeoutMs) || timeoutMs <= 0) return null;
  const user = Buffer.from(p.username ?? "");
  const password = Buffer.from(p.password ?? "");
  if (user.length > 255 || password.length > 255 || (!user.length && password.length)) return null;
  const greeting = user.length ? Buffer.from([5, 2, 0, 2]) : Buffer.from([5, 1, 0]);
  const auth = Buffer.concat([Buffer.from([1, user.length]), user, Buffer.from([password.length]), password]);
  const host = p.host.replace(/^\[(.*)\]$/, "$1");
  const stagger = Math.min(1500, timeoutMs / STUN_TARGETS.length);
  const deadline = started + timeoutMs;

  return new Promise<number | null>((resolve) => {
    const active = new Set<() => void>();
    let overall: NodeJS.Timeout;
    let next: NodeJS.Timeout | undefined;
    let cutover: NodeJS.Timeout | undefined;
    let targetIndex = 0;
    let concurrentAllowed = true;
    let hasAssociated = false;
    let finished = false;

    function clearCutover() {
      clearTimeout(cutover);
      cutover = undefined;
    }

    function finish(result: number | null) {
      if (finished) return;
      finished = true;
      clearCutover();
      clearTimeout(overall);
      clearTimeout(next);
      for (const close of active) close();
      resolve(result);
    }

    function checkDeadline() {
      const remaining = deadline - performance.now();
      if (remaining <= 0) finish(null);
      else overall = setTimeout(checkDeadline, Math.min(remaining, 0x7fffffff));
    }

    function armCutover() {
      if (cutover !== undefined || finished || concurrentAllowed || !active.size) return;
      const remainingTargets = STUN_TARGETS.length - targetIndex;
      const remainingBudget = deadline - performance.now();
      if (remainingTargets <= 0 || remainingBudget <= 0) return;
      const delay = Math.min(stagger, remainingBudget / (remainingTargets + 1));
      cutover = setTimeout(cutoverActive, Math.max(0, delay));
    }

    function cutoverActive() {
      cutover = undefined;
      if (finished || concurrentAllowed || !active.size) return;
      if (targetIndex >= STUN_TARGETS.length) return;
      for (const close of [...active]) close();
      scheduleNext(0);
    }

    function scheduleNext(delay: number) {
      clearTimeout(next);
      if (!finished && (concurrentAllowed || !active.size) && targetIndex < STUN_TARGETS.length) {
        next = setTimeout(startNext, delay);
      } else if (!active.size) {
        finish(null);
      }
    }

    function startNext() {
      if (finished) return;
      if (performance.now() >= deadline) return finish(null);
      const [target, port] = STUN_TARGETS[targetIndex++];
      const tcp = new Socket();
      let udp: DatagramSocket | undefined;
      let stage: "greeting" | "auth" | "associate" | "relay" | "udp" = "greeting";
      let relayLength = 0;

      function close() {
        active.delete(close);
        tcp.destroy();
        udp?.close();
        if (!active.size) clearCutover();
      }

      function targetFailed() {
        if (!active.has(close)) return;
        close();
        scheduleNext(0);
      }

      function controlFailed() {
        if (!active.has(close)) return;
        if (stage === "udp") return targetFailed();
        close();
        if (active.size) {
          // A proxy may limit concurrent connections. Continue one at a time.
          concurrentAllowed = false;
          clearTimeout(next);
          armCutover();
        } else if (!hasAssociated || targetIndex === STUN_TARGETS.length) {
          finish(null);
        } else if (!concurrentAllowed) {
          scheduleNext(0);
        }
      }

      active.add(close);
      tcp.on("error", controlFailed);
      tcp.on("close", controlFailed);
      tcp.on("end", controlFailed);
      tcp.once("connect", () => tcp.write(greeting));
      tcp.on("readable", () => {
        while (active.has(close)) {
          if (stage === "udp") {
            if (tcp.readableLength) targetFailed();
            return;
          }
          const size = stage === "associate" ? 4 : stage === "relay" ? relayLength + 2 : 2;
          const reply: Buffer | null = tcp.read(size);
          if (!reply) return;
          if (reply.length !== size) return controlFailed();

          if (stage === "greeting") {
            if (reply[0] !== 5) return finish(null);
            if (reply[1] === 0) {
              stage = "associate";
              tcp.write(ASSOCIATE_REQUEST);
            } else if (reply[1] === 2 && user.length) {
              stage = "auth";
              tcp.write(auth);
            } else {
              return finish(null);
            }
          } else if (stage === "auth") {
            if (reply[0] !== 1 || reply[1] !== 0) return finish(null);
            stage = "associate";
            tcp.write(ASSOCIATE_REQUEST);
          } else if (stage === "associate") {
            if (reply[0] !== 5 || reply[1] !== 0 || reply[2] !== 0) return finish(null);
            relayLength = reply[3] === 1 ? 4 : reply[3] === 4 ? 16 : 0;
            if (!relayLength) return finish(null);
            stage = "relay";
          } else {
            hasAssociated = true;
            stage = "udp";
            startExchange(reply);
          }
        }
      });

      function startExchange(reply: Buffer) {
        const address = reply.subarray(0, relayLength);
        const relayPort = reply.readUInt16BE(relayLength);
        const relayHost = relayAddress(address, tcp.remoteAddress);
        const domain = Buffer.from(target);
        if (!relayHost || !relayPort || !domain.length || domain.length > 255 || !port) return targetFailed();
        if (performance.now() >= deadline) return finish(null);

        const txid = randomBytes(12);
        const request = Buffer.concat([
          Buffer.from([0, 0, 0, 3, domain.length]), domain,
          Buffer.from([port >> 8, port & 0xff, 0, 1, 0, 0]), STUN_MAGIC, txid,
        ]);
        const socket = udp = createSocket(isIP(relayHost) === 6 ? "udp6" : "udp4");
        socket.on("error", targetFailed);
        socket.on("message", (message) => {
          if (!active.has(close) || !validStunReply(message, txid)) return;
          const now = performance.now();
          finish(now < deadline ? Math.round(now - started) : null);
        });
        socket.once("connect", () => {
          if (!active.has(close)) return;
          if (performance.now() >= deadline) return finish(null);
          socket.send(request, (error) => { if (error) targetFailed(); });
        });
        try {
          socket.connect(relayPort, relayHost);
        } catch {
          targetFailed();
        }
      }

      if (!concurrentAllowed) armCutover();
      // The next target uses a separate association; earlier ones keep listening.
      scheduleNext(stagger);
      try {
        tcp.connect({ host, port: p.port });
      } catch {
        controlFailed();
      }
    }

    checkDeadline();
    startNext();
  });
}

function relayAddress(address: Buffer, peer?: string): string | undefined {
  if (address.every((byte) => byte === 0)) {
    if (peer?.startsWith("::ffff:") && isIP(peer.slice(7)) === 4) return peer.slice(7);
    return peer;
  }
  if (address.length === 4) return address.join(".");
  if (address.subarray(0, 12).equals(IPV4_MAPPED_PREFIX)) return address.subarray(12).join(".");
  return Array.from({ length: 8 }, (_, index) => address.readUInt16BE(2 * index).toString(16)).join(":");
}

function validStunReply(packet: Buffer, txid: Buffer): boolean {
  if (packet.length < 4 || packet[0] !== 0 || packet[1] !== 0 || packet[2] !== 0) return false;
  let offset: number;
  switch (packet[3]) {
    case 1: offset = 10; break;
    case 4: offset = 22; break;
    case 3:
      if (!packet[4]) return false;
      offset = 7 + packet[4];
      break;
    default: return false;
  }
  const stun = packet.subarray(offset);
  if (stun.length < 20 || stun.readUInt16BE(0) !== 0x0101
      || !stun.subarray(4, 8).equals(STUN_MAGIC) || !stun.subarray(8, 20).equals(txid)) return false;
  const length = stun.readUInt16BE(2);
  if (length % 4 !== 0 || stun.length !== 20 + length) return false;

  let mapped = false;
  for (let start = 20; start < stun.length;) {
    if (stun.length - start < 4) return false;
    const kind = stun.readUInt16BE(start);
    const size = stun.readUInt16BE(start + 2);
    const value = start + 4;
    start = value + ((size + 3) & ~3);
    if (start > stun.length) return false;
    if (kind === 0x0001 || kind === 0x0020) {
      const family = stun[value + 1];
      if (!((family === 1 && size === 8) || (family === 2 && size === 20))) return false;
      mapped = true;
    }
  }
  return mapped;
}
