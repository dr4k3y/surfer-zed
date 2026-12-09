//! In-process manager for Surfer's remote waveform server ("surver").
//!
//! Large waveform files are not shipped to the browser as a whole. Instead a
//! surver instance (from the `surver` crate of the same Surfer release as the
//! embedded WASM viewer) parses the file natively on a loopback port, and the
//! viewer fetches hierarchy / time table / signals on demand through our own
//! HTTP server, which proxies `/<token>/surver/<id>/...` to it via
//! [`SurverManager::proxy`].
//!
//! Each instance runs on its own named thread with a single-threaded tokio
//! runtime and is guarded by a random URL token of its own. Instances that saw
//! no proxied request for [`IDLE_TIMEOUT`] are stopped by a background reaper
//! and restarted lazily by the next [`SurverManager::proxy`] call.

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Surfer release the `surver` dependency is built from. Must equal the
/// `SURFER_REF` default in `scripts/build-surfer-wasm.sh` and the git tag of
/// the `surver` dependency in `Cargo.toml` (enforced by a unit test), so that
/// the embedded WASM client and the native server speak the same protocol.
pub const SURVER_TAG: &str = "v0.7.0";

/// Instances without proxied requests for this long are shut down.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often the reaper looks for idle instances.
const REAP_INTERVAL: Duration = Duration::from_secs(60);
/// How long `ensure` waits for a new instance to start listening.
const START_TIMEOUT: Duration = Duration::from_secs(10);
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

/// Starts, proxies to and stops surver instances, one per registered file id.
pub struct SurverManager {
    inner: Arc<Inner>,
}

struct Inner {
    slots: Mutex<HashMap<String, Slot>>,
    /// Signalled whenever a `Starting` slot is resolved.
    slot_changed: Condvar,
    idle_timeout: Duration,
    reap_interval: Duration,
    reaper_started: AtomicBool,
    /// Bumped by `shutdown_all`; starts begun in an older generation are discarded.
    generation: AtomicUsize,
    /// Number of instances started so far (diagnostics and tests).
    starts: AtomicUsize,
    agent: ureq::Agent,
}

enum Slot {
    /// Some thread is starting an instance; others wait on `slot_changed`.
    Starting,
    Running(Arc<Instance>),
}

struct Instance {
    id: String,
    path: PathBuf,
    port: u16,
    /// Secret first path segment expected by surver. Never logged.
    token: String,
    last_access: Mutex<Instant>,
    /// Proxied requests whose body has not been dropped yet.
    active: AtomicUsize,
    /// Set by the instance thread right before it exits.
    finished: Arc<AtomicBool>,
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

