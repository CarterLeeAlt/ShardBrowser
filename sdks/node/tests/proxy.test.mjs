import assert from "node:assert/strict";
import dgram, { createSocket } from "node:dgram";
import { EventEmitter, once } from "node:events";
import { syncBuiltinESMExports } from "node:module";
import { createServer } from "node:net";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";

import { parseProxy, probeUdp } from "../dist/proxy.js";

const TARGETS = [
  ["stun.l.google.com", 19302],
  ["stun1.l.google.com", 19302],
  ["stun.cloudflare.com", 3478],
];
const ASSOCIATE = Buffer.from([5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
const STUN_REQUEST = Buffer.from("000100002112a442", "hex");
const IPV4 = Buffer.from("000000017f0000010d96", "hex");
const IPV6 = Buffer.from("00000004000000000000000000000000000000010d96", "hex");
const DOMAIN = Buffer.from("0000000301780d96", "hex");
const MAPPED_V4 = Buffer.from("00200008000112347f000001", "hex");
const MAPPED_V6 = Buffer.from("000100140002123400000000000000000000000000000001", "hex");
const OPTIONS = { timeout: 3500 };

function event(emitter, name) {
  return once(emitter, name, { signal: AbortSignal.timeout(2000) });
}

async function read(tcp, size) {
  while (!tcp.destroyed && !tcp.readableEnded) {
    const chunk = tcp.read(size);
    if (chunk) {
      assert.equal(chunk.length, size);
      return chunk;
    }
    await event(tcp, "readable");
  }
  assert.fail(`TCP closed before ${size} bytes were received`);
}

async function mockProxy(t, { host = "127.0.0.1", userInfo = "" } = {}) {
  const connections = [];
  const available = new EventEmitter();
  const server = createServer((tcp) => {
    const closed = once(tcp, "close");
    // Failure paths may reset a connection; read/close assertions report it.
    closed.catch(() => {});
    connections.push({ tcp, closed });
    available.emit("connection");
  });
  t.after(async () => {
    for (const { tcp } of connections) tcp.destroy();
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  });
  server.listen(0, host);
  await event(server, "listening");
  const address = host.includes(":") ? `[${host}]` : host;

  async function waitForConnection(index) {
    while (!connections[index]) await event(available, "connection");
    return connections[index];
  }

  async function accept(index, method = 0) {
    const connection = await waitForConnection(index);
    const greeting = method === 2
      ? Buffer.from([5, 2, 0, 2])
      : Buffer.from([5, 1, 0]);
    assert.deepEqual(await read(connection.tcp, greeting.length), greeting);
    return connection;
  }

  async function associate(index, { unspecified = false, auth = false, advertised, selected } = {}) {
    const { tcp, closed } = await accept(index, auth ? 2 : 0);
    const chosen = selected ?? (auth ? 2 : 0);
    tcp.write(Buffer.from([5, chosen]));
    if (auth && chosen === 2) {
      assert.deepEqual(await read(tcp, 11), Buffer.from("\x01\x04user\x04pass"));
      tcp.write(Buffer.from([1, 0]));
    }
    assert.deepEqual(await read(tcp, 10), ASSOCIATE);

    const ipv6 = host.includes(":");
    const udp = createSocket(ipv6 ? "udp6" : "udp4");
    t.after(() => new Promise((resolve) => udp.close(resolve)));
    udp.bind(0, host);
    await event(udp, "listening");
    const address = Buffer.alloc(ipv6 ? 16 : 4);
    if (!unspecified) {
      address[address.length - 1] = 1;
      if (!ipv6) address[0] = 127;
    }
    const port = Buffer.alloc(2);
    port.writeUInt16BE(udp.address().port);
    const packet = event(udp, "message");
    const relayAddress = advertised ?? address;
    tcp.write(Buffer.from([5, 0, 0, relayAddress.length === 16 ? 4 : 1]));
    await new Promise((resolve) => setImmediate(resolve));
    tcp.write(Buffer.concat([relayAddress, port]));
    const unexpected = [];
    tcp.on("data", (chunk) => unexpected.push(chunk));
    const [request, peer] = await packet;
    const [domain, destinationPort] = TARGETS[index];
    const end = 5 + domain.length;
    assert.deepEqual(request.subarray(0, 5), Buffer.from([0, 0, 0, 3, domain.length]));
    assert.equal(request.subarray(5, end).toString(), domain);
    assert.equal(request.readUInt16BE(end), destinationPort);
    assert.deepEqual(request.subarray(end + 2, end + 10), STUN_REQUEST);
    assert.equal(request.length, end + 22);
    const txid = request.subarray(end + 10);

    return {
      closed, peer, txid,
      assertOpen() {
        assert.equal(tcp.destroyed || tcp.readableEnded, false);
        assert.equal(unexpected.length + tcp.readableLength, 0);
      },
      send(reply) {
        return new Promise((resolve, reject) => udp.send(reply, peer.port, peer.address,
          (error) => error ? reject(error) : resolve()));
      },
    };
  }

  return { proxy: parseProxy(`socks5://${userInfo}${address}:${server.address().port}`), connections, accept, associate, waitForConnection };
}

function stunReply(txid, { wrapper = IPV4, attrs = MAPPED_V4, tail = Buffer.alloc(0) } = {}) {
  const header = Buffer.from("010100002112a442", "hex");
  header.writeUInt16BE(attrs.length, 2);
  return Buffer.concat([wrapper, header, txid, attrs, tail]);
}

async function assertUdpClosed(peer) {
  const socket = createSocket("udp4");
  try {
    socket.bind(peer.port, peer.address);
    await event(socket, "listening");
  } finally {
    await new Promise((resolve) => socket.close(resolve));
  }
}

for (const replyFromFirst of [false, true]) {
  test(replyFromFirst ? "late first reply wins with both associations alive" : "silent pinned relay falls back to a second association", OPTIONS, async (t) => {
    const mock = await mockProxy(t);
    const probe = probeUdp(mock.proxy, 1200);
    const first = await mock.associate(0, { unspecified: true });
    first.assertOpen();
    const second = await Promise.race([
      mock.associate(1),
      first.closed.then(() => assert.fail("first connection closed while waiting for second request")),
    ]);
    first.assertOpen();
    second.assertOpen();
    assert.notEqual(first.peer.port, second.peer.port);
    assert.notDeepEqual(first.txid, second.txid);
    const winner = replyFromFirst ? first : second;
    await winner.send(stunReply(winner.txid));
    const elapsed = await probe;
    assert.ok(elapsed >= 380 && elapsed < 1200, `unexpected elapsed time: ${elapsed}`);
    await Promise.all([first.closed, second.closed]);
    await assertUdpClosed(first.peer);
    await assertUdpClosed(second.peer);
    assert.equal(mock.connections.length, 2);
  });
}

for (const replyFromFirst of [true, false]) {
  const name = replyFromFirst
    ? "dropping the second control before the greeting reply preserves the first association"
    : "serial fallback resumes after the first association closes";
  test(name, OPTIONS, async (t) => {
    const mock = await mockProxy(t);
    const probe = probeUdp(mock.proxy, 900);
    const first = await mock.associate(0);
    const second = await mock.waitForConnection(1);
    second.tcp.destroy();
    await second.closed;

    // Wait inside the serial cutover window to detect new connections or loss of the first control.
    await delay(120);
    first.assertOpen();
    assert.equal(mock.connections.length, 2);
    let winner = first;
    if (!replyFromFirst) {
      mock.connections[0].tcp.end();
      winner = await mock.associate(2);
    }
    await winner.send(stunReply(winner.txid));
    assert.notEqual(await probe, null);
    await Promise.all([first.closed, winner.closed]);
    await assertUdpClosed(first.peer);
    if (!replyFromFirst) await assertUdpClosed(winner.peer);
  });
}

test("serial fallback cuts over a silent first association and succeeds on the third target", OPTIONS, async (t) => {
  const mock = await mockProxy(t);
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 900);
  const first = await mock.associate(0);
  first.assertOpen();
  const second = await mock.waitForConnection(1);
  second.tcp.destroy();
  await second.closed;
  await first.closed;
  assert.ok(performance.now() - started < 900, "first association must be cut over before the deadline");
  await assertUdpClosed(first.peer);
  const third = await mock.associate(2);
  await third.send(stunReply(third.txid));
  assert.notEqual(await probe, null);
  await Promise.all([third.closed]);
  await assertUdpClosed(third.peer);
  assert.equal(mock.connections.length, 3);
});

test("credentials permit a no-auth SOCKS5 server choice and skip RFC 1929", OPTIONS, async (t) => {
  const mock = await mockProxy(t, { userInfo: "user:pass@" });
  const probe = probeUdp(mock.proxy, 1200);
  const relay = await mock.associate(0, { auth: true, selected: 0 });
  await relay.send(stunReply(relay.txid));
  assert.notEqual(await probe, null);
  await relay.closed;
  assert.equal(mock.connections.length, 1);
});

test("credentials treat an unsupported SOCKS5 method as a protocol refusal", OPTIONS, async (t) => {
  const mock = await mockProxy(t, { userInfo: "user:pass@" });
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 1200);
  const first = await mock.accept(0, 2);
  first.tcp.write(Buffer.from([5, 0xff]));
  first.tcp.resume();
  assert.equal(await probe, null);
  assert.ok(performance.now() - started < 500);
  await first.closed;
  await delay(30);
  assert.equal(mock.connections.length, 1);
});

