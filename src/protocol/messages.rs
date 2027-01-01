//! RLRS-Protocol v1.0 message model, validation and peer directory.
//!
//! Mirrors `RLRS-Protocol/dotnet/src/Rlrs.Protocol` (SPEC §4/§5/§9/§11):
//! envelope validation, action levels, error codes, announce records and TTL
//! expiry. Business payloads stay as `serde_json::Value`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const PROTOCOL_VERSION: &str = "1.0";
pub const APP_ID: &str = "rlrs.stratic";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CONTROL_PATH: &str = "/rlrs";
pub const DISCOVERY_PORT: u16 = 47624;
pub const DEFAULT_DAEMON_PORT: u16 = 47626;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const MAX_SERVICE_NAME_BYTES: usize = 255;
pub const ANNOUNCE_INTERVAL_SECS: u64 = 10;
pub const PEER_TTL_SECS: u64 = 30;
pub const DEFAULT_REQUEST_TTL_SECS: i64 = 30;

/// 14 个生态成员的固定 `app_id`（SPEC §2）。
pub const APP_IDS: [&str; 14] = [
    "rlrs.brain",
    "rlrs.pumice",
    "rlrs.stratic",
    "rlrs.chert",
    "rlrs.basalt",
    "rlrs.breccia",
    "rlrs.lapidyn",
    "rlrs.geode",
    "rlrs.magnetite",
    "rlrs.rhyolite",
    "rlrs.bedrock",
    "rlrs.agate",
    "rlrs.lithic",
    "rlrs.cobble",
];

/// Stratic 实现的业务能力（SPEC §10 / registry/capabilities.json）。
/// 只声明已实现的能力（SPEC §5.3）。
pub const CAPABILITIES: [&str; 3] = [
    "stratic.commitPush",
    "stratic.syncArtifact",
    "stratic.triggerSync",
];

/// 作为事件接收方（Chert）的 action 名。
pub const ACTION_NOTIFY_CHANGE: &str = "stratic.notifyChange";

pub const ERROR_CODES: [&str; 12] = [
    "E_AUTH_REQUIRED",
    "E_AUTH_FAILED",
    "E_FORBIDDEN",
    "E_CAPABILITY_MISSING",
    "E_NOT_FOUND",
    "E_INVALID_PARAMS",
    "E_BUSY",
    "E_TIMEOUT",
    "E_TRANSFER_REJECTED",
    "E_HASH_MISMATCH",
    "E_UNSUPPORTED_VERSION",
    "E_ROUTE_NOT_FOUND",
];

pub const AUTH_REQUIRED: &str = "E_AUTH_REQUIRED";
pub const AUTH_FAILED: &str = "E_AUTH_FAILED";
pub const FORBIDDEN: &str = "E_FORBIDDEN";
pub const CAPABILITY_MISSING: &str = "E_CAPABILITY_MISSING";
pub const NOT_FOUND: &str = "E_NOT_FOUND";
pub const INVALID_PARAMS: &str = "E_INVALID_PARAMS";
pub const BUSY: &str = "E_BUSY";
pub const TIMEOUT: &str = "E_TIMEOUT";
pub const UNSUPPORTED_VERSION: &str = "E_UNSUPPORTED_VERSION";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RlrsError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl RlrsError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(code: &str, message: impl Into<String>, detail: Value) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            detail: Some(detail),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("code".into(), Value::String(self.code.clone()));
        map.insert("message".into(), Value::String(self.message.clone()));
        if let Some(detail) = &self.detail {
            map.insert("detail".into(), detail.clone());
        }
        Value::Object(map)
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn new_uuid() -> String {
    Uuid::new_v4().to_string()
}

pub fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

pub fn is_app_id(value: &str) -> bool {
    APP_IDS.contains(&value)
}

pub fn endpoint(app_id: &str, device_id: &str, instance_id: Option<&str>) -> Value {
    let mut map = Map::new();
    map.insert("app_id".into(), json!(app_id));
    map.insert("device_id".into(), json!(device_id));
    if let Some(instance_id) = instance_id {
        map.insert("instance_id".into(), json!(instance_id));
    }
    Value::Object(map)
}