    /// Asks the instance thread to stop; does not wait.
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

/// Why starting an instance failed.
enum StartError {
    /// surver could not bind its port; another port may work.
    Bind(String),
    Fatal(String),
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
                slot_changed: Condvar::new(),
                idle_timeout,
                reap_interval,
                reaper_started: AtomicBool::new(false),
                generation: AtomicUsize::new(0),
                starts: AtomicUsize::new(0),
                agent,
            }),
        }
    }

    /// Starts (if needed) a surver instance for the registered file `id` at
    /// `path` and returns once it is listening.
    pub fn ensure(&self, id: &str, path: &Path) -> Result<(), String> {
        self.ensure_instance(id, path).map(|_| ())
    }

    fn ensure_instance(&self, id: &str, path: &Path) -> Result<Arc<Instance>, String> {
        self.start_reaper();
        let mut slots = lock(&self.inner.slots);
        loop {
            match slots.get(id) {
                Some(Slot::Running(inst)) if inst.is_alive() && inst.path == path => {
                    inst.touch();
                    return Ok(inst.clone());
                }
                Some(Slot::Running(_)) => {
                    // Dead, or the id now refers to another file: replace it.
                    if let Some(Slot::Running(old)) = slots.remove(id) {
                        drop(slots);
                        if old.is_alive() {
                            eprintln!("[surfer-zed] surver for {id}: file changed, restarting");
                        } else {
                            eprintln!("[surfer-zed] surver for {id} has stopped, restarting");
                        }
                        old.stop();
                        slots = lock(&self.inner.slots);
                    }
                }
                Some(Slot::Starting) => {
                    slots = self
                        .inner
                        .slot_changed
                        .wait(slots)
                        .unwrap_or_else(|e| e.into_inner());
                }
                None => break,
            }
        }
        slots.insert(id.to_owned(), Slot::Starting);
        let generation = self.inner.generation.load(Ordering::SeqCst);
        drop(slots);

        let started = start_instance(id, path);
        if let Ok(inst) = &started {
            self.inner.starts.fetch_add(1, Ordering::SeqCst);
            inst.touch();
        }

        let mut slots = lock(&self.inner.slots);
        let result = match started {
            Ok(inst) if self.inner.generation.load(Ordering::SeqCst) == generation => {
                slots.insert(id.to_owned(), Slot::Running(inst.clone()));
                Ok(inst)
            }
            Ok(inst) => {
                // shutdown_all() ran while we were starting.
                slots.remove(id);
                drop(slots);
                inst.stop();
                slots = lock(&self.inner.slots);
                Err("surver manager is shutting down".to_owned())
            }
            Err(e) => {
                slots.remove(id);
                Err(e)
            }
        };
        drop(slots);
        self.inner.slot_changed.notify_all();
        result
    }

    /// Proxies `GET <rest>` (`""` for the base URL, else e.g. `get_status` or
    /// `0/get_signals/1/2`) to the instance for `id`, starting it if needed.
    pub fn proxy(&self, id: &str, path: &Path, rest: &str) -> Result<ProxyResponse, String> {
        let rest = rest.trim_start_matches('/');
        if !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
        {
            return Err(format!("invalid surver request path {rest:?}"));
        }

        let mut attempt = 0;
        loop {
            attempt += 1;
            let inst = self.ensure_instance(id, path)?;
            inst.touch();
            inst.active.fetch_add(1, Ordering::SeqCst);
            let guard = ActiveGuard(inst.clone());
            match self.inner.agent.get(&inst.url(rest)).call() {
                Ok(response) => return Ok(into_proxy_response(response, guard)),
                Err(e) if attempt == 1 && is_connect_error(&e) => {
                    // The instance died between ensure() and the request: restart once.
                    eprintln!("[surfer-zed] surver for {id} unreachable ({e}); restarting");
                    drop(guard);
                    self.discard(id, &inst);
                }
                Err(e) => return Err(format!("surver request for {id} failed: {e}")),
            }
        }
    }

    /// Stops every instance (called on LSP shutdown). Bounded wait.
    pub fn shutdown_all(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let instances: Vec<Arc<Instance>> = {
            let mut slots = lock(&self.inner.slots);
            let ids: Vec<String> = slots
                .iter()
                .filter(|(_, slot)| matches!(slot, Slot::Running(_)))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| match slots.remove(&id) {
                    Some(Slot::Running(inst)) => Some(inst),
                    _ => None,
                })
                .collect()
        };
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

    /// Removes `inst` from its slot (if it is still the current one) and stops it.
    fn discard(&self, id: &str, inst: &Arc<Instance>) {
        {
            let mut slots = lock(&self.inner.slots);
            if matches!(slots.get(id), Some(Slot::Running(cur)) if Arc::ptr_eq(cur, inst)) {
                slots.remove(id);
            }
        }
        inst.stop();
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
        matches!(lock(&self.inner.slots).get(id), Some(Slot::Running(i)) if i.is_alive())
    }

    #[cfg(test)]
    fn start_count(&self) -> usize {
        self.inner.starts.load(Ordering::SeqCst)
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

/// Periodically stops idle instances; exits once the manager is gone.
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
                .filter_map(|(id, slot)| match slot {
                    Slot::Running(inst)
                        if !inst.is_alive()
                            || (inst.active.load(Ordering::SeqCst) == 0
                                && inst.idle_for() >= inner.idle_timeout) =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();
            ids.iter()
                .filter_map(|id| match slots.remove(id) {
                    Some(Slot::Running(inst)) => Some(inst),
                    _ => None,
                })
                .collect()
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

/// Starts a new instance, retrying with fresh ports if binding fails.
fn start_instance(id: &str, path: &Path) -> Result<Arc<Instance>, String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("surver needs a UTF-8 path, got {}", path.display()))?;
    if !path.is_file() {
        return Err(format!("waveform file not found: {}", path.display()));
    }
    let mut last_err = String::new();
    for attempt in 1..=BIND_ATTEMPTS {
        let port = free_port().map_err(|e| format!("no free loopback port: {e}"))?;
        let token = random_token()?;
        match spawn_instance(id, path, path_str, port, token) {
            Ok(inst) => {
                eprintln!(
                    "[surfer-zed] surver {SURVER_TAG} for {id} listening on 127.0.0.1:{port} ({})",
                    path.display()
                );
                return Ok(inst);
            }
            Err(StartError::Bind(e)) => {
                eprintln!(
                    "[surfer-zed] surver for {id} could not bind 127.0.0.1:{port} (attempt {attempt}/{BIND_ATTEMPTS}): {e}"
                );
                last_err = e;
            }
            Err(StartError::Fatal(e)) => {
                eprintln!("[surfer-zed] surver for {id} failed to start: {e}");
                return Err(e);
            }
        }
    }
    Err(format!("surver could not bind a loopback port: {last_err}"))
}

/// Spawns the instance thread and waits until surver listens (or fails).
fn spawn_instance(
    id: &str,
    path: &Path,
    path_str: &str,
    port: u16,
    token: String,
) -> Result<Arc<Instance>, StartError> {
    let started: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (early_tx, early_rx) = mpsc::channel::<StartError>();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| StartError::Fatal(format!("cannot create tokio runtime: {e}")))?;

    let thread = {
        let started = started.clone();
        let finished = finished.clone();
        let files = vec![path_str.to_owned()];
        let token = token.clone();
        let id = id.to_owned();
        std::thread::Builder::new()
            .name(format!("surver-{id}"))
            .spawn(move || {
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
                        let _ = early_tx.send(if bind_failed {
                            StartError::Bind(msg)
                        } else {
                            StartError::Fatal(msg)
                        });
                    }
                }
                finished.store(true, Ordering::SeqCst);
            })
            .map_err(|e| StartError::Fatal(format!("cannot spawn surver thread: {e}")))?
    };

    let inst = Arc::new(Instance {
        id: id.to_owned(),
        path: path.to_owned(),
        port,
        token,
        last_access: Mutex::new(Instant::now()),
        active: AtomicUsize::new(0),
        finished,
        shutdown: Mutex::new(Some(shutdown_tx)),
        thread: Mutex::new(Some(thread)),
    });

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if started.load(Ordering::SeqCst) {
            return Ok(inst);
        }
        match early_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(err) => {
                inst.join(Instant::now() + STOP_TIMEOUT);
                return Err(err);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) if !started.load(Ordering::SeqCst) => {
                inst.join(Instant::now() + STOP_TIMEOUT);
                return Err(StartError::Fatal(
                    "surver thread exited unexpectedly".into(),
                ));
            }
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            // Header parsing may still block the runtime; the thread stops at
            // its next await point and is detached.
            inst.signal_stop();
            return Err(StartError::Fatal(format!(
                "surver did not start within {}s",
                START_TIMEOUT.as_secs()
            )));
        }
    }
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
        mgr.ensure("f1", &vcd.path).unwrap();
        assert!(mgr.is_running("f1"));

        let info = mgr.proxy("f1", &vcd.path, "").unwrap();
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

        let status = mgr.proxy("f1", &vcd.path, "get_status").unwrap();
        assert_eq!(status.status, 200);
        assert_eq!(header(&status, "Content-Type"), Some("application/json"));
        let json: serde_json::Value = serde_json::from_slice(&body(status)).unwrap();
        assert!(json["wellen_version"].is_string());
        assert_eq!(json["file_infos"].as_array().unwrap().len(), 1);

        let hier = mgr.proxy("f1", &vcd.path, "0/get_hierarchy").unwrap();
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
        let tt = mgr.proxy("f1", &vcd.path, "0/get_time_table").unwrap();
        assert_eq!(tt.status, 200);
        assert!(!body(tt).is_empty());
        let sig = mgr.proxy("f1", &vcd.path, "0/get_signals/0/1").unwrap();
        assert_eq!(sig.status, 200);
        assert!(!body(sig).is_empty());

        let missing = mgr.proxy("f1", &vcd.path, "nope").unwrap();
        assert_eq!(missing.status, 404);
        assert!(mgr.proxy("f1", &vcd.path, "a?b").is_err());

        assert_eq!(mgr.start_count(), 1);
        mgr.shutdown_all();
        assert!(!mgr.is_running("f1"));
    }

    #[test]
    fn surver_ensure_rejects_bad_files() {
        let vcd = TempVcd::new("bad");
        let mgr = SurverManager::new();
        assert!(mgr.ensure("missing", &vcd.dir.join("missing.vcd")).is_err());
        let garbage = vcd.dir.join("garbage.vcd");
        std::fs::write(&garbage, b"this is not a waveform").unwrap();
        assert!(mgr.ensure("garbage", &garbage).is_err());
        assert!(!mgr.is_running("garbage"));
        assert_eq!(mgr.start_count(), 0);
    }

    #[test]
    fn surver_idle_reaper_stops_and_proxy_restarts() {
        let vcd = TempVcd::new("reaper");
        let mgr =
            SurverManager::with_timeouts(Duration::from_millis(200), Duration::from_millis(50));
        mgr.ensure("f1", &vcd.path).unwrap();
        assert!(mgr.is_running("f1"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while mgr.is_running("f1") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!mgr.is_running("f1"), "idle instance was not reaped");

        let r = mgr.proxy("f1", &vcd.path, "get_status").unwrap();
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
        mgr.ensure("a", &a.path).unwrap();
        mgr.ensure("b", &b.path).unwrap();
        let ports: Vec<u16> = {
            let slots = lock(&mgr.inner.slots);
            slots
                .values()
                .map(|s| match s {
                    Slot::Running(i) => i.port,
                    Slot::Starting => unreachable!(),
                })
                .collect()
        };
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
        mgr.ensure("a", &a.path).unwrap();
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
                std::thread::spawn(move || mgr.ensure("same", &path))
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        assert_eq!(mgr.start_count(), 1);
        assert!(mgr.is_running("same"));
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
