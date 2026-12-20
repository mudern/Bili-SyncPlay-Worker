use crate::room::{
    ANNOUNCEMENT_PROTOCOL_VERSION, Connection, MEMBER_DELTA_PROTOCOL_VERSION,
    RELAY_ELAPSED_PROTOCOL_VERSION, Room, VERSION, error, frame, is_firefox_extension_origin,
    new_code, protocol_version, valid_code,
};
use futures::{future::join_all, lock::Mutex};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::net::IpAddr;
use uuid::Uuid;
use worker::*;

const MAX_MESSAGE: usize = 8192;
const MAX_SOCKETS: usize = 10;
const MINUTE: u64 = 60_000;

fn now() -> u64 {
    js_sys::Date::now() as u64
}

fn handle_error(socket: &WebSocket, code: &str) {
    let _ = socket.send(&error(code));
}

fn response_error(code: &str) -> Result<Response> {
    Response::from_json(&Reply {
        error: Some(code.into()),
        ..Reply::default()
    })
}

fn origin_allowed(env: &Env, origin: &str) -> bool {
    if is_firefox_extension_origin(origin) {
        return true;
    }
    env.var("ALLOWED_ORIGINS").ok().is_some_and(|allowed| {
        allowed
            .to_string()
            .split(',')
            .any(|value| value.trim() == origin)
    })
}

async fn request<T: Serialize, R: DeserializeOwned>(
    env: &Env,
    binding: &str,
    name: &str,
    path: &str,
    payload: &T,
) -> Result<R> {
    let namespace = env.durable_object(binding)?;
    let stub = namespace.id_from_name(name)?.get_stub()?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(serde_json::to_string(payload)?.into()));
    let mut response = stub
        .fetch_with_request(Request::new_with_init(
            &format!("https://internal.invalid/{path}"),
            &init,
        )?)
        .await?;
    response.json().await
}

