//! Application-layer auth for RLRS-Protocol v1.0 (SPEC §6 / §9).
//!
//! Token wire format is byte-compatible with `Rlrs.Protocol.DefaultTokenAuthority`:
//! `base64url(json).base64url(HMAC-SHA256(key, payload))` where the payload JSON
//! is `{app_id, device_id, capabilities, level, exp, nonce}` (level is numeric).
//! Until Lithic is wired into the ecosystem, each app persists its own random
//! `token.key` (the same transitional model as Breccia/Basalt).

use super::messages::{self, RlrsError, AUTH_REQUIRED, FORBIDDEN};
use crate::state::atomic_write;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const DEFAULT_L1_GRANT_SECS: u64 = 7 * 24 * 3600;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuthToken {
    pub app_id: String,
    pub device_id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub level: u8,
    pub exp: i64,
    #[serde(default)]
    pub nonce: String,
}

/// 与 `System.Security.Cryptography.HMACSHA256` 等价的纯 Rust 实现。
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        block[..digest.len()].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in &block {
        inner.update([byte ^ 0x36]);
    }
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    for byte in &block {
        outer.update([byte ^ 0x5c]);
    }
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub struct TokenAuthority {
    key: Vec<u8>,
}

impl TokenAuthority {
    pub fn from_key(key: Vec<u8>) -> Result<Self, String> {
        if key.is_empty() {
            return Err("token key must not be empty".to_string());
        }
        Ok(Self { key })
    }

    pub fn from_slice(key: &[u8]) -> Result<Self, String> {
        Self::from_key(key.to_vec())
    }

    /// 读取或生成 `token.key`（32 字节）。
    pub fn load_or_create(state_dir: &Path) -> Result<Self, String> {
        let file = state_dir.join("token.key");
        if let Ok(bytes) = fs::read(&file) {
            if bytes.len() >= 16 {
                return Ok(Self { key: bytes });
            }
        }
        let mut key = Vec::with_capacity(32);
        key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        fs::create_dir_all(state_dir)
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
        atomic_write(&file, &key)
            .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
        Ok(Self { key })
    }

    pub fn issue(
        &self,
        app_id: &str,
        device_id: &str,
        capabilities: &[String],
        level: u8,
        ttl_secs: u64,
    ) -> Result<String, String> {
        if !messages::is_app_id(app_id) {
            return Err(format!("非法 app_id：{app_id}"));
        }
        if !messages::is_uuid(device_id) {
            return Err(format!("非法 device_id（需要 UUID）：{device_id}"));
        }
        if level > 2 {
            return Err(format!("非法权限级别：{level}（应为 0/1/2）"));
        }
        let token = AuthToken {
            app_id: app_id.to_string(),
            device_id: device_id.to_lowercase(),
            capabilities: capabilities.to_vec(),
            level,
            exp: messages::now_secs() as i64 + ttl_secs as i64,
            nonce: uuid::Uuid::new_v4().simple().to_string(),
        };
        let body = serde_json::to_vec(&token).map_err(|error| error.to_string())?;
        let payload = URL_SAFE_NO_PAD.encode(body);
        let sig = URL_SAFE_NO_PAD.encode(hmac_sha256(&self.key, payload.as_bytes()));
        Ok(format!("{payload}.{sig}"))
    }

