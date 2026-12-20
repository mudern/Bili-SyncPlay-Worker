# Bili-SyncPlay-Worker

`Bili-SyncPlay-Worker`（Worker 名 `bili-syncplay-worker`）是 [Bili-SyncPlay](https://github.com/sky1wu/Bili-SyncPlay) 房间协议 v6 的 Cloudflare Workers 实现，用于给 BiliSail（哔帆）、BiliPai 和浏览器扩展的「一起看」功能提供自建同步服务。它在单个 Worker 内实现 WebSocket 接入与房间状态机，不包含上游服务的管理后台、公告发布和指标接口。

## 入口与绑定

- 公共 Worker 只接受 WebSocket 升级请求 `GET /`，并校验 `Origin` 在 `ALLOWED_ORIGINS` 白名单中。
- `GET /`、`/health`、`/healthz`、`/readyz` 返回健康检查和当前协议版本（`{"ok":true,"service":"bili-syncplay-worker","protocolVersion":6}`）。
- `Gateway` Durable Object：按来源 IP（`CF-Connecting-IP`）聚合连接，负责每 IP 连接数与消息速率限制，以及把房间广播投递到对应 WebSocket。
- `RoomObject` Durable Object：以 6 位房间码命名，持久化房间成员、共享视频、播放状态、序号与过期时间。
- 配置位于 `cloudflare.config.ts`，默认域名为 `bili-sync.muyanxin.cn`，允许的来源为 `https://bilisail.invalid`、`https://bilipai.invalid` 和两个浏览器扩展来源。自建或部署到其他域名时按需修改 `domains` 与 `ALLOWED_ORIGINS`。

## 命令

```bash
# Rust 单元测试（协议解析、房间规则、权限与容量）
npm test

# 构建 Worker 与 WASM
npm run build:wasm

# 本地开发（Vite + workerd，默认 http://127.0.0.1:5173/）
npm run dev

# 另一个终端运行端到端冒烟测试（默认 ws://localhost:5173/）
npm run smoke
# 或指定已部署的服务：
node scripts/smoke.mjs wss://your-domain.example/

# 部署（需要已登录 Cloudflare CLI 且有对应域名 zone）
npm run deploy
```

本地运行 `npm run dev` 前需要安装 Rust 工具链、`worker-build` 和 Node.js 依赖（`npm install`）。部署前需要执行 `cf auth login`，并确认当前账号拥有 `cloudflare.config.ts` 中的域名。`scripts/smoke.mjs` 覆盖来源校验、三人房间、邀请令牌校验、分 P 与番剧单集、播放/暂停/倍速同步、时钟探测、重连恢复、协议版本分流与 `relayElapsedMs`。

## 协议与行为

- 协议版本采用加法兼容：`room:create` / `room:join` 缺失 `protocolVersion` 时按 v1 处理，v1 及以上都接受（含未来版本）；小于 1 返回 `unsupported_protocol_version`，类型错误返回 `invalid_message`。
- `server:announcement` 仅发给 v5 及以上连接（当前始终为 `null`）；`room:member-joined` / `room:member-left` 增量仅发给 v2 及以上连接，v1 连接改为接收完整 `room:state`；共享归属变化或视频/播放状态变化时广播完整 `room:state`。
- `room:state` 每次下发都重新计算 `playbackAgeMs`。v6 及以上连接还会收到 `relayElapsedMs`（该连接首次发送含播放状态快照以来的毫秒数）。
- 共享视频只接受 `www.bilibili.com` 的 `/video/`、`/bangumi/play/`、`/festival/`、`/list/`、`/medialist/play/` 页面；比较身份时与协议 `parseBilibiliVideoRef` 一致（`BV...`、`BV...:pN`、`BV...:<cid>`、`ep...`/`ss...`），列表与活动页通过 `bvid`（及可选 `cid`/`p`）归一化到同一视频。
- 沿用协议字段上限：昵称 32 字符、标题 128 字符、URL 512 字符、`videoId` 128 字符并符合协议格式。
- 房间最多 8 个在线成员；成员掉线后保留席位 15 分钟（可用旧 `memberToken` 重连）；无人连接后房间保留 15 分钟，到期由 Durable Object alarm 删除。
- 播放控制沿用上游的 1.2 秒权威窗口简化实现：当前播放 `actorId` 在线时，其他成员的非显式更新会被忽略；显式 seek/倍速或当前 actor 离线后接受其他成员更新，旧 `seq` 被忽略。
- 限流：每 IP 每分钟最多 20 次 WebSocket 连接、同时最多 10 个连接；每分钟最多 10 次建房/进房；每连接每 10 秒最多 80 条消息；单条消息最大 8 KiB。

## 与上游服务的差异

- 不提供公告管理和 `/api/admin/*`、指标接口；公告状态固定为 `null`。
- 限流为固定的全局窗口，不是上游那样按消息类型细分的可配置限流。
- `relayElapsedMs` 使用 Worker 的 `Date.now()` 近似单调时间，极端墙钟跳变时不是严格单调；对 BiliSail 当前客户端无影响（客户端只读取 `playbackAgeMs`）。
- 未向上游贡献的客户端扩展协议字段会被忽略或按其加法兼容策略处理，不实现房间迁移、管理封禁等能力。

## 目录

- `src/edge.rs`：公共 Worker 入口、`Gateway` 与 `RoomObject` Durable Object、WebSocket 会话与投递。
- `src/room.rs`：纯房间状态机、协议校验、URL 归一化、播放状态与单元测试。
- `scripts/build-wasm.mjs`：调用 `worker-build` 并修正 Vite 的 WASM 模块导入。
- `scripts/smoke.mjs`：对本地或远端服务运行端到端协议冒烟测试。
