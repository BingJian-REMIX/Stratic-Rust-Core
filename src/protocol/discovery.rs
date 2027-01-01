//! UDP 47624 capability discovery (SPEC §3.4 / §5): announce every 10 s,
//! keep peers fresh for 30 s, ignore our own broadcasts.

use super::messages::{
    self, new_uuid, now_secs, valid_announce, PeerDirectory, ANNOUNCE_INTERVAL_SECS, APP_ID,
    APP_VERSION, DISCOVERY_PORT, PROTOCOL_VERSION, PEER_TTL_SECS,
};
use serde_json::{json, Value};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn local_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("8.8.8.8:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// 构造 announce（SPEC §5.1）；只声明已实现能力。
pub fn build_announce(
    instance_id: &str,
    device_id: &str,
    port: u16,
    ip: &str,
    status: &str,
) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "announce",
        "id": new_uuid(),
        "app_id": APP_ID,
        "device_id": device_id,
        "instance_id": instance_id,
        "ip": ip,
        "port": port,
        "protocol_version": PROTOCOL_VERSION,
        "app_version": APP_VERSION,
        "capabilities": messages::CAPABILITIES,
        "status": status,
        "trust_required": true,
        "link": { "can_initiate_quic": true, "can_host_quic": true },
        "ttl": PEER_TTL_SECS,
        "ts": now_secs(),
    })
}

/// 绑定发现端口：启用 SO_REUSEADDR，与其他生态应用的 47624 监听共存。
pub fn bind_socket(port: u16) -> Result<UdpSocket, String> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|error| format!("cannot create discovery socket: {error}"))?;
    socket
        .set_reuse_address(true)
        .map_err(|error| format!("cannot set SO_REUSEADDR: {error}"))?;
    socket
        .set_broadcast(true)
        .map_err(|error| format!("cannot enable UDP broadcast: {error}"))?;
    socket
        .bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())
        .map_err(|error| format!("cannot bind discovery UDP port {port}: {error}"))?;
    Ok(socket.into())
}

pub struct DiscoveryBeacon {
    pub socket: UdpSocket,
    pub target: SocketAddr,
    pub interval: Duration,
}

impl DiscoveryBeacon {
    pub fn new(socket: UdpSocket, target_ip: Option<IpAddr>, port: u16) -> Self {
        Self {
            socket,
            target: SocketAddr::new(
                target_ip.unwrap_or(IpAddr::V4(Ipv4Addr::BROADCAST)),
                port,
            ),
            interval: Duration::from_secs(ANNOUNCE_INTERVAL_SECS),
        }
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// 单线程收发循环：立即广播一次，之后每 `interval` 广播一次；读取超时
    /// 200 ms 以便及时响应停止信号。
    pub fn run(
        self,
        stop: Arc<AtomicBool>,
        peers: Arc<Mutex<PeerDirectory>>,
        announce: impl Fn() -> Value + Send + Sync + 'static,
    ) {
        let _ = self
            .socket
            .set_read_timeout(Some(Duration::from_millis(200)));
        let mut last_sent: Option<Instant> = None;
        let mut buffer = [0u8; 65_535];
        while !stop.load(Ordering::Relaxed) {
            let due = last_sent
                .map(|at| at.elapsed() >= self.interval)
                .unwrap_or(true);
            if due {
                let payload = announce();
                if let Ok(bytes) = serde_json::to_vec(&payload) {
                    let _ = self.socket.send_to(&bytes, self.target);
                }
                last_sent = Some(Instant::now());
            }
            match self.socket.recv_from(&mut buffer) {
                Ok((n, _from)) => {
                    let Ok(value) = serde_json::from_slice::<Value>(&buffer[..n]) else {
                        continue;
                    };
                    // 忽略本实例自己的广播（同端口其他应用照常收入）。
                    if value.get("app_id").and_then(Value::as_str) == Some(APP_ID)
                        && value.get("instance_id").and_then(Value::as_str)
                            == announce().get("instance_id").and_then(Value::as_str)
                    {
                        continue;
                    }
                    if valid_announce(&value) {
                        if let Ok(mut directory) = peers.lock() {
                            directory.update(value);
                        }
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    }
}

pub fn default_discovery_port() -> u16 {
    DISCOVERY_PORT
}

pub fn app_version() -> &'static str {
    APP_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn announce_shape_is_valid() {
        let announce = build_announce("inst", &new_uuid(), 9000, "127.0.0.1", "online");
        assert!(valid_announce(&announce));
        assert_eq!(announce["app_id"], "rlrs.stratic");
        assert_eq!(announce["capabilities"].as_array().unwrap().len(), 3);
        assert_eq!(announce["link"]["can_host_quic"], true);
    }

    #[test]
    fn two_beacons_discover_each_other() {
        // 用回环高位端口模拟两个实例，避免占用真实 47624。
        let listener_port = {
            let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let a = bind_socket(listener_port).unwrap();
        let b = bind_socket(listener_port).unwrap();
        let peers_a = Arc::new(Mutex::new(PeerDirectory::default()));
        let peers_b = Arc::new(Mutex::new(PeerDirectory::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let device_a = new_uuid();
        let device_b = new_uuid();

        let beacon_a = DiscoveryBeacon::new(a, Some(IpAddr::V4(Ipv4Addr::BROADCAST)), listener_port)
            .with_interval(Duration::from_millis(100));
        let beacon_b = DiscoveryBeacon::new(b, Some(IpAddr::V4(Ipv4Addr::BROADCAST)), listener_port)
            .with_interval(Duration::from_millis(100));
        let pa = Arc::clone(&peers_a);
        let pb = Arc::clone(&peers_b);
        let sa = Arc::clone(&stop);
        let sb = Arc::clone(&stop);
        let da = device_a.clone();
        let db = device_b.clone();
        let ta = thread::spawn(move || {
            beacon_a.run(sa, pa, move || {
                let mut announce = build_announce("inst-a", &da, 9001, "127.0.0.1", "online");
                announce["app_id"] = json!("rlrs.stratic");
                announce
            });
        });
        let tb = thread::spawn(move || {
            beacon_b.run(sb, pb, move || {
                let mut announce = build_announce("inst-b", &db, 9002, "127.0.0.1", "online");
                announce["app_id"] = json!("rlrs.chert");
                announce
            });
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let a_seen = peers_a
                .lock()
                .unwrap()
                .query(Some("rlrs.chert"), None)
                .len();
            let b_seen = peers_b
                .lock()
                .unwrap()
                .query(Some("rlrs.stratic"), None)
                .len();
            if a_seen >= 1 && b_seen >= 1 {
                break;
            }
            assert!(Instant::now() < deadline, "discovery timeout");
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
        let _ = ta.join();
        let _ = tb.join();
    }
}