    pub fn validate(&self, encoded: &str) -> Option<AuthToken> {
        let (payload, sig) = encoded.split_once('.')?;
        if payload.is_empty() || sig.is_empty() {
            return None;
        }
        let expected = hmac_sha256(&self.key, payload.as_bytes());
        let actual = URL_SAFE_NO_PAD.decode(sig).ok()?;
        if !constant_time_eq(&expected, &actual) {
            return None;
        }
        let body = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let token: AuthToken = serde_json::from_slice(&body).ok()?;
        if token.exp <= messages::now_secs() as i64 {
            return None;
        }
        if !messages::is_app_id(&token.app_id) {
            return None;
        }
        Some(token)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentMode {
    /// Headless default: L1 首次确认 / L2 逐次确认都拒绝（E_AUTH_REQUIRED）。
    Deny,
    /// `--auto-consent`：自动化/自测模式下自动同意。
    AutoGrant,
}

struct GrantCache {
    l1_until: HashMap<String, u64>,
}

pub struct TrustPolicy {
    trust_file: std::path::PathBuf,
    trusted: HashSet<String>,
    grants: GrantCache,
    consent: ConsentMode,
    l1_grant_secs: u64,
}

fn trust_key(app_id: &str, device_id: &str) -> String {
    format!("{}|{}", device_id.to_lowercase(), app_id)
}

impl TrustPolicy {
    pub fn load(state_dir: &Path, consent: ConsentMode) -> Result<Self, String> {
        fs::create_dir_all(state_dir)
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
        let trust_file = state_dir.join("trust.json");
        let mut trusted = HashSet::new();
        if let Ok(text) = fs::read_to_string(&trust_file) {
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid {}: {error}", trust_file.display()))?;
            if let Some(items) = value.get("trusted").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text) = item.as_str() {
                        if let Some((device, app)) = text.split_once('|') {
                            if messages::is_uuid(device) && messages::is_app_id(app) {
                                trusted.insert(trust_key(app, device));
                            }
                        }
                    }
                }
            }
        }
        Ok(Self {
            trust_file,
            trusted,
            grants: GrantCache {
                l1_until: HashMap::new(),
            },
            consent,
            l1_grant_secs: DEFAULT_L1_GRANT_SECS,
        })
    }

    pub fn consent(&self) -> ConsentMode {
        self.consent
    }

    pub fn set_consent(&mut self, consent: ConsentMode) {
        self.consent = consent;
    }

    fn save(&self) -> Result<(), String> {
        let mut entries: Vec<&String> = self.trusted.iter().collect();
        entries.sort();
        let body = serde_json::json!({ "trusted": entries });
        let text = serde_json::to_string_pretty(&body).map_err(|error| error.to_string())?;
        atomic_write(&self.trust_file, text.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", self.trust_file.display()))
    }

    pub fn trust(&mut self, app_id: &str, device_id: &str) -> Result<(), String> {
        if !messages::is_app_id(app_id) {
            return Err(format!("非法 app_id：{app_id}"));
        }
        if !messages::is_uuid(device_id) {
            return Err(format!("非法 device_id（需要 UUID）：{device_id}"));
        }
        self.trusted.insert(trust_key(app_id, device_id));
        self.save()
    }

    pub fn untrust(&mut self, app_id: &str, device_id: &str) -> Result<(), String> {
        let key = trust_key(app_id, device_id);
        self.trusted.remove(&key);
        let prefix = format!("{key}|");
        self.grants.l1_until.retain(|k, _| !k.starts_with(&prefix));
        self.save()
    }

    pub fn list(&self) -> Vec<String> {
        let mut items: Vec<String> = self.trusted.iter().cloned().collect();
        items.sort();
        items
    }

    pub fn is_trusted(&self, app_id: &str, device_id: Option<&str>) -> bool {
        device_id
            .map(|device| self.trusted.contains(&trust_key(app_id, device)))
            .unwrap_or(false)
    }

    /// 信任名单 + 用户授权策略（对应 SDK `TrustPolicy.Check`）。
    pub fn check(
        &mut self,
        app_id: &str,
        device_id: Option<&str>,
        action: &str,
        level: u8,
    ) -> Result<(), RlrsError> {
        if level == 0 {
            return Ok(());
        }
        let Some(device) = device_id else {
            return Err(RlrsError::new(
                AUTH_REQUIRED,
                "L1/L2 请求必须携带 device_id",
            ));
        };
        let now = messages::now_secs();
        let grant_key = format!("{}|{}|{}", device.to_lowercase(), app_id, action);
        if level == 1 {
            if let Some(until) = self.grants.l1_until.get(&grant_key) {
                if *until > now {
                    return Ok(());
                }
            }
        }
        if !self.trusted.contains(&trust_key(app_id, device)) {
            return Err(RlrsError::new(
                FORBIDDEN,
                format!("{app_id} 不在本机信任名单内"),
            ));
        }
        match self.consent {
            ConsentMode::Deny => {
                return Err(RlrsError::new(
                    AUTH_REQUIRED,
                    "该操作需要用户显式授权，但未配置用户授权（headless 默认拒绝；可使用 --auto-consent）",
                ));
            }
            ConsentMode::AutoGrant => {}
        }
        if level == 1 {
            self.grants
                .l1_until
                .insert(grant_key, now + self.l1_grant_secs);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::messages::{endpoint, new_uuid};

    #[test]
    fn hmac_matches_rfc4231_vector() {
        // RFC 4231 test case 1.
        let key = [0x0b; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        let expected =
            hex_bytes("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
        assert_eq!(mac.to_vec(), expected);
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn token_roundtrip_and_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let auth = TokenAuthority::load_or_create(dir.path()).unwrap();
        let device = new_uuid();
        let token = auth
            .issue("rlrs.agate", &device, &["stratic.commitPush".into()], 2, 60)
            .unwrap();
        let parsed = auth.validate(&token).unwrap();
        assert_eq!(parsed.app_id, "rlrs.agate");
        assert_eq!(parsed.level, 2);
        assert_eq!(parsed.capabilities, vec!["stratic.commitPush".to_string()]);

        // 重新加载同一目录：token.key 持久化稳定。
        let auth2 = TokenAuthority::load_or_create(dir.path()).unwrap();
        assert!(auth2.validate(&token).is_some());

        // 篡改签名 / payload / 换密钥都失败。
        let mut bad = token.clone();
        bad.push('x');
        assert!(auth.validate(&bad).is_none());
        assert!(auth2.validate("invalid").is_none());

        let other = TokenAuthority::from_slice(&[7u8; 32]).unwrap();
        assert!(other.validate(&token).is_none());
    }

    #[test]
    fn expired_token_rejected() {
        let auth = TokenAuthority::from_slice(&[1u8; 32]).unwrap();
        let token = auth
            .issue("rlrs.agate", &new_uuid(), &[], 1, 0)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(auth.validate(&token).is_none());
    }

    #[test]
    fn token_payload_matches_csharp_shape() {
        let key = [3u8; 32];
        let auth = TokenAuthority::from_slice(&key).unwrap();
        let device = "11111111-2222-4333-8444-555555555555";
        let token = auth
            .issue("rlrs.stratic", device, &["stratic.triggerSync".into()], 1, 300)
            .unwrap();
        let (payload, sig) = token.split_once('.').unwrap();
        let body = URL_SAFE_NO_PAD.decode(payload).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        for field in ["app_id", "device_id", "capabilities", "level", "exp", "nonce"] {
            assert!(value.get(field).is_some(), "missing {field}");
        }
        assert_eq!(value["level"], 1);
        assert!(value["exp"].is_i64());
        let expected = URL_SAFE_NO_PAD.encode(hmac_sha256(&key, payload.as_bytes()));
        assert_eq!(sig, expected);
    }

    #[test]
    fn trust_policy_levels_and_consent() {
        let dir = tempfile::tempdir().unwrap();
        let device = new_uuid();
        let mut policy = TrustPolicy::load(dir.path(), ConsentMode::Deny).unwrap();
        let err = policy
            .check("rlrs.agate", Some(&device), "stratic.commitPush", 2)
            .unwrap_err();
        assert_eq!(err.code, FORBIDDEN);

        policy.trust("rlrs.agate", &device).unwrap();
        // 已信任但 headless 无授权：L1/L2 都需要显式授权。
        let err = policy
            .check("rlrs.agate", Some(&device), "stratic.triggerSync", 1)
            .unwrap_err();
        assert_eq!(err.code, AUTH_REQUIRED);

        policy.set_consent(ConsentMode::AutoGrant);
        assert!(policy
            .check("rlrs.agate", Some(&device), "stratic.triggerSync", 1)
            .is_ok());
        assert!(policy
            .check("rlrs.agate", Some(&device), "stratic.commitPush", 2)
            .is_ok());
        // L0 永远放行；缺 device_id 的 L1 被拒。
        assert!(policy.check("rlrs.chert", None, "PING", 0).is_ok());
        let err = policy
            .check("rlrs.stratic", None, "stratic.triggerSync", 1)
            .unwrap_err();
        assert_eq!(err.code, AUTH_REQUIRED);

        // 持久化：新实例读回信任名单。
        let reloaded = TrustPolicy::load(dir.path(), ConsentMode::Deny).unwrap();
        assert!(reloaded.is_trusted("rlrs.agate", Some(&device)));
        assert!(reloaded.list()[0].starts_with(&device.to_lowercase()));

        let _ = endpoint("rlrs.agate", &device, None);
    }
}
