//! Language Server Protocol front end (stdio).

use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CodeActionProviderCapability, DocumentLinkOptions, ExecuteCommandOptions, MessageType, OneOf,
    ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
    WorkspaceFoldersServerCapabilities, WorkspaceServerCapabilities,
};
use serde_json::{json, Value};

use crate::config::{Config, Viewer};
use crate::env::{self, Environment};
use crate::http::{generate_token, AppState, HttpServer, VERSION};
use crate::registry::{canonicalize, is_waveform};
use crate::{instance, open};

pub const CMD_OPEN: &str = "surfer.open";
pub const CMD_SHOW_INDEX: &str = "surfer.showIndex";

/// Re-opening the same file within this interval is ignored (auto-open only).
const DEBOUNCE: Duration = Duration::from_secs(3);

type DynError = Box<dyn Error + Send + Sync>;

/// Runs the language server on stdio until `exit`. Returns the process exit
/// code (0 if `shutdown` preceded `exit`).
pub fn run() -> Result<i32, DynError> {
    let (connection, io_threads) = Connection::stdio();
    let (id, params) = connection.initialize_start()?;
    let init = InitInfo::parse(&params);
    let result = json!({
        "capabilities": server_capabilities(),
        "serverInfo": { "name": "surfer-zed-server", "version": VERSION },
    });
    connection.initialize_finish(id, result)?;
    log(&format!(
        "initialized (version {VERSION}, config {:?}, showDocument: {}, roots: {:?})",
        init.config, init.show_document, init.roots
    ));

    let exit_code = {
        let mut server = Server::new(&connection, init, Environment::detect_current());
        let code = server.main_loop();
        server.cleanup();
        code
    };
    drop(connection);
    io_threads.join()?;
    Ok(exit_code)
}

pub fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::NONE),
                ..Default::default()
            },
        )),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        }),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![CMD_OPEN.to_owned(), CMD_SHOW_INDEX.to_owned()],
            work_done_progress_options: Default::default(),
        }),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            file_operations: None,
        }),
        ..Default::default()
    }
}

fn log(msg: &str) {
    eprintln!("[surfer-zed] {msg}");
}

/// The parts of `InitializeParams` the server cares about. Parsed leniently
/// from JSON so unusual client payloads cannot break initialization.
#[derive(Debug)]
pub struct InitInfo {
    pub config: Config,
    pub show_document: bool,
    pub roots: Vec<PathBuf>,
}

impl InitInfo {
    pub fn parse(params: &Value) -> Self {
        let config = Config::from_init_options(params.get("initializationOptions"));
        let show_document = params
            .pointer("/capabilities/window/showDocument/support")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut roots: Vec<PathBuf> = params
            .get("workspaceFolders")
            .and_then(Value::as_array)
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|f| f.get("uri").and_then(Value::as_str))
                    .filter_map(uri_to_path)
                    .collect()
            })
            .unwrap_or_default();
        if roots.is_empty() {
            if let Some(p) = params
                .get("rootUri")
                .and_then(Value::as_str)
                .and_then(uri_to_path)
            {
                roots.push(p);
            } else if let Some(p) = params.get("rootPath").and_then(Value::as_str) {
                roots.push(PathBuf::from(p));
            }
        }
        Self {
            config,
            show_document,
            roots,
        }
    }
}

/// Converts a `file://` URI to a path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

/// Accepts either a `file://` URI or an absolute path.
fn arg_to_path(arg: &str) -> Option<PathBuf> {
    uri_to_path(arg).or_else(|| {
        let p = PathBuf::from(arg);
        p.is_absolute().then_some(p)
    })
}

/// Where the viewer is served from.
enum Endpoint {
    /// This process owns the HTTP server.
    Own,
    /// Another surfer-zed instance owns the port; it has this token. `base` is
    /// the origin it wants viewer URLs to use, if it told us.
    Delegate { token: String, base: Option<String> },
}

/// The listeners this process currently runs.
struct Bound {
    plan: env::Plan,
    /// 127.0.0.1:<port>: always present; also used for delegation.
    loopback: HttpServer,
    /// <server address>:<port> for direct access in SSH sessions.
    direct: Option<HttpServer>,
    /// Host used in viewer URLs (`localhost`, or the server address when direct).
    url_host: String,
}

impl Bound {
    fn port(&self) -> u16 {
        self.plan.port
    }

    fn base_url(&self) -> String {
        format!("http://{}:{}", self.url_host, self.plan.port)
    }

    fn stop(self) {
        self.loopback.stop();
        if let Some(direct) = self.direct {
            direct.stop();
        }
    }
}