fn connection_check_response(env: &Env, origin: Option<&str>, method: Method) -> Result<Response> {
    let allowed = origin.is_some_and(|origin| origin_allowed(env, origin));
    let mut response = if method == Method::Options {
        Response::empty()?.with_status(204)
    } else if method == Method::Get {
        Response::from_json(&json!({"ok":true,"data":{"websocketAllowed":allowed}}))?
    } else {
        Response::from_json(&json!({
            "ok":false,
            "error":{"code":"method_not_allowed","message":"Method not allowed."}
        }))?
        .with_status(405)
    };
    let headers = response.headers_mut();
    headers.set("Content-Type", "application/json; charset=utf-8")?;
    headers.set("Cache-Control", "no-store")?;
    headers.set("Vary", "origin")?;
    if allowed && let Some(origin) = origin {
        headers.set("Access-Control-Allow-Origin", origin)?;
        headers.set("Access-Control-Allow-Methods", "GET, OPTIONS")?;
        headers.set("Access-Control-Allow-Headers", "content-type")?;
    }
    Ok(response)
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _: Context) -> Result<Response> {
    let path = req.path();
    if path == "/api/connection-check" {
        let origin = req.headers().get("Origin")?;
        return connection_check_response(&env, origin.as_deref(), req.method());
    }
    if req.method() == Method::Get
        && matches!(path.as_str(), "/" | "/health" | "/healthz" | "/readyz")
        && req.headers().get("Upgrade")?.is_none()
    {
        return Response::from_json(
            &json!({"ok":true,"service":"bili-syncplay-worker","protocolVersion":VERSION}),
        );
    }
    if path != "/" || req.method() != Method::Get {
        return Response::error("Not found", 404);
    }
    if !req
        .headers()
        .get("Upgrade")?
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
    {
        return Response::error("Expected WebSocket", 426);
    }
    match req.headers().get("Origin")? {
        Some(origin) if origin_allowed(&env, &origin) => {}
        Some(origin) => {
            console_warn!("websocket origin rejected: {}", origin);
            return Response::error("Origin not allowed", 403);
        }
        None => {
            console_warn!("websocket origin missing");
            return Response::error("Origin not allowed", 403);
        }
    }
    let ip = req
        .headers()
        .get("CF-Connecting-IP")?
        .and_then(|value| value.parse::<IpAddr>().ok());
    let gateway = ip
        .map(|value| value.to_string())
        .unwrap_or_else(|| "local".into());
    let namespace = env.durable_object("GATEWAYS")?;
    let stub = namespace.id_from_name(&gateway)?.get_stub()?;
    // Only the public Worker accepts upgrades. The gateway name is supplied
    // by Cloudflare's peer address, never by a client-provided header.
    let headers = Headers::new();
    headers.set("Upgrade", "websocket")?;
    let mut init = RequestInit::new();
    init.with_headers(headers);
    stub.fetch_with_request(Request::new_with_init(
        &format!("https://internal.invalid/connect/{gateway}"),
        &init,
    )?)
    .await
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Window {
    start: u64,
    count: u32,
}

impl Window {
    fn take(&mut self, now: u64, duration: u64, max: u32) -> bool {
        if now.saturating_sub(self.start) >= duration {
            self.start = now;
            self.count = 0;
        }
        if self.count >= max {
            return false;
        }
        self.count += 1;
        true
    }
}

fn legacy_session_version() -> u64 {
    1
}

#[derive(Deserialize, Serialize)]
struct Session {
    connection: Connection,
    room: Option<String>,
    connected_at: u64,
    commands: Window,
    // Include the window's start time for recovering after hibernation.
    messages: Window,
    #[serde(default = "legacy_session_version")]
    protocol_version: u64,
    // Monotonic-ish stamp of the first playback snapshot sent on this socket.
    #[serde(default)]
    first_playback_send: Option<u64>,
}

impl Session {
    fn accepts(&self, value: &Value) -> bool {
        value["type"] != "server:announcement"
            || self.protocol_version >= ANNOUNCEMENT_PROTOCOL_VERSION
    }

    fn stamp(&mut self, mut value: Value, at: u64) -> Value {
        if self.protocol_version >= RELAY_ELAPSED_PROTOCOL_VERSION
            && value["type"] == "room:state"
            && value["payload"]["playback"].is_object()
        {
            let first = *self.first_playback_send.get_or_insert(at);
            value["payload"]["relayElapsedMs"] = json!(at.saturating_sub(first));
        }
        value
    }
}

#[derive(Deserialize, Serialize)]
struct Command {
    code: String,
    kind: String,
    payload: Value,
    from: Connection,
}

#[derive(Default, Deserialize, Serialize)]
struct Reply {
    error: Option<String>,
    frames: Vec<Value>,
    joined: bool,
    left: bool,
    local: Vec<Delivery>,
}

#[derive(Deserialize, Serialize)]
struct Delivery {
    code: String,
    socket: String,
    frames: Vec<Value>,
    replaced: bool,
}

#[durable_object]
struct Gateway {
    state: State,
    env: Env,
    messages: Mutex<()>,
}

impl DurableObject for Gateway {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            messages: Mutex::new(()),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.method() == Method::Post && req.path() == "/deliver" {
            let delivery: Delivery = req.json().await?;
            self.deliver_local(delivery)?;
            return Response::from_json(&true);
        }
        let path = req.path();
        let Some(gateway) = path.strip_prefix("/connect/") else {
            return Response::error("Not found", 404);
        };
        if req.method() != Method::Get {
            return Response::error("Method not allowed", 405);
        }
        let _guard = self.messages.lock().await;
        let timestamp = now();
        let store = self.state.storage();
        let mut attempts: Window = store.get("attempts").await?.unwrap_or_default();
        if !attempts.take(timestamp, MINUTE, 20) {
            return Response::error("Too many connections", 429);
        }
        store.put("attempts", &attempts).await?;
        let mut active = 0;
        for socket in self.state.get_websockets() {
            if socket
                .deserialize_attachment::<Session>()?
                .is_some_and(|s| {
                    s.room.is_none() && timestamp.saturating_sub(s.connected_at) > 120_000
                })
            {
                let _ = socket.close(Some(1008), Some("join_timeout"));
            } else {
                active += 1;
            }
        }
        if active >= MAX_SOCKETS {
            return Response::error("Too many connections", 429);
        }
        let pair = WebSocketPair::new()?;
        let socket = Uuid::new_v4().to_string();
        self.state
            .accept_websocket_with_tags(&pair.server, &[&socket]);
        pair.server.serialize_attachment(Session {
            connection: Connection {
                gateway: gateway.into(),
                socket,
            },
            room: None,
            connected_at: timestamp,
            commands: Window::default(),
            messages: Window::default(),
            protocol_version: 1,
            first_playback_send: None,
        })?;
        Response::from_websocket(pair.client)
    }

    async fn websocket_message(
        &self,
        socket: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        if let Err(err) = self.handle_message(&socket, message).await {
            console_error!("websocket command failed: {}", err);
            handle_error(&socket, "internal_error");
        }
        Ok(())
    }

    async fn websocket_close(&self, socket: WebSocket, _: usize, _: String, _: bool) -> Result<()> {
        self.disconnect(&socket).await
    }

    async fn websocket_error(&self, socket: WebSocket, _: Error) -> Result<()> {
        self.disconnect(&socket).await
    }
}

