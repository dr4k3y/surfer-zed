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

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Like `encodeURIComponent` unreserved set, minus `~`: keeps `-._` readable in URLs.
const FILE_NAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_');
use serde_json::json;

use crate::registry::{scan_workspace, Registry};

pub const APP_NAME: &str = "surfer-zed";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum accepted request body (only used by `/register`).
const MAX_BODY: u64 = 64 * 1024;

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
}

impl AppState {
    pub fn new(token: String) -> Self {
        Self {
            token,
            registry: Registry::default(),
            roots: RwLock::new(Vec::new()),
            url_base: RwLock::new(String::new()),
        }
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

    /// Path (without origin) of the viewer page for a registered id.
    pub fn view_path(&self, id: &str) -> String {
        format!("/{}/view/{}", self.token, id)
    }

    /// Path (without origin) of the workspace index page.
    pub fn index_path(&self) -> String {
        format!("/{}/", self.token)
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
}

pub struct HttpResponse {
    pub status: u16,
    pub content_type: Cow<'static, str>,
    pub no_store: bool,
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
            body: Body::Bytes(body.into()),
        }
    }

    fn html(status: u16, body: String) -> Self {
        Self::bytes(status, "text/html; charset=utf-8", body.into_bytes())
    }

    fn json(status: u16, value: serde_json::Value) -> Self {
        Self::bytes(status, "application/json", value.to_string().into_bytes())
    }

    fn not_found() -> Self {
        Self::bytes(404, "text/plain; charset=utf-8", &b"404 Not Found"[..])
    }

    /// Body bytes for in-memory bodies (used by tests).
    #[cfg(test)]
    pub fn body_bytes(&self) -> &[u8] {
        match &self.body {
            Body::Bytes(b) => b,
            Body::File(..) => &[],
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

    match (method, rest) {
        (_, "") if is_get => index_page(state),
        ("POST", "register") => register(state, body),
        (_, "info") if is_get => {
            HttpResponse::json(200, json!({ "base": state.url_base(), "version": VERSION }))
        }
        (_, r) if is_get => {
            if let Some(id) = r.strip_prefix("view/") {
                view_page(state, id)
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
         <li>In SSH sessions the server is reachable directly on the remote host by default \
         (<code>remote_access: \"direct\"</code>).</li>\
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

fn index_page(state: &AppState) -> HttpResponse {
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
                html_escape(&state.view_path(id)),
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

fn view_page(state: &AppState, id: &str) -> HttpResponse {
    let Some(path) = state.registry.get(id) else {
        return HttpResponse::not_found();
    };
    let name = file_name_of(&path);
    // Only [A-Za-z0-9%._-] remain after encoding: safe inside a JS string literal.
    let encoded_name = utf8_percent_encode(&name, FILE_NAME_ENCODE_SET).to_string();
    let token = &state.token;
    let body = format!(
        "<p>Opening <code>{name_html}</code> in Surfer&hellip;</p>\
         <script>\
         var o = location.origin;\
         location.replace(o + \"/{token}/app/index.html?load_url=\" + \
         encodeURIComponent(o + \"/{token}/files/{id}/{encoded_name}\"));\
         </script>\
         <noscript>JavaScript is required to run Surfer.</noscript>",
        name_html = html_escape(&name),
    );
    let mut resp = HttpResponse::html(200, page(&format!("Surfer - {name}"), &body));
    resp.no_store = true;
    resp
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
            body: Body::File(file, len),
        },
        Err(e) => {
            eprintln!("[surfer-zed] cannot open {}: {e}", path.display());
            HttpResponse::not_found()
        }
    }
}

fn register(state: &AppState, body: &[u8]) -> HttpResponse {
    let Ok(text) = std::str::from_utf8(body) else {
        return HttpResponse::json(400, json!({ "error": "body must be UTF-8" }));
    };
    let path = PathBuf::from(text.trim());
    match state.registry.register(&path) {
        Ok((id, _)) => HttpResponse::json(200, json!({ "id": id, "url": state.view_path(&id) })),
        Err(e) => HttpResponse::json(400, json!({ "error": e.to_string() })),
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
    let resp = route(state, &method, &url, &body);
    let mut headers = vec![
        header("Content-Type", &resp.content_type),
        header("X-Content-Type-Options", "nosniff"),
    ];
    if resp.no_store {
        headers.push(header("Cache-Control", "no-store"));
    }
    let (reader, len): (Box<dyn Read + Send>, u64) = match resp.body {
        Body::Bytes(b) => {
            let len = b.len() as u64;
            (Box::new(io::Cursor::new(b)), len)
        }
        Body::File(f, len) => (Box::new(io::BufReader::with_capacity(256 * 1024, f)), len),
    };
    let response = tiny_http::Response::new(
        tiny_http::StatusCode(resp.status),
        headers,
        reader,
        usize::try_from(len).ok(),
        None,
    );
    if let Err(e) = request.respond(response) {
        // Usually the browser closed the connection; not worth more than a log line.
        eprintln!(
            "[surfer-zed] HTTP {method} {} failed: {e}",
            strip_token(&url)
        );
    }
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
        assert_eq!(v["url"], format!("/{TOKEN}/view/{id}"));

        let r = route(&s, "GET", &format!("/{TOKEN}/view/{id}"), b"");
        assert_eq!(r.status, 200);
        let html = String::from_utf8_lossy(r.body_bytes()).into_owned();
        assert!(html.contains(&format!("/{TOKEN}/app/index.html?load_url=")));
        assert!(html.contains(&format!("/{TOKEN}/files/{id}/my%20dump.vcd")));
        assert!(html.contains("location.origin"));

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
            Body::Bytes(_) => panic!("expected a file body"),
        }

        let r = route(&s, "GET", &format!("/{TOKEN}/"), b"");
        assert!(String::from_utf8_lossy(r.body_bytes()).contains("my dump.vcd"));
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
}