/// Suppresses duplicate `didOpen` notifications for the same file.
#[derive(Default)]
struct Debounce {
    recent: HashMap<PathBuf, Instant>,
}

impl Debounce {
    /// Returns true if `key` was not recorded within the debounce window (and
    /// records it).
    fn allow(&mut self, key: &Path, now: Instant) -> bool {
        self.recent
            .retain(|_, t| now.saturating_duration_since(*t) < DEBOUNCE);
        if self.recent.contains_key(key) {
            return false;
        }
        self.recent.insert(key.to_path_buf(), now);
        true
    }

    /// Forgets `key` (the document was closed), so reopening it always opens
    /// the viewer again.
    fn forget(&mut self, key: &Path) {
        self.recent.remove(key);
    }
}

/// Outgoing requests waiting for a client response.
enum Pending {
    ShowDocument { url: String },
}

struct Server<'a> {
    conn: &'a Connection,
    state: Arc<AppState>,
    config: Config,
    env: Environment,
    bound: Option<Bound>,
    show_document: bool,
    pending: HashMap<RequestId, Pending>,
    next_request_id: i32,
    recent_opens: Debounce,
    /// Length (UTF-16 code units) of the first line of each open waveform
    /// document, by URI: the range of the "Open in Surfer" document link.
    first_line_lens: HashMap<String, u32>,
    shutdown_requested: bool,
}

impl<'a> Server<'a> {
    fn new(conn: &'a Connection, init: InitInfo, env: Environment) -> Self {
        let state = Arc::new(AppState::new(generate_token()));
        state.set_roots(init.roots);
        state.set_surver_settings(init.config.surver, init.config.surver_threshold_mb);
        let mut server = Self {
            conn,
            state,
            config: init.config,
            env,
            bound: None,
            show_document: init.show_document,
            pending: HashMap::new(),
            next_request_id: 1,
            recent_opens: Debounce::default(),
            first_line_lens: HashMap::new(),
            shutdown_requested: false,
        };
        // Bind eagerly so the index URL works right away; failures are only
        // reported when the user actually tries to open something.
        if let Err(e) = server.ensure_endpoint() {
            server.log_message(MessageType::WARNING, &e);
        }
        server
    }

    fn main_loop(&mut self) -> i32 {
        while let Ok(msg) = self.conn.receiver.recv() {
            match msg {
                Message::Request(req) => self.on_request(req),
                Message::Response(resp) => self.on_response(resp),
                Message::Notification(not) => {
                    if not.method == "exit" {
                        return if self.shutdown_requested { 0 } else { 1 };
                    }
                    self.on_notification(not);
                }
            }
        }
        // Client went away without `exit`.
        1
    }

    fn cleanup(&mut self) {
        self.state.surver.shutdown_all();
        if let Some(bound) = self.bound.take() {
            instance::remove_state_file(bound.port(), &self.state.token);
            bound.stop();
        }
    }

    // ---- outgoing messages -------------------------------------------------

    fn send(&self, msg: impl Into<Message>) {
        if self.conn.sender.send(msg.into()).is_err() {
            log("client channel closed; dropping message");
        }
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(Notification::new(method.to_owned(), params));
    }

    fn show_message(&self, typ: MessageType, message: &str) {
        log(message);
        self.notify(
            "window/showMessage",
            json!({ "type": typ, "message": message }),
        );
    }

    fn log_message(&self, typ: MessageType, message: &str) {
        log(message);
        self.notify(
            "window/logMessage",
            json!({ "type": typ, "message": message }),
        );
    }

    fn send_request(&mut self, method: &str, params: Value, pending: Pending) {
        let id = RequestId::from(format!("surfer-zed-{}", self.next_request_id));
        self.next_request_id += 1;
        self.pending.insert(id.clone(), pending);
        self.send(Request::new(id, method.to_owned(), params));
    }

    fn respond(&self, id: RequestId, result: Value) {
        self.send(Response::new_ok(id, result));
    }

    fn respond_err(&self, id: RequestId, code: ErrorCode, message: impl Into<String>) {
        self.send(Response::new_err(id, code as i32, message.into()));
    }

    // ---- incoming messages -------------------------------------------------

    fn on_request(&mut self, req: Request) {
        if self.shutdown_requested {
            self.respond_err(req.id, ErrorCode::InvalidRequest, "server is shutting down");
            return;
        }
        match req.method.as_str() {
            "shutdown" => {
                self.shutdown_requested = true;
                self.state.surver.shutdown_all();
                self.respond(req.id, Value::Null);
            }
            "textDocument/codeAction" => {
                self.respond(req.id, Value::Array(code_actions_for(&req.params)));
            }
            "textDocument/documentLink" => self.on_document_link(req),
            "workspace/executeCommand" => self.on_execute_command(req),
            _ => self.respond_err(
                req.id,
                ErrorCode::MethodNotFound,
                format!("unhandled method {}", req.method),
            ),
        }
    }

