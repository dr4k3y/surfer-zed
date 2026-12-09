//! HTTP server that serves the Surfer WASM app, a workspace index and the
//! registered waveform files.
//!
//! Routing is implemented as a pure function ([`route`]) so that it can be
//! tested without sockets; [`HttpServer`] only adapts it to `tiny_http`.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Like `encodeURIComponent` unreserved set, minus `~`: keeps `-._` readable in URLs.
const FILE_NAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_');
use serde_json::json;

use crate::config::SurverMode;
use crate::registry::{scan_workspace, Registry};
use crate::surver::{EnsureError, ProxyError, ProxyResponse, SurverManager};
use crate::viewer::{self, ViewerHub};

pub const APP_NAME: &str = "surfer-zed";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum accepted request body (only used by `/register`, `/open` and `/ack`).
const MAX_BODY: u64 = 64 * 1024;

/// How long `GET source/<id>` waits for a starting surver before answering
/// 202 ("still preparing"); the viewer page then asks again.
pub const SOURCE_WAIT: Duration = Duration::from_secs(3);

/// Embedded Surfer web build. The folder may be missing (fresh clone); then
/// [`assets_available`] returns false and an explanatory page is served.
#[derive(rust_embed::RustEmbed)]
#[folder = "assets/surfer/"]
#[allow_missing = true]
struct SurferAssets;

pub fn assets_available() -> bool {
    SurferAssets::get("index.html").is_some()
}

/// State shared between the LSP thread and the HTTP request threads.
pub struct AppState {
    /// Secret path prefix; every route except `/health` requires it.
    pub token: String,
    pub registry: Registry,
    /// Workspace folders, used by the index page.
    pub roots: RwLock<Vec<PathBuf>>,
    /// Origin the browser should use (`http://host:port`), set once bound.
    url_base: RwLock<String>,
    /// The viewer tab of each LSP session: commands pushed to it and its liveness.
    pub hub: ViewerHub,
    /// Embedded surver instances for large files.
    pub surver: Arc<SurverManager>,
    /// Surver decision settings (`surver`, `surver_threshold_mb`).
    surver_settings: RwLock<(SurverMode, u64)>,
    /// Maximum duration of one `/events` long poll (shortened in tests).
    pub poll_timeout: Duration,
    /// How long a push waits for the viewer tab's acknowledgement.
    pub ack_timeout: Duration,
    /// How long `source/<id>` waits for a starting surver.
    pub source_wait: Duration,
}

/// Outcome of [`AppState::open_file`].
#[derive(Debug)]
pub struct Opened {
    pub id: String,
    /// File name (for messages).
    pub name: String,
    /// Sequence number of the command pushed to the session's live viewer
    /// tab, if there is one. The push only counts once the tab acknowledged
    /// it ([`AppState::confirm_push`]); otherwise the caller opens a new tab.
    pub pushed: Option<u64>,
}

/// What the viewer loads for a registered file (`GET /<token>/source/<id>`).
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    /// Load this URL (path relative to the origin).
    Ready { name: String, url: String },
    /// surver is still parsing the file; ask again.
    Pending { name: String },
}

/// Decides whether a file of `size` bytes is served through surver.
pub fn wants_surver(mode: SurverMode, threshold_mb: u64, size: u64) -> bool {
    match mode {
        SurverMode::Always => true,
        SurverMode::Never => false,
        SurverMode::Auto => size >= threshold_mb.saturating_mul(1024 * 1024),
    }
}

impl AppState {
    pub fn new(token: String) -> Self {
        Self {
            token,
            registry: Registry::default(),
            roots: RwLock::new(Vec::new()),
            url_base: RwLock::new(String::new()),
            hub: ViewerHub::new(),
            surver: Arc::new(SurverManager::new()),
            surver_settings: RwLock::new((
                SurverMode::Auto,
                crate::config::DEFAULT_SURVER_THRESHOLD_MB,
            )),
            poll_timeout: viewer::POLL_TIMEOUT,
            ack_timeout: viewer::ACK_TIMEOUT,
            source_wait: SOURCE_WAIT,
        }
    }

    pub fn set_surver_settings(&self, mode: SurverMode, threshold_mb: u64) {
        *self
            .surver_settings
            .write()
            .unwrap_or_else(|e| e.into_inner()) = (mode, threshold_mb);
    }

    fn surver_settings(&self) -> (SurverMode, u64) {
        *self
            .surver_settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Decides how the registered file `id` is served: plain download or
    /// through surver (large files, depending on the settings).
    ///
    /// While surver is still parsing the file this returns [`Source::Pending`]
    /// and the viewer asks again: the plain file is only used if surver
    /// *fails*, never because it is slow (a slow start must not make the
    /// browser download a huge file). No duplicate surver is started for
    /// repeated requests.
    pub fn source_for(&self, id: &str) -> Result<Source, String> {
        let path = self
            .registry
            .get(id)
            .ok_or_else(|| "unknown file id".to_owned())?;
        let size = std::fs::metadata(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?
            .len();
        let name = file_name_of(&path);
        let (mode, threshold_mb) = self.surver_settings();
        if wants_surver(mode, threshold_mb, size) {
            match self.surver.ensure(id, &path, self.source_wait) {
                Ok(key) => {
                    return Ok(Source::Ready {
                        name,
                        url: format!("/{}/surver/{id}/{key}", self.token),
                    });
                }
                Err(EnsureError::Starting) => return Ok(Source::Pending { name }),
                Err(EnsureError::Failed(e)) => eprintln!(
                    "[surfer-zed] surver could not start for {} ({e}); serving the plain file",
                    path.display()
                ),
            }
        }
        // Only [A-Za-z0-9%._-] remain after encoding: safe in URLs and JS strings.
        let encoded = utf8_percent_encode(&name, FILE_NAME_ENCODE_SET);
        Ok(Source::Ready {
            url: format!("/{}/files/{id}/{encoded}", self.token),
            name,
        })
    }

    /// Registers `path` and, if a viewer tab of `session` is open, tells it to
    /// load the file ([`Opened::pushed`]). Fast: neither surver nor the
    /// acknowledgement is waited for (the tab resolves `source/<id>` itself).
    /// Without a session nothing is pushed.
    pub fn open_file(&self, path: &Path, session: Option<&str>) -> Result<Opened, String> {
        let (id, canonical) = self.registry.register(path).map_err(|e| e.to_string())?;
        let name = file_name_of(&canonical);
        let pushed = session.and_then(|s| self.hub.push_if_live(s, &id, &name));
        Ok(Opened { id, name, pushed })
    }

    /// Waits (up to `ack_timeout`) until the viewer tab of `session`
    /// acknowledged the pushed command `seq`. False means the tab is gone and
    /// the caller should open a new one.
    pub fn confirm_push(&self, session: &str, seq: u64) -> bool {
        self.hub.wait_ack(session, seq, self.ack_timeout)
    }

    pub fn set_url_base(&self, base: String) {
        *self.url_base.write().unwrap_or_else(|e| e.into_inner()) = base;
    }

    pub fn url_base(&self) -> String {
        self.url_base
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_roots(&self, roots: Vec<PathBuf>) {
        *self.roots.write().unwrap_or_else(|e| e.into_inner()) = roots;
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Path (without origin) of the viewer page that loads a registered id
    /// in the viewer tab of `session` (a standalone viewer without session).
    pub fn viewer_path(&self, id: &str, session: Option<&str>) -> String {
        match session {
            Some(s) => format!("/{}/viewer?s={s}&open={id}", self.token),
            None => format!("/{}/viewer?open={id}", self.token),
        }
    }

    /// Path (without origin) of the workspace index page; its links open the
    /// viewer tab of `session`.
    pub fn index_path(&self, session: Option<&str>) -> String {
        match session {
            Some(s) => format!("/{}/?s={s}", self.token),
            None => format!("/{}/", self.token),
        }
    }
}

/// Generates a random URL-safe token (32 chars, 192 bits of entropy).
pub fn generate_token() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 32];
    if let Err(e) = getrandom::fill(&mut bytes) {
        // Extremely unlikely; fall back to a weaker but still unpredictable-ish seed.
        eprintln!("[surfer-zed] getrandom failed ({e}); using time-based token");
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            ^ u128::from(std::process::id());
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (crate::registry::fnv1a64(&(seed + i as u128).to_le_bytes()) & 0xff) as u8;
        }
    }
    bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b & 63)] as char)
        .collect()
}

