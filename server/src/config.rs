//! Server configuration, read from `initializationOptions` and
//! `workspace/didChangeConfiguration`.

use std::path::PathBuf;

use serde_json::Value;

pub const DEFAULT_PORT: u16 = 8910;

/// How a waveform file is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    /// Surfer's WASM build served over HTTP and opened in the browser.
    Browser,
    /// The native `surfer` executable.
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Open the viewer automatically when a waveform file is opened in Zed.
    pub auto_open: bool,
    /// HTTP port on 127.0.0.1.
    pub port: u16,
    pub viewer: Viewer,
    /// Explicit path to the native `surfer` binary (otherwise searched on PATH).
    pub surfer_path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_open: true,
            port: DEFAULT_PORT,
            viewer: Viewer::Browser,
            surfer_path: None,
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
                Value::Null => self.port = DEFAULT_PORT,
                other => match other.as_u64().and_then(|p| u16::try_from(p).ok()) {
                    Some(p) if p != 0 => self.port = p,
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
        assert_eq!(c.port, 8910);
        assert_eq!(c.viewer, Viewer::Browser);
        assert_eq!(c.surfer_path, None);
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
            "surfer_path": "/opt/surfer/surfer"
        })));
        assert!(!c.auto_open);
        assert_eq!(c.port, 12345);
        assert_eq!(c.viewer, Viewer::Native);
        assert_eq!(c.surfer_path, Some(PathBuf::from("/opt/surfer/surfer")));
    }

    #[test]
    fn partial_keeps_defaults() {
        let c = Config::from_init_options(Some(&json!({ "port": 9000 })));
        assert_eq!(c.port, 9000);
        assert!(c.auto_open);
        assert_eq!(c.viewer, Viewer::Browser);
    }

    #[test]
    fn invalid_values_are_ignored() {
        let c = Config::from_init_options(Some(&json!({
            "port": 70000,
            "viewer": "vscode",
            "auto_open": "yes",
            "surfer_path": 3
        })));
        assert_eq!(c, Config::default());
        let c = Config::from_init_options(Some(&json!({ "port": 0 })));
        assert_eq!(c.port, DEFAULT_PORT);
    }

    #[test]
    fn nested_surfer_key() {
        let mut c = Config::default();
        assert!(c.apply_settings(&json!({ "surfer": { "viewer": "native", "port": 1234 } })));
        assert_eq!(c.viewer, Viewer::Native);
        assert_eq!(c.port, 1234);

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
        assert_eq!(c.port, DEFAULT_PORT);
    }
}