fn valid_endpoint(value: &Value, require_device: bool) -> Result<(String, Option<String>), RlrsError> {
    let obj = value
        .as_object()
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "endpoint 必须是对象"))?;
    if !require_device && obj.len() > 3 || obj.len() > 3 {
        return Err(RlrsError::new(INVALID_PARAMS, "endpoint 字段过多"));
    }
    let app_id = obj
        .get("app_id")
        .and_then(Value::as_str)
        .filter(|s| is_app_id(s))
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "endpoint.app_id 不在 14 项注册表内"))?
        .to_string();
    let device_id = match obj.get("device_id") {
        None | Some(Value::Null) => {
            if require_device {
                return Err(RlrsError::new(INVALID_PARAMS, "endpoint.device_id 缺失"));
            }
            None
        }
        Some(value) => {
            let text = value
                .as_str()
                .filter(|s| is_uuid(s))
                .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "endpoint.device_id 必须是 UUID"))?;
            Some(text.to_string())
        }
    };
    if let Some(instance) = obj.get("instance_id") {
        if !instance.is_null() && !instance.as_str().map(is_uuid).unwrap_or(false) {
            return Err(RlrsError::new(INVALID_PARAMS, "endpoint.instance_id 必须是 UUID"));
        }
    }
    Ok((app_id, device_id))
}

/// 校验 action 语法：核心大写动作或 `<domain>.<verb>`（SPEC §2 / schema `$defs.action`）。
pub fn is_action(value: &str) -> bool {
    if matches!(value, "PING" | "PONG" | "DISCOVER" | "FILE_TRANSFER" | "EXEC_COMMAND") {
        return true;
    }
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let Some(dot) = value.find('.') else {
        return false;
    };
    if dot == 0 || dot + 1 >= bytes.len() {
        return false;
    }
    let domain = &value[..dot];
    let verb = &value[dot + 1..];
    domain
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && verb
            .bytes()
            .next()
            .map(|b| b.is_ascii_alphabetic())
            .unwrap_or(false)
        && verb
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// action 所需权限级别（SPEC §9 / registry/capabilities.json）。
pub fn action_level(action: &str) -> u8 {
    match action {
        "PING" | "PONG" | "DISCOVER" => 0,
        "EXEC_COMMAND" => 2,
        "stratic.commitPush" | "lithic.signChallenge" | "lithic.gitCredential" => 2,
        // 其余业务能力与 FILE_TRANSFER 均为 L1；未声明的 action 在能力检查阶段被拒。
        _ => 1,
    }
}

pub fn is_business_action(action: &str) -> bool {
    action.contains('.') && action != "auth.challenge" && action != "auth.verify"
}

#[derive(Debug, Clone)]
pub struct ParsedRequest {
    pub id: String,
    pub from: Value,
    pub from_app: String,
    pub from_device: Option<String>,
    pub to_app: String,
    pub to_device: Option<String>,
    pub action: String,
    pub params: Value,
    pub auth_token: Option<String>,
    pub ts: Option<i64>,
    pub ttl: Option<i64>,
}

#[derive(Debug)]
pub enum Incoming {
    Request(ParsedRequest),
    Event,
    Other,
}

fn effective_type(obj: &Map<String, Value>) -> &str {
    if let Some(kind) = obj.get("type").and_then(Value::as_str) {
        return kind;
    }
    if obj.contains_key("status") {
        "response"
    } else {
        "request"
    }
}

fn validate_envelope(obj: &Map<String, Value>) -> Result<(), RlrsError> {
    match obj.get("v").and_then(Value::as_str) {
        Some(v) if v == PROTOCOL_VERSION => {}
        Some(other) => {
            return Err(RlrsError::new(
                UNSUPPORTED_VERSION,
                format!("协议版本 {other} 不兼容，期望 {PROTOCOL_VERSION}"),
            ))
        }
        None => return Err(RlrsError::new(UNSUPPORTED_VERSION, "缺少协议版本 v")),
    }
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "id 必须是 UUID v4"))?;
    if !is_uuid(id) {
        return Err(RlrsError::new(INVALID_PARAMS, "id 必须是 UUID v4"));
    }
    Ok(())
}

