//! In-process manager for Surfer's remote waveform server ("surver").
//!
//! Large waveform files are not shipped to the browser as a whole. Instead a
//! surver instance (from the `surver` crate of the same Surfer release as the
//! embedded WASM viewer) parses the file natively on a loopback port, and the
//! viewer fetches hierarchy / time table / signals on demand through our own
//! HTTP server, which proxies `/<token>/surver/<id>/<key>/...` to it via
//! [`SurverManager::proxy`].
//!
//! Each instance runs on its own named thread with a single-threaded tokio
//! runtime and is guarded by a random URL token of its own. Instances are keyed
//! on the file *version*: path, modification time and size ([`FileStamp`]).
//! When the file was rewritten (a new simulation run), [`SurverManager::ensure`]
//! stops the old instance and starts a new one; the version key is part of the
//! proxied URL, so a viewer never mixes data of two versions.
//!
//! An instance is tracked in its slot from the moment its thread is spawned
//! until it is stopped, also while surver still parses the file header (which
//! can take longer than a caller wants to wait). Callers that time out get
//! [`EnsureError::Starting`] and later calls wait for the same instance: there
//! is at most one parse per file version at a time, and
//! [`SurverManager::shutdown_all`] reaches starting instances too.
//!
//! Instances that saw no proxied request for [`IDLE_TIMEOUT`] are stopped by a
//! background reaper and restarted lazily by the next [`SurverManager::proxy`]
//! call (if the file did not change since).

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Surfer release the `surver` dependency is built from. Must equal the
/// `SURFER_REF` default in `scripts/build-surfer-wasm.sh` and the git tag of
/// the `surver` dependency in `Cargo.toml` (enforced by a unit test), so that
/// the embedded WASM client and the native server speak the same protocol.
pub const SURVER_TAG: &str = "v0.7.0";

/// Instances without proxied requests for this long are shut down.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often the reaper looks for idle instances.
const REAP_INTERVAL: Duration = Duration::from_secs(60);
/// How long a proxied request waits for a starting instance.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How many fresh ports are tried when surver cannot bind.
const BIND_ATTEMPTS: usize = 5;
/// Upper bound for joining instance threads when stopping them.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Connect timeout of the loopback proxy client.
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// surver answers `get_time_table` / `get_signals` only once the file body is
/// parsed, which can take minutes for multi-GB files: be generous.
const PROXY_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Maximum stall while streaming a response body.
const PROXY_BODY_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Upstream response headers passed through to the browser. The Surfer client
/// requires `Server: Surfer` plus the two version headers.
const PASSTHROUGH_HEADERS: [&str; 5] = [
    "Server",
    "x-wellen-version",
    "x-surfer-version",
    "Content-Type",
    "Cache-Control",
];

/// Response of a proxied surver request; converted into an HTTP response by
/// the caller.
pub struct ProxyResponse {
    pub status: u16,
    /// Headers to send verbatim: Server, x-wellen-version, x-surfer-version,
    /// Content-Type and Cache-Control (when upstream sent them).
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
    pub content_length: Option<u64>,
}

impl std::fmt::Debug for ProxyResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("content_length", &self.content_length)
            .finish_non_exhaustive()
    }
}

/// Why [`SurverManager::ensure`] did not return a listening instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureError {
    /// The instance is still parsing the file; ask again later (no duplicate
    /// instance is started).
    Starting,
    /// surver cannot serve the file (unreadable, not a waveform, ...).
    Failed(String),
}

impl std::fmt::Display for EnsureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnsureError::Starting => f.write_str("surver is still starting"),
            EnsureError::Failed(e) => f.write_str(e),
        }
    }
}

/// Why [`SurverManager::proxy`] failed.
#[derive(Debug)]
pub enum ProxyError {
    /// The URL names a file version that is no longer served (the file was
    /// rewritten); the viewer has to load the file again.
    Gone,
    Unavailable(String),
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProxyError::Gone => f.write_str("the file changed since it was loaded; open it again"),
            ProxyError::Unavailable(e) => f.write_str(e),
        }
    }
}

/// Version of a file on disk: an instance serves exactly one version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    mtime: Option<SystemTime>,
}