    fn on_execute_command(&mut self, req: Request) {
        let command = req
            .params
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("");
        match command {
            CMD_OPEN => {
                let path = req
                    .params
                    .pointer("/arguments/0")
                    .and_then(Value::as_str)
                    .and_then(arg_to_path);
                match path {
                    Some(path) => {
                        self.respond(req.id, Value::Null);
                        self.open(&path);
                    }
                    None => self.respond_err(
                        req.id,
                        ErrorCode::InvalidParams,
                        "surfer.open expects a file URI or absolute path as first argument",
                    ),
                }
            }
            CMD_SHOW_INDEX => {
                self.respond(req.id, Value::Null);
                self.show_index();
            }
            other => self.respond_err(
                req.id,
                ErrorCode::InvalidParams,
                format!("unknown command {other:?}"),
            ),
        }
    }

    fn on_response(&mut self, resp: Response) {
        let Some(pending) = self.pending.remove(&resp.id) else {
            log(&format!("ignoring response to unknown request {}", resp.id));
            return;
        };
        match pending {
            Pending::ShowDocument { url } => {
                let ok = match &resp.response_result {
                    Ok(v) => v.get("success").and_then(Value::as_bool).unwrap_or(false),
                    Err(e) => {
                        log(&format!(
                            "window/showDocument failed: {} ({})",
                            e.message, e.code
                        ));
                        false
                    }
                };
                if !ok {
                    self.show_url_manually(&url);
                }
            }
        }
    }