/// 解析一条控制面文本帧（SPEC §4 / §11）。
pub fn parse_incoming(text: &str) -> Result<Incoming, RlrsError> {
    if text.trim().is_empty() || text.len() > MAX_FRAME_BYTES {
        return Err(RlrsError::new(INVALID_PARAMS, "控制面单帧为空或超过 1 MiB"));
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|error| RlrsError::new(INVALID_PARAMS, format!("JSON 解析失败：{error}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "消息体不是合法对象"))?;
    validate_envelope(obj)?;
    let id = obj["id"].as_str().unwrap_or_default().to_string();

    match effective_type(obj) {
        "request" => {
            let from = obj
                .get("from")
                .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "请求缺少 from"))?;
            let (from_app, from_device) = valid_endpoint(from, false)?;
            let to = obj
                .get("to")
                .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "请求缺少 to"))?;
            let (to_app, to_device) = valid_endpoint(to, false)?;
            let action = obj
                .get("action")
                .and_then(Value::as_str)
                .filter(|a| is_action(a))
                .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "请求缺少合法 action"))?
                .to_string();
            let params = obj
                .get("params")
                .filter(|p| p.is_object())
                .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "请求 params 必须是对象"))?
                .clone();
            let ttl = match obj.get("ttl") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let n = v
                        .as_i64()
                        .ok_or_else(|| RlrsError::new(INVALID_PARAMS, "ttl 必须是正整数"))?;
                    if n < 1 {
                        return Err(RlrsError::new(INVALID_PARAMS, "ttl 必须是正整数"));
                    }
                    Some(n)
                }
            };
            let ts = obj.get("ts").and_then(Value::as_i64);
            let auth_token = obj
                .get("auth")
                .and_then(|a| a.get("token"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(Incoming::Request(ParsedRequest {
                id,
                from: from.clone(),
                from_app,
                from_device,
                to_app,
                to_device,
                action,
                params,
                auth_token,
                ts,
                ttl,
            }))
        }
        "event" => {
            if !obj.get("from").map(|v| valid_endpoint(v, false).is_ok()).unwrap_or(false) {
                return Err(RlrsError::new(INVALID_PARAMS, "事件缺少合法 from"));
            }
            if !obj.get("action").and_then(Value::as_str).map(is_action).unwrap_or(false) {
                return Err(RlrsError::new(INVALID_PARAMS, "事件缺少合法 action"));
            }
            if !obj.get("params").map(Value::is_object).unwrap_or(false) {
                return Err(RlrsError::new(INVALID_PARAMS, "事件 params 必须是对象"));
            }
            Ok(Incoming::Event)
        }
        "announce" => {
            if !valid_announce(&value) {
                return Err(RlrsError::new(INVALID_PARAMS, "发现广播字段不完整或 app_id 非法"));
            }
            Ok(Incoming::Other)
        }
        "response" => Ok(Incoming::Other),
        other => Err(RlrsError::new(INVALID_PARAMS, format!("未知消息类型：{other}"))),
    }
}

pub fn valid_announce(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let app_ok = obj
        .get("app_id")
        .and_then(Value::as_str)
        .map(is_app_id)
        .unwrap_or(false);
    let device_ok = obj
        .get("device_id")
        .and_then(Value::as_str)
        .map(is_uuid)
        .unwrap_or(false);
    let ip_ok = obj.get("ip").and_then(Value::as_str).is_some();
    let port_ok = obj
        .get("port")
        .and_then(Value::as_u64)
        .map(|p| (1..=65535).contains(&p))
        .unwrap_or(false);
    let caps_ok = obj.get("capabilities").map(Value::is_array).unwrap_or(false);
    app_ok && device_ok && ip_ok && port_ok && caps_ok
}

pub fn response_ok(id: &str, result: Value) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "response",
        "id": id,
        "status": "ok",
        "result": result,
    })
}

pub fn response_status(id: &str, status: &str, result: Value) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "response",
        "id": id,
        "status": status,
        "result": result,
    })
}

pub fn response_error(id: &str, error: &RlrsError) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "response",
        "id": id,
        "status": "error",
        "error": error.to_json(),
    })
}

pub fn build_event(from: &Value, action: &str, params: Value) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "event",
        "id": new_uuid(),
        "from": from,
        "action": action,
        "params": params,
        "ts": now_secs(),
    })
}

/// 在线器官目录：按 announce 刷新，30 s 未刷新视为离线。
#[derive(Default)]
pub struct PeerDirectory {
    peers: HashMap<String, (Value, u64)>,
}

impl PeerDirectory {
    pub fn update(&mut self, announce: Value) -> bool {
        if !valid_announce(&announce) {
            return false;
        }
        let key = format!(
            "{}|{}|{}",
            announce.get("device_id").and_then(Value::as_str).unwrap_or_default(),
            announce.get("instance_id").and_then(Value::as_str).unwrap_or_default(),
            announce.get("app_id").and_then(Value::as_str).unwrap_or_default()
        );
        self.peers.insert(key, (announce, now_ms()));
        true
    }

    pub fn prune(&mut self) {
        let ttl_ms = PEER_TTL_SECS * 1000;
        let now = now_ms();
        self.peers.retain(|_, (_, seen)| now.saturating_sub(*seen) <= ttl_ms);
    }

    pub fn query(&mut self, filter_app: Option<&str>, filter_cap: Option<&str>) -> Vec<Value> {
        self.prune();
        let mut out: Vec<Value> = self
            .peers
            .values()
            .map(|(announce, _)| announce.clone())
            .filter(|a| {
                a.get("status").and_then(Value::as_str) != Some("offline")
                    && filter_app
                        .map(|app| a.get("app_id").and_then(Value::as_str) == Some(app))
                        .unwrap_or(true)
                    && filter_cap
                        .map(|cap| {
                            a.get("capabilities")
                                .and_then(Value::as_array)
                                .map(|caps| caps.iter().any(|c| c.as_str() == Some(cap)))
                                .unwrap_or(false)
                        })
                        .unwrap_or(true)
            })
            .collect();
        out.sort_by(|a, b| {
            let left = a.get("app_id").and_then(Value::as_str).unwrap_or_default();
            let right = b.get("app_id").and_then(Value::as_str).unwrap_or_default();
            left.cmp(right)
        });
        out
    }

