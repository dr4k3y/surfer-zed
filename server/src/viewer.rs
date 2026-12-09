//! The single browser viewer tab: a hub that hands "load this file" commands
//! to the open tab (via long polling) and the wrapper page that runs in it.
//!
//! The wrapper page embeds Surfer's web build in an iframe. Loading another
//! file never needs a new browser tab: the server pushes a command, the page
//! polls for it and calls Surfer's `inject_message` with a
//! `LoadWaveformFileFromUrl` message.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A client that polled within this window counts as an open viewer tab. It
/// must be longer than the long-poll timeout plus a network round trip.
pub const LIVE_WINDOW: Duration = Duration::from_secs(35);

/// Maximum duration of one long poll.
pub const POLL_TIMEOUT: Duration = Duration::from_secs(25);

/// "Load this file" command for the viewer tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub seq: u64,
    /// File name shown in the tab title.
    pub name: String,
    /// URL of the file source, relative to the origin (`/<token>/files/...`
    /// or `/<token>/surver/<id>`).
    pub url: String,
}

#[derive(Default)]
struct Inner {
    seq: u64,
    last: Option<Command>,
    /// Last poll time per client id.
    clients: HashMap<String, Instant>,
}

pub struct ViewerHub {
    inner: Mutex<Inner>,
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

    /// Sequence number of the latest command (0 if none was pushed yet).
    pub fn current_seq(&self) -> u64 {
        self.lock().seq
    }

    /// Publishes a command and wakes all pollers. Returns its sequence number.
    pub fn push(&self, name: &str, url: &str) -> u64 {
        let mut inner = self.lock();
        inner.seq += 1;
        let seq = inner.seq;
        inner.last = Some(Command {
            seq,
            name: name.to_owned(),
            url: url.to_owned(),
        });
        drop(inner);
        self.cond.notify_all();
        seq
    }