impl Gateway {
    fn deliver_local(&self, delivery: Delivery) -> Result<()> {
        let at = now();
        for socket in self.state.get_websockets_with_tag(&delivery.socket) {
            let Some(mut session) = socket.deserialize_attachment::<Session>()? else {
                continue;
            };
            if session.room.as_deref() != Some(&delivery.code) {
                continue;
            }
            if delivery.replaced {
                let _ = socket.close(Some(4001), Some("session_replaced"));
                continue;
            }
            let mut stamped = Vec::new();
            for value in &delivery.frames {
                if session.accepts(value) {
                    stamped.push(session.stamp(value.clone(), at));
                }
            }
            socket.serialize_attachment(&session)?;
            for value in stamped {
                let _ = socket.send(&value);
            }
        }
        Ok(())
    }

    async fn handle_message(
        &self,
        socket: &WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let receive_time = now();
        let WebSocketIncomingMessage::String(text) = message else {
            handle_error(socket, "invalid_message");
            return Ok(());
        };
        if text.len() > MAX_MESSAGE {
            handle_error(socket, "payload_too_large");
            let _ = socket.close(Some(1009), Some("payload_too_large"));
            return Ok(());
        }
        let _guard = self.messages.lock().await;
        let Some(mut session) = socket.deserialize_attachment::<Session>()? else {
            return Ok(());
        };
        if !session.messages.take(receive_time, 10_000, 80) {
            handle_error(socket, "rate_limited");
            return Ok(());
        }
        socket.serialize_attachment(&session)?;
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            handle_error(socket, "invalid_message");
            return Ok(());
        };
        let payload = value.get("payload").cloned().unwrap_or(Value::Null);
        let Some(kind) = value["type"].as_str() else {
            handle_error(socket, "invalid_message");
            return Ok(());
        };
        let client_version = protocol_version(&payload).unwrap_or(1);
        if kind == "sync:ping" {
            match payload["clientSendTime"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                Some(client) => {
                    let _ = socket.send(&frame("sync:pong", json!({
                    "clientSendTime":client,"serverReceiveTime":receive_time,"serverSendTime":now()})));
                }
                None => handle_error(socket, "invalid_message"),
            }
            return Ok(());
        }
        let entering = matches!(kind, "room:create" | "room:join");
        let code = if entering {
            if session.room.is_some() {
                handle_error(socket, "invalid_message");
                return Ok(());
            }
            if !session.commands.take(receive_time, MINUTE, 10) {
                handle_error(socket, "rate_limited");
                return Ok(());
            }
            socket.serialize_attachment(&session)?;
            if kind == "room:create" {
                new_code()
            } else {
                let Some(code) = payload["roomCode"]
                    .as_str()
                    .map(str::to_ascii_uppercase)
                    .filter(|s| valid_code(s))
                else {
                    handle_error(socket, "invalid_message");
                    return Ok(());
                };
                code
            }
        } else {
            if !matches!(
                kind,
                "profile:update"
                    | "room:leave"
                    | "video:share"
                    | "playback:update"
                    | "sync:request"
            ) {
                handle_error(socket, "invalid_message");
                return Ok(());
            }
            let Some(code) = session.room.clone() else {
                handle_error(socket, "not_in_room");
                return Ok(());
            };
            code
        };
        let mut command = Command {
            code,
            kind: kind.into(),
            payload,
            from: session.connection.clone(),
        };
        for attempt in 0..4 {
            let reply: Reply =
                request(&self.env, "ROOMS", &command.code, "command", &command).await?;
            if reply.error.as_deref() == Some("code_collision") && attempt < 3 {
                command.code = new_code();
                continue;
            }
            if let Some(code) = reply.error {
                handle_error(
                    socket,
                    if code == "code_collision" {
                        "internal_error"
                    } else {
                        &code
                    },
                );
            }
            if reply.joined {
                session.room = Some(command.code.clone());
                session.protocol_version = client_version;
            }
            if reply.left {
                session.room = None;
            }
            let at = now();
            let mut stamped = Vec::new();
            for value in reply.frames {
                if session.accepts(&value) {
                    stamped.push(session.stamp(value, at));
                }
            }
            socket.serialize_attachment(&session)?;
            for value in stamped {
                let _ = socket.send(&value);
            }
            for delivery in reply.local {
                self.deliver_local(delivery)?;
            }
            break;
        }
        Ok(())
    }

    async fn disconnect(&self, socket: &WebSocket) -> Result<()> {
        let _guard = self.messages.lock().await;
        if let Some(mut session) = socket.deserialize_attachment::<Session>()?
            && let Some(code) = session.room.take()
        {
            socket.serialize_attachment(&session)?;
            let command = Command {
                code,
                kind: "disconnect".into(),
                payload: Value::Null,
                from: session.connection,
            };
            let reply: Reply =
                request(&self.env, "ROOMS", &command.code, "command", &command).await?;
            for delivery in reply.local {
                self.deliver_local(delivery)?;
            }
        }
        Ok(())
    }
}

