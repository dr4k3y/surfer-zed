//! Language Server Protocol front end (stdio).

use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CodeActionProviderCapability, ExecuteCommandOptions, MessageType, OneOf, ServerCapabilities,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
    WorkspaceFoldersServerCapabilities, WorkspaceServerCapabilities,
};
use serde_json::{json, Value};

use crate::config::{Config, Viewer};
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
        let mut server = Server::new(&connection, init);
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
    /// Another surfer-zed instance owns the port; it has this token.
    Delegate { token: String },
}

/// Outgoing requests waiting for a client response.
enum Pending {
    ShowDocument { url: String },
}

struct Server<'a> {
    conn: &'a Connection,
    state: Arc<AppState>,
    config: Config,
    http: Option<HttpServer>,
    show_document: bool,
    pending: HashMap<RequestId, Pending>,
    next_request_id: i32,
    recent_opens: HashMap<PathBuf, Instant>,
    shutdown_requested: bool,
}

impl<'a> Server<'a> {
    fn new(conn: &'a Connection, init: InitInfo) -> Self {
        let state = Arc::new(AppState::new(generate_token()));
        state.set_roots(init.roots);
        let mut server = Self {
            conn,
            state,
            config: init.config,
            http: None,
            show_document: init.show_document,
            pending: HashMap::new(),
            next_request_id: 1,
            recent_opens: HashMap::new(),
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
        if let Some(http) = self.http.take() {
            instance::remove_state_file(http.port, &self.state.token);
            http.stop();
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
                self.respond(req.id, Value::Null);
            }
            "textDocument/codeAction" => {
                let actions = req
                    .params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .filter(|uri| uri_to_path(uri).is_some_and(|p| is_waveform(&p)))
                    .map(code_actions)
                    .unwrap_or_default();
                self.respond(req.id, Value::Array(actions));
            }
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
                // Only the URI is extracted: the (possibly huge) text is never copied.
                let Some(path) = not
                    .params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
                else {
                    return;
                };
                if self.config.auto_open && is_waveform(&path) && self.debounce(&path) {
                    self.open(&path);
                }
            }
            "workspace/didChangeConfiguration" => {
                let settings = not.params.get("settings").cloned().unwrap_or(Value::Null);
                let old_port = self.config.port;
                if self.config.apply_settings(&settings) {
                    log(&format!("configuration changed: {:?}", self.config));
                    if self.config.port != old_port {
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
        let key = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let now = Instant::now();
        self.recent_opens
            .retain(|_, t| now.duration_since(*t) < DEBOUNCE);
        if self.recent_opens.contains_key(&key) {
            log(&format!("ignoring repeated open of {}", key.display()));
            return false;
        }
        self.recent_opens.insert(key, now);
        true
    }

    /// Makes sure the viewer is reachable: binds the configured port if this
    /// process does not own it yet, otherwise looks for another surfer-zed
    /// instance on that port.
    fn ensure_endpoint(&mut self) -> Result<Endpoint, String> {
        let port = self.config.port;
        if let Some(http) = self.http.take() {
            if http.port == port {
                self.http = Some(http);
                return Ok(Endpoint::Own);
            }
            // Port changed in the configuration: release the old one.
            instance::remove_state_file(http.port, &self.state.token);
            http.stop();
        }
        match HttpServer::start(port, Arc::clone(&self.state)) {
            Ok(http) => {
                if let Err(e) = instance::write_state_file(port, &self.state.token) {
                    log(&format!("cannot write state file: {e}"));
                }
                self.http = Some(http);
                self.log_message(
                    MessageType::INFO,
                    &format!("Surfer HTTP server listening on http://127.0.0.1:{port}"),
                );
                Ok(Endpoint::Own)
            }
            Err(bind_err) => {
                if instance::probe_surfer_zed(port) {
                    match instance::read_state_file(port) {
                        Some(sf) if sf.token != self.state.token => {
                            log(&format!("port {port} is owned by surfer-zed pid {}; delegating", sf.pid));
                            Ok(Endpoint::Delegate { token: sf.token })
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
                         \"lsp\": {{ \"surfer-zed\": {{ \"initialization_options\": {{ \"port\": 8911 }} }} }}"
                    ))
                }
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
        let view_path = match self.ensure_endpoint() {
            Ok(Endpoint::Own) => match self.state.registry.register(path) {
                Ok((id, _)) => self.state.view_path(&id),
                Err(e) => {
                    self.show_message(
                        MessageType::ERROR,
                        &format!("Surfer: cannot serve {}: {e}", path.display()),
                    );
                    return;
                }
            },
            Ok(Endpoint::Delegate { token }) => {
                match instance::delegate_register(self.config.port, &token, path) {
                    Ok(p) => p,
                    Err(e) => {
                        self.show_message(
                            MessageType::ERROR,
                            &format!(
                                "Surfer: the surfer-zed server on port {} refused {}: {e}",
                                self.config.port,
                                path.display()
                            ),
                        );
                        return;
                    }
                }
            }
            Err(e) => {
                self.show_message(MessageType::ERROR, &e);
                return;
            }
        };
        let url = format!("http://localhost:{}{view_path}", self.config.port);
        self.show_url(url);
    }

    fn show_index(&mut self) {
        let index_path = match self.ensure_endpoint() {
            Ok(Endpoint::Own) => self.state.index_path(),
            Ok(Endpoint::Delegate { token }) => format!("/{token}/"),
            Err(e) => {
                self.show_message(MessageType::ERROR, &e);
                return;
            }
        };
        let url = format!("http://localhost:{}{index_path}", self.config.port);
        self.show_url(url);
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
        assert_eq!(info.config.port, 18910);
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
}
