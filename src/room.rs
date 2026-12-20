use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use url::Url;
use uuid::Uuid;

pub const TTL: u64 = 15 * 60 * 1000;
pub const VERSION: u64 = 6;
pub const MIN_PROTOCOL_VERSION: u64 = 1;
pub const MEMBER_DELTA_PROTOCOL_VERSION: u64 = 2;
pub const ANNOUNCEMENT_PROTOCOL_VERSION: u64 = 5;
pub const RELAY_ELAPSED_PROTOCOL_VERSION: u64 = 6;
const MEMBER_LIMIT: usize = 8;
const DISPLAY_NAME_MAX_LENGTH: usize = 32;
const TITLE_MAX_LENGTH: usize = 128;
const URL_MAX_LENGTH: usize = 512;
const VIDEO_ID_MAX_LENGTH: usize = 128;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Connection {
    pub gateway: String,
    pub socket: String,
}

#[derive(Deserialize, Serialize)]
struct Member {
    id: String,
    token: String,
    name: String,
    connection: Option<Connection>,
    disconnected_until: u64,
    #[serde(default = "legacy_protocol_version")]
    protocol_version: u64,
}

fn legacy_protocol_version() -> u64 {
    MIN_PROTOCOL_VERSION
}

impl Member {
    fn public(&self) -> Value {
        json!({"id": self.id, "name": self.name})
    }
}

#[derive(Deserialize, Serialize)]
pub struct Room {
    pub code: String,
    join_token: String,
    members: Vec<Member>,
    shared: Option<Value>,
    playback: Option<Value>,
    authority_until: u64,
    sequences: Vec<(String, u64)>,
    pub expires_at: Option<u64>,
}

pub type ProtocolResult<T> = Result<T, &'static str>;

pub fn frame(kind: &str, payload: Value) -> Value {
    json!({"type":kind,"payload":payload})
}

pub fn error(code: &str) -> Value {
    frame(
        "error",
        json!({"code":code,"message":code.replace('_'," ")}),
    )
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn new_code() -> String {
    Uuid::new_v4().simple().to_string()[..6].to_ascii_uppercase()
}

pub fn valid_code(code: &str) -> bool {
    code.len() == 6
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Firefox assigns each extension install a bare `moz-extension://<uuid>`
/// origin. Like the reference server, accept any well-formed UUID origin in
/// addition to the static allowlist (the real authorization boundary is the
/// room and member tokens).
pub fn is_firefox_extension_origin(origin: &str) -> bool {
    let Some(host) = origin.strip_prefix("moz-extension://") else {
        return false;
    };
    let bytes = host.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
    })
}

fn token_matches(expected: &str, token: Option<&str>) -> bool {
    token.is_some_and(|value| bool::from(expected.as_bytes().ct_eq(value.as_bytes())))
}

/// Protocol versions are additive: versions above `VERSION` are accepted so
/// newer clients keep working, while versions below the minimum or malformed
/// values are rejected the same way the reference server does.
pub fn protocol_version(payload: &Value) -> ProtocolResult<u64> {
    match payload.get("protocolVersion") {
        None | Some(Value::Null) => Ok(MIN_PROTOCOL_VERSION),
        Some(value) => match value.as_u64() {
            Some(version) if version >= MIN_PROTOCOL_VERSION => Ok(version),
            Some(_) => Err("unsupported_protocol_version"),
            None => Err("invalid_message"),
        },
    }
}

fn name(payload: &Value) -> String {
    let candidate = payload["displayName"].as_str().unwrap_or("").trim();
    let clean: String = candidate
        .chars()
        .filter(|c| !c.is_control())
        .take(DISPLAY_NAME_MAX_LENGTH)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        "观众".to_string()
    } else {
        clean.to_string()
    }
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn positive_decimal(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(b'1'..=b'9')) && bytes.all(|b| b.is_ascii_digit())
}