test("dropping the first control before the greeting reply stops the probe", OPTIONS, async (t) => {
  const mock = await mockProxy(t);
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 1200);
  const first = await mock.accept(0);
  first.tcp.end();
  assert.equal(await probe, null);
  assert.ok(performance.now() - started < 400);
  await first.closed;
  assert.equal(mock.connections.length, 1);
});

test("a SOCKS5 refusal on the second control closes the first association", OPTIONS, async (t) => {
  const mock = await mockProxy(t);
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 1200);
  const first = await mock.associate(0);
  const second = await mock.accept(1);
  first.assertOpen();
  second.tcp.write(Buffer.from([5, 0]));
  assert.deepEqual(await read(second.tcp, 10), ASSOCIATE);
  second.tcp.write(Buffer.from([5, 7, 0, 1]));
  second.tcp.resume();
  assert.equal(await probe, null);
  assert.ok(performance.now() - started < 800);
  await Promise.all([first.closed, second.closed]);
  await assertUdpClosed(first.peer);
  assert.equal(mock.connections.length, 2);
});

for (const usePeer of [false, true]) {
  test(`IPv4-mapped IPv6 ${usePeer ? "TCP peer" : "relay address"} uses a native IPv4 socket`, OPTIONS, async (t) => {
    const mock = await mockProxy(t);
    const nativeCreateSocket = dgram.createSocket;
    const families = [];
    dgram.createSocket = (family) => {
      families.push(family);
      return nativeCreateSocket(family);
    };
    syncBuiltinESMExports();
    try {
      const entry = usePeer ? { ...mock.proxy, host: "[::ffff:127.0.0.1]" } : mock.proxy;
      const advertised = usePeer ? Buffer.alloc(16) : Buffer.from("00000000000000000000ffff7f000001", "hex");
      const probe = probeUdp(entry, 1200);
      const relay = await mock.associate(0, { advertised });
      await relay.send(stunReply(relay.txid));
      assert.notEqual(await probe, null);
      await relay.closed;
      assert.deepEqual(families, ["udp4", "udp4"]); // Mock relay, then SDK.
    } finally {
      dgram.createSocket = nativeCreateSocket;
      syncBuiltinESMExports();
    }
  });
}

