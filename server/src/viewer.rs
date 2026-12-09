//! The single browser viewer tab per LSP session: a hub that hands "load
//! this file" commands to the open tab (via long polling) and the wrapper page
//! that runs in it.
//!
//! The wrapper page embeds Surfer's web build in an iframe. Loading another
//! file never needs a new browser tab: the server pushes a command with the
//! registered file id, the page polls for it, acknowledges it (`POST ack`),
//! resolves `source/<id>` itself and calls Surfer's `inject_message` with a
//! `LoadWaveformFileFromUrl` message.
//!
//! Every LSP instance (Zed window / SSH session) has its own session id. Viewer
//! URLs carry it (`viewer?s=<session>&open=<id>`), and liveness and commands
//! are tracked per session, so two sessions sharing one HTTP server (one
//! delegating to the other) never push files into each other's tab.
//!
//! Liveness: only the *start* of a poll counts as a sign of life, and a push is
//! only considered delivered once the tab acknowledged it ([`ViewerHub::wait_ack`]).
//! A closed tab cannot acknowledge, so the caller falls back to opening a new
//! tab after [`ACK_TIMEOUT`].

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A client whose last poll started within this window counts as an open
/// viewer tab. It must be longer than the long-poll timeout plus a network
/// round trip.
pub const LIVE_WINDOW: Duration = Duration::from_secs(35);

/// Maximum duration of one long poll.
pub const POLL_TIMEOUT: Duration = Duration::from_secs(25);

/// How long a push waits for the viewer tab to acknowledge it before the tab
/// is considered gone (and a new one is opened instead).
pub const ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// True for ids usable as session or client ids: 1-64 chars of `[A-Za-z0-9_-]`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// "Load this file" command for the viewer tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub seq: u64,
    /// Registered file id; the page resolves `source/<id>` itself.
    pub id: String,
    /// File name shown in the tab title.
    pub name: String,
}

#[derive(Default)]
struct Session {
    /// Latest unconsumed-or-acknowledged command (retracted when unacknowledged).
    last: Option<Command>,
    /// Highest sequence number acknowledged by a tab of this session.
    acked: u64,
    /// Start time of the latest poll (or acknowledgement) per client id.
    clients: HashMap<String, Instant>,
}

#[derive(Default)]
struct Inner {
    /// Global sequence counter (shared by all sessions).
    seq: u64,
    sessions: HashMap<String, Session>,
}

pub struct ViewerHub {
    inner: Mutex<Inner>,
    /// Signalled on every push and acknowledgement.
    cond: Condvar,
    live_window: Duration,
}

impl Default for ViewerHub {
    fn default() -> Self {
        Self::with_live_window(LIVE_WINDOW)
    }
}

