//! HTTP client abstraction for the forwarder plus the real `ureq`
//! implementation. The trait exists so the forwarder logic can be unit
//! tested against a fake client on every platform.

use std::fmt;
use std::io::Read;
use std::time::Duration;

/// Connection timeout for the real client.
pub const CONNECT_TIMEOUT_S: u64 = 10;
/// Whole-request timeout for the real client's JSON event posts. Media PUTs
/// are exempt from this ceiling: each carries its own media timeout
/// (issue #78 - media uploads can be large).
pub const REQUEST_TIMEOUT_S: u64 = 300;

/// How a failed HTTP interaction should be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// Transport-level failure or server-side (5xx) failure: back off
    /// exponentially and retry.
    Backoff,
    /// The server understood us and refused (4xx): retrying unchanged will
    /// not help - wait a normal interval and log it.
    SkipCycle,
}

/// A failed HTTP interaction, classified by the presence of a status code.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpError {
    /// HTTP status if the server responded, `None` for transport failures.
    pub status: Option<u16>,
    pub message: String,
}

impl HttpError {
    pub fn transport(message: impl Into<String>) -> HttpError {
        HttpError {
            status: None,
            message: message.into(),
        }
    }

    pub fn http(status: u16, message: impl Into<String>) -> HttpError {
        HttpError {
            status: Some(status),
            message: message.into(),
        }
    }

    /// Classify this failure for the retry loop.
    pub fn class(&self) -> RetryClass {
        match self.status {
            None => RetryClass::Backoff,
            Some(code) if code >= 500 => RetryClass::Backoff,
            _ => RetryClass::SkipCycle,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(code) => write!(f, "HTTP {}: {}", code, self.message),
            None => write!(f, "transport error: {}", self.message),
        }
    }
}

impl std::error::Error for HttpError {}

/// The forwarder's view of the hub API (two endpoints).
pub trait HttpClient: Send + Sync {
    /// `POST {url}` with a JSON body; returns the response body on 2xx.
    fn post_events(&self, url: &str, body: &serde_json::Value) -> Result<String, HttpError>;

    /// `PUT {url}` with the given reader as body and an `X-SHA256` header;
    /// returns the response body on 2xx.
    fn put_media(
        &self,
        url: &str,
        sha256_hex: &str,
        reader: Box<dyn Read + '_>,
    ) -> Result<String, HttpError>;
}

/// Blocking HTTP client for the forwarder loop (no async runtime needed).
pub struct UreqClient {
    agent: ureq::Agent,
    media_timeout: Duration,
}

impl UreqClient {
    pub fn new() -> UreqClient {
        UreqClient::with_media_timeout(Duration::from_secs(
            crate::settings::DEFAULT_MEDIA_UPLOAD_TIMEOUT_S,
        ))
    }

    /// Client whose media PUTs use `media_timeout` as their whole-request
    /// timeout (per-request override of the agent timeout): one large video
    /// file must not be cut off by the general event-post ceiling, and a
    /// timed-out upload must surface as a transport error so the forwarder
    /// can skip the file for the round.
    pub fn with_media_timeout(media_timeout: Duration) -> UreqClient {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(CONNECT_TIMEOUT_S))
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_S))
            .build();
        UreqClient {
            agent,
            media_timeout,
        }
    }
}

impl Default for UreqClient {
    fn default() -> Self {
        UreqClient::new()
    }
}

/// Error bodies can be large; keep log lines sane.
fn clip(s: &str) -> String {
    s.trim().chars().take(400).collect()
}

fn body_text(resp: ureq::Response) -> String {
    resp.into_string()
        .map(|s| clip(&s))
        .unwrap_or_else(|e| format!("<unreadable body: {e}>"))
}

fn ok_body(resp: ureq::Response) -> Result<String, HttpError> {
    resp.into_string()
        .map_err(|e| HttpError::transport(format!("failed to read response body: {e}")))
}

impl HttpClient for UreqClient {
    fn post_events(&self, url: &str, body: &serde_json::Value) -> Result<String, HttpError> {
        match self.agent.post(url).send_json(body) {
            Ok(resp) => ok_body(resp),
            Err(ureq::Error::Status(code, resp)) => Err(HttpError::http(code, body_text(resp))),
            Err(ureq::Error::Transport(t)) => Err(HttpError::transport(t.to_string())),
        }
    }