    fn on_notification(&mut self, not: Notification) {
        match not.method.as_str() {
            "textDocument/didOpen" => {
                // Only the URI and the first line are extracted: the (possibly
                // huge) text is never copied.
                let Some(uri) = not
                    .params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                else {
                    return;
                };
                let Some(path) = uri_to_path(uri) else {
                    return;
                };
                if is_waveform(&path) {
                    let text = not
                        .params
                        .pointer("/textDocument/text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.first_line_lens
                        .insert(uri.to_owned(), first_line_len_utf16(text));
                }
                if self.config.auto_open && is_waveform(&path) && self.debounce(&path) {
                    self.open(&path);
                }
            }
            "textDocument/didClose" => {
                // Closing the tab ends the debounce window: reopening it must
                // always open the viewer again.
                if let Some(uri) = not
                    .params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    self.first_line_lens.remove(uri);
                    if let Some(path) = uri_to_path(uri) {
                        self.recent_opens.forget(&debounce_key(&path));
                    }
                }
            }
            "workspace/didChangeConfiguration" => {
                let settings = not.params.get("settings").cloned().unwrap_or(Value::Null);
                let old = (self.config.port, self.config.remote_access);
                if self.config.apply_settings(&settings) {
                    log(&format!("configuration changed: {:?}", self.config));
                    self.state
                        .set_surver_settings(self.config.surver, self.config.surver_threshold_mb);
                    if (self.config.port, self.config.remote_access) != old {
                        if let Err(e) = self.ensure_endpoint() {
                            self.log_message(MessageType::WARNING, &e);
                        }
                    }
                }
            }
            "workspace/didChangeWorkspaceFolders" => {
                let mut roots = self.state.roots();
                let paths = |key: &str| -> Vec<PathBuf> {
                    not.params
                        .pointer(&format!("/event/{key}"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|f| f.get("uri").and_then(Value::as_str))
                                .filter_map(uri_to_path)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let removed = paths("removed");
                roots.retain(|r| !removed.contains(r));
                for p in paths("added") {
                    if !roots.contains(&p) {
                        roots.push(p);
                    }
                }
                self.state.set_roots(roots);
            }
            _ => {}
        }
    }

    // ---- behaviour ---------------------------------------------------------

    /// Returns true if `path` was not auto-opened within the debounce window.
    fn debounce(&mut self, path: &Path) -> bool {
        let key = debounce_key(path);
        let allowed = self.recent_opens.allow(&key, Instant::now());
        if !allowed {
            log(&format!("ignoring repeated open of {}", key.display()));
        }
        allowed
    }

    /// Makes sure the viewer is reachable: binds the planned listeners if this
    /// process does not own them yet (or the settings changed), otherwise looks
    /// for another surfer-zed instance on that port.
    fn ensure_endpoint(&mut self) -> Result<Endpoint, String> {
        let plan = env::plan(&self.env, self.config.port, self.config.remote_access);
        let port = plan.port;
        if let Some(bound) = self.bound.take() {
            if bound.plan == plan {
                self.bound = Some(bound);
                return Ok(Endpoint::Own);
            }
            // Port or access mode changed in the configuration: rebind.
            instance::remove_state_file(bound.port(), &self.state.token);
            bound.stop();
        }
        let loopback_addr = SocketAddr::from(([127, 0, 0, 1], port));
        match HttpServer::start(loopback_addr, Arc::clone(&self.state)) {
            Ok(loopback) => {
                if let Err(e) = instance::write_state_file(port, &self.state.token) {
                    log(&format!("cannot write state file: {e}"));
                }
                let (direct, url_host) = self.bind_direct(&plan);
                let bound = Bound {
                    plan,
                    loopback,
                    direct,
                    url_host,
                };
                self.state.set_url_base(bound.base_url());
                self.log_message(MessageType::INFO, &describe_listening(&bound));
                self.bound = Some(bound);
                Ok(Endpoint::Own)
            }
            Err(bind_err) => {
                if instance::probe_surfer_zed(port) {
                    match instance::read_state_file(port) {
                        Some(sf) if sf.token != self.state.token => {
                            log(&format!(
                                "port {port} is owned by surfer-zed pid {}; delegating",
                                sf.pid
                            ));
                            let base = instance::delegate_base(port, &sf.token);
                            Ok(Endpoint::Delegate {
                                token: sf.token,
                                base,
                            })
                        }
                        _ => Err(format!(
                            "Port {port} is used by another surfer-zed server, but its state file ({}) \
                             could not be read. Close the other Zed window or set a different `port`.",
                            instance::state_file_path(port)
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        )),
                    }
                } else {
                    Err(format!(
                        "Surfer: port {port} on 127.0.0.1 is in use by another program ({bind_err}). \
                         Choose a free port in your Zed settings: \
                         \"lsp\": {{ \"surfer-zed\": {{ \"initialization_options\": {{ \"port\": 18910 }} }} }}"
                    ))
                }
            }
        }
    }

    /// Binds the optional direct-access listener of an SSH session. Returns the
    /// listener and the host to use in viewer URLs.
    fn bind_direct(&self, plan: &env::Plan) -> (Option<HttpServer>, String) {
        let Some(addr) = &plan.direct else {
            return (None, "localhost".to_owned());
        };
        let port = plan.port;
        match HttpServer::start(addr.socket_addr(port), Arc::clone(&self.state)) {
            Ok(server) => (Some(server), addr.url_host()),
            Err(e) => {
                self.show_message(
                    MessageType::WARNING,
                    &format!(
                        "Surfer: cannot listen on {}:{port} ({e}); the viewer is only reachable \
                         on localhost:{port} of your local machine. Add \
                         \"port_forwards\": [{{\"local_port\": {port}, \"remote_port\": {port}}}] \
                         to this SSH connection in your Zed settings, or set \
                         `remote_access` to \"forward\".",
                        addr.display()
                    ),
                );
                (None, "localhost".to_owned())
            }
        }
    }

    fn open(&mut self, path: &Path) {
        let canonical = match canonicalize(path) {
            Ok(p) => p,
            Err(e) => {
                self.show_message(
                    MessageType::ERROR,
                    &format!("Surfer: cannot open {}: {e}", path.display()),
                );
                return;
            }
        };
        if self.config.viewer == Viewer::Native && self.open_native(&canonical) {
            return;
        }
        self.open_browser(&canonical);
    }

    /// Returns false if the browser viewer should be used as fallback.
    fn open_native(&mut self, path: &Path) -> bool {
        let Some(exe) = open::find_surfer(self.config.surfer_path.as_deref()) else {
            let msg = match &self.config.surfer_path {
                Some(p) => format!(
                    "Surfer: native viewer not found at {}; using the browser viewer instead.",
                    p.display()
                ),
                None => "Surfer: `surfer` was not found on PATH (set `surfer_path`); \
                         using the browser viewer instead."
                    .to_owned(),
            };
            self.show_message(MessageType::WARNING, &msg);
            return false;
        };
        match open::spawn_detached(&exe, path) {
            Ok(()) => {
                self.log_message(
                    MessageType::INFO,
                    &format!("Started {} {}", exe.display(), path.display()),
                );
                true
            }
            Err(e) => {
                self.show_message(
                    MessageType::WARNING,
                    &format!(
                        "Surfer: failed to start {} ({e}); using the browser viewer instead.",
                        exe.display()
                    ),
                );
                false
            }
        }
    }

    fn open_browser(&mut self, path: &Path) {
        match self.ensure_endpoint() {
            Ok(Endpoint::Own) => match self.state.open_file(path) {
                Ok(opened) if opened.pushed => self.log_pushed(&opened.name),
                Ok(opened) => {
                    let url = format!(
                        "{}{}",
                        self.own_base_or_local(),
                        self.state.viewer_path(&opened.id)
                    );
                    self.show_url(url);
                }
                Err(e) => self.show_message(
                    MessageType::ERROR,
                    &format!("Surfer: cannot serve {}: {e}", path.display()),
                ),
            },
            Ok(Endpoint::Delegate { token, base }) => {
                let port = self.delegate_port();
                match instance::delegate_open(port, &token, path) {
                    Ok(opened) if opened.pushed => {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        self.log_pushed(&name);
                    }
                    Ok(opened) => {
                        let base = base.unwrap_or_else(|| self.own_base_or_local());
                        self.show_url(format!("{base}{}", opened.url));
                    }
                    Err(e) => self.show_message(
                        MessageType::ERROR,
                        &format!(
                            "Surfer: the surfer-zed server on port {port} refused {}: {e}",
                            path.display()
                        ),
                    ),
                }
            }
            Err(e) => self.show_message(MessageType::ERROR, &e),
        }
    }

    fn log_pushed(&self, name: &str) {
        self.log_message(
            MessageType::INFO,
            &format!("Surfer viewer: loaded {name} in the open viewer tab"),
        );
    }

    /// Registers `path` (without opening it) and returns the absolute viewer
    /// URL that loads it: the target of the document link.
    fn viewer_link_target(&mut self, path: &Path) -> Result<String, String> {
        let canonical = canonicalize(path).map_err(|e| e.to_string())?;
        match self.ensure_endpoint()? {
            Endpoint::Own => {
                let (id, _) = self
                    .state
                    .registry
                    .register(&canonical)
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "{}{}",
                    self.own_base_or_local(),
                    self.state.viewer_path(&id)
                ))
            }
            Endpoint::Delegate { token, base } => {
                let url = instance::delegate_register(self.delegate_port(), &token, &canonical)?;
                let base = base.unwrap_or_else(|| self.own_base_or_local());
                Ok(format!("{base}{url}"))
            }
        }
    }