impl FileStamp {
    pub fn of(path: &Path) -> Result<Self, String> {
        let meta =
            std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("waveform file not found: {}", path.display()));
        }
        Ok(Self {
            len: meta.len(),
            mtime: meta.modified().ok(),
        })
    }

    /// URL-safe key (16 hex chars) of this version of `path`.
    pub fn key(&self, path: &Path) -> String {
        let nanos = self
            .mtime
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let mut bytes = path.to_string_lossy().into_owned().into_bytes();
        bytes.push(0);
        bytes.extend_from_slice(&self.len.to_le_bytes());
        bytes.extend_from_slice(&nanos.to_le_bytes());
        format!("{:016x}", crate::registry::fnv1a64(&bytes))
    }
}

/// Starts, proxies to and stops surver instances, one per registered file id.
pub struct SurverManager {
    inner: Arc<Inner>,
}

struct Inner {
    /// The current instance per file id (starting or listening).
    slots: Mutex<HashMap<String, Arc<Instance>>>,
    idle_timeout: Duration,
    reap_interval: Duration,
    reaper_started: AtomicBool,
    /// Number of instance threads spawned so far (diagnostics and tests).
    spawns: AtomicUsize,
    agent: ureq::Agent,
}

/// Why starting an instance failed.
#[derive(Debug, Clone)]
enum StartError {
    /// surver could not bind its port; another port may work.
    Bind(String),
    Fatal(String),
}

/// State of an instance as seen by a waiting caller.
enum StartState {
    Listening,
    Starting,
    Failed(StartError),
}

struct Instance {
    id: String,
    path: PathBuf,
    stamp: FileStamp,
    /// [`FileStamp::key`] of the served version (part of the proxied URL).
    key: String,
    port: u16,
    /// Secret first path segment expected by surver. Never logged.
    token: String,
    /// Set by surver once it listens.
    started: Arc<AtomicBool>,
    /// Set by the instance thread right before it exits.
    finished: Arc<AtomicBool>,
    /// Why the instance thread exited before listening.
    start_error: Arc<Mutex<Option<StartError>>>,
    last_access: Mutex<Instant>,
    /// Proxied requests whose body has not been dropped yet.
    active: AtomicUsize,
    shutdown: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Instance {
    fn touch(&self) {
        *lock(&self.last_access) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        lock(&self.last_access).elapsed()
    }

    fn is_alive(&self) -> bool {
        !self.finished.load(Ordering::SeqCst)
    }

    fn is_listening(&self) -> bool {
        self.started.load(Ordering::SeqCst) && self.is_alive()
    }

    /// Waits until the instance listens, fails, or `deadline` passes.
    fn wait_started(&self, deadline: Instant) -> StartState {
        loop {
            if !self.is_alive() {
                let err = lock(&self.start_error).clone().unwrap_or_else(|| {
                    StartError::Fatal(if self.started.load(Ordering::SeqCst) {
                        "surver stopped".to_owned()
                    } else {
                        "surver thread exited unexpectedly".to_owned()
                    })
                });
                return StartState::Failed(err);
            }
            if self.started.load(Ordering::SeqCst) {
                return StartState::Listening;
            }
            let now = Instant::now();
            if now >= deadline {
                return StartState::Starting;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }
    }

    /// Asks the instance thread to stop; does not wait. A thread that is
    /// still parsing the file header notices it at its next await point.
    fn signal_stop(&self) {
        if let Some(tx) = lock(&self.shutdown).take() {
            let _ = tx.send(());
        }
    }

    /// Waits (at most until `deadline`) for the instance thread to exit.
    fn join(&self, deadline: Instant) {
        let Some(handle) = lock(&self.thread).take() else {
            return;
        };
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            eprintln!(
                "[surfer-zed] surver for {} did not stop in time; detaching its thread",
                self.id
            );
        }
    }

    fn stop(&self) {
        self.signal_stop();
        self.join(Instant::now() + STOP_TIMEOUT);
    }

    fn url(&self, rest: &str) -> String {
        if rest.is_empty() {
            format!("http://127.0.0.1:{}/{}", self.port, self.token)
        } else {
            format!("http://127.0.0.1:{}/{}/{rest}", self.port, self.token)
        }
    }
}

impl SurverManager {
    /// Creates an empty manager; no threads are started until first use.
    pub fn new() -> Self {
        Self::with_timeouts(IDLE_TIMEOUT, REAP_INTERVAL)
    }

