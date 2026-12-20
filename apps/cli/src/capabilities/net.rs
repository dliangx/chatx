//! Network capability (Phase 2): `http_request` — fetch http(s) URLs on the
//! model's behalf ("查找网络内容").
//!
//! Safety layers (every rejection is an error string fed back to the model, so
//! it can self-correct or explain):
//! - **scheme gate**: only `http`/`https` (no `file://`, `ftp://`, …);
//! - **domain allowlist**: `[net] allow_domains` in tool-policies.toml —
//!   empty (the default) = unrestricted, backstopped by the tool's Ask
//!   policy; a non-empty list admits exact hosts and their subdomains;
//! - **method gate**: GET/POST only — the tool fetches, it does not act on
//!   remote state (no PUT/DELETE/PATCH);
//! - **body cap**: 64 KiB (design doc §9) — reading stops at the cap, so a
//!   huge download can't flood the model or the actor thread;
//! - **timeouts**: hard connect/read caps (a stalled socket must not wedge
//!   the actor thread — same reasoning as the chatx-core clients).

use super::{opt_str_arg, str_arg};
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::time::Duration;

/// Largest response body returned to the model (64 KiB, design doc §9).
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Error-status bodies are summarised with at most this many bytes.
const ERROR_SNIPPET_BYTES: usize = 2048;

/// The tool's HTTP client: hard timeouts, ureq's default 5-redirect cap, a
/// modest identifiable user agent. Built once (connection pool reused across
/// calls).
fn http_agent() -> &'static ureq::Agent {
    static A: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(10))
            .user_agent("Mozilla/5.0 (compatible; ChatX assistant)")
            .build()
    });
    &A
}

/// Parse + gate the model-supplied URL: must be absolute http(s).
fn parse_http_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw.trim())
        .map_err(|e| format!("invalid URL {raw:?}: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        s => {
            return Err(format!(
                "unsupported URL scheme {s:?} — only http and https are allowed"
            ))
        }
    }
    Ok(url)
}

/// Domain allowlist gate. An entry matches when it equals the host or is a
/// parent domain of it (subdomains allowed). An empty list = unrestricted.
/// Comparison is case-insensitive; IPv6 bracket literals are stripped.
fn domain_allowed(host: &str, allow: &[String]) -> bool {
    if allow.is_empty() {
        return true;
    }
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    allow.iter().any(|d| {
        let d = d.trim().trim_start_matches('.').to_ascii_lowercase();
        !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
    })
}

/// Read at most `cap` bytes (one byte more, to detect truncation). Read errors
/// propagate — a body that dies mid-stream is an error, not silent truncation.
fn read_capped<R: std::io::Read>(r: R, cap: usize) -> Result<(Vec<u8>, bool), String> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut limited = r.take(cap as u64 + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading response body: {e}"))?;
    if buf.len() > cap {
        buf.truncate(cap);
        Ok((buf, true))
    } else {
        Ok((buf, false))
    }
}

/// Fetch an http(s) URL (GET/POST); body capped at 64 KiB.
#[derive(Default)]
pub struct HttpRequest {
    /// Explicit domain allowlist (tests/override); `None` = the persisted
    /// `[net] allow_domains` (read per call, so file edits take effect).
    allow_domains: Option<Vec<String>>,
}

impl HttpRequest {
    pub fn new() -> Self {
        Self::default()
    }
    /// Test/override constructor: allow exactly these domains (plus subdomains).
    pub fn with_allow_domains(domains: Vec<String>) -> Self {
        Self {
            allow_domains: Some(domains),
        }
    }

    fn allow_domains(&self) -> Vec<String> {
        self.allow_domains
            .clone()
            .unwrap_or_else(crate::capabilities::permissions::load_allow_domains)
    }
}

