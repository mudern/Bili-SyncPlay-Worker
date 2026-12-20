# Bili-SyncPlay-Worker

A Cloudflare Workers implementation of the [Bili-SyncPlay](https://github.com/sky1wu/Bili-SyncPlay) room protocol v6. It provides a self-hosted WebSocket room server for watch-together clients: connection handling and room state live in a single Worker with Durable Objects. It does not include the upstream admin panel, announcement publishing, or metrics endpoints.

## Endpoints and bindings

- The public Worker only accepts WebSocket upgrade requests at `GET /` and requires the `Origin` header to be in the `ALLOWED_ORIGINS` allowlist. Well-formed bare Firefox extension origins (`moz-extension://<uuid>`) are also accepted, matching the upstream server's per-install Firefox policy.
- `GET /`, `/health`, `/healthz`, and `/readyz` return a health check with the current protocol version:
  `{"ok":true,"service":"bili-syncplay-worker","protocolVersion":6}`.
- `GET /api/connection-check` reports whether the caller's `Origin` is allowed to open a WebSocket (`{"ok":true,"data":{"websocketAllowed":true}}`), with CORS headers only for allowed origins. Clients use this to distinguish an origin rejection from an unreachable server.
- `Gateway` Durable Object: groups connections by peer IP (`CF-Connecting-IP`), enforces per-connection and message rate limits, and delivers room broadcasts to the matching WebSockets.
- `RoomObject` Durable Object: named by the 6-character room code; persists members, the shared video, playback state, sequence numbers, and expiry.
- Configuration lives in `cloudflare.config.ts`. Set `worker.domains` and `ALLOWED_ORIGINS` for your own deployment; the checked-in file contains example defaults.

## Commands

```bash
# Rust unit tests (protocol parsing, room rules, authority, capacity)
npm test

# Build the Worker and WASM
npm run build:wasm

# Local development (Vite + workerd, http://127.0.0.1:5173/ by default)
npm run dev

# Run the end-to-end smoke test in another terminal (defaults to ws://localhost:5173/)
npm run smoke
# Or point it at a deployed server:
node scripts/smoke.mjs wss://your-domain.example/

# Deploy (requires Cloudflare CLI login and a zone for the configured domain)
npm run deploy
```

Before running `npm run dev`, install the Rust toolchain, `worker-build`, and Node.js dependencies (`npm install`). Before deploying, run `cf auth login` and confirm the account owns the domain configured in `cloudflare.config.ts`. `scripts/smoke.mjs` covers origin checks, a multi-peer room, invite token validation, video parts and bangumi episodes, play/pause/rate sync, clock probing, reconnect recovery, protocol version gating, and `relayElapsedMs`.

## Protocol behavior

- Protocol versions are additive: a missing `protocolVersion` on `room:create` / `room:join` is treated as v1, and every version >= 1 (including future versions) is accepted. Versions below 1 return `unsupported_protocol_version`; malformed values return `invalid_message`.
- `server:announcement` is sent only to v5+ connections (currently always `null`). `room:member-joined` / `room:member-left` deltas are sent only to v2+ connections; v1 connections receive a full `room:state` instead. A full `room:state` is broadcast when share ownership changes or when the shared video or playback state changes.
- `playbackAgeMs` is recomputed on every `room:state` send. v6+ connections also receive `relayElapsedMs` (milliseconds since the first playback-bearing snapshot on that connection).
- Shared videos are limited to `www.bilibili.com` `/video/`, `/bangumi/play/`, `/festival/`, `/list/`, and `/medialist/play/` pages. Identity comparison matches the protocol's `parseBilibiliVideoRef`: `BV...`, `BV...:pN`, `BV...:<cid>`, `ep...`, and `ss...`; list and festival URLs resolve through `bvid` (plus optional `cid`/`p`) to the same video.
- Protocol field limits are enforced: display names up to 32 characters, titles up to 128, URLs up to 512, and `videoId` up to 128 characters in the protocol format.
- A room supports up to 8 online members. A disconnected member keeps its seat for 15 minutes (reconnect with the old `memberToken`); an empty room is retained for 15 minutes and deleted by a Durable Object alarm after expiry.
- Playback control uses a simplified 1.2-second authority window: while the current playback `actorId` is online, non-explicit updates from other members are ignored. Explicit seek/rate changes, or the current actor going offline, allow other members to update the room; stale `seq` values are ignored.
- Limits: up to 20 WebSocket connections per IP per minute and 10 concurrent connections per IP; up to 10 create/join commands per minute; up to 80 messages per connection per 10 seconds; messages up to 8 KiB.

## Differences from the upstream server

- No announcement management, `/api/admin/*`, or metrics endpoints; the announcement state is always `null`.
- Rate limits are fixed global windows rather than the upstream configurable per-message-type limits.
- `relayElapsedMs` uses the Worker's `Date.now()` as an approximate monotonic clock, so it is not strictly monotonic across wall-clock jumps.
- Upstream features such as room migration and admin bans are not implemented.

## Layout

- `src/edge.rs`: public Worker entrypoint, `Gateway` and `RoomObject` Durable Objects, WebSocket sessions, and delivery.
- `src/room.rs`: pure room state machine, protocol validation, URL normalization, playback state, and unit tests.
- `scripts/build-wasm.mjs`: invokes `worker-build` and fixes up the Vite WASM module import.
- `scripts/smoke.mjs`: end-to-end protocol smoke test against a local or remote server.