    /// `textDocument/documentLink`: one link over the first line of a waveform
    /// document that opens it in Surfer (Ctrl/Cmd+click in Zed).
    fn on_document_link(&mut self, req: Request) {
        let uri = req
            .params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        let path = uri_to_path(uri).filter(|p| is_waveform(p));
        let len = self.first_line_lens.get(uri).copied();
        let (Some(path), Some(len)) = (path, len) else {
            self.respond(req.id, Value::Array(Vec::new()));
            return;
        };
        // The native viewer has no URL to link to.
        if self.config.viewer == Viewer::Native {
            self.respond(req.id, Value::Array(Vec::new()));
            return;
        }
        match self.viewer_link_target(&path) {
            Ok(target) => self.respond(req.id, Value::Array(vec![document_link(len, &target)])),
            Err(e) => {
                log(&format!("no document link for {}: {e}", path.display()));
                self.respond(req.id, Value::Array(Vec::new()));
            }
        }
    }

    fn show_index(&mut self) {
        let (index_path, base) = match self.ensure_endpoint() {
            Ok(Endpoint::Own) => (self.state.index_path(), self.own_base_or_local()),
            Ok(Endpoint::Delegate { token, base }) => (
                format!("/{token}/"),
                base.unwrap_or_else(|| self.own_base_or_local()),
            ),
            Err(e) => {
                self.show_message(MessageType::ERROR, &e);
                return;
            }
        };
        self.show_url(format!("{base}{index_path}"));
    }

    /// Port of the instance we delegate to (we do not own a listener then).
    fn delegate_port(&self) -> u16 {
        env::plan(&self.env, self.config.port, self.config.remote_access).port
    }

    /// Origin for viewer URLs: our own if we own the listeners, otherwise
    /// `localhost` on the port of the instance we delegate to (used when that
    /// instance did not report its origin).
    fn own_base_or_local(&self) -> String {
        match &self.bound {
            Some(bound) => bound.base_url(),
            None => format!("http://localhost:{}", self.delegate_port()),
        }
    }

    fn show_url(&mut self, url: String) {
        self.log_message(MessageType::INFO, &format!("Surfer viewer: {url}"));
        if self.show_document {
            let params = json!({ "uri": url, "external": true, "takeFocus": true });
            self.send_request("window/showDocument", params, Pending::ShowDocument { url });
        } else {
            self.show_url_manually(&url);
        }
    }

    fn show_url_manually(&self, url: &str) {
        self.show_message(
            MessageType::INFO,
            &format!("Surfer viewer: open {url} in your browser"),
        );
    }
}

