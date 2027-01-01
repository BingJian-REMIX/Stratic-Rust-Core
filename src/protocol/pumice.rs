//! Blocking loopback HTTP client for the `pumice-daemon` v0.2 control plane.
//!
//! Pumice only carries byte streams and service routes; this client registers
//! `rlrs.stratic -> control port` (SPEC §3.2) and never parses RLRS semantics.
//! Mirrors `Rlrs.Protocol.PumiceBridge` / Geode `ecosystem/pumice.rs`.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

pub struct PumiceClient {
    port: u16,
    timeout: Duration,
}

impl PumiceClient {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(port: u16, timeout: Duration) -> Self {
        Self { port, timeout }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let addr = format!("127.0.0.1:{}", self.port);
        let resolved = addr
            .to_socket_addrs()
            .map_err(|error| format!("invalid daemon address: {error}"))?
            .next()
            .ok_or_else(|| "invalid daemon address".to_string())?;
        let mut stream = TcpStream::connect_timeout(&resolved, self.timeout).map_err(|_| {
            format!(
                "pumice-daemon 未运行（127.0.0.1:{}），请先启动守护进程",
                self.port
            )
        })?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));
        let body_text = body.map(|value| value.to_string()).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUser-Agent: stratic/{}\r\nAccept: application/json\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            self.port,
            super::messages::APP_VERSION,
            body_text.len(),
            body_text
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("daemon request failed: {error}"))?;
        stream.flush().ok();

        let mut raw = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut expected_total: Option<usize> = None;
        loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|error| format!("daemon response read failed: {error}"))?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if raw.len() > MAX_RESPONSE_BYTES {
                return Err("daemon response exceeds 2 MiB".into());
            }
            if expected_total.is_none() {
                if let Some(pos) = find_bytes(&raw, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..pos]).to_string();
                    let length = head.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    });
                    if let Some(length) = length {
                        expected_total = Some(pos + 4 + length);
                    }
                }
            }
            if let Some(total) = expected_total {
                if raw.len() >= total {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&raw);
        let (head, payload) = text
            .split_once("\r\n\r\n")
            .ok_or_else(|| "malformed daemon HTTP response".to_string())?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| "malformed daemon HTTP status".to_string())?;
        let value: Value = serde_json::from_str(payload.trim())
            .map_err(|error| format!("malformed daemon JSON: {error}"))?;
        if (200..300).contains(&status) && value.get("ok").and_then(Value::as_bool) != Some(false) {
            return Ok(value);
        }
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
            .unwrap_or("E_DAEMON_ERROR");
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
            .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
            .unwrap_or("daemon error");
        Err(format!("{code}: {message}"))
    }

    pub fn status(&self) -> Result<Value, String> {
        self.request("GET", "/v1/status", None)
    }

    pub fn register_service(&self, name: &str, port: u16, owner: &str) -> Result<Value, String> {
        self.request(
            "POST",
            "/v1/services",
            Some(&json!({ "name": name, "port": port, "owner": owner })),
        )
    }

    pub fn unregister_service(&self, name: &str, owner: &str) -> Result<Value, String> {
        self.request(
            "POST",
            "/v1/services/unregister",
            Some(&json!({ "name": name, "owner": owner })),
        )
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    type Seen = Arc<Mutex<Vec<(String, String)>>>;

    fn mock_daemon(status: &'static str, payload: &'static str) -> (u16, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let request_line = text.lines().next().unwrap_or("").to_string();
                let body = text
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_default();
                seen_clone.lock().unwrap().push((request_line, body));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, seen)
    }

    #[test]
    fn registers_and_unregisters_service() {
        let (port, seen) = mock_daemon("201 Created", r#"{"ok":true,"service":{"name":"rlrs.stratic","port":8927}}"#);
        let client = PumiceClient::new(port);
        let reply = client.register_service("rlrs.stratic", 8927, "stratic:1").unwrap();
        assert_eq!(reply["service"]["name"], "rlrs.stratic");
        client.unregister_service("rlrs.stratic", "stratic:1").unwrap();
        let calls = seen.lock().unwrap();
        assert!(calls[0].0.starts_with("POST /v1/services "));
        let body: Value = serde_json::from_str(&calls[0].1).unwrap();
        assert_eq!(body["name"], "rlrs.stratic");
        assert_eq!(body["port"], 8927);
        assert_eq!(body["owner"], "stratic:1");
        assert!(calls[1].0.starts_with("POST /v1/services/unregister "));
    }

    #[test]
    fn error_response_preserves_code() {
        let (port, _) = mock_daemon(
            "409 Conflict",
            r#"{"ok":false,"code":"E_FORBIDDEN","error":"service owned by another process"}"#,
        );
        let client = PumiceClient::new(port);
        let error = client.register_service("rlrs.stratic", 1, "x").unwrap_err();
        assert!(error.starts_with("E_FORBIDDEN"), "unexpected error: {error}");
    }

    #[test]
    fn unreachable_daemon_reports_clear_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let error = PumiceClient::with_timeout(port, Duration::from_millis(300))
            .status()
            .unwrap_err();
        assert!(error.contains("pumice-daemon"), "unexpected error: {error}");
    }
}
