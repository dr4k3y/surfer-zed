//! Server configuration, read from `initializationOptions` and
//! `workspace/didChangeConfiguration`.

use std::path::PathBuf;

use serde_json::Value;

/// How a remote (SSH) session makes the viewer reachable from the client's browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAccess {
    /// Opt-in: also listen on the address the SSH client used to reach this
    /// host (plain HTTP on the network, trusted LAN/VPN only).
    Direct,
    /// Default: listen on 127.0.0.1 only; the user forwards the port (Zed
    /// `port_forwards`), so viewer URLs use `localhost`.
    Forward,
}

/// How a waveform file is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    /// Surfer's WASM build served over HTTP and opened in the browser.
    Browser,
    /// The native `surfer` executable.
    Native,
}

/// When large waveform files are served through an embedded `surver`
/// (parsed server side, only the viewed signals are sent to the browser).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurverMode {
    /// Use surver for files of at least `surver_threshold_mb`.
    Auto,
    /// Use surver for every file.
    Always,
    /// Always serve the plain file.
    Never,
}

/// Default for [`Config::surver_threshold_mb`].
pub const DEFAULT_SURVER_THRESHOLD_MB: u64 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Open the viewer automatically when a waveform file is opened in Zed.
    pub auto_open: bool,
    /// Explicit HTTP port; `None` selects the default for the detected
    /// environment (8910 local, 8911 for WSL and SSH).
    pub port: Option<u16>,
    pub viewer: Viewer,
    /// Explicit path to the native `surfer` binary (otherwise searched on PATH).
    pub surfer_path: Option<PathBuf>,
    /// How SSH sessions expose the viewer (see [`RemoteAccess`]).
    pub remote_access: RemoteAccess,
    /// Whether files are served through an embedded surver (see [`SurverMode`]).
    pub surver: SurverMode,
    /// In `auto` mode, files of at least this size (MiB) go through surver.
    pub surver_threshold_mb: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_open: true,
            port: None,
            viewer: Viewer::Browser,
            surfer_path: None,
            remote_access: RemoteAccess::Forward,
            surver: SurverMode::Auto,
            surver_threshold_mb: DEFAULT_SURVER_THRESHOLD_MB,
        }
    }
}

impl Config {
    /// Builds a config from `initializationOptions` (null/absent -> defaults).
    pub fn from_init_options(options: Option<&Value>) -> Self {
        let mut config = Self::default();
        if let Some(options) = options {
            config.apply_settings(options);
        }
        config
    }

    /// Applies a settings object as sent in `workspace/didChangeConfiguration`.
    /// The options may be at the top level or nested under `"surfer"`
    /// (or `"surfer-zed"`). Returns true if any known field was present.
    pub fn apply_settings(&mut self, settings: &Value) -> bool {
        for key in ["surfer", "surfer-zed"] {
            if let Some(nested) = settings.get(key).filter(|v| v.is_object()) {
                return self.apply(nested);
            }
        }
        self.apply(settings)
    }