pub enum Body {
    Bytes(Cow<'static, [u8]>),
    File(File, u64),
    /// Streamed body of unknown or known length (proxied surver responses).
    Stream(Box<dyn Read + Send>, Option<u64>),
}

pub struct HttpResponse {
    pub status: u16,
    pub content_type: Cow<'static, str>,
    pub no_store: bool,
    /// Extra headers, sent verbatim (e.g. `Server`, `Location`).
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl HttpResponse {
    fn bytes(
        status: u16,
        content_type: impl Into<Cow<'static, str>>,
        body: impl Into<Cow<'static, [u8]>>,
    ) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            no_store: false,
            headers: Vec::new(),
            body: Body::Bytes(body.into()),
        }
    }

    fn html(status: u16, body: String) -> Self {
        Self::bytes(status, "text/html; charset=utf-8", body.into_bytes())
    }

    fn json(status: u16, value: serde_json::Value) -> Self {
        Self::bytes(status, "application/json", value.to_string().into_bytes())
    }

    fn redirect(location: String) -> Self {
        let mut resp = Self::html(
            302,
            page(
                "Redirecting",
                &format!(
                    "<p>Redirecting to <a href=\"{0}\">{0}</a></p>",
                    html_escape(&location)
                ),
            ),
        );
        resp.no_store = true;
        resp.headers.push(("Location".to_owned(), location));
        resp
    }

    fn not_found() -> Self {
        Self::bytes(404, "text/plain; charset=utf-8", &b"404 Not Found"[..])
    }

    /// Body bytes for in-memory bodies (used by tests).
    #[cfg(test)]
    pub fn body_bytes(&self) -> &[u8] {
        match &self.body {
            Body::Bytes(b) => b,
            Body::File(..) | Body::Stream(..) => &[],
        }
    }
}

/// Routes a request. `url` is the raw request target (path plus optional query).
pub fn route(state: &AppState, method: &str, url: &str, body: &[u8]) -> HttpResponse {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let is_get = method == "GET" || method == "HEAD";

    if path == "/health" {
        return if is_get {
            HttpResponse::json(200, json!({ "app": APP_NAME, "version": VERSION }))
        } else {
            HttpResponse::not_found()
        };
    }

    // The first path segment must be the token; anything else gets a helpful 404.
    let first = path.strip_prefix('/').and_then(|p| p.split('/').next());
    if first != Some(state.token.as_str()) {
        return unknown_link_page();
    }
    let rest = path[1 + state.token.len()..]
        .strip_prefix('/')
        .unwrap_or_default();

    // `s` (LSP session id), if given, must be well formed.
    let session = match query_param(url, "s").filter(|s| !s.is_empty()) {
        Some(s) if viewer::valid_id(&s) => Some(s),
        Some(_) => return HttpResponse::json(400, json!({ "error": "invalid session id" })),
        None => None,
    };
    let session = session.as_deref();

    match (method, rest) {
        (_, "") if is_get => index_page(state, session),
        ("POST", "register") => register(state, session, body),
        ("POST", "open") => open_route(state, session, body),
        ("POST", "ack") => ack_route(state, body),
        (_, "info") if is_get => {
            HttpResponse::json(200, json!({ "base": state.url_base(), "version": VERSION }))
        }
        (_, r) if is_get => {
            if r == "viewer" {
                viewer_route(state, session, url)
            } else if r == "events" {
                events_route(state, session, url)
            } else if let Some(id) = r.strip_prefix("source/") {
                source_route(state, id)
            } else if let Some(r) = r.strip_prefix("surver/") {
                surver_route(state, r)
            } else if let Some(id) = r.strip_prefix("view/") {
                view_redirect(state, id)
            } else if let Some(asset) = r.strip_prefix("app/") {
                app_asset(asset)
            } else if r == "app" {
                app_asset("")
            } else if let Some(file) = r.strip_prefix("files/") {
                let id = file.split('/').next().unwrap_or("");
                serve_file(state, id)
            } else {
                HttpResponse::not_found()
            }
        }
        _ => HttpResponse::not_found(),
    }
}

/// 404 page for requests whose first path segment is not this server's token.
/// It reveals nothing but the version.
fn unknown_link_page() -> HttpResponse {
    let body = format!(
        "<h1>Unknown link</h1>\
         <p>This surfer-zed server (version {version}) does not know this link.</p>\
         <p>The most common cause is a port conflict: another surfer-zed instance (for example \
         the one of a local Zed window) occupies this port on your machine, so an SSH port \
         forward of a remote session could not bind it and the browser reached the wrong server.</p>\
         <ul>\
         <li>Local sessions use port 8910 by default, remote (SSH) and WSL sessions use 8911.</li>\
         <li>In SSH sessions add <code>\"port_forwards\": [{{\"local_port\": 8911, \"remote_port\": 8911}}]</code> \
         to the SSH connection in your Zed settings, and make sure nothing else uses port 8911 \
         on your machine.</li>\
         <li>Alternatively set the <code>port</code> initialization option explicitly, for example \
         to different values for different projects.</li>\
         </ul>\
         <p class=\"dim\">Links are only valid while the Zed session that created them is running; \
         open the file again in Zed to get a fresh link.</p>",
        version = html_escape(VERSION)
    );
    HttpResponse::html(404, page("Unknown link - surfer-zed", &body))
}