impl ViewerHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hub with a custom liveness window (tests).
    pub fn with_live_window(live_window: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            cond: Condvar::new(),
            live_window,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets clients that have not polled within the liveness window, and
    /// sessions with neither clients nor a command (one small entry per LSP
    /// session at most remains).
    fn prune(&self, inner: &mut Inner, now: Instant) {
        let window = self.live_window;
        for session in inner.sessions.values_mut() {
            session
                .clients
                .retain(|_, t| now.saturating_duration_since(*t) < window);
        }
        inner
            .sessions
            .retain(|_, s| !s.clients.is_empty() || s.last.is_some());
    }

    /// Sequence number of the latest command of any session (0 if none was
    /// pushed yet). A new page starts after it, so nothing is replayed.
    pub fn current_seq(&self) -> u64 {
        self.lock().seq
    }

    /// Publishes a command for `session` if a viewer tab of that session is
    /// live, and wakes its pollers. Returns the sequence number to pass to
    /// [`Self::wait_ack`], or `None` if there is no live tab.
    pub fn push_if_live(&self, session: &str, id: &str, name: &str) -> Option<u64> {
        let mut inner = self.lock();
        self.prune(&mut inner, Instant::now());
        if !inner
            .sessions
            .get(session)
            .is_some_and(|s| !s.clients.is_empty())
        {
            return None;
        }
        inner.seq += 1;
        let seq = inner.seq;
        let cmd = Command {
            seq,
            id: id.to_owned(),
            name: name.to_owned(),
        };
        inner.sessions.get_mut(session)?.last = Some(cmd);
        drop(inner);
        self.cond.notify_all();
        Some(seq)
    }

    /// Publishes a command for `session` even without a live tab (tests).
    #[cfg(test)]
    pub fn push(&self, session: &str, id: &str, name: &str) -> u64 {
        let mut inner = self.lock();
        inner.seq += 1;
        let seq = inner.seq;
        inner.sessions.entry(session.to_owned()).or_default().last = Some(Command {
            seq,
            id: id.to_owned(),
            name: name.to_owned(),
        });
        drop(inner);
        self.cond.notify_all();
        seq
    }

    /// Long poll for `client` of `session`: returns the session's latest
    /// command if its sequence number is greater than `after`, otherwise waits
    /// up to `timeout` for a new one. Only the start of the poll counts as a
    /// sign of life: a tab that was closed during the poll is not kept alive
    /// by the timeout.
    pub fn poll(
        &self,
        session: &str,
        client: &str,
        after: u64,
        timeout: Duration,
    ) -> Option<Command> {
        let start = Instant::now();
        let deadline = start + timeout;
        let mut inner = self.lock();
        self.prune(&mut inner, start);
        inner
            .sessions
            .entry(session.to_owned())
            .or_default()
            .clients
            .insert(client.to_owned(), start);
        loop {
            let latest = inner.sessions.get(session).and_then(|s| s.last.as_ref());
            if let Some(cmd) = latest.filter(|c| c.seq > after) {
                return Some(cmd.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self
                .cond
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Records that `client` of `session` received command `seq`. Returns
    /// false for an unknown session or a sequence number never issued.
    pub fn ack(&self, session: &str, client: &str, seq: u64) -> bool {
        let mut inner = self.lock();
        if seq == 0 || seq > inner.seq {
            return false;
        }
        let Some(s) = inner.sessions.get_mut(session) else {
            return false;
        };
        s.acked = s.acked.max(seq);
        s.clients.insert(client.to_owned(), Instant::now());
        drop(inner);
        self.cond.notify_all();
        true
    }

    /// Waits up to `timeout` until a tab of `session` acknowledged command
    /// `seq` (or a later one). On timeout the command is retracted (a tab that
    /// wakes up later does not load it) and the session's clients that did not
    /// poll since the push are forgotten, so the next open does not wait for
    /// them again. Returns true if the command was acknowledged.
    pub fn wait_ack(&self, session: &str, seq: u64, timeout: Duration) -> bool {
        let pushed_at = Instant::now();
        let deadline = pushed_at + timeout;
        let mut inner = self.lock();
        loop {
            if inner.sessions.get(session).is_some_and(|s| s.acked >= seq) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .cond
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
        if let Some(s) = inner.sessions.get_mut(session) {
            if s.last.as_ref().is_some_and(|c| c.seq == seq) {
                s.last = None;
            }
            s.clients.retain(|_, t| *t > pushed_at);
        }
        let now = Instant::now();
        self.prune(&mut inner, now);
        false
    }

    /// True if a viewer tab of `session` started a poll within the liveness window.
    #[cfg(test)]
    pub fn has_live_viewer(&self, session: &str) -> bool {
        let window = self.live_window;
        let now = Instant::now();
        self.lock().sessions.get(session).is_some_and(|s| {
            s.clients
                .values()
                .any(|t| now.saturating_duration_since(*t) < window)
        })
    }
}

/// Escapes a JSON value for embedding in an inline `<script>`.
fn json_for_script(value: &serde_json::Value) -> String {
    value
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// HTML of the wrapper page for `GET /<token>/viewer[?s=<session>][&open=<id>]`.
///
/// `session` is the LSP session the tab belongs to; without one the page is a
/// standalone viewer that neither polls for commands nor takes over other
/// tabs. `open` is the registered file id to load first (`name` its file
/// name); `seq` is the hub's current sequence number (commands up to it are
/// not replayed).
pub fn viewer_page(
    token: &str,
    session: Option<&str>,
    open: Option<&str>,
    name: Option<&str>,
    seq: u64,
) -> String {
    let config = json_for_script(&serde_json::json!({
        "token": token,
        "session": session,
        "open": open,
        "name": name,
        "seq": seq,
    }));
    VIEWER_TEMPLATE.replace("/*CONFIG*/", &config)
}

const VIEWER_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Surfer</title>
<style>
html,body{margin:0;height:100%;background:#1e1e1e;overflow:hidden}
iframe{position:fixed;inset:0;width:100%;height:100%;border:0}
#status{display:none;position:fixed;top:.8em;left:50%;transform:translateX(-50%);z-index:5;
background:rgba(20,20,20,.9);color:#eee;font:14px system-ui,sans-serif;padding:.4em 1em;
border-radius:4px;pointer-events:none}
#replaced{display:none;position:fixed;inset:0;background:rgba(20,20,20,.94);color:#eee;
font-family:system-ui,sans-serif;align-items:center;justify-content:center;flex-direction:column;
text-align:center;padding:2em;z-index:10}
#replaced p{max-width:30em;line-height:1.5;margin:.3em 0 1em}
#replaced button{font:inherit;padding:.4em 1.2em;cursor:pointer}
</style>
</head>
<body>
<iframe id="app" allow="clipboard-read; clipboard-write; fullscreen" title="Surfer"></iframe>
<div id="status" role="status"></div>
<div id="replaced">
<p>This Surfer viewer was replaced by a newer tab. You can close this tab.</p>
<button id="reuse" type="button">Use this tab again</button>
</div>
<script>
(function () {
"use strict";
var CFG = /*CONFIG*/;
var P = "/" + CFG.token + "/";
var frame = document.getElementById("app");
var statusBox = document.getElementById("status");
var cid = (window.crypto && crypto.randomUUID)
  ? crypto.randomUUID().replace(/-/g, "")
  : String(Math.random()).slice(2) + String(Date.now());
// Sequence number of the newest load this tab handles; older loads give up.
var seq = CFG.seq;
var stopped = false;
var abort = null;
var baseTitle = "Surfer";
var unread = false;
var frameStarted = false;
// Give up waiting for the server to prepare a file after this long.
var PREPARE_LIMIT_MS = 30 * 60 * 1000;

function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }

function updateTitle() {
  document.title = (unread ? "\u25cf " : "") + baseTitle;
}
function setFile(name) {
  baseTitle = name + " \u2014 Surfer";
  updateTitle();
}
document.addEventListener("visibilitychange", function () {
  if (!document.hidden && unread) { unread = false; updateTitle(); }
});

function showStatus(text) {
  statusBox.textContent = text;
  statusBox.style.display = text ? "block" : "none";
}

function absolute(url) { return location.origin + url; }

// Waits until the Surfer app inside the iframe exposes inject_message.
function injectReady() {
  var deadline = Date.now() + 30000;
  return new Promise(function (resolve, reject) {
    (function check() {
      var ok = false;
      try { ok = typeof frame.contentWindow.inject_message === "function"; } catch (e) {}
      if (ok) { resolve(); }
      else if (Date.now() > deadline) { reject(new Error("Surfer did not become ready")); }
      else { setTimeout(check, 100); }
    })();
  });
}

function startFrame(url) {
  frameStarted = true;
  frame.src = P + "app/index.html" + (url ? "?load_url=" + encodeURIComponent(url) : "");
}

// Asks the server how to load a registered file. The server answers 202 while
// it is still preparing the file (surver parsing a large file); then retry.
// Returns null if a newer load superseded this one.
async function resolveSource(id, mySeq) {
  var deadline = Date.now() + PREPARE_LIMIT_MS;
  while (mySeq === seq) {
    var res = await fetch(P + "source/" + encodeURIComponent(id), { cache: "no-store" });
    if (res.status === 200) { return await res.json(); }
    if (res.status !== 202) { throw new Error("HTTP " + res.status); }
    var info = await res.json();
    if (mySeq === seq) { showStatus("Preparing " + info.name + " on the server\u2026"); }
    if (Date.now() > deadline) { throw new Error("the server did not finish preparing the file"); }
    await sleep(500);
  }
  return null;
}

async function load(mySeq, id, name) {
  if (name) { setFile(name); }
  try {
    var info = await resolveSource(id, mySeq);
    if (!info || mySeq !== seq) { return; }
    showStatus("");
    setFile(info.name);
    var url = absolute(info.url);
    if (!frameStarted) { startFrame(url); return; }
    await injectReady();
    if (mySeq !== seq) { return; }
    frame.contentWindow.inject_message(
      JSON.stringify({ LoadWaveformFileFromUrl: [url, "Clear"] }));
  } catch (e) {
    console.error("surfer-zed: cannot load " + (name || id), e);
    if (mySeq === seq) { showStatus("Cannot load " + (name || "the file") + ": " + e.message); }
    if (!frameStarted) { startFrame(null); }
  }
}

// Tells the server that this tab received command `n`, before loading it:
// a push without acknowledgement makes the server open a new tab instead.
function ack(n) {
  fetch(P + "ack", {
    method: "POST", cache: "no-store", keepalive: true,
    body: JSON.stringify({ s: CFG.session, client: cid, seq: n })
  }).catch(function (e) { console.error("surfer-zed: acknowledgement failed", e); });
}

function onCommand(cmd) {
  seq = cmd.seq;
  ack(cmd.seq);
  if (document.hidden) { unread = true; }
  load(cmd.seq, cmd.id, cmd.name);
}

async function pollLoop() {
  while (!stopped) {
    try {
      abort = new AbortController();
      var res = await fetch(P + "events?s=" + encodeURIComponent(CFG.session) +
        "&client=" + encodeURIComponent(cid) + "&after=" + seq,
        { cache: "no-store", signal: abort.signal });
      if (res.status === 200) { onCommand(await res.json()); }
      else if (res.status !== 204) { await sleep(2000); }
    } catch (e) {
      if (stopped) { return; }
      await sleep(2000);
    }
  }
}

function showReplaced() {
  document.getElementById("replaced").style.display = "flex";
}
document.getElementById("reuse").addEventListener("click", function () {
  location.reload();
});

function takenOver() {
  if (stopped) { return; }
  stopped = true;
  if (abort) { abort.abort(); }
  try { window.close(); } catch (e) {}
  setTimeout(showReplaced, 300);
}

// Only tabs of an LSP session receive pushed files; the newest tab of a
// session takes over from older ones (other sessions are not affected).
if (CFG.session) {
  if (typeof BroadcastChannel === "function") {
    var channel = new BroadcastChannel("surfer-zed-" + CFG.token + "-" + CFG.session);
    channel.onmessage = function (e) {
      var d = e.data;
      if (d && d.type === "takeover" && d.cid !== cid) { takenOver(); }
    };
    channel.postMessage({ type: "takeover", cid: cid });
  }
  pollLoop();
}
if (CFG.open) { load(seq, CFG.open, CFG.name); } else { startFrame(null); }
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    const SHORT: Duration = Duration::from_millis(30);

    fn cmd(seq: u64, id: &str, name: &str) -> Command {
        Command {
            seq,
            id: id.into(),
            name: name.into(),
        }
    }

    #[test]
    fn id_validation() {
        assert!(valid_id("abc-DEF_123"));
        assert!(!valid_id(""));
        assert!(!valid_id("a b"));
        assert!(!valid_id("a/b"));
        assert!(!valid_id(&"x".repeat(65)));
    }

    #[test]
    fn push_then_poll_returns_command() {
        let hub = ViewerHub::new();
        assert_eq!(hub.current_seq(), 0);
        let seq = hub.push("s", "0123", "a.vcd");
        assert_eq!(seq, 1);
        assert_eq!(hub.current_seq(), 1);
        assert_eq!(
            hub.poll("s", "c1", 0, SHORT).unwrap(),
            cmd(1, "0123", "a.vcd")
        );
    }

    #[test]
    fn after_seq_semantics() {
        let hub = ViewerHub::new();
        hub.push("s", "1", "a");
        // Already seen: nothing new, times out.
        assert!(hub.poll("s", "c", 1, SHORT).is_none());
        assert!(hub.poll("s", "c", 5, SHORT).is_none());
        // Only the latest command is kept; older sequence numbers get it.
        hub.push("s", "2", "b");
        assert_eq!(hub.poll("s", "c", 0, SHORT).unwrap().name, "b");
        assert_eq!(hub.poll("s", "c", 1, SHORT).unwrap().seq, 2);
        assert!(hub.poll("s", "c", 2, SHORT).is_none());
    }

    #[test]
    fn poll_times_out_with_none() {
        let hub = ViewerHub::new();
        let t0 = Instant::now();
        assert!(hub.poll("s", "c", 0, Duration::from_millis(80)).is_none());
        assert!(t0.elapsed() >= Duration::from_millis(70));
    }

    #[test]
    fn poll_wakes_on_push() {
        let hub = Arc::new(ViewerHub::new());
        let waiter = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || hub.poll("s", "c", 0, Duration::from_secs(10)))
        };
        thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        assert_eq!(hub.push_if_live("s", "1", "x.vcd"), Some(1));
        let cmd = waiter.join().unwrap().unwrap();
        assert_eq!(cmd.name, "x.vcd");
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn push_wakes_all_pollers_of_the_session() {
        let hub = Arc::new(ViewerHub::new());
        let waiters: Vec<_> = (0..3)
            .map(|i| {
                let hub = Arc::clone(&hub);
                thread::spawn(move || hub.poll("s", &format!("c{i}"), 0, Duration::from_secs(10)))
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        hub.push_if_live("s", "1", "x").unwrap();
        for w in waiters {
            assert_eq!(w.join().unwrap().unwrap().seq, 1);
        }
    }

    #[test]
    fn sessions_are_isolated() {
        let hub = Arc::new(ViewerHub::new());
        let other = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || hub.poll("other", "c", 0, Duration::from_millis(400)))
        };
        thread::sleep(Duration::from_millis(50));
        assert!(hub.has_live_viewer("other"));
        assert!(!hub.has_live_viewer("mine"));
        // No live tab in "mine": nothing is pushed, and "other" gets nothing.
        assert_eq!(hub.push_if_live("mine", "1", "a.vcd"), None);
        assert!(other.join().unwrap().is_none());
        // Pushes to "other" do not reach pollers of "mine".
        assert!(hub.poll("mine", "m", 0, SHORT).is_none());
        let seq = hub.push_if_live("other", "1", "b.vcd").unwrap();
        assert!(hub.poll("mine", "m", 0, SHORT).is_none());
        assert_eq!(hub.poll("other", "c", 0, SHORT).unwrap().seq, seq);
        // An acknowledgement only counts for its own session.
        assert!(hub.ack("mine", "m", seq));
        assert!(!hub.wait_ack("other", seq, SHORT));
    }

    #[test]
    fn only_the_start_of_a_poll_counts_as_life() {
        let hub = ViewerHub::with_live_window(Duration::from_millis(150));
        assert!(!hub.has_live_viewer("s"));
        // A poll marks the client alive when it starts...
        assert!(hub.poll("s", "c", 0, SHORT).is_none());
        assert!(hub.has_live_viewer("s"));
        // ...until the window passes without another poll.
        thread::sleep(Duration::from_millis(200));
        assert!(!hub.has_live_viewer("s"));

        // A long poll that times out does not refresh liveness: a tab closed
        // while its poll was pending is gone one window after the poll started.
        assert!(hub.poll("s", "c", 0, Duration::from_millis(120)).is_none());
        thread::sleep(Duration::from_millis(60));
        assert!(!hub.has_live_viewer("s"));
    }

    #[test]
    fn viewer_is_live_while_a_poll_is_in_flight() {
        let hub = Arc::new(ViewerHub::with_live_window(Duration::from_secs(5)));
        let waiter = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || hub.poll("s", "c", 0, Duration::from_millis(300)))
        };
        thread::sleep(Duration::from_millis(100));
        assert!(hub.has_live_viewer("s"));
        assert!(waiter.join().unwrap().is_none());
    }

    #[test]
    fn acknowledged_push_is_delivered() {
        let hub = Arc::new(ViewerHub::new());
        // A tab: poll, acknowledge, poll again.
        let tab = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || {
                let cmd = hub.poll("s", "tab", 0, Duration::from_secs(10)).unwrap();
                assert!(hub.ack("s", "tab", cmd.seq));
                cmd
            })
        };
        thread::sleep(Duration::from_millis(50));
        let seq = hub.push_if_live("s", "id1", "a.vcd").unwrap();
        let t0 = Instant::now();
        assert!(hub.wait_ack("s", seq, Duration::from_secs(5)));
        assert!(t0.elapsed() < Duration::from_secs(4));
        assert_eq!(tab.join().unwrap(), cmd(seq, "id1", "a.vcd"));
        assert!(hub.has_live_viewer("s"));
        // Bogus acknowledgements are rejected.
        assert!(!hub.ack("s", "tab", 0));
        assert!(!hub.ack("s", "tab", seq + 1));
        assert!(!hub.ack("unknown", "tab", seq));
    }

    #[test]
    fn closed_tab_is_detected_by_the_missing_ack() {
        let hub = ViewerHub::new();
        // The tab polled once and was closed afterwards: it still looks live.
        assert!(hub.poll("s", "closed", 0, SHORT).is_none());
        assert!(hub.has_live_viewer("s"));
        let seq = hub.push_if_live("s", "id1", "a.vcd").unwrap();
        let t0 = Instant::now();
        assert!(!hub.wait_ack("s", seq, Duration::from_millis(100)));
        assert!(t0.elapsed() >= Duration::from_millis(90));
        // The stale tab is forgotten: the next open opens a tab right away...
        assert!(!hub.has_live_viewer("s"));
        assert_eq!(hub.push_if_live("s", "id2", "b.vcd"), None);
        // ...and the unacknowledged command is retracted, so a tab that comes
        // back later does not load it on top of the new tab.
        assert!(hub.poll("s", "closed", 0, SHORT).is_none());
    }

    #[test]
    fn page_embeds_config_as_safe_json() {
        let html = viewer_page(
            "tok_en-1",
            Some("sess"),
            Some("0123456789abcdef"),
            Some("a.vcd"),
            7,
        );
        assert!(html.contains(
            r#"var CFG = {"name":"a.vcd","open":"0123456789abcdef","seq":7,"session":"sess","token":"tok_en-1"};"#
        ));
        assert!(html.contains("app/index.html"));
        assert!(html.contains("surfer-zed-"));
        assert!(html.contains("takeover"));
        assert!(html.contains("LoadWaveformFileFromUrl"));
        assert!(html.contains("inject_message"));
        assert!(html.contains("\"ack\""));
        assert!(html.contains("events?s="));
        assert!(!html.contains("/*CONFIG*/"));

        let html = viewer_page("t", None, None, None, 0);
        assert!(html.contains(r#"{"name":null,"open":null,"seq":0,"session":null,"token":"t"}"#));

        // Nothing can break out of the script element.
        let html = viewer_page(
            "</script><script>alert(1)",
            None,
            None,
            Some("</script>"),
            0,
        );
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("\\u003c/script\\u003e"));
    }
}