    fn put_media(
        &self,
        url: &str,
        sha256_hex: &str,
        reader: Box<dyn Read + '_>,
    ) -> Result<String, HttpError> {
        let req = self
            .agent
            .put(url)
            .timeout(self.media_timeout)
            .set("Content-Type", "application/octet-stream")
            .set("X-SHA256", sha256_hex);
        match req.send(reader) {
            Ok(resp) => ok_body(resp),
            Err(ureq::Error::Status(code, resp)) => Err(HttpError::http(code, body_text(resp))),
            Err(ureq::Error::Transport(t)) => Err(HttpError::transport(t.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::to_hex;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn classification_of_statuses() {
        assert_eq!(HttpError::transport("refused").class(), RetryClass::Backoff);
        assert_eq!(
            HttpError::http(503, "unavailable").class(),
            RetryClass::Backoff
        );
        assert_eq!(
            HttpError::http(400, "bad batch").class(),
            RetryClass::SkipCycle
        );
        assert_eq!(
            HttpError::http(401, "bad token").class(),
            RetryClass::SkipCycle
        );
    }

    #[test]
    fn display_includes_status_or_transport() {
        assert!(HttpError::http(404, "nope")
            .to_string()
            .contains("HTTP 404"));
        assert!(HttpError::transport("dns")
            .to_string()
            .contains("transport"));
    }

    /// One line from the request stream (tests only; call volumes are tiny).
    fn read_line(stream: &mut TcpStream) -> String {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = stream.read(&mut byte).expect("read request line");
            assert_eq!(n, 1, "fake hub peer closed mid-line");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        String::from_utf8(line)
            .expect("utf8 request line")
            .trim_end_matches('\r')
            .to_string()
    }

    /// Drain the chunked request body (`Request::send` streams readers with
    /// chunked transfer encoding), pausing every `pause_every` chunks so the
    /// upload is slow from the client's perspective.
    fn read_chunked_body(stream: &mut TcpStream, pause_every: usize, pause: Duration) -> Vec<u8> {
        let mut body = Vec::new();
        let mut chunk_no = 0;
        loop {
            let size = usize::from_str_radix(read_line(stream).trim(), 16)
                .expect("chunk size line is hex");
            if size == 0 {
                while !read_line(stream).is_empty() {}
                return body;
            }
            let mut chunk = vec![0u8; size];
            stream.read_exact(&mut chunk).expect("chunk bytes");
            body.extend_from_slice(&chunk);
            assert_eq!(read_line(stream), "", "chunk must end with CRLF");
            chunk_no += 1;
            if pause_every > 0 && chunk_no % pause_every == 0 {
                std::thread::sleep(pause);
            }
        }
    }

    /// Serve one PUT: read headers + chunked body, ack with the received
    /// bytes' checksum (sync v2 hub behaviour).
    fn serve_one_verified_put(listener: TcpListener, pause_every: usize, pause: Duration) {
        let (mut socket, _) = listener.accept().expect("accept");
        while !read_line(&mut socket).is_empty() {}
        let body = read_chunked_body(&mut socket, pause_every, pause);
        let ack = serde_json::json!({
            "stored": "media/video/2026/12/05/meet.mp4",
            "bytes": body.len(),
            "sha256": to_hex(&Sha256::digest(&body)),
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ack.len(),
            ack
        );
        socket.write_all(response.as_bytes()).expect("write ack");
        socket.flush().expect("flush ack");
    }

    #[test]
    fn slow_large_media_put_completes_within_the_media_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            serve_one_verified_put(listener, 8, Duration::from_millis(30));
        });

        // ~1 MB read by the fake hub in pausing steps: slow, but far inside
        // the media timeout (issue #78 - a slow large upload must finish)
        let body = vec![0xa5u8; 1024 * 1024];
        let sha = to_hex(&Sha256::digest(&body));
        let client = UreqClient::with_media_timeout(Duration::from_secs(60));
        let ack = client
            .put_media(
                &format!("http://{addr}/ingest/media/video/2026-12-05/meet.mp4"),
                &sha,
                Box::new(std::io::Cursor::new(body)),
            )
            .expect("slow upload completes within the media timeout");
        let ack: serde_json::Value = serde_json::from_str(&ack).expect("ack json");
        assert_eq!(ack["sha256"], sha, "ack must echo the verified checksum");
        assert_eq!(ack["bytes"], 1024 * 1024);
        server.join().expect("fake hub thread");
    }

    #[test]
    fn hung_media_put_times_out_on_the_per_request_media_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        // accept and hold the connection open without ever responding: only
        // the media timeout can end this PUT
        std::thread::spawn(move || {
            let (_socket, _) = listener.accept().expect("accept");
            std::thread::sleep(Duration::from_secs(2));
        });

        let client = UreqClient::with_media_timeout(Duration::from_millis(300));
        let started = std::time::Instant::now();
        let err = client
            .put_media(
                &format!("http://{addr}/ingest/media/video/2026-12-05/hang.mp4"),
                &"0".repeat(64),
                Box::new(std::io::Cursor::new(vec![0u8; 64])),
            )
            .expect_err("a hub that never responds must time out");
        assert_eq!(err.status, None, "a timeout is a transport failure: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the per-request media timeout must fire, not the agent's 300 s ceiling (took {:?})",
            started.elapsed()
        );
    }
}