impl Tool for HttpRequest {
    fn name(&self) -> &'static str {
        "http_request"
    }
    fn description(&self) -> &'static str {
        "Fetch an http(s) URL and return the response body as text (capped at \
         64 KiB; redirects followed up to 5; gzip decoded). Use it to read web \
         pages, APIs and other online content. Args: {\"url\": string, \
         \"method\"?: \"GET\"|\"POST\" (default GET), \"body\"?: string (POST body)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "http(s) URL to fetch"},
                "method": {"type": "string", "description": "GET (default) or POST"},
                "body": {"type": "string", "description": "POST request body"}
            },
            "required": ["url"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::Network
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let raw_url = str_arg(&args, "url")?;
        let method = opt_str_arg(&args, "method")
            .unwrap_or_else(|| "GET".to_string())
            .to_ascii_uppercase();
        if method != "GET" && method != "POST" {
            return Err(format!(
                "unsupported method {method:?} — only GET and POST are allowed"
            ));
        }
        let body = opt_str_arg(&args, "body");
        let url = parse_http_url(&raw_url)?;
        let allow = self.allow_domains();
        let host = url.host_str().unwrap_or("");
        if host.is_empty() || !domain_allowed(host, &allow) {
            return Err(format!(
                "host {host:?} is not in the allowed domains ({})",
                if allow.is_empty() { "unrestricted".to_string() } else { allow.join(", ") }
            ));
        }

        let agent = http_agent();
        let resp = if method == "POST" {
            match body {
                Some(b) => agent.post(url.as_str()).send_string(&b),
                None => agent.post(url.as_str()).call(),
            }
        } else {
            agent.get(url.as_str()).call()
        };

        match resp {
            Ok(resp) => {
                let status = resp.status();
                // Redirects may have left the allowlist — gate the final URL.
                let final_url = resp.get_url().to_string();
                let final_host = url::Url::parse(&final_url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_string()))
                    .unwrap_or_default();
                if !domain_allowed(&final_host, &allow) {
                    return Err(format!(
                        "redirected to {final_host:?}, outside the allowed domains"
                    ));
                }
                let content_type = resp.header("content-type").map(|s| s.to_string());
                let (bytes, truncated) = read_capped(resp.into_reader(), MAX_BODY_BYTES)?;
                let text = String::from_utf8_lossy(&bytes);
                Ok(json!({
                    "url": final_url,
                    "status": status,
                    "content_type": content_type,
                    "body": text,
                    "truncated": truncated,
                }))
            }
            Err(ureq::Error::Status(code, resp)) => {
                // 4xx/5xx: summarise the error body for the model (it may fix
                // the URL/headers and retry — the agent loop feeds errors back).
                let (bytes, _) = read_capped(resp.into_reader(), ERROR_SNIPPET_BYTES)
                    .unwrap_or_default();
                let snippet = String::from_utf8_lossy(&bytes);
                let snippet = snippet.trim();
                if snippet.is_empty() {
                    Err(format!("HTTP {code} from {raw_url:?}"))
                } else {
                    Err(format!("HTTP {code} from {raw_url:?}: {snippet}"))
                }
            }
            Err(e) => Err(format!("request failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn url_scheme_gate() {
        assert!(parse_http_url("https://example.com/a?b=c").is_ok());
        assert!(parse_http_url("http://127.0.0.1:8080/x").is_ok());
        let e = parse_http_url("file:///etc/passwd").unwrap_err();
        assert!(e.contains("scheme"), "{e}");
        assert!(parse_http_url("ftp://example.com/x").unwrap_err().contains("scheme"));
        assert!(parse_http_url("not a url").is_err());
    }

    #[test]
    fn allowlist_matching() {
        let allow = vec!["example.com".to_string(), "Test.Org".to_string()];
        assert!(domain_allowed("example.com", &allow));
        assert!(domain_allowed("www.example.com", &allow));
        assert!(domain_allowed("a.b.example.com", &allow));
        assert!(domain_allowed("test.org", &allow)); // entries are case-insensitive
        assert!(domain_allowed("EXAMPLE.COM", &allow));
        assert!(!domain_allowed("notexample.com", &allow)); // suffix trap
        assert!(!domain_allowed("example.com.evil.net", &allow));
        assert!(domain_allowed("anything.io", &[])); // empty = unrestricted
        assert!(domain_allowed("[::1]", &["::1".to_string()])); // IPv6 literals
    }

    #[test]
    fn read_capped_caps_and_propagates_errors() {
        let big: Vec<u8> = (0..200 * 1024).map(|i| (i % 251) as u8).collect();
        let (bytes, truncated) = read_capped(std::io::Cursor::new(big.clone()), MAX_BODY_BYTES).unwrap();
        assert!(truncated);
        assert_eq!(bytes.len(), MAX_BODY_BYTES);
        assert_eq!(bytes, big[..MAX_BODY_BYTES]);
        let (bytes, truncated) = read_capped(std::io::Cursor::new(b"small".to_vec()), MAX_BODY_BYTES).unwrap();
        assert!(!truncated);
        assert_eq!(bytes, b"small");
        // A read error propagates (a body that dies mid-stream is an error).
        struct Bad;
        impl Read for Bad {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "boom"))
            }
        }
        assert!(read_capped(Bad, 1024).is_err());
    }

    /// Spawn a minimal HTTP/1.1 test server on an ephemeral 127.0.0.1 port.
    /// Routes: `/small` (short body), `/big` (200 KiB), `/missing` (404),
    /// `/echo` (reflects the request body). Returns the port. The thread
    /// outlives the test (blocked on accept/read) — harmless; the test process
    /// exit reclaims it.
    fn spawn_test_server() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    // Read until the header block is complete.
                    let head_end = loop {
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break 0,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    if head_end == 0 {
                        break; // connection closed
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or("");
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let content_length: usize = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, val)| val.trim().parse().ok())
                        .unwrap_or(0);
                    // Read the request body (if any).
                    while buf.len() < head_end + content_length {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let have = content_length.min(buf.len().saturating_sub(head_end));
                    let req_body: Vec<u8> = buf[head_end..head_end + have].to_vec();
                    // Respond by path.
                    let (status_line, body): (&str, Vec<u8>) = match path.as_str() {
                        "/small" => ("200 OK", b"hello from the test server".to_vec()),
                        "/big" => ("200 OK", vec![b'x'; 200 * 1024]),
                        "/missing" => ("404 Not Found", b"not found here".to_vec()),
                        "/echo" => ("200 OK", req_body),
                        _ => ("404 Not Found", Vec::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: keep-alive\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(resp.as_bytes()).and_then(|_| stream.write_all(&body)).is_err() {
                        break;
                    }
                    let consumed = (head_end + have).min(buf.len());
                    buf.drain(..consumed);
                }
            }
        });
        port
    }

    #[test]
    fn live_get_post_truncation_and_allowlist() {
        let port = spawn_test_server();
        let base = format!("http://127.0.0.1:{port}");
        let tool = HttpRequest::with_allow_domains(vec!["127.0.0.1".to_string()]);
        // GET: status, body, no truncation.
        let v = tool.execute(json!({"url": format!("{base}/small")})).unwrap();
        assert_eq!(v["status"].as_u64(), Some(200));
        assert_eq!(v["body"].as_str(), Some("hello from the test server"));
        assert_eq!(v["truncated"].as_bool(), Some(false));
        assert_eq!(v["content_type"].as_str(), Some("text/plain"));
        // GET over the cap: truncated at exactly 64 KiB.
        let v = tool.execute(json!({"url": format!("{base}/big")})).unwrap();
        assert_eq!(v["truncated"].as_bool(), Some(true));
        assert_eq!(v["body"].as_str().unwrap().len(), MAX_BODY_BYTES);
        // 4xx surfaces as an error string (fed back to the model).
        let err = tool.execute(json!({"url": format!("{base}/missing")})).unwrap_err();
        assert!(err.contains("404"), "{err}");
        assert!(err.contains("not found here"), "{err}");
        // POST echoes the body.
        let v = tool
            .execute(json!({"url": format!("{base}/echo"), "method": "POST", "body": "roundtrip"}))
            .unwrap();
        assert_eq!(v["body"].as_str(), Some("roundtrip"));
        // Method gate.
        assert!(tool.execute(json!({"url": format!("{base}/small"), "method": "DELETE"})).is_err());
        // Scheme gate.
        assert!(tool.execute(json!({"url": "file:///etc/passwd"})).is_err());
        // Allowlist blocks other hosts.
        let tool2 = HttpRequest::with_allow_domains(vec!["example.com".to_string()]);
        let err = tool2.execute(json!({"url": format!("{base}/small")})).unwrap_err();
        assert!(err.contains("not in the allowed domains"), "{err}");
    }
}