for (const recover of [false, true]) {
  test(recover ? "malformed STUN replies do not prevent a later valid reply" : "malformed STUN replies alone never succeed", OPTIONS, async (t) => {
    const mock = await mockProxy(t);
    const probe = probeUdp(mock.proxy, 600);
    const first = await mock.associate(0);
    const invalid = Buffer.from(first.txid);
    invalid[0] ^= 1;
    const fragmented = stunReply(first.txid);
    fragmented[2] = 1;
    for (const reply of [stunReply(invalid), stunReply(first.txid, { attrs: Buffer.alloc(0) }),
      stunReply(first.txid, { tail: Buffer.alloc(4) }), fragmented,
      stunReply(first.txid, { attrs: Buffer.from("00200008", "hex") }),
      stunReply(first.txid, { attrs: Buffer.from("0001000400010000", "hex") })]) {
      await first.send(reply);
    }
    if (recover) {
      first.assertOpen();
      await first.send(stunReply(first.txid, { wrapper: DOMAIN }));
      assert.notEqual(await probe, null);
      await first.closed;
      assert.equal(mock.connections.length, 1);
    } else {
      const second = await mock.associate(1);
      const third = await mock.associate(2);
      assert.equal(await probe, null);
      await Promise.all([first.closed, second.closed, third.closed]);
    }
  });
}