    /// Applies the fields present in `value` on top of the current config.
    /// Invalid values are logged and ignored. Returns true if any known field
    /// was present.
    pub fn apply(&mut self, value: &Value) -> bool {
        let Some(obj) = value.as_object() else {
            return false;
        };
        let mut touched = false;

        if let Some(v) = obj.get("auto_open") {
            touched = true;
            match v {
                Value::Bool(b) => self.auto_open = *b,
                Value::Null => self.auto_open = Config::default().auto_open,
                other => log_invalid("auto_open", other),
            }
        }
        if let Some(v) = obj.get("port") {
            touched = true;
            match v {
                Value::Null => self.port = None,
                other => match other.as_u64().and_then(|p| u16::try_from(p).ok()) {
                    Some(p) if p != 0 => self.port = Some(p),
                    _ => log_invalid("port", other),
                },
            }
        }
        if let Some(v) = obj.get("viewer") {
            touched = true;
            match v {
                Value::Null => self.viewer = Viewer::Browser,
                Value::String(s) if s.eq_ignore_ascii_case("browser") => {
                    self.viewer = Viewer::Browser
                }
                Value::String(s) if s.eq_ignore_ascii_case("native") => {
                    self.viewer = Viewer::Native
                }
                other => log_invalid("viewer", other),
            }
        }
        if let Some(v) = obj.get("surfer_path") {
            touched = true;
            match v {
                Value::Null => self.surfer_path = None,
                Value::String(s) if s.trim().is_empty() => self.surfer_path = None,
                Value::String(s) => self.surfer_path = Some(PathBuf::from(s)),
                other => log_invalid("surfer_path", other),
            }
        }
        if let Some(v) = obj.get("remote_access") {
            touched = true;
            match v {
                Value::Null => self.remote_access = Config::default().remote_access,
                Value::String(s) if s.eq_ignore_ascii_case("direct") => {
                    self.remote_access = RemoteAccess::Direct
                }
                Value::String(s) if s.eq_ignore_ascii_case("forward") => {
                    self.remote_access = RemoteAccess::Forward
                }
                // Like every other key: keep the previous value. In particular an
                // invalid value must never switch the server to direct access.
                other => log_invalid("remote_access", other),
            }
        }
        if let Some(v) = obj.get("surver") {
            touched = true;
            match v {
                Value::Null => self.surver = SurverMode::Auto,
                Value::String(s) if s.eq_ignore_ascii_case("auto") => {
                    self.surver = SurverMode::Auto
                }
                Value::String(s) if s.eq_ignore_ascii_case("always") => {
                    self.surver = SurverMode::Always
                }
                Value::String(s) if s.eq_ignore_ascii_case("never") => {
                    self.surver = SurverMode::Never
                }
                other => log_invalid("surver", other),
            }
        }
        if let Some(v) = obj.get("surver_threshold_mb") {
            touched = true;
            match v {
                Value::Null => self.surver_threshold_mb = DEFAULT_SURVER_THRESHOLD_MB,
                other => match other.as_u64() {
                    Some(mb) => self.surver_threshold_mb = mb,
                    None => log_invalid("surver_threshold_mb", other),
                },
            }
        }
        touched
    }
}