/// Escapes text for HTML element content and attribute values.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "waveform".to_owned())
}

const PAGE_STYLE: &str = "body{font-family:system-ui,sans-serif;margin:2em;line-height:1.5}\
code{background:#8882;padding:0 .3em;border-radius:3px}li{margin:.2em 0}.dim{opacity:.65}";

fn page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{}</title><style>{PAGE_STYLE}</style></head><body>{body}</body></html>",
        html_escape(title)
    )
}

fn index_page(state: &AppState, session: Option<&str>) -> HttpResponse {
    let roots = state.roots();
    let scanned = scan_workspace(&roots);

    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in &scanned {
        let Ok((id, canonical)) = state.registry.register(path) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let label = roots
            .iter()
            .find_map(|r| path.strip_prefix(r).ok())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| canonical.display().to_string());
        items.push((id, label));
    }
    for (id, path) in state.registry.all() {
        if seen.insert(id.clone()) {
            items.push((id, path.display().to_string()));
        }
    }

    let mut body = String::from("<h1>Surfer waveform files</h1>");
    if roots.is_empty() {
        body.push_str("<p class=\"dim\">No workspace folders are known.</p>");
    } else {
        body.push_str("<p class=\"dim\">Workspace folders: ");
        let list: Vec<_> = roots
            .iter()
            .map(|r| format!("<code>{}</code>", html_escape(&r.display().to_string())))
            .collect();
        body.push_str(&list.join(", "));
        body.push_str("</p>");
    }
    if items.is_empty() {
        body.push_str("<p>No waveform files (.vcd, .fst, .ghw) found.</p>");
    } else {
        body.push_str("<ul>");
        for (id, label) in &items {
            body.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                html_escape(&state.viewer_path(id, session)),
                html_escape(label)
            ));
        }
        body.push_str("</ul>");
    }
    body.push_str(&format!(
        "<p class=\"dim\">surfer-zed-server {VERSION}. Open the plain viewer: <a href=\"/{}/app/\">Surfer</a></p>",
        html_escape(&state.token)
    ));
    let mut resp = HttpResponse::html(200, page("Surfer waveform files", &body));
    resp.no_store = true;
    resp
}

/// Value of query parameter `key` in the raw request target.
fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split('#').next()?.split_once('?')?.1;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// Wrapper page of the viewer tab (see [`viewer::viewer_page`]).
fn viewer_route(state: &AppState, session: Option<&str>, url: &str) -> HttpResponse {
    let open = query_param(url, "open").filter(|id| !id.is_empty());
    let mut name = None;
    if let Some(id) = &open {
        // Ids are hex and registered; anything else is a stale or bogus link.
        match state.registry.get(id) {
            Some(path) => name = Some(file_name_of(&path)),
            None => return HttpResponse::not_found(),
        }
    }
    let page = viewer::viewer_page(
        &state.token,
        session,
        open.as_deref(),
        name.as_deref(),
        state.hub.current_seq(),
    );
    let mut resp = HttpResponse::html(200, page);
    resp.no_store = true;
    resp
}

/// Long poll for the viewer tab of a session: 200 with the latest command
/// (`{"seq","id","name"}`) or 204.
fn events_route(state: &AppState, session: Option<&str>, url: &str) -> HttpResponse {
    let Some(session) = session else {
        return HttpResponse::json(400, json!({ "error": "missing session id" }));
    };
    let client = query_param(url, "client").unwrap_or_default();
    if !viewer::valid_id(&client) {
        return HttpResponse::json(400, json!({ "error": "invalid client id" }));
    }
    let after = query_param(url, "after")
        .and_then(|a| a.parse::<u64>().ok())
        .unwrap_or(0);
    let mut resp = match state.hub.poll(session, &client, after, state.poll_timeout) {
        Some(cmd) => HttpResponse::json(
            200,
            json!({ "seq": cmd.seq, "id": cmd.id, "name": cmd.name }),
        ),
        None => HttpResponse::bytes(204, "text/plain; charset=utf-8", &b""[..]),
    };
    resp.no_store = true;
    resp
}

/// `POST ack` with `{"s": <session>, "client": <id>, "seq": <n>}`: the viewer
/// tab received command `n`.
fn ack_route(state: &AppState, body: &[u8]) -> HttpResponse {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let session = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
    let client = v.get("client").and_then(|c| c.as_str()).unwrap_or("");
    let seq = v.get("seq").and_then(|n| n.as_u64());
    match seq {
        Some(seq) if viewer::valid_id(session) && viewer::valid_id(client) => {
            let accepted = state.hub.ack(session, client, seq);
            let mut resp = HttpResponse::json(200, json!({ "ok": accepted }));
            resp.no_store = true;
            resp
        }
        _ => HttpResponse::json(
            400,
            json!({ "error": "expected {\"s\", \"client\", \"seq\"}" }),
        ),
    }
}

/// `{"name","url"}` (200), or `{"name","pending":true}` (202) while surver
/// is still preparing the file.
fn source_route(state: &AppState, id: &str) -> HttpResponse {
    if state.registry.get(id).is_none() {
        return HttpResponse::not_found();
    }
    let mut resp = match state.source_for(id) {
        Ok(Source::Ready { name, url }) => {
            HttpResponse::json(200, json!({ "name": name, "url": url }))
        }
        Ok(Source::Pending { name }) => {
            HttpResponse::json(202, json!({ "name": name, "pending": true }))
        }
        Err(e) => HttpResponse::json(500, json!({ "error": e })),
    };
    resp.no_store = true;
    resp
}

/// Reverse proxy to the surver instance of a registered file. `rest` is
/// `<id>/<version key>[/<path...>]`.
fn surver_route(state: &AppState, rest: &str) -> HttpResponse {
    let mut parts = rest.splitn(3, '/');
    let (id, key, sub) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    let Some(path) = state.registry.get(id) else {
        return HttpResponse::not_found();
    };
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return HttpResponse::not_found();
    }
    if sub.contains('\\') || sub.split('/').any(|s| s == ".." || s == ".") {
        return HttpResponse::not_found();
    }
    match state.surver.proxy(id, key, &path, sub) {
        Ok(proxied) => proxy_response(proxied),
        Err(ProxyError::Gone) => HttpResponse::bytes(
            410,
            "text/plain; charset=utf-8",
            format!("{}", ProxyError::Gone).into_bytes(),
        ),
        Err(ProxyError::Unavailable(e)) => {
            eprintln!(
                "[surfer-zed] surver proxy failed for {}: {e}",
                path.display()
            );
            HttpResponse::bytes(
                502,
                "text/plain; charset=utf-8",
                format!("surver unavailable: {e}").into_bytes(),
            )
        }
    }
}

