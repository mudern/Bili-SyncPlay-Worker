import assert from "node:assert/strict";
import { once } from "node:events";
import WebSocket from "ws";

const endpoint = process.argv[2] ?? "ws://localhost:5173/";
const httpEndpoint = endpoint.replace(/^ws/, "http");
const health = await (await fetch(new URL("/health", httpEndpoint))).json();
assert.equal(health.ok, true);
assert.equal(health.protocolVersion, 6);
const allowedCheck = await (
  await fetch(new URL("/api/connection-check", httpEndpoint), {
    headers: { Origin: "https://bilisail.invalid" },
  })
).json();
assert.equal(allowedCheck.data.websocketAllowed, true);
const deniedCheck = await (
  await fetch(new URL("/api/connection-check", httpEndpoint), {
    headers: { Origin: "https://unlisted.invalid" },
  })
).json();
assert.equal(deniedCheck.data.websocketAllowed, false);
const timeout = AbortSignal.timeout(30_000);

async function connect(origin) {
  const socket = new WebSocket(endpoint, { origin });
  const events = [];
  socket.on("message", (message) => events.push(JSON.parse(message)));
  await once(socket, "open", { signal: timeout });
  return {
    send(type, payload) { socket.send(JSON.stringify({ type, payload })); },
    close() { socket.close(); },
    saw(type) { return events.some((e) => e.type === type); },
    async settle() { await new Promise((resolve) => setTimeout(resolve, 150)); },
    async take(type, predicate = () => true) {
      for (;;) {
        const index = events.findIndex((e) => e.type === type && predicate(e.payload));
        if (index >= 0) return events.splice(index, 1)[0].payload;
        const error = events.find((e) => e.type === "error");
        if (error && type !== "error") throw Error(JSON.stringify(error));
        timeout.throwIfAborted();
        await new Promise((resolve) => setTimeout(resolve, 20));
      }
    },
  };
}

await assert.rejects(connect("https://unlisted.invalid"), /403/);
await assert.rejects(connect("moz-extension://not-a-uuid"), /403/);
const firefox = await connect("moz-extension://2b83faf4-40af-4e98-a9aa-e63c93821add");
firefox.close();
const chrome = await connect("chrome-extension://lbmckljnginagfabglpfdepofoglfdkj");
const sail = await connect("https://bilisail.invalid");
const pai = await connect("https://bilipai.invalid");
const legacy = await connect("https://bilisail.invalid");
const future = await connect("https://bilisail.invalid");
let reconnect;
try {
  chrome.send("room:create", { protocolVersion: 6, displayName: "Extension" });
  const host = await chrome.take("room:created");
  assert.equal(host.serverProtocolVersion, 6);
  assert.match(host.roomCode, /^[A-Z0-9]{6}$/);
  assert.match(host.memberId, /^[A-Za-z0-9](?:[A-Za-z0-9:_-]{0,63})$/);
  const { roomCode, joinToken } = host;
  assert.equal((await chrome.take("server:announcement")).announcement, null);
  sail.send("room:join", { roomCode, joinToken: "invalid", protocolVersion: 6 });
  assert.equal((await sail.take("error")).code, "join_token_invalid");
  sail.send("room:join", { roomCode, joinToken, protocolVersion: 9, displayName: "BiliSail" });
  const member = await sail.take("room:joined");
  assert.equal(await sail.take("server:announcement").then((p) => p.announcement), null);
  await chrome.take("room:member-joined", (p) => p.member.id === member.memberId);
  // v4 is below the announcement protocol version (5) and must not receive it.
  legacy.send("room:join", { roomCode, joinToken, protocolVersion: 4, displayName: "Legacy" });
  const legacyMember = await legacy.take("room:joined");
  await legacy.take("room:state", (p) => p.members.some((m) => m.id === legacyMember.memberId));
  await legacy.settle();
  assert.equal(legacy.saw("server:announcement"), false);
  // Future protocol versions are accepted (additive compatibility).
  future.send("room:join", { roomCode, joinToken, protocolVersion: 7, displayName: "Future" });
  const futureMember = await future.take("room:joined");
  await future.take("server:announcement");
  pai.send("room:join", { roomCode, joinToken, protocolVersion: 6, displayName: "BiliPai" });
  const third = await pai.take("room:joined");
  await pai.take("room:state", (p) => p.members.length === 5);

  const url = "https://www.bilibili.com/video/BV1ab411c7mD?p=2";
  const playback = {
    url, currentTime: 10, playState: "playing", playbackRate: 1,
    updatedAt: Date.now(), serverTime: 0, actorId: host.memberId, seq: 1,
  };
  chrome.send("video:share", { memberToken: host.memberToken,
    video: { url, videoId: "BV1ab411c7mD:p2", title: "Part 2" }, playback });
  await pai.take("room:state", (p) => p.sharedVideo?.url === url);
  const firstRelay = (await sail.take("room:state", (p) => p.sharedVideo?.url === url))
    .relayElapsedMs;
  assert.ok(firstRelay === undefined || firstRelay >= 0);
  await new Promise((resolve) => setTimeout(resolve, 1_300));
  sail.send("playback:update", { memberToken: member.memberToken, playback: {
    ...playback, currentTime: 41, playState: "paused", playbackRate: 1.25,
    userInitiated: true, syncIntent: "explicit-seek", actorId: "wrong-actor"
  } });
  for (const client of [chrome, pai]) {
    const received = await client.take("room:state", (p) => p.playback?.currentTime === 41);
    assert.equal(received.playback.playState, "paused");
    assert.equal(received.playback.playbackRate, 1.25);
    assert.equal(received.playback.actorId, member.memberId);
    assert.ok(received.playbackAgeMs >= 0);
    if (client === pai) {
      assert.ok(received.relayElapsedMs >= 0);
    }
  }
  // v6 sockets receive the monotonic relay counter; v4 sockets do not.
  const relayUpdate = await sail.take("room:state", (p) => p.playback?.currentTime === 41);
  assert.ok(relayUpdate.relayElapsedMs > 0);
  assert.ok(relayUpdate.relayElapsedMs >= (firstRelay ?? 0));
  const legacyState = await legacy.take("room:state", (p) => p.playback?.currentTime === 41);
  assert.equal(legacyState.relayElapsedMs, undefined);

  {
    const timestamp = Date.now();
    sail.send("sync:ping", { clientSendTime: timestamp });
    const pong = await sail.take("sync:pong");
    assert.equal(pong.clientSendTime, timestamp);
    assert.ok(pong.serverSendTime >= pong.serverReceiveTime);
  }
  pai.close();
  await chrome.take("room:member-left", (p) => p.member.id === third.memberId);
  reconnect = await connect("https://bilipai.invalid");
  reconnect.send("room:join", { roomCode, joinToken, memberToken: third.memberToken, protocolVersion: 6 });
  assert.equal((await reconnect.take("room:joined")).memberId, third.memberId);
  await reconnect.take("room:state", (p) => p.playback?.currentTime === 41);

  const pgc = "https://www.bilibili.com/bangumi/play/ep367149";
  reconnect.send("video:share", { memberToken: third.memberToken,
    video: { url: pgc, videoId: "ep367149", title: "Episode" } });
  await chrome.take("room:state", (p) => p.sharedVideo?.url === pgc);
  console.log("Origin policy, Firefox extension origin, peers, invite validation, P2, cid keys, seek, pause, rate, clock, version gating, relay age, reconnect and episode passed.");
} finally {
  for (const client of [chrome, sail, pai, legacy, future, reconnect]) client?.close();
}
process.exit(0);