fn log_invalid(key: &str, value: &Value) {
    eprintln!("[surfer-zed] ignoring invalid value for `{key}`: {value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults() {
        let c = Config::from_init_options(None);
        assert_eq!(c, Config::default());
        assert!(c.auto_open);
        assert_eq!(c.port, None);
        assert_eq!(c.remote_access, RemoteAccess::Forward);
        assert_eq!(c.viewer, Viewer::Browser);
        assert_eq!(c.surfer_path, None);
        assert_eq!(c.surver, SurverMode::Auto);
        assert_eq!(c.surver_threshold_mb, 20);
        assert_eq!(
            Config::from_init_options(Some(&Value::Null)),
            Config::default()
        );
        assert_eq!(
            Config::from_init_options(Some(&json!({}))),
            Config::default()
        );
    }

    #[test]
    fn full() {
        let c = Config::from_init_options(Some(&json!({
            "auto_open": false,
            "port": 12345,
            "viewer": "native",
            "surfer_path": "/opt/surfer/surfer",
            "remote_access": "direct",
            "surver": "always",
            "surver_threshold_mb": 5
        })));
        assert_eq!(c.remote_access, RemoteAccess::Direct);
        assert_eq!(c.surver, SurverMode::Always);
        assert_eq!(c.surver_threshold_mb, 5);
        assert!(!c.auto_open);
        assert_eq!(c.port, Some(12345));
        assert_eq!(c.viewer, Viewer::Native);
        assert_eq!(c.surfer_path, Some(PathBuf::from("/opt/surfer/surfer")));
    }

    #[test]
    fn partial_keeps_defaults() {
        let c = Config::from_init_options(Some(&json!({ "port": 9000 })));
        assert_eq!(c.port, Some(9000));
        assert!(c.auto_open);
        assert_eq!(c.viewer, Viewer::Browser);
    }

    #[test]
    fn invalid_values_are_ignored() {
        let c = Config::from_init_options(Some(&json!({
            "port": 70000,
            "viewer": "vscode",
            "auto_open": "yes",
            "surfer_path": 3,
            "remote_access": 7,
            "surver": "sometimes",
            "surver_threshold_mb": -3
        })));
        assert_eq!(c, Config::default());
        let c = Config::from_init_options(Some(&json!({ "port": 0 })));
        assert_eq!(c.port, None);
    }

    #[test]
    fn nested_surfer_key() {
        let mut c = Config::default();
        assert!(c.apply_settings(&json!({ "surfer": { "viewer": "native", "port": 1234 } })));
        assert_eq!(c.viewer, Viewer::Native);
        assert_eq!(c.port, Some(1234));

        // Top level, applied on top of the current config.
        assert!(c.apply_settings(&json!({ "auto_open": false })));
        assert!(!c.auto_open);
        assert_eq!(c.viewer, Viewer::Native);

        // Unrelated settings do not change anything.
        let before = c.clone();
        assert!(!c.apply_settings(&json!({ "something": 1 })));
        assert!(!c.apply_settings(&Value::Null));
        assert_eq!(c, before);
    }

    #[test]
    fn null_resets_field() {
        let mut c = Config::from_init_options(Some(&json!({ "surfer_path": "x", "port": 1 })));
        c.apply(&json!({ "surfer_path": null, "port": null }));
        assert_eq!(c.surfer_path, None);
        assert_eq!(c.port, None);
    }

    #[test]
    fn remote_access_values() {
        let mut c = Config::default();
        assert_eq!(c.remote_access, RemoteAccess::Forward);
        c.apply(&json!({ "remote_access": "Direct" }));
        assert_eq!(c.remote_access, RemoteAccess::Direct);
        c.apply(&json!({ "remote_access": "forward" }));
        assert_eq!(c.remote_access, RemoteAccess::Forward);
        // Invalid values are logged and ignored: the previous value stays, so a
        // typo can never open the server to the network.
        for invalid in [json!("tunnel"), json!(""), json!(true), json!(1), json!({})] {
            c.apply(&json!({ "remote_access": invalid }));
            assert_eq!(c.remote_access, RemoteAccess::Forward, "{invalid}");
        }
        c.apply(&json!({ "remote_access": "direct" }));
        c.apply(&json!({ "remote_access": "lan" }));
        assert_eq!(c.remote_access, RemoteAccess::Direct);
        // null restores the default (forward).
        c.apply(&json!({ "remote_access": null }));
        assert_eq!(c.remote_access, RemoteAccess::Forward);
    }

    #[test]
    fn surver_values() {
        let mut c = Config::default();
        c.apply(&json!({ "surver": "Never" }));
        assert_eq!(c.surver, SurverMode::Never);
        // Invalid values are ignored (the previous value stays).
        c.apply(&json!({ "surver": "maybe", "surver_threshold_mb": "big" }));
        assert_eq!(c.surver, SurverMode::Never);
        assert_eq!(c.surver_threshold_mb, 20);
        c.apply(&json!({ "surver_threshold_mb": 0.5 }));
        assert_eq!(c.surver_threshold_mb, 20);
        // 0 is valid: every file goes through surver in auto mode.
        c.apply(&json!({ "surver": "auto", "surver_threshold_mb": 0 }));
        assert_eq!(c.surver, SurverMode::Auto);
        assert_eq!(c.surver_threshold_mb, 0);
        // null resets to the defaults.
        c.apply(&json!({ "surver": "always", "surver_threshold_mb": 99 }));
        c.apply(&json!({ "surver": null, "surver_threshold_mb": null }));
        assert_eq!(c.surver, SurverMode::Auto);
        assert_eq!(c.surver_threshold_mb, 20);
        // Reachable through the nested settings key too.
        assert!(c.apply_settings(&json!({ "surfer": { "surver": "never" } })));
        assert_eq!(c.surver, SurverMode::Never);
    }
}
