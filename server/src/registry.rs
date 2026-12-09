//! Registry of waveform files that may be served over HTTP, plus helpers for
//! waveform detection, stable ids and workspace scanning.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File extensions (lowercase, without dot) recognised as waveform files.
pub const WAVEFORM_EXTENSIONS: [&str; 3] = ["vcd", "fst", "ghw"];

/// Limits for the workspace scan.
pub const SCAN_MAX_DEPTH: usize = 8;
pub const SCAN_MAX_FILES: usize = 1000;

/// Directory names that are never descended into (hidden dirs are skipped too).
const SKIPPED_DIRS: [&str; 3] = ["target", "node_modules", "__pycache__"];

/// Returns true if `path` has a waveform extension (case-insensitive).
pub fn is_waveform(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        WAVEFORM_EXTENSIONS
            .iter()
            .any(|w| e.eq_ignore_ascii_case(w))
    })
}

/// 64-bit FNV-1a hash.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes
        .iter()
        .fold(OFFSET, |hash, b| (hash ^ u64::from(*b)).wrapping_mul(PRIME))
}

/// Stable id (16 lowercase hex chars) for a canonical path.
pub fn file_id(canonical: &Path) -> String {
    format!("{:016x}", fnv1a64(canonical.to_string_lossy().as_bytes()))
}

/// Canonicalizes a path and strips the Windows verbatim prefix (`\\?\`) so that
/// paths stay readable and usable as command line arguments.
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    fs::canonicalize(path).map(simplify_verbatim)
}

fn simplify_verbatim(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    Relative,
    UnsupportedType,
    Missing,
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RegisterError::Relative => "path is not absolute",
            RegisterError::UnsupportedType => "not a waveform file (.vcd, .fst, .ghw)",
            RegisterError::Missing => "file does not exist",
        })
    }
}

/// Maps ids to canonical paths of files that may be served.
#[derive(Default)]
pub struct Registry {
    files: Mutex<HashMap<String, PathBuf>>,
}

impl Registry {
    /// Registers an existing waveform file and returns its id and canonical path.
    pub fn register(&self, path: &Path) -> Result<(String, PathBuf), RegisterError> {
        if !path.is_absolute() {
            return Err(RegisterError::Relative);
        }
        if !is_waveform(path) {
            return Err(RegisterError::UnsupportedType);
        }
        let canonical = canonicalize(path).map_err(|_| RegisterError::Missing)?;
        if !canonical.is_file() || !is_waveform(&canonical) {
            return Err(RegisterError::Missing);
        }
        let id = file_id(&canonical);
        self.lock().insert(id.clone(), canonical.clone());
        Ok((id, canonical))
    }

    pub fn get(&self, id: &str) -> Option<PathBuf> {
        self.lock().get(id).cloned()
    }

    /// All registered files, sorted by path.
    pub fn all(&self) -> Vec<(String, PathBuf)> {
        let mut v: Vec<_> = self
            .lock()
            .iter()
            .map(|(k, p)| (k.clone(), p.clone()))
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1));
        v
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PathBuf>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Recursively collects waveform files below `roots` (skipping hidden dirs,
/// `target`, `node_modules`), up to [`SCAN_MAX_DEPTH`] and [`SCAN_MAX_FILES`].
/// Symlinks are not followed.
pub fn scan_workspace(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in roots {
        scan_dir(root, 0, &mut found);
        if found.len() >= SCAN_MAX_FILES {
            break;
        }
    }
    found.sort();
    found.dedup();
    found
}

fn scan_dir(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if depth > SCAN_MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if found.len() >= SCAN_MAX_FILES {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_dir() {
            if !name.starts_with('.') && !SKIPPED_DIRS.contains(&name.as_ref()) {
                subdirs.push(entry.path());
            }
        } else if file_type.is_file() && is_waveform(Path::new(name.as_ref())) {
            found.push(entry.path());
        }
    }
    subdirs.sort();
    for sub in subdirs {
        if found.len() >= SCAN_MAX_FILES {
            return;
        }
        scan_dir(&sub, depth + 1, found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_extensions() {
        assert!(is_waveform(Path::new("a/b/c.vcd")));
        assert!(is_waveform(Path::new("C.VCD")));
        assert!(is_waveform(Path::new("x.Fst")));
        assert!(is_waveform(Path::new("x.ghw")));
        assert!(!is_waveform(Path::new("x.v")));
        assert!(!is_waveform(Path::new("vcd")));
        assert!(!is_waveform(Path::new("x.vcd.txt")));
    }

    #[test]
    fn fnv_known_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn id_is_stable() {
        let p = Path::new("/home/user/sim/dump.vcd");
        let id = file_id(p);
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id, file_id(p));
        assert_eq!(id, format!("{:016x}", fnv1a64(b"/home/user/sim/dump.vcd")));
        assert_ne!(id, file_id(Path::new("/home/user/sim/dump2.vcd")));
    }

    #[test]
    fn verbatim_prefix_is_stripped() {
        assert_eq!(
            simplify_verbatim(PathBuf::from(r"\\?\C:\x\y.vcd")),
            PathBuf::from(r"C:\x\y.vcd")
        );
        assert_eq!(
            simplify_verbatim(PathBuf::from(r"\\?\UNC\server\share\y.vcd")),
            PathBuf::from(r"\\server\share\y.vcd")
        );
        assert_eq!(
            simplify_verbatim(PathBuf::from("/a/b")),
            PathBuf::from("/a/b")
        );
    }

    #[test]
    fn register_and_scan() {
        let dir = std::env::temp_dir().join(format!("surfer-zed-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join(".hidden")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("a.vcd"), "$enddefinitions $end").unwrap();
        fs::write(dir.join("sub").join("b.FST"), "x").unwrap();
        fs::write(dir.join(".hidden").join("c.vcd"), "x").unwrap();
        fs::write(dir.join("target").join("d.vcd"), "x").unwrap();
        fs::write(dir.join("notes.txt"), "x").unwrap();

        let reg = Registry::default();
        assert_eq!(
            reg.register(Path::new("rel.vcd")),
            Err(RegisterError::Relative)
        );
        assert_eq!(
            reg.register(&dir.join("notes.txt")),
            Err(RegisterError::UnsupportedType)
        );
        assert_eq!(
            reg.register(&dir.join("missing.vcd")),
            Err(RegisterError::Missing)
        );
        let (id, canonical) = reg.register(&dir.join("a.vcd")).unwrap();
        assert_eq!(reg.get(&id), Some(canonical.clone()));
        assert_eq!(id, file_id(&canonical));
        assert_eq!(reg.register(&dir.join("a.vcd")).unwrap().0, id);

        let found = scan_workspace(std::slice::from_ref(&dir));
        let names: Vec<_> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.vcd", "b.FST"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
