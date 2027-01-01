//! Minimal blocking RFC 6455 WebSocket server/client used by the `/rlrs`
//! control plane. Text frames only; no extensions, no TLS (loopback / Pumice
//! tunnel only). Keeps the crate free of async runtimes.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use sha1::{Digest, Sha1};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// 计算 `Sec-WebSocket-Accept`。
pub fn accept_key(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    STANDARD.encode(hasher.finalize())
}

pub struct WsWriter {
    stream: TcpStream,
    mask_outgoing: bool,
}

impl WsWriter {
    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.write_frame(0x1, text.as_bytes())
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> io::Result<()> {
        self.write_frame(0xA, payload)
    }

    pub fn send_close(&mut self) {
        let _ = self.write_frame(0x8, &[]);
    }

    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control frame exceeds 1 MiB",
            ));
        }
        let mut header = Vec::with_capacity(14 + payload.len());
        header.push(0x80 | (opcode & 0x0f));
        let mask_bit = if self.mask_outgoing { 0x80 } else { 0x00 };
        if payload.len() < 126 {
            header.push(mask_bit | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            header.push(mask_bit | 126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            header.push(mask_bit | 127);
            header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        if self.mask_outgoing {
            let key_bytes = *Uuid::new_v4().as_bytes();
            let mask = [key_bytes[0], key_bytes[1], key_bytes[2], key_bytes[3]];
            header.extend_from_slice(&mask);
            let mut masked = Vec::with_capacity(payload.len());
            for (index, byte) in payload.iter().enumerate() {
                masked.push(byte ^ mask[index % 4]);
            }
            header.extend_from_slice(&masked);
        } else {
            header.extend_from_slice(payload);
        }
        self.stream.write_all(&header)?;
        self.stream.flush()
    }
}

/// 一条已完成握手的 WebSocket 连接：读由一个线程持有，写可共享（事件推送）。
pub struct WsConn {
    reader: BufReader<TcpStream>,
    writer: Arc<Mutex<WsWriter>>,
}

impl WsConn {
    /// 服务端握手：只接受 `GET /rlrs` 的 Upgrade 请求。
    pub fn accept(mut stream: TcpStream) -> io::Result<Self> {
        let _ = stream.set_nodelay(true);
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty handshake"));
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let path = target.split('?').next().unwrap_or(target);
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut total = request_line.len();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            total += n;
            if total > 16 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "handshake too large"));
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        if method != "GET" || path != super::messages::CONTROL_PATH {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return Err(io::Error::new(io::ErrorKind::NotFound, "path must be /rlrs"));
        }
        let header = |name: &str| -> Option<&str> {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let upgrade_ok = header("upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);
        let connection_ok = header("connection")
            .map(|v| v.to_ascii_lowercase().contains("upgrade"))
            .unwrap_or(false);
        let Some(key) = header("sec-websocket-key") else {
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing Sec-WebSocket-Key"));
        };
        if !upgrade_ok || !connection_ok {
            let _ = stream.write_all(
                b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "websocket upgrade required"));
        }
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        );
        let writer_stream = stream.try_clone()?;
        writer_stream.set_nodelay(true).ok();
        let mut raw = stream;
        raw.write_all(response.as_bytes())?;
        raw.flush()?;
        Ok(Self {
            reader: BufReader::new(writer_stream.try_clone()?),
            writer: Arc::new(Mutex::new(WsWriter {
                stream: raw,
                mask_outgoing: false,
            })),
        })
    }

    /// 客户端握手：`ws://host:port/rlrs` 的阻塞实现（测试与自检用）。
    pub fn connect(addr: &str, path: &str, timeout: Duration) -> io::Result<Self> {
        let resolved = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid address"))?;
        let mut stream = TcpStream::connect_timeout(&resolved, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let key = STANDARD.encode(Uuid::new_v4().as_bytes());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        if !status_line.contains(" 101 ") {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("websocket handshake failed: {}", status_line.trim()),
            ));
        }
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        Ok(Self {
            reader,
            writer: Arc::new(Mutex::new(WsWriter {
                stream,
                mask_outgoing: true,
            })),
        })
    }

    pub fn writer(&self) -> Arc<Mutex<WsWriter>> {
        Arc::clone(&self.writer)
    }

    pub fn send_text(&self, text: &str) -> io::Result<()> {
        self.writer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .send_text(text)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }

    pub fn shutdown(&self) -> io::Result<()> {
        self.reader.get_ref().shutdown(std::net::Shutdown::Both)
    }

    /// 读取下一条完整文本消息；连接正常关闭时返回 `Ok(None)`。
    pub fn read_text(&mut self) -> io::Result<Option<String>> {
        let mut assembling: Option<Vec<u8>> = None;
        let mut skipping_binary = false;
        loop {
            let Some(frame) = self.read_frame()? else {
                return Ok(None);
            };
            match frame.opcode {
                0x8 => {
                    self.writer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .send_close();
                    return Ok(None);
                }
                0x9 => {
                    let mut writer = self
                        .writer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    writer.send_pong(&frame.payload)?;
                    continue;
                }
                0xA => continue,
                0x1 => {
                    skipping_binary = false;
                    if frame.fin {
                        let text = String::from_utf8(frame.payload).map_err(|error| {
                            io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                        })?;
                        return Ok(Some(text));
                    }
                    assembling = Some(frame.payload);
                }
                0x2 => {
                    assembling = None;
                    skipping_binary = !frame.fin;
                }
                0x0 => {
                    if skipping_binary {
                        if frame.fin {
                            skipping_binary = false;
                        }
                        continue;
                    }
                    let Some(buffer) = assembling.as_mut() else {
                        continue;
                    };
                    if buffer.len() + frame.payload.len() > MAX_FRAME_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "fragmented message exceeds 1 MiB",
                        ));
                    }
                    buffer.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let bytes = assembling.take().unwrap_or_default();
                        let text = String::from_utf8(bytes).map_err(|error| {
                            io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                        })?;
                        return Ok(Some(text));
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported opcode {other}"),
                    ));
                }
            }
        }
    }

    fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        let mut head = [0u8; 2];
        match self.reader.read_exact(&mut head) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        let fin = head[0] & 0x80 != 0;
        if head[0] & 0x70 != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "reserved bits set"));
        }
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let mut len = (head[1] & 0x7f) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            self.reader.read_exact(&mut ext)?;
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            self.reader.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext);
        }
        if len as usize > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame exceeds 1 MiB"));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.reader.read_exact(&mut mask)?;
        }
        let mut payload = vec![0u8; len as usize];
        if len > 0 {
            self.reader.read_exact(&mut payload)?;
        }
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok(Some(Frame {
            fin,
            opcode,
            payload,
        }))
    }
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn accept_key_matches_rfc6455_example() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn echo_small_medium_and_large_text() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = WsConn::accept(stream).unwrap();
            while let Some(text) = conn.read_text().unwrap() {
                conn.send_text(&format!("echo:{text}")).unwrap();
            }
        });
        let mut client = WsConn::connect(&addr, "/rlrs", Duration::from_secs(5)).unwrap();
        for payload in ["hi".to_string(), "x".repeat(200), "y".repeat(70_000)] {
            client.send_text(&payload).unwrap();
            let reply = client.read_text().unwrap().unwrap();
            assert_eq!(reply, format!("echo:{payload}"));
        }
        client.send_text("").unwrap();
        assert_eq!(client.read_text().unwrap().unwrap(), "echo:");
        // 关闭写端后服务端读到 None 退出。
        drop(client);
        let _ = client_done(&addr);
        server.join().unwrap();
    }

    fn client_done(_addr: &str) -> io::Result<()> {
        Ok(())
    }

    #[test]
    fn rejects_wrong_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = WsConn::accept(stream);
        });
        let result = WsConn::connect(&addr, "/other", Duration::from_secs(5));
        assert!(result.is_err());
        server.join().unwrap();
    }
}