    /// Long poll for `client`: returns the latest command if its sequence
    /// number is greater than `after`, otherwise waits up to `timeout` for a
    /// new one. Counts as a sign of life of `client`.
    pub fn poll(&self, client: &str, after: u64, timeout: Duration) -> Option<Command> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.lock();
        inner.clients.insert(client.to_owned(), Instant::now());
        loop {
            if let Some(cmd) = inner.last.as_ref().filter(|c| c.seq > after) {
                return Some(cmd.clone());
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
        // The client is alive until it returns for the next poll.
        let window = self.live_window;
        let now = Instant::now();
        inner.clients.insert(client.to_owned(), now);
        inner
            .clients
            .retain(|_, t| now.saturating_duration_since(*t) < window);
        None
    }

    /// True if some viewer tab polled within the liveness window.
    pub fn has_live_viewer(&self) -> bool {
        let window = self.live_window;
        let now = Instant::now();
        self.lock()
            .clients
            .values()
            .any(|t| now.saturating_duration_since(*t) < window)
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

/// HTML of the wrapper page for `GET /<token>/viewer[?open=<id>]`.
/// `open` is the registered file id to load first; `seq` is the hub's
/// current sequence number (commands up to it are already reflected).
pub fn viewer_page(token: &str, open: Option<&str>, seq: u64) -> String {
    let config = json_for_script(&serde_json::json!({
        "token": token,
        "open": open,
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
#replaced{display:none;position:fixed;inset:0;background:rgba(20,20,20,.94);color:#eee;
font-family:system-ui,sans-serif;align-items:center;justify-content:center;flex-direction:column;
text-align:center;padding:2em;z-index:10}
#replaced p{max-width:30em;line-height:1.5;margin:.3em 0 1em}
#replaced button{font:inherit;padding:.4em 1.2em;cursor:pointer}
</style>
</head>
<body>
<iframe id="app" allow="clipboard-read; clipboard-write; fullscreen" title="Surfer"></iframe>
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
var cid = (window.crypto && crypto.randomUUID)
  ? crypto.randomUUID().replace(/-/g, "")
  : String(Math.random()).slice(2) + String(Date.now());
var seq = CFG.seq;
var stopped = false;
var abort = null;
var baseTitle = "Surfer";
var unread = false;
var chain = Promise.resolve();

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

function deliver(cmd) {
  return injectReady().then(function () {
    frame.contentWindow.inject_message(
      JSON.stringify({ LoadWaveformFileFromUrl: [absolute(cmd.url), "Clear"] }));
  }).catch(function (e) { console.error("surfer-zed: cannot load file", e); });
}

function onCommand(cmd) {
  seq = cmd.seq;
  setFile(cmd.name);
  if (document.hidden) { unread = true; updateTitle(); }
  chain = chain.then(function () { return deliver(cmd); });
}

async function pollLoop() {
  while (!stopped) {
    try {
      abort = new AbortController();
      var res = await fetch(P + "events?client=" + encodeURIComponent(cid) +
        "&after=" + seq, { cache: "no-store", signal: abort.signal });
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

var channel = null;
if (typeof BroadcastChannel === "function") {
  channel = new BroadcastChannel("surfer-zed-" + CFG.token);
  channel.onmessage = function (e) {
    var d = e.data;
    if (d && d.type === "takeover" && d.cid !== cid) { takenOver(); }
  };
  channel.postMessage({ type: "takeover", cid: cid });
}

async function start() {
  var src = P + "app/index.html";
  if (CFG.open) {
    try {
      var res = await fetch(P + "source/" + encodeURIComponent(CFG.open), { cache: "no-store" });
      if (!res.ok) { throw new Error("HTTP " + res.status); }
      var info = await res.json();
      setFile(info.name);
      src += "?load_url=" + encodeURIComponent(absolute(info.url));
    } catch (e) {
      console.error("surfer-zed: cannot load the requested file", e);
    }
  }
  frame.src = src;
  pollLoop();
}
start();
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

    #[test]
    fn push_then_poll_returns_command() {
        let hub = ViewerHub::new();
        assert_eq!(hub.current_seq(), 0);
        let seq = hub.push("a.vcd", "/t/files/1/a.vcd");
        assert_eq!(seq, 1);
        assert_eq!(hub.current_seq(), 1);
        let cmd = hub.poll("c1", 0, SHORT).unwrap();
        assert_eq!(
            cmd,
            Command {
                seq: 1,
                name: "a.vcd".into(),
                url: "/t/files/1/a.vcd".into()
            }
        );
    }

    #[test]
    fn after_seq_semantics() {
        let hub = ViewerHub::new();
        hub.push("a", "/a");
        // Already seen: nothing new, times out.
        assert!(hub.poll("c", 1, SHORT).is_none());
        assert!(hub.poll("c", 5, SHORT).is_none());
        // Only the latest command is kept; older sequence numbers get it.
        hub.push("b", "/b");
        assert_eq!(hub.poll("c", 0, SHORT).unwrap().name, "b");
        assert_eq!(hub.poll("c", 1, SHORT).unwrap().seq, 2);
        assert!(hub.poll("c", 2, SHORT).is_none());
    }

    #[test]
    fn poll_times_out_with_none() {
        let hub = ViewerHub::new();
        let t0 = Instant::now();
        assert!(hub.poll("c", 0, Duration::from_millis(80)).is_none());
        assert!(t0.elapsed() >= Duration::from_millis(70));
    }

    #[test]
    fn poll_wakes_on_push() {
        let hub = Arc::new(ViewerHub::new());
        let waiter = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || hub.poll("c", 0, Duration::from_secs(10)))
        };
        thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        hub.push("x.vcd", "/x");
        let cmd = waiter.join().unwrap().unwrap();
        assert_eq!(cmd.name, "x.vcd");
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn push_wakes_all_pollers() {
        let hub = Arc::new(ViewerHub::new());
        let waiters: Vec<_> = (0..3)
            .map(|i| {
                let hub = Arc::clone(&hub);
                thread::spawn(move || hub.poll(&format!("c{i}"), 0, Duration::from_secs(10)))
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        hub.push("x", "/x");
        for w in waiters {
            assert_eq!(w.join().unwrap().unwrap().seq, 1);
        }
    }

    #[test]
    fn live_viewer_detection() {
        let hub = ViewerHub::with_live_window(Duration::from_millis(150));
        assert!(!hub.has_live_viewer());
        // A poll (even one that times out) marks the client alive...
        assert!(hub.poll("c", 0, SHORT).is_none());
        assert!(hub.has_live_viewer());
        // ...until the window passes without another poll.
        thread::sleep(Duration::from_millis(200));
        assert!(!hub.has_live_viewer());
        assert!(hub.poll("c", 0, SHORT).is_none());
        assert!(hub.has_live_viewer());
    }

    #[test]
    fn viewer_is_live_while_a_poll_is_in_flight() {
        let hub = Arc::new(ViewerHub::with_live_window(Duration::from_secs(5)));
        let waiter = {
            let hub = Arc::clone(&hub);
            thread::spawn(move || hub.poll("c", 0, Duration::from_millis(300)))
        };
        thread::sleep(Duration::from_millis(100));
        assert!(hub.has_live_viewer());
        assert!(waiter.join().unwrap().is_none());
    }

    #[test]
    fn page_embeds_config_as_safe_json() {
        let html = viewer_page("tok_en-1", Some("0123456789abcdef"), 7);
        assert!(
            html.contains(r#"var CFG = {"open":"0123456789abcdef","seq":7,"token":"tok_en-1"};"#)
        );
        assert!(html.contains("app/index.html"));
        assert!(html.contains("surfer-zed-"));
        assert!(html.contains("takeover"));
        assert!(html.contains("LoadWaveformFileFromUrl"));
        assert!(html.contains("inject_message"));
        assert!(!html.contains("/*CONFIG*/"));

        let html = viewer_page("t", None, 0);
        assert!(html.contains(r#"{"open":null,"seq":0,"token":"t"}"#));

        // Nothing can break out of the script element.
        let html = viewer_page("</script><script>alert(1)", None, 0);
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("\\u003c/script\\u003e"));
    }
}