for (const [name, greeting, auth, associate] of [
  ["non-SOCKS5 version", [4, 0]],
  ["unoffered authentication method", [5, 2]],
  ["authentication failure", [5, 2], [1, 1]],
  ["invalid authentication version", [5, 2], [2, 0]],
  ["UDP_ASSOCIATE refusal", [5, 0], null, [5, 7, 0, 1]],
  ["invalid UDP_ASSOCIATE version", [5, 0], null, [4, 0, 0, 1]],
  ["unsupported relay ATYP", [5, 0], null, [5, 0, 0, 3]],
]) {
  test(`${name} stops after exactly one TCP connection`, OPTIONS, async (t) => {
    const mock = await mockProxy(t, { userInfo: auth ? "a:b@" : "" });
    const started = performance.now();
    const probe = probeUdp(mock.proxy, 1500);
    const { tcp, closed } = await mock.accept(0, auth ? 2 : 0);
    tcp.write(Buffer.from(greeting));
    if (auth) {
      assert.deepEqual(await read(tcp, 5), Buffer.from("\x01\x01a\x01b"));
      tcp.write(Buffer.from(auth));
    }
    if (associate) {
      assert.deepEqual(await read(tcp, 10), ASSOCIATE);
      tcp.write(Buffer.from(associate));
    }
    tcp.resume();
    assert.equal(await probe, null);
    assert.ok(performance.now() - started < 500);
    await closed;
    await delay(30);
    assert.equal(mock.connections.length, 1);
  });
}

test("target failures bypass the stagger and release all connections", OPTIONS, async (t) => {
  const mock = await mockProxy(t);
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 1500);
  for (let index = 0; index < TARGETS.length; index++) {
    const { tcp, closed } = await mock.accept(index);
    tcp.write(Buffer.from([5, 0]));
    assert.deepEqual(await read(tcp, 10), ASSOCIATE);
    tcp.write(Buffer.from([5, 0, 0, 1, 127, 0, 0, 1, 0, 0]));
    tcp.resume();
    await closed;
  }
  assert.equal(await probe, null);
  assert.ok(performance.now() - started < 500);
});

for (const unspecified of [false, true]) {
  test(`authenticated IPv6 relay (${unspecified ? "unspecified" : "explicit"} address)`, OPTIONS, async (t) => {
    const mock = await mockProxy(t, { host: "::1", userInfo: "user:pass@" });
    const probe = probeUdp(mock.proxy, 1200);
    const relay = await mock.associate(0, { auth: true, unspecified });
    await relay.send(stunReply(relay.txid, { wrapper: IPV6, attrs: MAPPED_V6 }));
    assert.notEqual(await probe, null);
    await relay.closed;
  });
}

test("a single deadline covers both UDP receive and stalled TCP handshake", OPTIONS, async (t) => {
  const mock = await mockProxy(t);
  const started = performance.now();
  const probe = probeUdp(mock.proxy, 450);
  const first = await mock.associate(0);
  const second = await mock.accept(1);
  second.tcp.write(Buffer.from([5]));
  second.tcp.resume();
  const third = await mock.accept(2);
  third.tcp.resume();
  assert.equal(await probe, null);
  const elapsed = performance.now() - started;
  assert.ok(elapsed >= 420 && elapsed < 700, `unexpected elapsed time: ${elapsed}`);
  await Promise.all([first.closed, second.closed, third.closed]);
  await assertUdpClosed(first.peer);
});

test("invalid scheme, timeouts and credentials fail before opening a TCP connection", OPTIONS, async (t) => {
  const { proxy, connections } = await mockProxy(t);
  for (const [entry, timeout] of [
    [{ ...proxy, scheme: "http" }, 900], [proxy, 0], [proxy, -1], [proxy, NaN],
    [{ ...proxy, password: "pass" }, 900], [{ ...proxy, username: "é".repeat(128) }, 900],
    [{ ...proxy, username: "user", password: "x".repeat(256) }, 900],
  ]) assert.equal(await probeUdp(entry, timeout), null);
  await delay(30);
  assert.equal(connections.length, 0);
});
