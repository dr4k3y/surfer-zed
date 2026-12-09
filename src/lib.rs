use std::fs;
use zed_extension_api::{
    self as zed, current_platform, download_file, latest_github_release, make_file_executable,
    serde_json, settings::LspSettings, Architecture, Command, DownloadedFileType, GithubReleaseOptions,
    LanguageServerId, LanguageServerInstallationStatus, Os, Result, Worktree,
};

const GITHUB_REPO: &str = "dr4k3y/surfer-zed";
const SERVER_NAME: &str = "surfer-zed";
const BINARY_NAME: &str = "surfer-zed-server";
const DIR_PREFIX: &str = "surfer-zed-server-";

struct SurferExtension {
    cached_binary_path: Option<String>,
}

fn binary_file_name(os: Os) -> &'static str {
    match os {
        Os::Windows => "surfer-zed-server.exe",
        _ => BINARY_NAME,
    }
}

impl SurferExtension {
    fn find_existing(&self, os: Os) -> Option<String> {
        let mut best: Option<String> = None;
        for entry in fs::read_dir(".").ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(DIR_PREFIX) {
                let path = format!("{name}/{}", binary_file_name(os));
                if fs::metadata(&path).is_ok_and(|m| m.is_file())
                    && best.as_ref().is_none_or(|b| path > *b)
                {
                    best = Some(path);
                }
            }
        }
        best
    }

    fn download(&self, id: &LanguageServerId, os: Os, arch: Architecture) -> Result<String> {
        let target = match (os, arch) {
            (Os::Mac, Architecture::Aarch64) => "aarch64-apple-darwin",
            (Os::Mac, Architecture::X8664) => "x86_64-apple-darwin",
            (Os::Linux, Architecture::X8664) => "x86_64-unknown-linux-musl",
            (Os::Linux, Architecture::Aarch64) => "aarch64-unknown-linux-musl",
            (Os::Windows, Architecture::X8664) => "x86_64-pc-windows-msvc",
            _ => return Err("unsupported platform".to_string()),
        };
        let (ext, file_type) = match os {
            Os::Windows => ("zip", DownloadedFileType::Zip),
            _ => ("tar.gz", DownloadedFileType::GzipTar),
        };
        let release = latest_github_release(
            GITHUB_REPO,
            GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )?;
        let asset_name = format!("{BINARY_NAME}-{target}.{ext}");
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| format!("no asset found matching {asset_name:?}"))?;

        let version_dir = format!("{DIR_PREFIX}{}", release.version);
        let binary_path = format!("{version_dir}/{}", binary_file_name(os));

        if !fs::metadata(&binary_path).is_ok_and(|m| m.is_file()) {
            zed::set_language_server_installation_status(
                id,
                &LanguageServerInstallationStatus::Downloading,
            );
            download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|e| format!("failed to download {asset_name}: {e}"))?;
            if os != Os::Windows {
                make_file_executable(&binary_path)?;
            }
            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with(DIR_PREFIX) && name != version_dir {
                        fs::remove_dir_all(entry.path()).ok();
                    }
                }
            }
        }
        Ok(binary_path)
    }

    fn resolve_binary(&mut self, id: &LanguageServerId) -> Result<String> {
        let (os, arch) = current_platform();
        if let Some(path) = &self.cached_binary_path {
            if fs::metadata(path).is_ok_and(|m| m.is_file()) {
                return Ok(path.clone());
            }
        }
        zed::set_language_server_installation_status(
            id,
            &LanguageServerInstallationStatus::CheckingForUpdate,
        );
        let path = match self.download(id, os, arch) {
            Ok(p) => p,
            Err(e) => match self.find_existing(os) {
                Some(p) => p,
                None => {
                    zed::set_language_server_installation_status(
                        id,
                        &LanguageServerInstallationStatus::Failed(e.clone()),
                    );
                    return Err(e);
                }
            },
        };
        zed::set_language_server_installation_status(id, &LanguageServerInstallationStatus::None);
        self.cached_binary_path = Some(path.clone());
        Ok(path)
    }
}

impl zed::Extension for SurferExtension {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Command> {
        let env = worktree.shell_env();
        let binary = LspSettings::for_worktree(SERVER_NAME, worktree)
            .ok()
            .and_then(|s| s.binary);
        if let Some(b) = binary {
            if let Some(path) = b.path {
                return Ok(Command {
                    command: path,
                    args: b.arguments.unwrap_or_default(),
                    env,
                });
            }
        }
        if let Some(path) = worktree.which(BINARY_NAME) {
            return Ok(Command {
                command: path,
                args: vec![],
                env,
            });
        }
        let path = self.resolve_binary(id)?;
        Ok(Command {
            command: path,
            args: vec![],
            env,
        })
    }

    fn language_server_initialization_options(
        &mut self,
        _id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(LspSettings::for_worktree(SERVER_NAME, worktree)
            .ok()
            .and_then(|s| s.initialization_options.clone()))
    }

    fn language_server_workspace_configuration(
        &mut self,
        _id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(LspSettings::for_worktree(SERVER_NAME, worktree)
            .ok()
            .and_then(|s| s.settings.clone()))
    }
}

zed::register_extension!(SurferExtension);