#[durable_object]
struct RoomObject {
    state: State,
    env: Env,
    commands: Mutex<()>,
}

impl DurableObject for RoomObject {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            commands: Mutex::new(()),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.method() != Method::Post || req.path() != "/command" {
            return Response::error("Not found", 404);
        }
        let event: Command = req.json().await?;
        let _guard = self.commands.lock().await;
        let store = self.state.storage();
        let timestamp = now();
        let existing: Option<Room> = store.get("room").await?;
        let existing =
            existing.filter(|room| room.expires_at.is_none_or(|until| until > timestamp));
        let create = event.kind == "room:create";
        if create && existing.is_some() {
            return response_error("code_collision");
        }
        let mut room = match existing {
            Some(room) => room,
            None if create => Room::new(event.code.clone()),
            None => return response_error("room_not_found"),
        };
        let owner_before = room.resolved_owner_id().map(str::to_string);
        let mut reply = Reply::default();
        let mut delta = None;
        let mut state_broadcast = false;
        let mut replaced = None;
        match event.kind.as_str() {
            "room:create" | "room:join" => {
                let result = room.join(create, &event.payload, &event.from, timestamp);
                let (ack, old) = match result {
                    Ok(value) => value,
                    Err(code) => return response_error(code),
                };
                replaced = old.filter(|old| old != &event.from);
                reply.joined = true;
                reply.frames = vec![
                    ack,
                    frame("server:announcement", json!({"announcement":null})),
                    room.snapshot(now()),
                ];
                if let Some(member) = room.member_on(&event.from) {
                    delta = Some(frame(
                        "room:member-joined",
                        json!({"roomCode":room.code,"member":member}),
                    ));
                }
            }
            "disconnect" | "room:leave" => {
                let explicit = event.kind == "room:leave";
                if explicit
                    && !event.payload["memberToken"].is_null()
                    && let Err(code) =
                        room.control(&event.kind, &event.payload, &event.from, timestamp)
                {
                    return response_error(code);
                }
                if let Some(member) = room.leave(&event.from, explicit, timestamp) {
                    delta = Some(frame(
                        "room:member-left",
                        json!({"roomCode":room.code,"member":member}),
                    ));
                }
                reply.left = explicit;
            }
            _ => match room.control(&event.kind, &event.payload, &event.from, timestamp) {
                Ok(true) if event.kind == "sync:request" => {
                    reply.frames.push(room.snapshot(now()));
                    return Response::from_json(&reply);
                }
                Ok(true) => state_broadcast = true,
                Ok(false) => return Response::from_json(&reply),
                Err(code) => return response_error(code),
            },
        }
        store.put("room", &room).await?;
        if let Some(until) = room.expires_at {
            store
                .set_alarm(std::time::Duration::from_millis(
                    until.saturating_sub(now()),
                ))
                .await?;
        }
        if !create {
            let state = room.snapshot(now());
            let ownership_changed = owner_before != room.resolved_owner_id().map(str::to_string);
            let mut deliveries = Vec::new();
            for route in room.routes() {
                if reply.joined && route == &event.from {
                    continue;
                }
                let frames = if state_broadcast {
                    vec![state.clone()]
                } else if let Some(delta) = &delta {
                    // Older clients only understand full state snapshots;
                    // v2+ also get member deltas, plus a full resync when a
                    // membership change handed the shared video to someone
                    // else (their cached ownership would otherwise be stale).
                    if room.protocol_version_on(route) < MEMBER_DELTA_PROTOCOL_VERSION {
                        vec![state.clone()]
                    } else if ownership_changed {
                        vec![delta.clone(), state.clone()]
                    } else {
                        vec![delta.clone()]
                    }
                } else {
                    continue;
                };
                let delivery = Delivery {
                    code: room.code.clone(),
                    socket: route.socket.clone(),
                    frames,
                    replaced: false,
                };
                if route.gateway == event.from.gateway {
                    reply.local.push(delivery);
                } else {
                    deliveries.push(self.deliver(&route.gateway, delivery));
                }
            }
            if let Some(old) = &replaced {
                let delivery = Delivery {
                    code: room.code.clone(),
                    socket: old.socket.clone(),
                    frames: vec![],
                    replaced: true,
                };
                if old.gateway == event.from.gateway {
                    reply.local.push(delivery);
                } else {
                    deliveries.push(self.deliver(&old.gateway, delivery));
                }
            }
            join_all(deliveries).await;
        }
        Response::from_json(&reply)
    }

    async fn alarm(&self) -> Result<Response> {
        let _guard = self.commands.lock().await;
        let store = self.state.storage();
        if let Some(room) = store.get::<Room>("room").await?
            && let Some(until) = room.expires_at
        {
            let remaining = until.saturating_sub(now());
            if remaining == 0 {
                store.delete("room").await?;
            } else {
                store
                    .set_alarm(std::time::Duration::from_millis(remaining))
                    .await?;
            }
        }
        Response::ok("ok")
    }
}

impl RoomObject {
    async fn deliver(&self, gateway: &str, delivery: Delivery) {
        if request::<_, bool>(&self.env, "GATEWAYS", gateway, "deliver", &delivery)
            .await
            .is_err()
        {
            console_warn!("room delivery failed");
        }
    }
}
