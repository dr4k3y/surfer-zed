//! Launching the native Surfer executable.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Resolves the native `surfer` executable: the configured path if given
/// (absolute, or a bare name looked up on PATH), otherwise `surfer` on PATH.
pub fn find_surfer(configured: Option<&Path>) -> Option<PathBuf> {
    match configured {
        Some(p) if p.is_file() => Some(p.to_path_buf()),
        Some(p) => which::which(p).ok(),
        None => which::which("surfer").ok(),
    }
}

/// Spawns `surfer <file>` detached from this process.
pub fn spawn_detached(exe: &Path, file: &Path) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    cmd.arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = file.parent() {
        cmd.current_dir(dir);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: signals sent to the language server's group
        // (e.g. when Zed stops it) do not take the viewer down.
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;
    // Reap the child when it exits so it does not linger as a zombie.
    std::thread::Builder::new()
        .name("surfer-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}
