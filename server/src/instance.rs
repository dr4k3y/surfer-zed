//! Coordination between several server instances (one per Zed window or
//! worktree) that want the same port: the instance that owns the port writes a
//! state file with its token; others detect it via `/health` and register their
//! files with it ("delegate mode").

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::http::APP_NAME;

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateFile {
    pub token: String,
    pub pid: u32,
}

/// `<cache_dir>/surfer-zed/port-<port>.json`
pub fn state_file_path(port: u16) -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("surfer-zed").join(format!("port-{port}.json")))
}

pub fn write_state_file(port: u16, token: &str) -> io::Result<PathBuf> {
    let path = state_file_path(port).ok_or_else(|| io::Error::other("no cache directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let content = serde_json::to_string(&StateFile {
        token: token.to_owned(),
        pid: std::process::id(),
    })?;
    // Write to a temp file and rename so readers never see a partial file.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    write_private(&tmp, content.as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    std::fs::write(path, data)
}

pub fn read_state_file(port: u16) -> Option<StateFile> {
    let path = state_file_path(port)?;
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Removes the state file if it still belongs to this process.
pub fn remove_state_file(port: u16, token: &str) {
    if let Some(sf) = read_state_file(port) {
        if sf.token == token && sf.pid == std::process::id() {
            if let Some(path) = state_file_path(port) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Minimal blocking HTTP/1.0 client for 127.0.0.1. Returns (status, body).
fn http_request(port: u16, method: &str, path: &str, body: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut raw)?;
    parse_response(&raw).ok_or_else(|| io::Error::other("malformed HTTP response"))
}

fn parse_response(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, raw[split + 4..].to_vec()))
}

/// Returns true if a surfer-zed server answers on 127.0.0.1:`port`.
pub fn probe_surfer_zed(port: u16) -> bool {
    match http_request(port, "GET", "/health", b"") {
        Ok((200, body)) => serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .is_some_and(|v| v.get("app").and_then(|a| a.as_str()) == Some(APP_NAME)),
        _ => false,
    }
}

/// Asks the surfer-zed instance owning `port` for the origin (`http://host:port`)
/// its viewer URLs should use. `None` if it cannot be determined.
pub fn delegate_base(port: u16, token: &str) -> Option<String> {
    let (status, resp) = http_request(port, "GET", &format!("/{token}/info"), b"").ok()?;
    if status != 200 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&resp).ok()?;
    v.get("base")
        .and_then(|b| b.as_str())
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
}

fn json_or_error(status: u16, resp: &[u8]) -> Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_slice(resp).unwrap_or_default();
    if status == 200 {
        Ok(v)
    } else {
        Err(v
            .get("error")
            .and_then(|e| e.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("HTTP status {status}")))
    }
}

/// Registers `path` with the surfer-zed instance owning `port` (whose token is
/// `token`) without opening it. Returns the viewer path
/// (`/<token>/viewer?open=<id>`), e.g. for a document link.
pub fn delegate_register(port: u16, token: &str, path: &Path) -> Result<String, String> {
    let body = path.to_string_lossy();
    let (status, resp) = http_request(port, "POST", &format!("/{token}/register"), body.as_bytes())
        .map_err(|e| format!("request failed: {e}"))?;
    json_or_error(status, &resp)?
        .get("url")
        .and_then(|u| u.as_str())
        .map(str::to_owned)
        .ok_or_else(|| "response without url".to_owned())
}

/// Result of [`delegate_open`].
#[derive(Debug, PartialEq, Eq)]
pub struct DelegatedOpen {
    /// True if the owner pushed the file to its already open viewer tab.
    pub pushed: bool,
    /// Viewer path (`/<token>/viewer?open=<id>`).
    pub url: String,
}

/// Asks the instance owning `port` to open `path`: it registers the file and
/// pushes it to the open viewer tab if there is one.
pub fn delegate_open(port: u16, token: &str, path: &Path) -> Result<DelegatedOpen, String> {
    let body = path.to_string_lossy();
    let (status, resp) = http_request(port, "POST", &format!("/{token}/open"), body.as_bytes())
        .map_err(|e| format!("request failed: {e}"))?;
    let v = json_or_error(status, &resp)?;
    match (
        v.get("pushed").and_then(|p| p.as_bool()),
        v.get("url").and_then(|u| u.as_str()),
    ) {
        (Some(pushed), Some(url)) => Ok(DelegatedOpen {
            pushed,
            url: url.to_owned(),
        }),
        _ => Err("malformed response".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_response() {
        let (status, body) = parse_response(b"HTTP/1.1 200 OK\r\nA: b\r\n\r\n{\"x\":1}").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"x\":1}");
        assert!(parse_response(b"garbage").is_none());
    }

    #[test]
    fn probe_and_delegate_against_real_server() {
        use std::sync::Arc;
        let state = Arc::new(crate::http::AppState::new(crate::http::generate_token()));
        // Find a free port by binding an ephemeral listener first.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let server = crate::http::HttpServer::start(addr, Arc::clone(&state)).unwrap();
        assert!(probe_surfer_zed(port));
        assert_eq!(delegate_base(port, &state.token), None);
        state.set_url_base(format!("http://localhost:{port}"));
        assert_eq!(
            delegate_base(port, &state.token),
            Some(format!("http://localhost:{port}"))
        );
        assert_eq!(delegate_base(port, "badtoken"), None);

        let dir = std::env::temp_dir().join(format!("surfer-zed-inst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vcd = dir.join("d.vcd");
        std::fs::write(&vcd, "x").unwrap();
        let url = delegate_register(port, &state.token, &vcd).unwrap();
        assert!(url.starts_with(&format!("/{}/viewer?open=", state.token)));
        assert!(delegate_register(port, "badtoken", &vcd).is_err());
        assert!(delegate_register(port, &state.token, &dir.join("d.txt")).is_err());

        // /open: not pushed while no viewer tab polls, pushed afterwards.
        let opened = delegate_open(port, &state.token, &vcd).unwrap();
        assert!(!opened.pushed);
        assert_eq!(opened.url, url);
        assert!(state
            .hub
            .poll("tab1", 0, std::time::Duration::from_millis(10))
            .is_none());
        let opened = delegate_open(port, &state.token, &vcd).unwrap();
        assert!(opened.pushed);
        assert_eq!(state.hub.current_seq(), 1);
        assert!(delegate_open(port, "badtoken", &vcd).is_err());
        assert!(delegate_open(port, &state.token, &dir.join("d.txt")).is_err());

        // A second bind on the same port must fail.
        assert!(crate::http::HttpServer::start(addr, Arc::clone(&state)).is_err());
        server.stop();
    }
}