/// Key under which a document is tracked by the debounce.
fn debounce_key(path: &Path) -> PathBuf {
    canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Describes the listeners for the startup log.
fn describe_listening(bound: &Bound) -> String {
    let port = bound.port();
    let plan = &bound.plan;
    let mut text = format!("{} -> listening on 127.0.0.1:{port}", plan.environment);
    match (&bound.direct, &plan.direct) {
        (Some(_), Some(addr)) => {
            text.push_str(&format!(
                " and {}:{port}, direct access",
                addr.url_host().trim_matches(['[', ']'])
            ));
        }
        (None, Some(_)) => text.push_str(" only (direct bind failed, localhost only)"),
        _ if plan.forward_mode => text.push_str(
            " only, forward mode (add \"port_forwards\" for this port to your Zed SSH connection)",
        ),
        _ => {}
    }
    if plan.explicit_port {
        text.push_str(&format!("; port {port} set explicitly"));
    }
    text.push_str(&format!("; viewer URLs: {}/...", bound.base_url()));
    text
}

/// Length of the first line of `text` in UTF-16 code units (LSP positions),
/// not counting the line break. Only scans up to the first `\n`.
fn first_line_len_utf16(text: &str) -> u32 {
    let line = text.split('\n').next().unwrap_or("");
    let line = line.strip_suffix('\r').unwrap_or(line);
    u32::try_from(line.encode_utf16().count()).unwrap_or(u32::MAX)
}

/// The "Open in Surfer" document link over the first line (`len` UTF-16 code
/// units; an empty first line gets a one-character range).
fn document_link(len: u32, target: &str) -> Value {
    json!({
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": len.max(1) },
        },
        "target": target,
        "tooltip": "Open in Surfer",
    })
}

/// Code actions for a `textDocument/codeAction` request. The range is
/// deliberately ignored: in a waveform document the actions are offered
/// everywhere, so they show up in Zed's code actions menu (ctrl+. / cmd+.)
/// no matter where the cursor is. That menu is the way to reopen the viewer
/// for an already open tab, which sends no `didOpen`.
fn code_actions_for(params: &Value) -> Vec<Value> {
    params
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)
        .filter(|uri| uri_to_path(uri).is_some_and(|p| is_waveform(&p)))
        .map(code_actions)
        .unwrap_or_default()
}