    pub fn discover_result(&mut self, params: &Value) -> Value {
        let filter = params.get("filter");
        let app = filter.and_then(|f| f.get("app_id")).and_then(Value::as_str);
        let cap = filter
            .and_then(|f| f.get("capabilities"))
            .and_then(Value::as_str);
        json!({ "peers": self.query(app, cap) })
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: &str, params: Value) -> Value {
        json!({
            "v": "1.0",
            "type": "request",
            "id": new_uuid(),
            "from": endpoint("rlrs.agate", &new_uuid(), None),
            "to": endpoint(APP_ID, &new_uuid(), None),
            "action": action,
            "params": params,
            "ts": now_secs(),
            "ttl": 30,
        })
    }

    #[test]
    fn parses_valid_request() {
        let raw = request("stratic.commitPush", json!({"repo": "demo", "message": "m"})).to_string();
        match parse_incoming(&raw).unwrap() {
            Incoming::Request(req) => {
                assert_eq!(req.action, "stratic.commitPush");
                assert_eq!(req.from_app, "rlrs.agate");
                assert_eq!(req.params["repo"], "demo");
            }
            _ => panic!("expected request"),
        }
    }

    #[test]
    fn rejects_bad_version_action_id_and_params() {
        let mut bad = request("stratic.commitPush", json!({}));
        bad["v"] = json!("2.0");
        assert_eq!(parse_incoming(&bad.to_string()).unwrap_err().code, UNSUPPORTED_VERSION);

        let mut bad = request("stratic.commitPush", json!({}));
        bad["action"] = json!("Stratic.Bad!");
        assert_eq!(parse_incoming(&bad.to_string()).unwrap_err().code, INVALID_PARAMS);

        let mut bad = request("stratic.commitPush", json!({}));
        bad["id"] = json!("not-a-uuid");
        assert_eq!(parse_incoming(&bad.to_string()).unwrap_err().code, INVALID_PARAMS);

        let bad = request("stratic.commitPush", json!(["x"]));
        assert_eq!(parse_incoming(&bad.to_string()).unwrap_err().code, INVALID_PARAMS);

        let mut bad = request("stratic.commitPush", json!({}));
        bad["ttl"] = json!(0);
        assert_eq!(parse_incoming(&bad.to_string()).unwrap_err().code, INVALID_PARAMS);
    }

    #[test]
    fn action_levels_match_registry() {
        assert_eq!(action_level("PING"), 0);
        assert_eq!(action_level("stratic.commitPush"), 2);
        assert_eq!(action_level("stratic.syncArtifact"), 1);
        assert_eq!(action_level("stratic.triggerSync"), 1);
    }

    #[test]
    fn peer_directory_keeps_fresh_and_filters() {
        let mut dir = PeerDirectory::default();
        let mut announce = json!({
            "v": "1.0", "type": "announce", "id": new_uuid(),
            "app_id": "rlrs.chert", "device_id": new_uuid(), "instance_id": new_uuid(),
            "ip": "127.0.0.1", "port": 9000, "protocol_version": "1.0",
            "app_version": "2.6.0", "capabilities": ["stratic.notifyChange"],
            "status": "online", "ttl": 30
        });
        assert!(dir.update(announce.clone()));
        assert_eq!(dir.query(None, None).len(), 1);
        assert_eq!(dir.query(Some("rlrs.chert"), Some("stratic.notifyChange")).len(), 1);
        assert_eq!(dir.query(Some("rlrs.basalt"), None).len(), 0);

        announce["app_id"] = json!("not-an-app");
        assert!(!dir.update(announce));
    }

    #[test]
    fn expired_peer_is_pruned() {
        let mut dir = PeerDirectory::default();
        let announce = json!({
            "v": "1.0", "type": "announce", "id": new_uuid(),
            "app_id": "rlrs.chert", "device_id": new_uuid(),
            "ip": "127.0.0.1", "port": 9000, "capabilities": [],
            "status": "online"
        });
        assert!(dir.update(announce));
        // 手动把 seen 时间戳拨到 TTL 之前。
        for (_, (_, seen)) in dir.peers.iter_mut() {
            *seen = now_ms().saturating_sub((PEER_TTL_SECS + 5) * 1000);
        }
        assert!(dir.query(None, None).is_empty());
    }
}