    fn with_timeouts(idle_timeout: Duration, reap_interval: Duration) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                // Pass every status (304 for `reload`, 404, ...) through unchanged.
                .http_status_as_error(false)
                // Never route loopback traffic through an HTTP(S)_PROXY from the environment.
                .proxy(None)
                // Instances come and go on reused ports: do not keep pooled connections.
                .max_idle_connections(0)
                .max_idle_connections_per_host(0)
                .timeout_connect(Some(PROXY_CONNECT_TIMEOUT))
                .timeout_recv_response(Some(PROXY_RESPONSE_TIMEOUT))
                .timeout_recv_body(Some(PROXY_BODY_TIMEOUT))
                .build(),
        );
        Self {
            inner: Arc::new(Inner {
                slots: Mutex::new(HashMap::new()),
                idle_timeout,
                reap_interval,
                reaper_started: AtomicBool::new(false),
                spawns: AtomicUsize::new(0),
                agent,
            }),
        }
    }

    /// Makes sure a surver instance serves the current version of the
    /// registered file `id` at `path`, waiting up to `wait` for it to listen.
    /// Returns the version key to use in proxied URLs. A file rewritten since
    /// the instance started gets a new instance (the old one is stopped).
    /// [`EnsureError::Starting`] means the instance is still parsing; it stays
    /// tracked and later calls wait for it instead of starting another one.
    pub fn ensure(&self, id: &str, path: &Path, wait: Duration) -> Result<String, EnsureError> {
        self.ensure_instance(id, path, wait)
            .map(|inst| inst.key.clone())
    }

    fn ensure_instance(
        &self,
        id: &str,
        path: &Path,
        wait: Duration,
    ) -> Result<Arc<Instance>, EnsureError> {
        self.start_reaper();
        let stamp = FileStamp::of(path).map_err(EnsureError::Failed)?;
        let deadline = Instant::now() + wait;
        let mut attempt = 1;
        loop {
            let inst = self.current_or_spawn(id, path, &stamp)?;
            match inst.wait_started(deadline) {
                StartState::Listening => {
                    inst.touch();
                    return Ok(inst);
                }
                StartState::Starting => return Err(EnsureError::Starting),
                StartState::Failed(err) => {
                    self.remove_if_current(id, &inst);
                    inst.join(Instant::now() + STOP_TIMEOUT);
                    match err {
                        StartError::Bind(e) if attempt < BIND_ATTEMPTS => {
                            eprintln!(
                                "[surfer-zed] surver for {id} could not bind 127.0.0.1:{} (attempt {attempt}/{BIND_ATTEMPTS}): {e}",
                                inst.port
                            );
                            attempt += 1;
                        }
                        StartError::Bind(e) => {
                            return Err(EnsureError::Failed(format!(
                                "surver could not bind a loopback port: {e}"
                            )));
                        }
                        StartError::Fatal(e) => {
                            eprintln!("[surfer-zed] surver for {id} failed to start: {e}");
                            return Err(EnsureError::Failed(e));
                        }
                    }
                }
            }
        }
    }

    /// Returns the tracked instance for this version of the file, or spawns
    /// one (replacing and stopping an instance of another version or a dead one).
    fn current_or_spawn(
        &self,
        id: &str,
        path: &Path,
        stamp: &FileStamp,
    ) -> Result<Arc<Instance>, EnsureError> {
        let mut slots = lock(&self.inner.slots);
        if let Some(cur) = slots.get(id) {
            if cur.is_alive() && cur.path == path && cur.stamp == *stamp {
                return Ok(cur.clone());
            }
        }
        let inst = spawn_instance(id, path, stamp.clone()).map_err(EnsureError::Failed)?;
        self.inner.spawns.fetch_add(1, Ordering::SeqCst);
        let old = slots.insert(id.to_owned(), inst.clone());
        drop(slots);
        if let Some(old) = old {
            if old.is_alive() {
                eprintln!("[surfer-zed] surver for {id}: the file changed, restarting");
            } else {
                eprintln!("[surfer-zed] surver for {id} has stopped, restarting");
            }
            old.stop();
        }
        Ok(inst)
    }

    /// Removes `inst` from its slot if it is still the current one.
    fn remove_if_current(&self, id: &str, inst: &Arc<Instance>) {
        let mut slots = lock(&self.inner.slots);
        if slots.get(id).is_some_and(|cur| Arc::ptr_eq(cur, inst)) {
            slots.remove(id);
        }
    }

    /// The instance serving version `key` of file `id`, started if needed
    /// (only when `key` is still the current version of the file).
    fn instance_for(&self, id: &str, key: &str, path: &Path) -> Result<Arc<Instance>, ProxyError> {
        let tracked = lock(&self.inner.slots)
            .get(id)
            .filter(|i| i.key == key && i.is_alive())
            .cloned();
        let inst = match tracked {
            Some(inst) => inst,
            None => {
                // Stopped (idle) or replaced: restart only the same version.
                let stamp = FileStamp::of(path).map_err(ProxyError::Unavailable)?;
                if stamp.key(path) != key {
                    return Err(ProxyError::Gone);
                }
                self.current_or_spawn(id, path, &stamp)
                    .map_err(|e| ProxyError::Unavailable(e.to_string()))?
            }
        };
        if inst.key != key {
            return Err(ProxyError::Gone);
        }
        match inst.wait_started(Instant::now() + START_TIMEOUT) {
            StartState::Listening => Ok(inst),
            StartState::Starting => Err(ProxyError::Unavailable(EnsureError::Starting.to_string())),
            StartState::Failed(StartError::Bind(e) | StartError::Fatal(e)) => {
                self.remove_if_current(id, &inst);
                Err(ProxyError::Unavailable(e))
            }
        }
    }

    /// Proxies `GET <rest>` (`""` for the base URL, else e.g. `get_status` or
    /// `0/get_signals/1/2`) to the instance serving version `key` of `id`.
    pub fn proxy(
        &self,
        id: &str,
        key: &str,
        path: &Path,
        rest: &str,
    ) -> Result<ProxyResponse, ProxyError> {
        let rest = rest.trim_start_matches('/');
        if !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
        {
            return Err(ProxyError::Unavailable(format!(
                "invalid surver request path {rest:?}"
            )));
        }
        self.start_reaper();

        let mut attempt = 0;
        loop {
            attempt += 1;
            let inst = self.instance_for(id, key, path)?;
            inst.touch();
            inst.active.fetch_add(1, Ordering::SeqCst);
            let guard = ActiveGuard(inst.clone());
            match self.inner.agent.get(&inst.url(rest)).call() {
                Ok(response) => return Ok(into_proxy_response(response, guard)),
                Err(e) if attempt == 1 && is_connect_error(&e) => {
                    // The instance died between the lookup and the request: restart once.
                    eprintln!("[surfer-zed] surver for {id} unreachable ({e}); restarting");
                    drop(guard);
                    self.remove_if_current(id, &inst);
                    inst.stop();
                }
                Err(e) => {
                    return Err(ProxyError::Unavailable(format!(
                        "surver request for {id} failed: {e}"
                    )))
                }
            }
        }
    }

    /// Stops every instance, including those still starting (called on LSP
    /// shutdown). Bounded wait: a thread still busy parsing a header is
    /// detached and exits at its next await point.
    pub fn shutdown_all(&self) {
        let instances: Vec<Arc<Instance>> =
            lock(&self.inner.slots).drain().map(|(_, i)| i).collect();
        if instances.is_empty() {
            return;
        }
        for inst in &instances {
            inst.signal_stop();
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        for inst in &instances {
            inst.join(deadline);
        }
        eprintln!(
            "[surfer-zed] stopped {} surver instance(s)",
            instances.len()
        );
    }

    fn start_reaper(&self) {
        if self.inner.reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let interval = self.inner.reap_interval;
        let spawned = std::thread::Builder::new()
            .name("surver-reaper".into())
            .spawn(move || reaper(weak, interval));
        if let Err(e) = spawned {
            eprintln!("[surfer-zed] could not start the surver idle reaper: {e}");
            self.inner.reaper_started.store(false, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    fn is_running(&self, id: &str) -> bool {
        lock(&self.inner.slots)
            .get(id)
            .is_some_and(|i| i.is_listening())
    }

    #[cfg(test)]
    pub(crate) fn is_tracked(&self, id: &str) -> bool {
        lock(&self.inner.slots).contains_key(id)
    }

    #[cfg(test)]
    fn start_count(&self) -> usize {
        self.inner.spawns.load(Ordering::SeqCst)
    }
}

impl Default for SurverManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SurverManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// Periodically stops idle and dead instances; exits once the manager is gone.
/// Instances that are still starting are left alone.
fn reaper(inner: Weak<Inner>, interval: Duration) {
    loop {
        std::thread::sleep(interval);
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let idle: Vec<Arc<Instance>> = {
            let mut slots = lock(&inner.slots);
            let ids: Vec<String> = slots
                .iter()
                .filter(|(_, inst)| {
                    !inst.is_alive()
                        || (inst.is_listening()
                            && inst.active.load(Ordering::SeqCst) == 0
                            && inst.idle_for() >= inner.idle_timeout)
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| slots.remove(id)).collect()
        };
        drop(inner);
        for inst in idle {
            if inst.is_alive() {
                eprintln!(
                    "[surfer-zed] stopping idle surver for {} (idle {}s)",
                    inst.id,
                    inst.idle_for().as_secs()
                );
            }
            inst.stop();
        }
    }
}

/// Spawns the instance thread for one version of a file; does not wait for
/// it to listen (see [`Instance::wait_started`]).
fn spawn_instance(id: &str, path: &Path, stamp: FileStamp) -> Result<Arc<Instance>, String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("surver needs a UTF-8 path, got {}", path.display()))?
        .to_owned();
    let port = free_port().map_err(|e| format!("no free loopback port: {e}"))?;
    let token = random_token()?;
    let started = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let start_error: Arc<Mutex<Option<StartError>>> = Arc::new(Mutex::new(None));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot create tokio runtime: {e}"))?;

    let thread = {
        let started = started.clone();
        let finished = finished.clone();
        let start_error = start_error.clone();
        let token = token.clone();
        let id = id.to_owned();
        std::thread::Builder::new()
            .name(format!("surver-{id}"))
            .spawn(move || {
                let files = vec![path_str];
                let outcome = runtime.block_on(async {
                    tokio::select! {
                        r = surver::surver_main(
                            port,
                            "127.0.0.1".into(),
                            Some(token),
                            &files,
                            Some(started.clone()),
                        ) => Some(r),
                        _ = shutdown_rx => None,
                    }
                });
                // Dropping the runtime cancels all connection tasks of this instance.
                drop(runtime);
                match outcome {
                    None => {}
                    Some(Ok(())) => eprintln!("[surfer-zed] surver for {id} exited"),
                    Some(Err(e)) if started.load(Ordering::SeqCst) => {
                        eprintln!("[surfer-zed] surver for {id} stopped with an error: {e:#}");
                    }
                    Some(Err(e)) => {
                        let bind_failed = e.downcast_ref::<io::Error>().is_some_and(|io| {
                            matches!(
                                io.kind(),
                                io::ErrorKind::AddrInUse
                                    | io::ErrorKind::AddrNotAvailable
                                    | io::ErrorKind::PermissionDenied
                            )
                        });
                        let msg = format!("{e:#}");
                        *lock(&start_error) = Some(if bind_failed {
                            StartError::Bind(msg)
                        } else {
                            StartError::Fatal(msg)
                        });
                    }
                }
                finished.store(true, Ordering::SeqCst);
            })
            .map_err(|e| format!("cannot spawn surver thread: {e}"))?
    };
    eprintln!(
        "[surfer-zed] starting surver {SURVER_TAG} for {id} on 127.0.0.1:{port} ({})",
        path.display()
    );
    let key = stamp.key(path);
    Ok(Arc::new(Instance {
        id: id.to_owned(),
        path: path.to_owned(),
        stamp,
        key,
        port,
        token,
        started,
        finished,
        start_error,
        last_access: Mutex::new(Instant::now()),
        active: AtomicUsize::new(0),
        shutdown: Mutex::new(Some(shutdown_tx)),
        thread: Mutex::new(Some(thread)),
    }))
}

/// Decrements the instance's in-flight counter when the response body is dropped.
struct ActiveGuard(Arc<Instance>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// Response body that keeps its instance marked busy until dropped.
struct GuardedBody {
    reader: ureq::BodyReader<'static>,
    _guard: ActiveGuard,
}

impl Read for GuardedBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

fn into_proxy_response(
    response: ureq::http::Response<ureq::Body>,
    guard: ActiveGuard,
) -> ProxyResponse {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| {
            PASSTHROUGH_HEADERS
                .iter()
                .any(|h| name.as_str().eq_ignore_ascii_case(h))
        })
        .filter_map(|(name, value)| {
            let canonical = PASSTHROUGH_HEADERS
                .iter()
                .find(|h| name.as_str().eq_ignore_ascii_case(h))?;
            Some(((*canonical).to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect();
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let reader = response.into_body().into_reader();
    ProxyResponse {
        status,
        headers,
        body: Box::new(GuardedBody {
            reader,
            _guard: guard,
        }),
        content_length,
    }
}

fn is_connect_error(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(io) => matches!(
            io.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
        ),
        _ => false,
    }
}

/// Asks the OS for a currently free loopback port. The port is released before
/// surver binds it, so a race is possible; callers retry on bind failures.
fn free_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// 32 hex characters (128 bits) from the OS RNG; URL-safe.
fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("OS random generator failed: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;

    const VCD: &str = "$date today $end\n\
        $timescale 1ns $end\n\
        $scope module top $end\n\
        $var wire 1 ! clk $end\n\
        $var wire 8 \" data [7:0] $end\n\
        $upscope $end\n\
        $enddefinitions $end\n\
        #0\n0!\nb00000000 \"\n\
        #5\n1!\nb00000001 \"\n\
        #10\n0!\nb00000010 \"\n\
        #15\n1!\n";

    /// A VCD file in a fresh temp directory, removed on drop.
    struct TempVcd {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempVcd {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "surfer-zed-surver-test-{}-{name}-{}",
                std::process::id(),
                random_token().unwrap()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("test.vcd");
            std::fs::write(&path, VCD).unwrap();
            Self { dir, path }
        }
    }

    impl Drop for TempVcd {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn header<'a>(r: &'a ProxyResponse, name: &str) -> Option<&'a str> {
        r.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body(r: ProxyResponse) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut body = r.body;
        body.read_to_end(&mut buf).unwrap();
        buf
    }

    #[test]
    fn surver_manager_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SurverManager>();
    }

    #[test]
    fn surver_tag_matches_build_script_and_cargo_toml() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = std::fs::read_to_string(root.join("../scripts/build-surfer-wasm.sh")).unwrap();
        let default_ref = script
            .lines()
            .find_map(|l| l.trim().strip_prefix("SURFER_REF=\"${SURFER_REF:-"))
            .and_then(|l| l.strip_suffix("}\""))
            .expect("SURFER_REF default in build-surfer-wasm.sh");
        assert_eq!(default_ref, SURVER_TAG);

        let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let dep = cargo
            .lines()
            .find(|l| l.trim_start().starts_with("surver ="))
            .expect("surver dependency in Cargo.toml");
        assert!(
            dep.contains(&format!("tag = \"{SURVER_TAG}\"")),
            "Cargo.toml surver tag must be {SURVER_TAG}: {dep}"
        );
    }

    #[test]
    fn surver_proxy_serves_surfer_protocol() {
        let vcd = TempVcd::new("proxy");
        let mgr = SurverManager::new();
        let key = mgr.ensure("f1", &vcd.path, START_TIMEOUT).unwrap();
        assert_eq!(key, FileStamp::of(&vcd.path).unwrap().key(&vcd.path));
        assert!(mgr.is_running("f1"));

        let info = mgr.proxy("f1", &key, &vcd.path, "").unwrap();
        assert_eq!(info.status, 200);
        assert_eq!(header(&info, "Server"), Some("Surfer"));
        assert!(header(&info, "x-wellen-version").is_some());
        assert!(header(&info, "x-surfer-version").is_some());
        assert!(header(&info, "Content-Type")
            .unwrap()
            .starts_with("text/html"));
        assert!(info.content_length.is_some());
        let html = String::from_utf8(body(info)).unwrap();
        assert!(html.contains("Surver"));

        let status = mgr.proxy("f1", &key, &vcd.path, "get_status").unwrap();
        assert_eq!(status.status, 200);
        assert_eq!(header(&status, "Content-Type"), Some("application/json"));
        let json: serde_json::Value = serde_json::from_slice(&body(status)).unwrap();
        assert!(json["wellen_version"].is_string());
        assert_eq!(json["file_infos"].as_array().unwrap().len(), 1);

        let hier = mgr.proxy("f1", &key, &vcd.path, "0/get_hierarchy").unwrap();
        assert_eq!(hier.status, 200);
        assert_eq!(
            header(&hier, "Content-Type"),
            Some("application/octet-stream")
        );
        let len = hier.content_length;
        let bytes = body(hier);
        assert!(!bytes.is_empty());
        assert_eq!(len, Some(bytes.len() as u64));

        // Waits for the body to be parsed.
        let tt = mgr
            .proxy("f1", &key, &vcd.path, "0/get_time_table")
            .unwrap();
        assert_eq!(tt.status, 200);
        assert!(!body(tt).is_empty());
        let sig = mgr
            .proxy("f1", &key, &vcd.path, "0/get_signals/0/1")
            .unwrap();
        assert_eq!(sig.status, 200);
        assert!(!body(sig).is_empty());

        let missing = mgr.proxy("f1", &key, &vcd.path, "nope").unwrap();
        assert_eq!(missing.status, 404);
        assert!(mgr.proxy("f1", &key, &vcd.path, "a?b").is_err());
        // An unknown version key is never served.
        assert!(matches!(
            mgr.proxy("f1", "0000000000000000", &vcd.path, "get_status"),
            Err(ProxyError::Gone)
        ));

        assert_eq!(mgr.start_count(), 1);
        mgr.shutdown_all();
        assert!(!mgr.is_running("f1"));
    }

    #[test]
    fn surver_ensure_rejects_bad_files() {
        let vcd = TempVcd::new("bad");
        let mgr = SurverManager::new();
        assert!(matches!(
            mgr.ensure("missing", &vcd.dir.join("missing.vcd"), START_TIMEOUT),
            Err(EnsureError::Failed(_))
        ));
        assert_eq!(mgr.start_count(), 0);
        let garbage = vcd.dir.join("garbage.vcd");
        std::fs::write(&garbage, b"this is not a waveform").unwrap();
        assert!(matches!(
            mgr.ensure("garbage", &garbage, START_TIMEOUT),
            Err(EnsureError::Failed(_))
        ));
        assert!(!mgr.is_running("garbage"));
        assert!(!mgr.is_tracked("garbage"));
    }

    #[test]
    fn surver_idle_reaper_stops_and_proxy_restarts() {
        let vcd = TempVcd::new("reaper");
        let mgr =
            SurverManager::with_timeouts(Duration::from_millis(200), Duration::from_millis(50));
        let key = mgr.ensure("f1", &vcd.path, START_TIMEOUT).unwrap();
        assert!(mgr.is_running("f1"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while mgr.is_running("f1") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!mgr.is_running("f1"), "idle instance was not reaped");

        let r = mgr.proxy("f1", &key, &vcd.path, "get_status").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(mgr.start_count(), 2);
        // A body that is still being read keeps the instance alive.
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            mgr.is_running("f1"),
            "instance with an open response was reaped"
        );
        drop(r);
    }

    #[test]
    fn surver_shutdown_all_stops_everything() {
        let a = TempVcd::new("shutdown-a");
        let b = TempVcd::new("shutdown-b");
        let mgr = SurverManager::new();
        mgr.ensure("a", &a.path, START_TIMEOUT).unwrap();
        mgr.ensure("b", &b.path, START_TIMEOUT).unwrap();
        let ports: Vec<u16> = lock(&mgr.inner.slots).values().map(|i| i.port).collect();
        mgr.shutdown_all();
        assert!(!mgr.is_running("a") && !mgr.is_running("b"));
        for port in ports {
            // Short timeout: refused loopback connects take ~2 s on Windows.
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            assert!(
                TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err(),
                "port {port} still accepts connections"
            );
        }
        // The manager stays usable afterwards.
        mgr.ensure("a", &a.path, START_TIMEOUT).unwrap();
        assert!(mgr.is_running("a"));
    }

    #[test]
    fn surver_concurrent_ensure_starts_one_instance() {
        let vcd = TempVcd::new("concurrent");
        let mgr = Arc::new(SurverManager::new());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let mgr = mgr.clone();
                let path = vcd.path.clone();
                std::thread::spawn(move || mgr.ensure("same", &path, START_TIMEOUT))
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        assert_eq!(mgr.start_count(), 1);
        assert!(mgr.is_running("same"));
    }

    #[test]
    fn surver_rewritten_file_gets_a_new_instance() {
        let vcd = TempVcd::new("rewrite");
        let mgr = SurverManager::new();
        let old_key = mgr.ensure("f", &vcd.path, START_TIMEOUT).unwrap();
        let old_port = lock(&mgr.inner.slots)["f"].port;
        let hier = body(
            mgr.proxy("f", &old_key, &vcd.path, "0/get_hierarchy")
                .unwrap(),
        );
        assert!(!contains(&hier, b"fresh_signal"));
        // Unchanged file: the instance is reused.
        assert_eq!(mgr.ensure("f", &vcd.path, START_TIMEOUT).unwrap(), old_key);
        assert_eq!(mgr.start_count(), 1);

        // A new simulation run rewrites the file (other signals, other size).
        std::fs::write(
            &vcd.path,
            "$timescale 1ns $end\n$scope module top $end\n$var wire 1 # fresh_signal $end\n\
             $upscope $end\n$enddefinitions $end\n#0\n0#\n#100\n1#\n#200\n0#\n",
        )
        .unwrap();
        let new_key = mgr.ensure("f", &vcd.path, START_TIMEOUT).unwrap();
        assert_ne!(new_key, old_key);
        assert_eq!(mgr.start_count(), 2);
        let hier = body(
            mgr.proxy("f", &new_key, &vcd.path, "0/get_hierarchy")
                .unwrap(),
        );
        assert!(contains(&hier, b"fresh_signal"));
        let status: serde_json::Value = serde_json::from_slice(&body(
            mgr.proxy("f", &new_key, &vcd.path, "get_status").unwrap(),
        ))
        .unwrap();
        assert!(status["file_infos"][0]["bytes"].as_u64().unwrap() > 0);

        // The old instance is stopped and its version is gone for good.
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], old_port));
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err());
        assert!(matches!(
            mgr.proxy("f", &old_key, &vcd.path, "get_status"),
            Err(ProxyError::Gone)
        ));
        assert_eq!(mgr.start_count(), 2);
        mgr.shutdown_all();
    }

    #[test]
    fn surver_idle_restart_keeps_the_version_and_refuses_changed_files() {
        let vcd = TempVcd::new("idle-version");
        let mgr =
            SurverManager::with_timeouts(Duration::from_millis(100), Duration::from_millis(30));
        let key = mgr.ensure("f", &vcd.path, START_TIMEOUT).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while mgr.is_tracked("f") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(!mgr.is_tracked("f"), "idle instance was not reaped");
        // Same version: restarted transparently by the proxy.
        assert_eq!(
            mgr.proxy("f", &key, &vcd.path, "get_status")
                .unwrap()
                .status,
            200
        );
        mgr.shutdown_all();
        // Changed file: the old URL must not silently serve the new content.
        std::fs::write(&vcd.path, format!("{VCD}#20\n0!\n")).unwrap();
        assert!(matches!(
            mgr.proxy("f", &key, &vcd.path, "get_status"),
            Err(ProxyError::Gone)
        ));
    }

    #[test]
    fn surver_starting_instance_is_tracked_and_never_duplicated() {
        let vcd = TempVcd::new("starting");
        let mgr = Arc::new(SurverManager::new());
        // Nobody waits: the caller learns that surver is still starting...
        assert_eq!(
            mgr.ensure("s", &vcd.path, Duration::ZERO),
            Err(EnsureError::Starting)
        );
        assert!(mgr.is_tracked("s"));
        // ...and repeated or concurrent calls attach to the same instance.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let mgr = mgr.clone();
                let path = vcd.path.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let _ = mgr.ensure("s", &path, Duration::ZERO);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        mgr.ensure("s", &vcd.path, START_TIMEOUT).unwrap();
        assert_eq!(mgr.start_count(), 1);
        assert!(mgr.is_running("s"));
        mgr.shutdown_all();
    }

    #[test]
    fn surver_shutdown_all_reaches_starting_instances() {
        let vcd = TempVcd::new("shutdown-starting");
        let mgr = SurverManager::new();
        assert_eq!(
            mgr.ensure("s", &vcd.path, Duration::ZERO),
            Err(EnsureError::Starting)
        );
        let inst = lock(&mgr.inner.slots)["s"].clone();
        mgr.shutdown_all();
        assert!(!mgr.is_tracked("s"));
        assert!(!inst.is_alive(), "starting instance was not stopped");
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// The Surfer client rejects responses without `Server: Surfer`. tiny_http
    /// only adds its own `Server` header when the response has none, so passing
    /// the upstream header through is enough.
    #[test]
    fn surver_tiny_http_keeps_server_header() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            for len in [5usize, 100_000] {
                let request = server.recv().unwrap();
                let body = vec![b'x'; len];
                let response = tiny_http::Response::new(
                    tiny_http::StatusCode(200),
                    vec![
                        tiny_http::Header::from_bytes(&b"Server"[..], &b"Surfer"[..]).unwrap(),
                        tiny_http::Header::from_bytes(&b"x-wellen-version"[..], &b"1"[..]).unwrap(),
                    ],
                    io::Cursor::new(body),
                    Some(len),
                    None,
                );
                request.respond(response).unwrap();
            }
        });
        for _ in 0..2 {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).unwrap();
            let text = String::from_utf8_lossy(&raw);
            let head = text.split("\r\n\r\n").next().unwrap();
            let servers: Vec<&str> = head
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("server:"))
                .collect();
            assert_eq!(servers, vec!["Server: Surfer"], "headers: {head}");
        }
        handle.join().unwrap();
    }
}