fn code_actions(uri: &str) -> Vec<Value> {
    vec![
        json!({
            "title": "Open in Surfer",
            "command": { "title": "Open in Surfer", "command": CMD_OPEN, "arguments": [uri] },
        }),
        json!({
            "title": "Surfer: list waveform files in workspace",
            "command": {
                "title": "Surfer: list waveform files in workspace",
                "command": CMD_SHOW_INDEX,
                "arguments": [],
            },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_info_parsing() {
        let root_uri = if cfg!(windows) {
            "file:///C:/work/proj"
        } else {
            "file:///work/proj"
        };
        let info = InitInfo::parse(&json!({
            "processId": 1,
            "rootUri": root_uri,
            "capabilities": { "window": { "showDocument": { "support": true } } },
            "initializationOptions": { "port": 18910 }
        }));
        assert!(info.show_document);
        assert_eq!(info.config.port, Some(18910));
        assert_eq!(info.roots, vec![uri_to_path(root_uri).unwrap()]);

        let info = InitInfo::parse(&json!({ "capabilities": {}, "initializationOptions": null }));
        assert!(!info.show_document);
        assert_eq!(info.config, Config::default());
        assert!(info.roots.is_empty());
    }

    #[test]
    fn code_actions_are_commands() {
        let a = code_actions("file:///x/y.vcd");
        assert_eq!(a.len(), 2);
        assert_eq!(a[0]["command"]["command"], CMD_OPEN);
        assert_eq!(a[0]["command"]["arguments"][0], "file:///x/y.vcd");
        assert_eq!(a[1]["command"]["command"], CMD_SHOW_INDEX);
    }

    #[test]
    fn code_actions_for_any_range_of_a_waveform_document() {
        let uri = if cfg!(windows) {
            "file:///C:/x/y.vcd"
        } else {
            "file:///x/y.vcd"
        };
        for (line, ch) in [(0, 0), (5, 3), (1_000_000, 0)] {
            let params = json!({
                "textDocument": { "uri": uri },
                "range": {
                    "start": { "line": line, "character": ch },
                    "end": { "line": line, "character": ch }
                },
                "context": { "diagnostics": [] }
            });
            let a = code_actions_for(&params);
            assert_eq!(a.len(), 2);
            // "Open in Surfer" is listed first.
            assert_eq!(a[0]["title"], "Open in Surfer");
            assert_eq!(a[0]["command"]["command"], CMD_OPEN);
        }
        // Not a waveform document, or no document at all: nothing.
        assert!(
            code_actions_for(&json!({ "textDocument": { "uri": "file:///x/y.rs" } })).is_empty()
        );
        assert!(code_actions_for(&json!({})).is_empty());
    }

    #[test]
    fn debounce_suppresses_duplicates_and_close_resets() {
        let mut d = Debounce::default();
        let key = PathBuf::from("/x/y.vcd");
        let other = PathBuf::from("/x/z.vcd");
        let t0 = Instant::now();
        assert!(d.allow(&key, t0));
        // Duplicate didOpen inside the window is ignored; other files are not affected.
        assert!(!d.allow(&key, t0 + Duration::from_secs(1)));
        assert!(d.allow(&other, t0 + Duration::from_secs(1)));
        // didClose forgets the entry: closing and reopening opens the viewer again.
        d.forget(&key);
        assert!(d.allow(&key, t0 + Duration::from_secs(2)));
        // The window expires on its own.
        assert!(!d.allow(&key, t0 + Duration::from_secs(4)));
        assert!(d.allow(&key, t0 + DEBOUNCE + Duration::from_secs(3)));
    }

    #[test]
    fn startup_log_describes_listeners() {
        use crate::config::RemoteAccess;
        let ssh = Environment::detect(|k| {
            (k == "SSH_CONNECTION").then(|| "10.0.0.2 4000 192.168.1.20 22".to_owned())
        });
        let plan = env::plan(&ssh, None, RemoteAccess::Direct);
        let state = Arc::new(AppState::new("tok".into()));
        let loopback =
            HttpServer::start(SocketAddr::from(([127, 0, 0, 1], 0)), Arc::clone(&state)).unwrap();
        let direct = plan.direct.is_some().then(|| {
            HttpServer::start(SocketAddr::from(([127, 0, 0, 1], 0)), Arc::clone(&state)).unwrap()
        });
        let bound = Bound {
            plan,
            loopback,
            direct,
            url_host: "192.168.1.20".into(),
        };
        let text = describe_listening(&bound);
        assert!(text.starts_with(
            "SSH session detected (SSH_CONNECTION, server address 192.168.1.20) -> listening on 127.0.0.1:8911 and 192.168.1.20:8911, direct access"
        ), "{text}");
        assert!(text.contains("http://192.168.1.20:8911/..."));
        bound.stop();
    }

    #[test]
    fn capabilities_list_commands() {
        let caps = serde_json::to_value(server_capabilities()).unwrap();
        assert_eq!(
            caps["executeCommandProvider"]["commands"],
            json!([CMD_OPEN, CMD_SHOW_INDEX])
        );
        assert_eq!(caps["codeActionProvider"], json!(true));
        assert_eq!(caps["textDocumentSync"]["openClose"], json!(true));
    }

    #[test]
    fn uri_conversion() {
        assert!(uri_to_path("https://example.com/a.vcd").is_none());
        assert!(arg_to_path("relative.vcd").is_none());
        let abs = if cfg!(windows) {
            r"C:\a\b.vcd"
        } else {
            "/a/b.vcd"
        };
        assert_eq!(arg_to_path(abs), Some(PathBuf::from(abs)));
    }

    #[test]
    fn capabilities_include_document_links() {
        let caps = serde_json::to_value(server_capabilities()).unwrap();
        assert_eq!(
            caps["documentLinkProvider"]["resolveProvider"],
            json!(false)
        );
    }

    #[test]
    fn first_line_length_is_utf16_and_stops_at_newline() {
        assert_eq!(first_line_len_utf16(""), 0);
        assert_eq!(first_line_len_utf16("$date"), 5);
        assert_eq!(first_line_len_utf16("$date\n$end\n"), 5);
        assert_eq!(first_line_len_utf16("$date\r\n$end"), 5);
        assert_eq!(first_line_len_utf16("\nabc"), 0);
        // Non-BMP characters take two UTF-16 code units, BMP ones one.
        assert_eq!(first_line_len_utf16("a\u{1F600}\u{e9}\nxx"), 4);
    }

    #[test]
    fn document_link_shape() {
        let link = document_link(12, "http://localhost:8910/t/viewer?open=abc");
        assert_eq!(
            link,
            json!({
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 12 },
                },
                "target": "http://localhost:8910/t/viewer?open=abc",
                "tooltip": "Open in Surfer",
            })
        );
        // An empty first line still gets a (one character) range.
        assert_eq!(document_link(0, "x")["range"]["end"]["character"], 1);
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn test_vcd(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surfer-zed-lsp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, "$date today $end\n$enddefinitions $end\n").unwrap();
        p
    }

    fn drain(client: &Connection) -> Vec<Message> {
        std::thread::sleep(Duration::from_millis(20));
        client.receiver.try_iter().collect()
    }

    fn show_document_urls(msgs: &[Message]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                Message::Request(r) if r.method == "window/showDocument" => {
                    r.params["uri"].as_str().map(str::to_owned)
                }
                _ => None,
            })
            .collect()
    }

    fn did_open(uri: &str, text: &str) -> Notification {
        Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({ "textDocument": { "uri": uri, "languageId": "vcd", "version": 1, "text": text } }),
        )
    }

    fn file_uri(path: &Path) -> String {
        url::Url::from_file_path(path).unwrap().to_string()
    }

    /// A server bound to a free port, plus the client side of the connection.
    fn test_server(conn: &Connection) -> Server<'_> {
        let init = InitInfo::parse(&json!({
            "capabilities": { "window": { "showDocument": { "support": true } } },
            "initializationOptions": { "port": free_port() }
        }));
        Server::new(conn, init, Environment::detect(|_| None))
    }

    #[test]
    fn document_link_request_for_waveform_documents() {
        let (conn, client) = Connection::memory();
        let mut server = test_server(&conn);
        let vcd = test_vcd("link.vcd");
        let uri = file_uri(&vcd);
        // The text is not stored, only the length of the first line.
        server.on_notification(did_open(&uri, "$date \u{1F600}\n$end\n"));
        assert_eq!(server.first_line_lens.get(&uri), Some(&8));
        let _ = drain(&client);

        let request = |uri: &str| {
            Request::new(
                RequestId::from(1),
                "textDocument/documentLink".to_owned(),
                json!({ "textDocument": { "uri": uri } }),
            )
        };
        server.on_request(request(&uri));
        let msgs = drain(&client);
        let Some(Message::Response(resp)) = msgs.iter().find(|m| matches!(m, Message::Response(_)))
        else {
            panic!("no response: {msgs:?}");
        };
        let links = resp.response_result.clone().unwrap();
        let links = links.as_array().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0]["range"]["end"],
            json!({ "line": 0, "character": 8 })
        );
        assert_eq!(links[0]["tooltip"], "Open in Surfer");
        let target = links[0]["target"].as_str().unwrap();
        let id = server.state.registry.all()[0].0.clone();
        assert_eq!(
            target,
            format!(
                "{}/{}/viewer?open={id}",
                server.own_base_or_local(),
                server.state.token
            )
        );

        // Unknown documents and non-waveform files get no links.
        server.on_request(request("file:///nowhere/other.vcd"));
        server.on_request(request(&file_uri(&test_vcd("x.txt"))));
        let msgs = drain(&client);
        for m in &msgs {
            if let Message::Response(r) = m {
                assert_eq!(r.response_result.as_ref().ok(), Some(&json!([])));
            }
        }

        // Closing the document forgets the stored length.
        server.on_notification(Notification::new(
            "textDocument/didClose".to_owned(),
            json!({ "textDocument": { "uri": uri } }),
        ));
        assert!(server.first_line_lens.is_empty());
        server.cleanup();
    }

    #[test]
    fn open_pushes_to_a_live_viewer_else_shows_the_viewer_url() {
        let (conn, client) = Connection::memory();
        let mut server = test_server(&conn);
        let vcd = test_vcd("open.vcd");
        let _ = drain(&client);

        // No viewer tab yet: a new one is opened.
        server.open(&vcd);
        let msgs = drain(&client);
        let urls = show_document_urls(&msgs);
        assert_eq!(urls.len(), 1, "{msgs:?}");
        let id = server.state.registry.all()[0].0.clone();
        assert!(urls[0].ends_with(&format!("/{}/viewer?open={id}", server.state.token)));
        assert_eq!(server.state.hub.current_seq(), 0);

        // A viewer tab polls: the file is pushed, no new tab.
        assert!(server
            .state
            .hub
            .poll("tab", 0, Duration::from_millis(5))
            .is_none());
        server.open(&vcd);
        let msgs = drain(&client);
        assert!(show_document_urls(&msgs).is_empty(), "{msgs:?}");
        assert!(msgs.iter().any(|m| matches!(m, Message::Notification(n)
            if n.params["message"].as_str().is_some_and(|t|
                t.contains("loaded open.vcd in the open viewer tab")))));
        let cmd = server
            .state
            .hub
            .poll("tab", 0, Duration::from_millis(5))
            .unwrap();
        assert_eq!(cmd.name, "open.vcd");
        server.cleanup();
    }
}