/// Converts a surver response, passing its headers through verbatim except
/// those `tiny_http` (or the connection) owns. `Server: Surfer` must survive:
/// tiny_http only adds its own `Server` header when none is present.
fn proxy_response(p: ProxyResponse) -> HttpResponse {
    let mut content_type = None;
    let mut has_cache_control = false;
    let mut headers = Vec::new();
    for (name, value) in p.headers {
        match name.to_ascii_lowercase().as_str() {
            "content-length" | "transfer-encoding" | "connection" | "keep-alive" | "date" => {}
            "content-type" => content_type = Some(value),
            lower => {
                has_cache_control |= lower == "cache-control";
                headers.push((name, value));
            }
        }
    }
    HttpResponse {
        status: p.status,
        content_type: content_type
            .unwrap_or_else(|| "application/octet-stream".to_owned())
            .into(),
        no_store: !has_cache_control,
        headers,
        body: Body::Stream(p.body, p.content_length),
    }
}

/// Old `view/<id>` links redirect to the viewer page.
fn view_redirect(state: &AppState, id: &str) -> HttpResponse {
    if state.registry.get(id).is_none() {
        return HttpResponse::not_found();
    }
    HttpResponse::redirect(state.viewer_path(id, None))
}

/// Content type for an asset path; JS and WASM are forced to the values
/// browsers require for module scripts and streaming compilation.
pub fn content_type_for(path: &str) -> Cow<'static, str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8".into(),
        "js" | "mjs" => "text/javascript; charset=utf-8".into(),
        "wasm" => "application/wasm".into(),
        "css" => "text/css; charset=utf-8".into(),
        "json" => "application/json".into(),
        "webmanifest" => "application/manifest+json".into(),
        _ => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            if mime.type_() == mime_guess::mime::TEXT {
                format!("{mime}; charset=utf-8").into()
            } else {
                mime.to_string().into()
            }
        }
    }
}

fn app_asset(raw: &str) -> HttpResponse {
    if !assets_available() {
        return HttpResponse::html(503, page("Surfer assets missing", ASSETS_MISSING_BODY));
    }
    let Ok(decoded) = percent_decode_str(raw).decode_utf8() else {
        return HttpResponse::not_found();
    };
    let decoded = if decoded.is_empty() {
        "index.html".into()
    } else {
        decoded
    };
    if decoded.contains('\\') || decoded.split('/').any(|s| s == ".." || s == ".") {
        return HttpResponse::not_found();
    }
    match SurferAssets::get(&decoded) {
        Some(file) => HttpResponse::bytes(200, content_type_for(&decoded), file.data),
        None => HttpResponse::not_found(),
    }
}

const ASSETS_MISSING_BODY: &str = "<h1>Surfer web assets are not built</h1>\
<p>This <code>surfer-zed-server</code> binary was compiled without the Surfer WASM build.</p>\
<p>Run <code>scripts/build-surfer-wasm.sh</code> in the surfer-zed repository (it fills \
<code>server/assets/surfer/</code>), then rebuild the server with \
<code>cargo build --release</code> in <code>server/</code>. Release binaries from GitHub \
already include the assets.</p>\
<p>Alternatively set <code>\"viewer\": \"native\"</code> in the <code>surfer-zed</code> \
initialization options to use a locally installed <code>surfer</code>.</p>";

fn serve_file(state: &AppState, id: &str) -> HttpResponse {
    let Some(path) = state.registry.get(id) else {
        return HttpResponse::not_found();
    };
    let opened = File::open(&path).and_then(|f| {
        let len = f.metadata()?.len();
        Ok((f, len))
    });
    match opened {
        Ok((file, len)) => HttpResponse {
            status: 200,
            content_type: "application/octet-stream".into(),
            no_store: true,
            headers: Vec::new(),
            body: Body::File(file, len),
        },
        Err(e) => {
            eprintln!("[surfer-zed] cannot open {}: {e}", path.display());
            HttpResponse::not_found()
        }
    }
}

fn read_path(body: &[u8]) -> Result<PathBuf, HttpResponse> {
    match std::str::from_utf8(body) {
        Ok(text) => Ok(PathBuf::from(text.trim())),
        Err(_) => Err(HttpResponse::json(
            400,
            json!({ "error": "body must be UTF-8" }),
        )),
    }
}