fn valid_bvid(id: &str) -> bool {
    id.strip_prefix("BV")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn valid_video_base(id: &str) -> bool {
    valid_bvid(id)
        || ["av", "ep", "ss"]
            .iter()
            .any(|prefix| id.strip_prefix(prefix).is_some_and(digits))
}

/// Matches the protocol's `isVideoId` guard: `BV...`, `av123`, `ep456`,
/// `ss789`, optionally followed by `:p<page>` or `:<cid>`.
pub fn valid_video_id(id: &str) -> bool {
    if id.is_empty() || id.len() > VIDEO_ID_MAX_LENGTH {
        return false;
    }
    let (base, suffix) = match id.split_once(':') {
        Some((base, suffix)) => (base, Some(suffix)),
        None => (id, None),
    };
    if !valid_video_base(base) {
        return false;
    }
    match suffix {
        None => true,
        Some(suffix) => suffix
            .strip_prefix('p')
            .map_or_else(|| positive_decimal(suffix), positive_decimal),
    }
}

fn valid_list_segment(segment: &str) -> bool {
    segment == "watchlater" || segment.strip_prefix("ml").is_some_and(digits) || digits(segment)
}

/// Canonical video identity, matching the protocol's `parseBilibiliVideoRef`
/// video ids (`BV...`, `BV...:p2`, `BV...:<cid>`, `ep123`). List and festival
/// URLs resolve through their `bvid` (and optional `cid`/`p` query) so they
/// compare equal to the plain `/video/...` URL.
fn video_key(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > URL_MAX_LENGTH {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str() != Some("www.bilibili.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let mut segments = path.split('/').skip(1);
    let kind = segments.next()?;
    let id = segments.next()?;
    let query = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    let positive = |key: &str| query(key).filter(|value| positive_decimal(value));
    let with_part = |base: &str| -> Option<String> {
        if let Some(cid) = positive("cid") {
            Some(format!("{base}:{cid}"))
        } else if let Some(page) = positive("p") {
            Some(format!("{base}:p{page}"))
        } else if query("cid").is_some() || query("p").is_some() {
            None
        } else {
            Some(base.to_string())
        }
    };
    match kind {
        "video" => {
            if segments.next().is_some() {
                return None;
            }
            let valid = valid_bvid(id) || id.strip_prefix("av").is_some_and(digits);
            valid.then(|| with_part(id)).flatten()
        }
        "bangumi" if id == "play" => {
            let episode = segments.next()?;
            if segments.next().is_some() {
                return None;
            }
            ["ep", "ss"]
                .iter()
                .any(|prefix| episode.strip_prefix(prefix).is_some_and(digits))
                .then(|| episode.to_string())
        }
        "festival" => {
            if segments.next().is_some() {
                return None;
            }
            let bvid = query("bvid").filter(|id| valid_bvid(id))?;
            with_part(&bvid)
        }
        "list" => {
            if !valid_list_segment(id) || segments.next().is_some() {
                return None;
            }
            let bvid = query("bvid").filter(|id| valid_bvid(id))?;
            with_part(&bvid)
        }
        "medialist" => {
            if id != "play" {
                return None;
            }
            let segment = segments.next()?;
            if !valid_list_segment(segment) || segments.next().is_some() {
                return None;
            }
            let bvid = query("bvid").filter(|id| valid_bvid(id))?;
            with_part(&bvid)
        }
        _ => None,
    }
}

fn checked_playback(
    input: &Value,
    shared_url: &str,
    actor: &str,
    now: u64,
) -> ProtocolResult<Value> {
    let url = input["url"].as_str().ok_or("invalid_message")?;
    if video_key(shared_url)
        .zip(video_key(url))
        .is_none_or(|(a, b)| a != b)
    {
        return Err("invalid_message");
    }
    let time = input["currentTime"]
        .as_f64()
        .filter(|v| (0.0..=31_536_000.0).contains(v));
    let rate = input["playbackRate"]
        .as_f64()
        .filter(|v| (0.1..=16.0).contains(v));
    let state = input["playState"]
        .as_str()
        .filter(|v| matches!(*v, "playing" | "paused" | "buffering"));
    let seq = input["seq"]
        .as_u64()
        .filter(|v| *v <= 9_007_199_254_740_991);
    let updated = input["updatedAt"]
        .as_u64()
        .filter(|v| *v <= 9_007_199_254_740_991);
    let (Some(time), Some(rate), Some(state), Some(seq), Some(updated)) =
        (time, rate, state, seq, updated)
    else {
        return Err("invalid_message");
    };
    let mut playback = json!({
        "url":shared_url,"currentTime":time,"playState":state,"playbackRate":rate,
        "seq":seq,"updatedAt":updated,"serverTime":now,"actorId":actor
    });
    for key in ["userInitiated", "naturalEnd"] {
        if let Some(value) = input[key].as_bool() {
            playback[key] = json!(value);
        }
    }
    if let Some(value @ ("explicit-seek" | "explicit-ratechange")) = input["syncIntent"].as_str() {
        playback["syncIntent"] = json!(value);
    }
    Ok(playback)
}

impl Room {
    pub fn new(code: String) -> Self {
        Self {
            code,
            join_token: new_token(),
            members: vec![],
            shared: None,
            playback: None,
            authority_until: 0,
            sequences: vec![],
            expires_at: None,
        }
    }

    pub fn routes(&self) -> impl Iterator<Item = &Connection> {
        self.members
            .iter()
            .filter_map(|member| member.connection.as_ref())
    }

    pub fn member_on(&self, connection: &Connection) -> Option<Value> {
        self.members
            .iter()
            .find(|member| member.connection.as_ref() == Some(connection))
            .map(Member::public)
    }

    /// The member currently credited with the share: the stored sharer while
    /// online, otherwise the oldest online member (recomputed per snapshot,
    /// never persisted, so a reconnecting sharer takes it back).
    fn resolved_owner(&self) -> Option<&Member> {
        self.shared.as_ref()?;
        let stored = self
            .shared
            .as_ref()
            .and_then(|value| value["sharedByMemberId"].as_str());
        stored
            .and_then(|id| {
                self.members
                    .iter()
                    .find(|m| m.connection.is_some() && m.id == id)
            })
            .or_else(|| self.members.iter().find(|m| m.connection.is_some()))
    }

    pub fn resolved_owner_id(&self) -> Option<&str> {
        self.resolved_owner().map(|m| m.id.as_str())
    }

    pub fn protocol_version_on(&self, connection: &Connection) -> u64 {
        self.members
            .iter()
            .find(|member| member.connection.as_ref() == Some(connection))
            .map_or(MIN_PROTOCOL_VERSION, |member| member.protocol_version)
    }

    pub fn snapshot(&self, now: u64) -> Value {
        let mut shared = self.shared.clone();
        if let Some(value) = &mut shared {
            if let Some(owner) = self.resolved_owner() {
                value["sharedByMemberId"] = json!(owner.id);
                value["sharedByDisplayName"] = json!(owner.name);
            } else if let Some(object) = value.as_object_mut() {
                object.remove("sharedByMemberId");
                object.remove("sharedByDisplayName");
            }
        }
        let mut payload = json!({"roomCode":self.code,"sharedVideo":shared,"playback":self.playback,
            "members":self.members.iter().filter(|m| m.connection.is_some()).map(Member::public).collect::<Vec<_>>()});
        if let Some(time) = self
            .playback
            .as_ref()
            .and_then(|p| p["serverTime"].as_u64())
        {
            payload["playbackAgeMs"] = json!(now.saturating_sub(time));
        }
        frame("room:state", payload)
    }

    pub fn join(
        &mut self,
        create: bool,
        payload: &Value,
        connection: &Connection,
        now: u64,
    ) -> ProtocolResult<(Value, Option<Connection>)> {
        let version = protocol_version(payload)?;
        if !create && !token_matches(&self.join_token, payload["joinToken"].as_str()) {
            return Err("join_token_invalid");
        }
        self.members
            .retain(|m| m.connection.is_some() || m.disconnected_until > now);
        self.sequences
            .retain(|(id, _)| self.members.iter().any(|m| &m.id == id));
        let previous_member = self
            .members
            .iter()
            .position(|m| token_matches(&m.token, payload["memberToken"].as_str()));
        let mut previous_connection = None;
        let index = if let Some(index) = previous_member {
            if self.members[index].connection.is_none() && self.routes().count() >= MEMBER_LIMIT {
                return Err("room_full");
            }
            let member = &mut self.members[index];
            previous_connection = member.connection.replace(connection.clone());
            member.protocol_version = version;
            self.sequences.retain(|(id, _)| id != &member.id);
            index
        } else {
            if self.routes().count() >= MEMBER_LIMIT || self.members.len() >= 64 {
                return Err("room_full");
            }
            self.members.push(Member {
                id: Uuid::new_v4().to_string(),
                token: new_token(),
                name: name(payload),
                connection: Some(connection.clone()),
                disconnected_until: 0,
                protocol_version: version,
            });
            self.members.len() - 1
        };
        self.expires_at = None;
        let member = &self.members[index];
        let mut response = json!({"roomCode":self.code,"memberId":member.id,"memberToken":member.token,"serverProtocolVersion":VERSION});
        if create {
            response["joinToken"] = json!(self.join_token);
        }
        Ok((
            frame(
                if create {
                    "room:created"
                } else {
                    "room:joined"
                },
                response,
            ),
            previous_connection,
        ))
    }

    pub fn leave(&mut self, connection: &Connection, explicit: bool, now: u64) -> Option<Value> {
        let index = self
            .members
            .iter()
            .position(|m| m.connection.as_ref() == Some(connection))?;
        let member = self.members[index].public();
        if explicit {
            let removed = self.members.remove(index);
            self.sequences.retain(|(id, _)| id != &removed.id);
        } else {
            self.members[index].connection = None;
            self.members[index].disconnected_until = now + TTL;
        }
        if self.routes().next().is_none() {
            self.expires_at = Some(now + TTL);
        }
        Some(member)
    }

    pub fn control(
        &mut self,
        kind: &str,
        payload: &Value,
        connection: &Connection,
        now: u64,
    ) -> ProtocolResult<bool> {
        let index = self
            .members
            .iter()
            .position(|m| m.connection.as_ref() == Some(connection))
            .ok_or("not_in_room")?;
        let member = &self.members[index];
        if !token_matches(&member.token, payload["memberToken"].as_str()) {
            return Err("member_token_invalid");
        }
        let actor = member.id.clone();
        match kind {
            "profile:update" => {
                if payload["displayName"].as_str().is_none() {
                    return Err("invalid_message");
                }
                self.members[index].name = name(payload);
            }
            "video:share" => {
                let video = &payload["video"];
                let url = video["url"]
                    .as_str()
                    .filter(|url| video_key(url).is_some())
                    .ok_or("invalid_message")?;
                let id = video["videoId"]
                    .as_str()
                    .filter(|id| valid_video_id(id))
                    .ok_or("invalid_message")?;
                let title = video["title"]
                    .as_str()
                    .filter(|title| title.chars().count() <= TITLE_MAX_LENGTH)
                    .ok_or("invalid_message")?;
                let playback = payload
                    .get("playback")
                    .filter(|p| !p.is_null())
                    .map(|p| checked_playback(p, url, &actor, now))
                    .transpose()?;
                self.sequences.clear();
                if let Some(value) = &playback {
                    self.sequences
                        .push((actor.clone(), value["seq"].as_u64().unwrap_or_default()));
                }
                self.shared = Some(
                    json!({"url":url,"videoId":id,"title":title,"sharedByMemberId":actor,"sharedByDisplayName":member.name}),
                );
                self.playback = playback;
                self.authority_until = now + 1_200;
            }
            "playback:update" => {
                let url = self
                    .shared
                    .as_ref()
                    .and_then(|v| v["url"].as_str())
                    .ok_or("not_in_room")?;
                let playback = checked_playback(&payload["playback"], url, &actor, now)?;
                let seq = playback["seq"].as_u64().ok_or("invalid_message")?;
                let previous = self.sequences.iter_mut().find(|(id, _)| id == &actor);
                if previous.as_ref().is_some_and(|(_, old)| seq <= *old) {
                    return Ok(false);
                }
                let explicit =
                    playback["userInitiated"] == true || playback.get("syncIntent").is_some();
                let owner = self
                    .playback
                    .as_ref()
                    .and_then(|p| p["actorId"].as_str())
                    .or_else(|| {
                        self.shared
                            .as_ref()
                            .and_then(|p| p["sharedByMemberId"].as_str())
                    });
                if owner != Some(&actor)
                    && (now < self.authority_until || !explicit)
                    && owner.is_some_and(|id| {
                        self.members
                            .iter()
                            .any(|m| m.id == id && m.connection.is_some())
                    })
                {
                    return Ok(false);
                }
                if let Some((_, old)) = previous {
                    *old = seq;
                } else {
                    self.sequences.push((actor, seq));
                }
                if explicit {
                    self.authority_until = now + 1_200;
                }
                self.playback = Some(playback);
            }
            "room:leave" | "sync:request" => {}
            _ => return Err("invalid_message"),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str) -> Connection {
        Connection {
            gateway: "gateway".into(),
            socket: id.into(),
        }
    }

    #[test]
    fn reconnect_reuses_identity_and_explicit_leave_revokes_it() {
        let mut room = Room::new("ABC123".into());
        let (created, _) = room
            .join(true, &json!({"protocolVersion":6}), &route("1"), 100)
            .unwrap();
        let credentials = &created["payload"];
        assert_eq!(
            room.join(false, &json!({"joinToken":"wrong"}), &route("2"), 105),
            Err("join_token_invalid")
        );
        room.leave(&route("1"), false, 110).unwrap();
        assert_eq!(room.expires_at, Some(110 + TTL));
        let join =
            json!({"joinToken":credentials["joinToken"],"memberToken":credentials["memberToken"]});
        let (joined, _) = room.join(false, &join, &route("2"), 120).unwrap();
        assert_eq!(joined["payload"]["memberId"], credentials["memberId"]);
        assert_eq!(room.expires_at, None);
        room.leave(&route("2"), true, 130).unwrap();
        let (joined, _) = room.join(false, &join, &route("3"), 140).unwrap();
        assert_ne!(joined["payload"]["memberId"], credentials["memberId"]);
    }

    #[test]
    fn validates_host_and_separates_parts() {
        assert!(video_key("https://www.bilibili.com.evil.test/video/BV1ab411c7mD").is_none());
        assert!(video_key("https://www.bilibili.com@invalid.test/video/BV1ab411c7mD").is_none());
        assert_eq!(
            video_key("https://www.bilibili.com/video/BV1ab411c7mD").unwrap(),
            "BV1ab411c7mD"
        );
        assert_eq!(
            video_key("https://www.bilibili.com/video/BV1ab411c7mD?p=1").unwrap(),
            "BV1ab411c7mD:p1"
        );
        assert_eq!(
            video_key("https://www.bilibili.com/video/BV1ab411c7mD?p=2").unwrap(),
            "BV1ab411c7mD:p2"
        );
        assert_ne!(
            video_key("https://www.bilibili.com/video/BV1ab411c7mD?p=2"),
            video_key("https://www.bilibili.com/video/BV1ab411c7mD")
        );
        assert_eq!(
            video_key("https://www.bilibili.com/video/BV1ab411c7mD?cid=12345").unwrap(),
            "BV1ab411c7mD:12345"
        );
        assert_eq!(
            video_key("https://www.bilibili.com/bangumi/play/ep367149").unwrap(),
            "ep367149"
        );
        assert_eq!(
            video_key("https://www.bilibili.com/bangumi/play/ss3671").unwrap(),
            "ss3671"
        );
    }

    #[test]
    fn list_and_festival_urls_share_identity_with_video_urls() {
        let video = video_key("https://www.bilibili.com/video/BV1ab411c7mD?p=2");
        assert_eq!(
            video_key("https://www.bilibili.com/list/watchlater?bvid=BV1ab411c7mD&p=2"),
            video
        );
        assert_eq!(
            video_key("https://www.bilibili.com/list/ml1234?bvid=BV1ab411c7mD&p=2"),
            video
        );
        assert_eq!(
            video_key("https://www.bilibili.com/list/42?bvid=BV1ab411c7mD&p=2"),
            video
        );
        assert_eq!(
            video_key("https://www.bilibili.com/medialist/play/watchlater?bvid=BV1ab411c7mD&p=2"),
            video
        );
        assert_eq!(
            video_key("https://www.bilibili.com/festival/123?bvid=BV1ab411c7mD&cid=9988").unwrap(),
            "BV1ab411c7mD:9988"
        );
        assert!(video_key("https://www.bilibili.com/list/not-a-list?bvid=BV1ab411c7mD").is_none());
        assert!(video_key("https://www.bilibili.com/list/watchlater").is_none());
        assert!(video_key("https://www.bilibili.com/festival/123").is_none());
        assert!(video_key("https://www.bilibili.com/video/BV1ab411c7mD?p=0").is_none());
        assert!(video_key("https://www.bilibili.com/video/BV1ab411c7mD?cid=abc").is_none());
        assert!(
            video_key(&format!(
                "https://www.bilibili.com/video/BV1ab411c7mD?p={}",
                "1".repeat(600)
            ))
            .is_none()
        );
    }

    #[test]
    fn accepts_additive_protocol_versions_and_clamps_names() {
        assert_eq!(protocol_version(&json!({})).unwrap(), 1);
        assert_eq!(protocol_version(&json!({"protocolVersion": 1})).unwrap(), 1);
        assert_eq!(protocol_version(&json!({"protocolVersion": 6})).unwrap(), 6);
        assert_eq!(protocol_version(&json!({"protocolVersion": 9})).unwrap(), 9);
        assert_eq!(
            protocol_version(&json!({"protocolVersion": 0})),
            Err("unsupported_protocol_version")
        );
        assert_eq!(
            protocol_version(&json!({"protocolVersion": -1})),
            Err("invalid_message")
        );
        assert_eq!(
            protocol_version(&json!({"protocolVersion": 1.5})),
            Err("invalid_message")
        );
        let long = "名".repeat(80);
        let cleaned = name(&json!({"displayName": format!(" \u{0007}{long} ")}));
        assert_eq!(cleaned.chars().count(), DISPLAY_NAME_MAX_LENGTH);
        assert_eq!(name(&json!({"displayName": "   "})), "观众");
    }

    #[test]
    fn validates_video_ids_and_share_limits() {
        for id in [
            "BV1ab411c7mD",
            "BV1ab411c7mD:p2",
            "BV1ab411c7mD:9988",
            "av170001",
            "av170001:p3",
            "ep367149",
            "ss3671",
        ] {
            assert!(valid_video_id(id), "{id} should be accepted");
        }
        for id in [
            "",
            "video:1",
            "ep",
            "ep0x1",
            ":p2",
            "BV1ab411c7mD:p0",
            "ep1:",
            "x:y",
        ] {
            assert!(!valid_video_id(id), "{id} should be rejected");
        }

        let mut room = Room::new("ABC123".into());
        let host = route("host");
        room.join(true, &json!({"protocolVersion": 6}), &host, 100)
            .unwrap();
        let token = room.members[0].token.clone();
        let url = "https://www.bilibili.com/video/BV1ab411c7mD?p=2";
        let share = |title: String, video_id: &str| {
            json!({
                "memberToken": token,
                "video": {"url": url, "videoId": video_id, "title": title},
                "playback": null,
            })
        };
        assert_eq!(
            room.control(
                "video:share",
                &share("x".repeat(129), "BV1ab411c7mD:p2"),
                &host,
                200
            ),
            Err("invalid_message")
        );
        assert_eq!(
            room.control("video:share", &share("ok".into(), "video:1"), &host, 200),
            Err("invalid_message")
        );
        assert!(
            room.control(
                "video:share",
                &share("ok".into(), "BV1ab411c7mD:p2"),
                &host,
                200
            )
            .unwrap()
        );
        assert_eq!(room.shared.as_ref().unwrap()["videoId"], "BV1ab411c7mD:p2");
    }

    #[test]
    fn owner_keeps_authority_briefly_and_other_members_can_seek_later() {
        let mut room = Room::new("ABC123".into());
        let host = route("host");
        let guest = route("guest");
        let (created, _) = room
            .join(
                true,
                &json!({"protocolVersion": 6, "displayName": "Host"}),
                &host,
                100,
            )
            .unwrap();
        let join_token = created["payload"]["joinToken"]
            .as_str()
            .unwrap()
            .to_string();
        room.join(
            false,
            &json!({"joinToken": join_token, "protocolVersion": 6, "displayName": "Guest"}),
            &guest,
            110,
        )
        .unwrap();
        let host_token = room.members[0].token.clone();
        let guest_token = room.members[1].token.clone();
        let url = "https://www.bilibili.com/video/BV1ab411c7mD?p=2";
        let playback = |seq: u64, time: f64, user: bool| {
            json!({
                "url": url, "currentTime": time, "playState": "paused",
                "playbackRate": 1.0, "updatedAt": 1000, "seq": seq,
                "userInitiated": user,
            })
        };
        room.control(
            "video:share",
            &json!({
                "memberToken": host_token,
                "video": {"url": url, "videoId": "BV1ab411c7mD:p2", "title": "Part 2"},
                "playback": playback(1, 10.0, true),
            }),
            &host,
            1000,
        )
        .unwrap();

        // Non-owner, non-explicit ticks never move the timeline while the
        // current actor is still online.
        assert_eq!(
            room.control(
                "playback:update",
                &json!({"memberToken": guest_token, "playback": playback(2, 20.0, false)}),
                &guest,
                3000,
            ),
            Ok(false)
        );

        // Explicit controls inside the 1.2s window are treated as follows.
        assert_eq!(
            room.control(
                "playback:update",
                &json!({"memberToken": guest_token, "playback": playback(3, 30.0, true)}),
                &guest,
                1500,
            ),
            Ok(false)
        );
        // After the window closes, an explicit action is accepted.
        assert!(
            room.control(
                "playback:update",
                &json!({"memberToken": guest_token, "playback": playback(4, 30.0, true)}),
                &guest,
                2200,
            )
            .unwrap()
        );
        assert_eq!(room.playback.as_ref().unwrap()["currentTime"], 30.0);
        assert_eq!(
            room.playback.as_ref().unwrap()["actorId"],
            room.members[1].id
        );

        // Replaying an older sequence number from the same actor is ignored.
        assert_eq!(
            room.control(
                "playback:update",
                &json!({"memberToken": guest_token, "playback": playback(2, 5.0, true)}),
                &guest,
                2500,
            ),
            Ok(false)
        );

        // A non-explicit update from another member is ignored while the
        // current actor is online; an explicit action is accepted once the
        // authority window has passed.
        assert_eq!(
            room.control(
                "playback:update",
                &json!({"memberToken": host_token, "playback": playback(5, 31.0, false)}),
                &host,
                2600,
            ),
            Ok(false)
        );
        assert_eq!(
            room.control(
                "playback:update",
                &json!({"memberToken": host_token, "playback": playback(6, 32.0, true)}),
                &host,
                3300,
            ),
            Ok(false)
        );
        assert!(
            room.control(
                "playback:update",
                &json!({"memberToken": host_token, "playback": playback(7, 32.0, true)}),
                &host,
                3500,
            )
            .unwrap()
        );
        assert_eq!(
            room.playback.as_ref().unwrap()["actorId"],
            room.members[0].id
        );
    }

    #[test]
    fn enforces_member_limit_and_keeps_disconnected_seats() {
        let mut room = Room::new("ABC123".into());
        let host = route("0");
        let (created, _) = room
            .join(true, &json!({"protocolVersion": 6}), &host, 100)
            .unwrap();
        let join_token = created["payload"]["joinToken"]
            .as_str()
            .unwrap()
            .to_string();
        let mut tokens = vec![
            created["payload"]["memberToken"]
                .as_str()
                .unwrap()
                .to_string(),
        ];
        for index in 1..MEMBER_LIMIT {
            let connection = route(&index.to_string());
            let (joined, _) = room
                .join(
                    false,
                    &json!({"joinToken": join_token, "protocolVersion": 6, "displayName": format!("m{index}")}),
                    &connection,
                    100,
                )
                .unwrap();
            tokens.push(
                joined["payload"]["memberToken"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let extra = route("extra");
        assert_eq!(
            room.join(
                false,
                &json!({"joinToken": join_token, "protocolVersion": 6}),
                &extra,
                100,
            ),
            Err("room_full")
        );

        // A disconnected member keeps its seat until its TTL expires and can
        // reconnect with the same token even when the room is full.
        room.leave(&route("1"), false, 200).unwrap();
        let reconnect = route("reconnect");
        let (joined, _) = room
            .join(
                false,
                &json!({"joinToken": join_token, "memberToken": tokens[1], "protocolVersion": 6}),
                &reconnect,
                300,
            )
            .unwrap();
        assert_eq!(joined["payload"]["memberToken"], tokens[1]);

        // After a disconnected seat's TTL passes, it is pruned by the next join
        // and the token becomes a fresh seat instead of being reused.
        room.leave(&route("2"), false, 400).unwrap();
        let later = 400 + TTL + 1;
        let (fresh, _) = room
            .join(
                false,
                &json!({"joinToken": join_token, "memberToken": tokens[2], "protocolVersion": 6}),
                &route("late"),
                later,
            )
            .unwrap();
        assert_ne!(fresh["payload"]["memberToken"], tokens[2]);
    }

    #[test]
    fn room_expires_after_everyone_leaves_and_clears_on_rejoin() {
        let mut room = Room::new("ABC123".into());
        let host = route("host");
        let (created, _) = room
            .join(true, &json!({"protocolVersion": 6}), &host, 100)
            .unwrap();
        let join_token = created["payload"]["joinToken"]
            .as_str()
            .unwrap()
            .to_string();
        let member_token = created["payload"]["memberToken"].as_str().unwrap();
        room.leave(&host, false, 200).unwrap();
        assert_eq!(room.expires_at, Some(200 + TTL));
        let (rejoined, _) = room
            .join(
                false,
                &json!({"joinToken": join_token, "memberToken": member_token}),
                &route("new"),
                300,
            )
            .unwrap();
        assert_eq!(
            rejoined["payload"]["memberId"],
            created["payload"]["memberId"]
        );
        assert_eq!(room.expires_at, None);
        // Reconnect with the old token keeps identity only while within TTL;
        // a fresh join after explicit leave gets a new member id.
        room.leave(&route("new"), true, 310).unwrap();
        assert!(room.expires_at.is_some());
        let (after_leave, _) = room
            .join(
                false,
                &json!({"joinToken": join_token, "memberToken": member_token}),
                &route("after"),
                320,
            )
            .unwrap();
        assert_ne!(
            after_leave["payload"]["memberId"],
            created["payload"]["memberId"]
        );
    }
    #[test]
    fn accepts_bare_firefox_extension_origins() {
        assert!(is_firefox_extension_origin(
            "moz-extension://2b83faf4-40af-4e98-a9aa-e63c93821add"
        ));
        assert!(!is_firefox_extension_origin(
            "moz-extension://2b83faf4-40af-4e98-a9aa-e63c93821add/"
        ));
        assert!(!is_firefox_extension_origin("moz-extension://not-a-uuid"));
        assert!(!is_firefox_extension_origin(
            "moz-extension://2B83FAF4-40AF-4E98-A9AA-E63C93821ADD"
        ));
        assert!(!is_firefox_extension_origin(
            "https://2b83faf4-40af-4e98-a9aa-e63c93821add"
        ));
    }
}