/// Registers a file without opening anything (used for document links and
/// by older delegating instances). With `?s=<session>` the returned viewer URL
/// belongs to that session.
fn register(state: &AppState, session: Option<&str>, body: &[u8]) -> HttpResponse {
    let path = match read_path(body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match state.registry.register(&path) {
        Ok((id, _)) => HttpResponse::json(
            200,
            json!({ "id": id, "url": state.viewer_path(&id, session) }),
        ),
        Err(e) => HttpResponse::json(400, json!({ "error": e.to_string() })),
    }
}

/// `POST open?s=<session>` (body: absolute path), used by delegating
/// instances: registers the file and pushes it to the viewer tab of that
/// session if there is one; `pushed` is only true once the tab acknowledged it
/// (waits at most `ack_timeout`). Without a session (0.2.0 delegates) nothing
/// is pushed, so the caller opens its own tab and never lands in another
/// session's tab. Never starts surver.
fn open_route(state: &AppState, session: Option<&str>, body: &[u8]) -> HttpResponse {
    let path = match read_path(body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match state.open_file(&path, session) {
        Ok(o) => {
            let pushed = match (session, o.pushed) {
                (Some(s), Some(seq)) => state.confirm_push(s, seq),
                _ => false,
            };
            HttpResponse::json(
                200,
                json!({ "id": o.id, "pushed": pushed, "url": state.viewer_path(&o.id, session) }),
            )
        }
        Err(e) => HttpResponse::json(400, json!({ "error": e })),
    }
}

/// A running HTTP server bound to one socket address.
pub struct HttpServer {
    server: Arc<tiny_http::Server>,
    thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    /// Binds `addr` and starts serving in a background thread.
    pub fn start(addr: SocketAddr, state: Arc<AppState>) -> io::Result<Self> {
        let server = tiny_http::Server::http(addr).map_err(io::Error::other)?;
        let server = Arc::new(server);
        let accept = Arc::clone(&server);
        let thread = std::thread::Builder::new()
            .name("http-accept".into())
            .spawn(move || {
                for request in accept.incoming_requests() {
                    let state = Arc::clone(&state);
                    // Thread per request: a large file download must not block others.
                    let spawned = std::thread::Builder::new()
                        .name("http-request".into())
                        .spawn(move || handle(request, &state));
                    if let Err(e) = spawned {
                        eprintln!("[surfer-zed] failed to spawn HTTP thread: {e}");
                    }
                }
            })?;
        Ok(Self {
            server,
            thread: Some(thread),
        })
    }

    /// Stops accepting connections.
    pub fn stop(mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle(mut request: tiny_http::Request, state: &AppState) {
    let method = request.method().as_str().to_owned();
    let url = request.url().to_owned();
    let mut body = Vec::new();
    if method == "POST" {
        if let Err(e) = request.as_reader().take(MAX_BODY).read_to_end(&mut body) {
            eprintln!("[surfer-zed] failed to read request body: {e}");
            return;
        }
    }
    let response = to_tiny_response(route(state, &method, &url, &body));
    if let Err(e) = request.respond(response) {
        // Usually the browser closed the connection; not worth more than a log line.
        eprintln!(
            "[surfer-zed] HTTP {method} {} failed: {e}",
            strip_token(&url)
        );
    }
}

/// Converts a routed response to a `tiny_http` one. Extra headers are sent
/// verbatim; tiny_http only adds its own `Server` header when none is present,
/// so a proxied `Server: Surfer` reaches the browser unchanged.
fn to_tiny_response(resp: HttpResponse) -> tiny_http::Response<Box<dyn Read + Send>> {
    let mut headers = vec![
        header("Content-Type", &resp.content_type),
        header("X-Content-Type-Options", "nosniff"),
    ];
    if resp.no_store {
        headers.push(header("Cache-Control", "no-store"));
    }
    for (name, value) in &resp.headers {
        match tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            Ok(h) => headers.push(h),
            Err(()) => eprintln!("[surfer-zed] dropping invalid response header {name:?}"),
        }
    }
    let (reader, len): (Box<dyn Read + Send>, Option<u64>) = match resp.body {
        Body::Bytes(b) => {
            let len = b.len() as u64;
            (Box::new(io::Cursor::new(b)), Some(len))
        }
        Body::File(f, len) => (
            Box::new(io::BufReader::with_capacity(256 * 1024, f)),
            Some(len),
        ),
        Body::Stream(reader, len) => (reader, len),
    };
    tiny_http::Response::new(
        tiny_http::StatusCode(resp.status),
        headers,
        reader,
        len.and_then(|l| usize::try_from(l).ok()),
        None,
    )
}

fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
        .expect("static header names and ASCII values are valid")
}

/// Removes the secret token from a URL before logging it.
fn strip_token(url: &str) -> String {
    match url.strip_prefix('/').and_then(|u| u.split_once('/')) {
        Some((_, rest)) => format!("/<token>/{rest}"),
        None => url.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "testtoken_ABCDEFGHIJKLMNOPQRSTUV";

    fn state() -> AppState {
        AppState::new(TOKEN.to_owned())
    }

    fn temp_vcd(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surfer-zed-http-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, "$timescale 1ns $end\n$enddefinitions $end\n").unwrap();
        p
    }

    #[test]
    fn token_shape() {
        let t = generate_token();
        assert!(t.len() >= 22);
        assert!(t
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(t, generate_token());
    }

    #[test]
    fn health_needs_no_token() {
        let s = state();
        let r = route(&s, "GET", "/health", b"");
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_slice(r.body_bytes()).unwrap();
        assert_eq!(v["app"], "surfer-zed");
        assert_eq!(v["version"], VERSION);
    }

    #[test]
    fn wrong_token_or_unknown_path_is_404() {
        let s = state();
        assert_eq!(route(&s, "GET", "/", b"").status, 404);
        assert_eq!(route(&s, "GET", "/wrong/", b"").status, 404);
        assert_eq!(route(&s, "GET", "/wrong/app/index.html", b"").status, 404);
        assert_eq!(route(&s, "GET", &format!("/{TOKEN}x/"), b"").status, 404);
        assert_eq!(route(&s, "GET", &format!("/{TOKEN}/nope"), b"").status, 404);
        assert_eq!(route(&s, "DELETE", &format!("/{TOKEN}/"), b"").status, 404);
        assert_eq!(
            route(&s, "GET", &format!("/{TOKEN}/register"), b"").status,
            404
        );
        assert_eq!(route(&s, "GET", &format!("/{TOKEN}/"), b"").status, 200);
    }

    #[test]
    fn unknown_token_gets_helpful_html_404() {
        let s = state();
        for url in ["/", "/wrong/", "/favicon.ico", &format!("/{TOKEN}x/")] {
            let r = route(&s, "GET", url, b"");
            assert_eq!(r.status, 404, "{url}");
            assert!(r.content_type.starts_with("text/html"));
            let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
            assert!(html.contains(&format!("version {VERSION}")), "{url}");
            assert!(html.contains("8910") && html.contains("8911"));
            assert!(!html.contains(TOKEN));
        }
        // A request with the right token but unknown route stays a plain 404.
        let r = route(&s, "GET", &format!("/{TOKEN}/nope"), b"");
        assert_eq!(r.status, 404);
        assert!(r.content_type.starts_with("text/plain"));
    }

    #[test]
    fn info_route_reports_base() {
        let s = state();
        s.set_url_base("http://localhost:8910".into());
        let r = route(&s, "GET", &format!("/{TOKEN}/info"), b"");
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_slice(r.body_bytes()).unwrap();
        assert_eq!(v["base"], "http://localhost:8910");
        assert_eq!(route(&s, "GET", "/wrong/info", b"").status, 404);
    }

    #[test]
    fn unknown_id_is_404() {
        let s = state();
        assert_eq!(
            route(&s, "GET", &format!("/{TOKEN}/view/0123456789abcdef"), b"").status,
            404
        );
        assert_eq!(
            route(
                &s,
                "GET",
                &format!("/{TOKEN}/files/0123456789abcdef/x.vcd"),
                b""
            )
            .status,
            404
        );
    }

    #[test]
    fn register_rejects_non_waveform() {
        let s = state();
        let txt = temp_vcd("x.vcd").with_extension("txt");
        std::fs::write(&txt, "hi").unwrap();
        let r = route(
            &s,
            "POST",
            &format!("/{TOKEN}/register"),
            txt.to_string_lossy().as_bytes(),
        );
        assert_eq!(r.status, 400);
        let r = route(&s, "POST", &format!("/{TOKEN}/register"), b"relative.vcd");
        assert_eq!(r.status, 400);
        let r = route(
            &s,
            "POST",
            "/wrong/register",
            txt.to_string_lossy().as_bytes(),
        );
        assert_eq!(r.status, 404);
    }

    #[test]
    fn register_view_and_download() {
        let s = state();
        let vcd = temp_vcd("my dump.vcd");
        let r = route(
            &s,
            "POST",
            &format!("/{TOKEN}/register"),
            vcd.to_string_lossy().as_bytes(),
        );
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_slice(r.body_bytes()).unwrap();
        let id = v["id"].as_str().unwrap().to_owned();
        assert_eq!(v["url"], format!("/{TOKEN}/viewer?open={id}"));
        // With a session the viewer URL belongs to it.
        let r = route(
            &s,
            "POST",
            &format!("/{TOKEN}/register?s=sess1"),
            vcd.to_string_lossy().as_bytes(),
        );
        assert_eq!(
            json_body(&r)["url"],
            format!("/{TOKEN}/viewer?s=sess1&open={id}")
        );

        // Plain download source for a small file in the default (auto) mode.
        let r = route(&s, "GET", &format!("/{TOKEN}/source/{id}"), b"");
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_slice(r.body_bytes()).unwrap();
        assert_eq!(v["name"], "my dump.vcd");
        assert_eq!(v["url"], format!("/{TOKEN}/files/{id}/my%20dump.vcd"));

        let r = route(
            &s,
            "GET",
            &format!("/{TOKEN}/files/{id}/my%20dump.vcd"),
            b"",
        );
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "application/octet-stream");
        assert!(r.no_store);
        match r.body {
            Body::File(_, len) => assert_eq!(len, std::fs::metadata(&vcd).unwrap().len()),
            Body::Bytes(_) | Body::Stream(..) => panic!("expected a file body"),
        }

        let r = route(&s, "GET", &format!("/{TOKEN}/"), b"");
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains("my dump.vcd"));
        assert!(html.contains(&format!("/{TOKEN}/viewer?open={id}")));
        // The index of a session links to that session's viewer tab.
        let r = route(&s, "GET", &format!("/{TOKEN}/?s=sess1"), b"");
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains(&format!("/{TOKEN}/viewer?s=sess1&amp;open={id}")));
        // Malformed session ids are rejected.
        assert_eq!(
            route(&s, "GET", &format!("/{TOKEN}/?s=a%20b"), b"").status,
            400
        );
    }

    #[test]
    fn index_escapes_html() {
        let s = state();
        assert_eq!(
            html_escape("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
        // `<` and `>` are not valid in Windows file names; `&` and `'` are.
        let vcd = temp_vcd("a&b'c.vcd");
        s.registry.register(&vcd).unwrap();
        let r = route(&s, "GET", &format!("/{TOKEN}/"), b"");
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains("a&amp;b&#39;c.vcd"));
        assert!(!html.contains("a&b'c"));
    }

    #[test]
    fn mime_types() {
        assert_eq!(content_type_for("surfer_bg.wasm"), "application/wasm");
        assert_eq!(
            content_type_for("surfer.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type_for("index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type_for("manifest.json"), "application/json");
        assert_eq!(content_type_for("icon.png"), "image/png");
        assert_eq!(content_type_for("noext"), "application/octet-stream");
    }

    #[test]
    fn app_route() {
        let s = state();
        let r = route(&s, "GET", &format!("/{TOKEN}/app/index.html"), b"");
        if assets_available() {
            assert_eq!(r.status, 200);
            assert!(r.content_type.starts_with("text/html"));
            let r = route(&s, "GET", &format!("/{TOKEN}/app/"), b"");
            assert_eq!(r.status, 200);
            let r = route(&s, "GET", &format!("/{TOKEN}/app/../Cargo.toml"), b"");
            assert_eq!(r.status, 404);
        } else {
            assert_eq!(r.status, 503);
            assert!(String::from_utf8_lossy(r.body_bytes()).contains("build-surfer-wasm.sh"));
        }
    }

    #[test]
    fn token_is_stripped_from_logs() {
        assert_eq!(strip_token("/secret/app/x.js"), "/<token>/app/x.js");
        assert_eq!(strip_token("/health"), "/health");
    }

    fn register_id(s: &AppState, path: &Path) -> String {
        s.registry.register(path).unwrap().0
    }

    fn json_body(r: &HttpResponse) -> serde_json::Value {
        serde_json::from_slice(r.body_bytes()).unwrap()
    }

    fn valid_vcd(name: &str) -> PathBuf {
        let p = temp_vcd(name);
        std::fs::write(
            &p,
            "$timescale 1ns $end\n$scope module top $end\n$var wire 1 ! clk $end\n\
             $upscope $end\n$enddefinitions $end\n#0\n0!\n#5\n1!\n",
        )
        .unwrap();
        p
    }

    #[test]
    fn surver_decision_by_size_and_mode() {
        const MB: u64 = 1024 * 1024;
        assert!(!wants_surver(SurverMode::Never, 0, u64::MAX));
        assert!(wants_surver(SurverMode::Always, 1000, 0));
        assert!(!wants_surver(SurverMode::Auto, 20, 20 * MB - 1));
        assert!(wants_surver(SurverMode::Auto, 20, 20 * MB));
        assert!(wants_surver(SurverMode::Auto, 0, 0));
        assert!(!wants_surver(SurverMode::Auto, u64::MAX, u64::MAX - 1));
    }

    #[test]
    fn source_route_follows_surver_settings() {
        let s = state();
        let vcd = valid_vcd("src.vcd");
        let id = register_id(&s, &vcd);
        let size = std::fs::metadata(&vcd).unwrap().len();
        let files = format!("/{TOKEN}/files/{id}/src.vcd");
        let surver = format!("/{TOKEN}/surver/{id}/");
        let url = |s: &AppState| {
            let r = route(s, "GET", &format!("/{TOKEN}/source/{id}"), b"");
            assert_eq!(r.status, 200);
            json_body(&r)["url"].as_str().unwrap().to_owned()
        };

        // auto: a tiny file stays below the default threshold.
        assert!(size < 20 * 1024 * 1024);
        assert_eq!(url(&s), files);
        s.set_surver_settings(SurverMode::Never, 0);
        assert_eq!(url(&s), files);
        // always / auto with threshold 0: surver, with the file version in the URL.
        s.set_surver_settings(SurverMode::Always, 20);
        let first = url(&s);
        assert!(first.starts_with(&surver), "{first}");
        s.set_surver_settings(SurverMode::Auto, 0);
        assert_eq!(url(&s), first);

        // The proxied URL works through the router.
        let r = route(&s, "GET", &format!("{first}/get_status"), b"");
        assert_eq!(r.status, 200);
        // Unknown or malformed versions are refused.
        let r = route(
            &s,
            "GET",
            &format!("{surver}0000000000000000/get_status"),
            b"",
        );
        assert_eq!(r.status, 410);
        let r = route(&s, "GET", &format!("{surver}nothex/get_status"), b"");
        assert_eq!(r.status, 404);
        let r = route(&s, "GET", &format!("/{TOKEN}/surver/{id}"), b"");
        assert_eq!(r.status, 404);

        // A rewritten file gets a new URL (and a new surver instance).
        std::fs::write(
            &vcd,
            "$timescale 1ns $end\n$scope module top $end\n$var wire 1 # other $end\n\
             $upscope $end\n$enddefinitions $end\n#0\n0#\n#7\n1#\n",
        )
        .unwrap();
        let second = url(&s);
        assert!(second.starts_with(&surver));
        assert_ne!(second, first);
        s.surver.shutdown_all();

        assert_eq!(
            route(&s, "GET", &format!("/{TOKEN}/source/0123456789abcdef"), b"").status,
            404
        );
    }

    #[test]
    fn source_route_reports_a_starting_surver_as_pending() {
        let mut s = state();
        // Nobody waits for surver: it is still starting when the route answers.
        s.source_wait = Duration::ZERO;
        let vcd = valid_vcd("pending.vcd");
        let id = register_id(&s, &vcd);
        s.set_surver_settings(SurverMode::Always, 0);
        let r = route(&s, "GET", &format!("/{TOKEN}/source/{id}"), b"");
        assert_eq!(r.status, 202);
        assert!(r.no_store);
        assert_eq!(
            json_body(&r),
            json!({ "name": "pending.vcd", "pending": true })
        );
        // Not the plain file while surver is merely slow; once it listens the
        // same instance is used.
        s.source_wait = crate::surver::START_TIMEOUT;
        let r = route(&s, "GET", &format!("/{TOKEN}/source/{id}"), b"");
        assert_eq!(r.status, 200);
        assert!(json_body(&r)["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("/{TOKEN}/surver/{id}/")));
        s.surver.shutdown_all();
    }

    #[test]
    fn surver_start_failure_falls_back_to_plain_file() {
        let s = state();
        // Valid extension but not parseable: surver cannot load it.
        let bad = temp_vcd("bad.fst");
        std::fs::write(&bad, "definitely not an fst file").unwrap();
        let id = register_id(&s, &bad);
        s.set_surver_settings(SurverMode::Always, 20);
        assert_eq!(
            s.source_for(&id).unwrap(),
            Source::Ready {
                name: "bad.fst".into(),
                url: format!("/{TOKEN}/files/{id}/bad.fst")
            }
        );
        s.surver.shutdown_all();
    }

    #[test]
    fn viewer_page_route() {
        let s = state();
        let vcd = temp_vcd("v.vcd");
        let id = register_id(&s, &vcd);

        let r = route(&s, "GET", &format!("/{TOKEN}/viewer"), b"");
        assert_eq!(r.status, 200);
        assert!(r.content_type.starts_with("text/html"));
        assert!(r.no_store);
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains(&format!("\"token\":\"{TOKEN}\"")));
        assert!(html.contains("\"open\":null"));
        assert!(html.contains("\"session\":null"));

        let r = route(
            &s,
            "GET",
            &format!("/{TOKEN}/viewer?s=sess1&open={id}"),
            b"",
        );
        assert_eq!(r.status, 200);
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains(&format!("\"open\":\"{id}\"")));
        assert!(html.contains("\"name\":\"v.vcd\""));
        assert!(html.contains("\"session\":\"sess1\""));

        // The page starts after the latest command so it is not replayed.
        s.hub.push("sess1", &id, "v.vcd");
        let r = route(&s, "GET", &format!("/{TOKEN}/viewer?open={id}"), b"");
        assert!(String::from_utf8_lossy(r.body_bytes()).contains("\"seq\":1"));

        let r = route(
            &s,
            "GET",
            &format!("/{TOKEN}/viewer?open=0123456789abcdef"),
            b"",
        );
        assert_eq!(r.status, 404);
        let r = route(&s, "GET", &format!("/{TOKEN}/viewer?s=bad%2Fid"), b"");
        assert_eq!(r.status, 400);
        assert_eq!(route(&s, "GET", "/wrong/viewer", b"").status, 404);
    }

    #[test]
    fn view_redirects_to_viewer() {
        let s = state();
        let id = register_id(&s, &temp_vcd("redir.vcd"));
        let r = route(&s, "GET", &format!("/{TOKEN}/view/{id}"), b"");
        assert_eq!(r.status, 302);
        assert_eq!(
            r.headers,
            vec![("Location".to_owned(), format!("/{TOKEN}/viewer?open={id}"))]
        );
        assert_eq!(
            route(&s, "GET", &format!("/{TOKEN}/view/0123456789abcdef"), b"").status,
            404
        );
    }

    #[test]
    fn events_long_poll_and_ack() {
        let mut s = state();
        s.poll_timeout = Duration::from_millis(50);
        let events = |s: &AppState, q: &str| route(s, "GET", &format!("/{TOKEN}/events{q}"), b"");
        let ack =
            |s: &AppState, body: &str| route(s, "POST", &format!("/{TOKEN}/ack"), body.as_bytes());

        assert!(!s.hub.has_live_viewer("sess"));
        let r = events(&s, "?s=sess&client=tab1&after=0");
        assert_eq!(r.status, 204);
        assert!(r.body_bytes().is_empty());
        assert!(s.hub.has_live_viewer("sess"));
        assert!(!s.hub.has_live_viewer("other"));

        s.hub.push("sess", "0123456789abcdef", "a.vcd");
        let r = events(&s, "?s=sess&client=tab1&after=0");
        assert_eq!(r.status, 200);
        assert_eq!(
            json_body(&r),
            json!({ "seq": 1, "id": "0123456789abcdef", "name": "a.vcd" })
        );
        assert_eq!(events(&s, "?s=sess&client=tab1&after=1").status, 204);
        // `after` defaults to 0.
        assert_eq!(events(&s, "?s=sess&client=tab1").status, 200);
        // Other sessions do not see the command.
        assert_eq!(events(&s, "?s=other&client=tab2&after=0").status, 204);

        // Acknowledgements.
        let r = ack(&s, r#"{"s":"sess","client":"tab1","seq":1}"#);
        assert_eq!(r.status, 200);
        assert_eq!(json_body(&r), json!({ "ok": true }));
        assert!(s.hub.wait_ack("sess", 1, Duration::ZERO));
        let r = ack(&s, r#"{"s":"sess","client":"tab1","seq":9}"#);
        assert_eq!(json_body(&r), json!({ "ok": false }));
        assert_eq!(ack(&s, "{}").status, 400);
        assert_eq!(ack(&s, r#"{"s":"a b","client":"x","seq":1}"#).status, 400);
        assert_eq!(ack(&s, "not json").status, 400);
        assert_eq!(route(&s, "GET", &format!("/{TOKEN}/ack"), b"").status, 404);

        assert_eq!(events(&s, "").status, 400);
        assert_eq!(events(&s, "?client=tab1").status, 400);
        assert_eq!(events(&s, "?s=sess&client=a%20b").status, 400);
        assert_eq!(
            route(&s, "GET", "/wrong/events?s=x&client=x", b"").status,
            404
        );
    }

    #[test]
    fn open_route_pushes_only_to_the_acknowledging_viewer_of_the_session() {
        let mut s = state();
        s.ack_timeout = Duration::from_millis(200);
        let s = Arc::new(s);
        let vcd = temp_vcd("open.vcd");
        let post = |s: &AppState, q: &str, body: &[u8]| {
            route(s, "POST", &format!("/{TOKEN}/open{q}"), body)
        };
        let body = vcd.to_string_lossy().into_owned();

        let r = post(&s, "?s=sess", body.as_bytes());
        assert_eq!(r.status, 200);
        let v = json_body(&r);
        let id = v["id"].as_str().unwrap().to_owned();
        assert_eq!(v["pushed"], false);
        assert_eq!(v["url"], format!("/{TOKEN}/viewer?s=sess&open={id}"));
        assert_eq!(s.hub.current_seq(), 0);

        // A viewer tab of the session polls and acknowledges: pushed.
        let tab = {
            let s = Arc::clone(&s);
            std::thread::spawn(move || {
                let cmd = s
                    .hub
                    .poll("sess", "tab", 0, Duration::from_secs(5))
                    .unwrap();
                assert!(s.hub.ack("sess", "tab", cmd.seq));
                cmd
            })
        };
        while !s.hub.has_live_viewer("sess") {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Requests without a session (0.2.0 delegates) never push.
        let r = post(&s, "", body.as_bytes());
        assert_eq!(json_body(&r)["pushed"], false);
        assert_eq!(json_body(&r)["url"], format!("/{TOKEN}/viewer?open={id}"));
        // Nor do requests of another session.
        assert_eq!(
            json_body(&post(&s, "?s=other", body.as_bytes()))["pushed"],
            false
        );
        let r = post(&s, "?s=sess", body.as_bytes());
        assert_eq!(json_body(&r)["pushed"], true);
        // Only the file id is pushed: the tab resolves the source itself.
        assert_eq!(
            tab.join().unwrap(),
            crate::viewer::Command {
                seq: 1,
                id: id.clone(),
                name: "open.vcd".into()
            }
        );

        // The tab is gone now (no acknowledgement): not pushed, quickly.
        let t0 = std::time::Instant::now();
        assert_eq!(
            json_body(&post(&s, "?s=sess", body.as_bytes()))["pushed"],
            false
        );
        assert!(t0.elapsed() < Duration::from_secs(2));

        assert_eq!(post(&s, "?s=sess", b"relative.vcd").status, 400);
        assert_eq!(post(&s, "?s=sess", b"\xff\xfe").status, 400);
        assert_eq!(post(&s, "?s=a%20b", body.as_bytes()).status, 400);
        assert_eq!(
            route(&s, "POST", "/wrong/open", body.as_bytes()).status,
            404
        );
        assert_eq!(route(&s, "GET", &format!("/{TOKEN}/open"), b"").status, 404);
    }

    #[test]
    fn proxy_headers_pass_through_and_server_header_survives() {
        let proxied = ProxyResponse {
            status: 200,
            headers: vec![
                ("Server".into(), "Surfer".into()),
                ("x-wellen-version".into(), "0.20.5".into()),
                ("x-surfer-version".into(), "0.7.0".into()),
                ("Content-Type".into(), "application/json".into()),
                ("Cache-Control".into(), "max-age=60".into()),
                ("Content-Length".into(), "999".into()),
                ("Connection".into(), "keep-alive".into()),
                ("Date".into(), "never".into()),
            ],
            body: Box::new(io::Cursor::new(b"{\"ok\":1}".to_vec())),
            content_length: Some(8),
        };
        let resp = proxy_response(proxied);
        assert_eq!(resp.content_type, "application/json");
        assert!(!resp.no_store);
        let names: Vec<_> = resp.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "Server",
                "x-wellen-version",
                "x-surfer-version",
                "Cache-Control"
            ]
        );

        // Through a real tiny_http server: the Server header is not replaced.
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            request.respond(to_tiny_response(resp)).unwrap();
        });
        let raw = raw_request(port, "GET", "/x", b"");
        handle.join().unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let head = text.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
        assert!(head.contains("\r\nserver: surfer"), "{head}");
        assert!(!head.contains("tiny-http"), "{head}");
        assert!(head.contains("\r\nx-wellen-version: 0.20.5"));
        assert!(head.contains("\r\ncontent-length: 8"));
        assert_eq!(head.matches("content-type:").count(), 1);
        assert!(text.ends_with("{\"ok\":1}"));
    }

    #[test]
    fn plain_responses_still_get_a_server_header() {
        let r = to_tiny_response(HttpResponse::not_found());
        let mut out = Vec::new();
        r.raw_print(&mut out, (1, 1).into(), &[], false, None)
            .unwrap();
        let text = String::from_utf8_lossy(&out).to_ascii_lowercase();
        assert!(text.contains("server: tiny-http"));
    }

    /// Minimal HTTP/1.0 client; returns the raw response.
    fn raw_request(port: u16, method: &str, path: &str, body: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let head = format!(
            "{method} {path} HTTP/1.0\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        raw
    }

    #[test]
    fn long_poll_does_not_block_other_requests() {
        let mut state = state();
        state.poll_timeout = Duration::from_secs(3);
        let state = Arc::new(state);
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let server =
            HttpServer::start(SocketAddr::from(([127, 0, 0, 1], port)), Arc::clone(&state))
                .unwrap();

        let poller = std::thread::spawn(move || {
            raw_request(
                port,
                "GET",
                &format!("/{TOKEN}/events?s=sess&client=t1&after=0"),
                b"",
            )
        });
        // Wait until the poll is in flight.
        let t0 = std::time::Instant::now();
        while !state.hub.has_live_viewer("sess") {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let t1 = std::time::Instant::now();
        let raw = raw_request(port, "GET", "/health", b"");
        assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.0 200"));
        assert!(t1.elapsed() < Duration::from_secs(2));

        // A push ends the poll early with the command.
        state.hub.push("sess", "0123456789abcdef", "late.vcd");
        let raw = String::from_utf8_lossy(&poller.join().unwrap()).into_owned();
        assert!(raw.starts_with("HTTP/1.0 200"), "{raw}");
        assert!(raw.contains("late.vcd"));
        server.stop();
    }
}
