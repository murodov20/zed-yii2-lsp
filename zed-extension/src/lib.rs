//! Zed extension for Yii 2: starts `yii2-lsp` as an additional PHP server.
//!
//! Where the binary comes from, in order:
//! 1. `lsp.yii2.binary.path` in Zed settings,
//! 2. `yii2-lsp` on the worktree's `PATH`,
//! 3. the latest GitHub release of this repository (downloaded once).

use std::fs;

use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Result};

const SERVER_NAME: &str = "yii2";
const BINARY: &str = "yii2-lsp";
const REPO: &str = "murodov20/zed-yii2-lsp";

struct Yii2Extension {
    cached_binary: Option<String>,
}

impl Yii2Extension {
    fn binary_path(&mut self, id: &LanguageServerId, worktree: &zed::Worktree) -> Result<String> {
        if let Some(path) = worktree.which(BINARY) {
            return Ok(path);
        }
        if let Some(path) = &self.cached_binary {
            if fs::metadata(path).is_ok_and(|m| m.is_file()) {
                return Ok(path.clone());
            }
        }
        let path = self.download(id).map_err(|e| {
            format!(
                "{e}. Install the server with `cargo install --git https://github.com/{REPO} yii2-lsp` \
                 or set lsp.yii2.binary.path in Zed settings."
            )
        })?;
        self.cached_binary = Some(path.clone());
        Ok(path)
    }

    fn download(&self, id: &LanguageServerId) -> Result<String> {
        zed::set_language_server_installation_status(id, &zed::LanguageServerInstallationStatus::CheckingForUpdate);
        let release =
            zed::latest_github_release(REPO, zed::GithubReleaseOptions { require_assets: true, pre_release: false })?;

        let (os, arch) = zed::current_platform();
        let target = match (os, arch) {
            (zed::Os::Mac, zed::Architecture::Aarch64) => "aarch64-apple-darwin",
            (zed::Os::Mac, zed::Architecture::X8664) => "x86_64-apple-darwin",
            (zed::Os::Linux, zed::Architecture::Aarch64) => "aarch64-unknown-linux-gnu",
            (zed::Os::Linux, zed::Architecture::X8664) => "x86_64-unknown-linux-gnu",
            (zed::Os::Windows, zed::Architecture::X8664) => "x86_64-pc-windows-msvc",
            _ => return Err("no prebuilt yii2-lsp for this platform".into()),
        };
        let (ext, file_type, exe) = match os {
            zed::Os::Windows => ("zip", zed::DownloadedFileType::Zip, "yii2-lsp.exe"),
            _ => ("tar.gz", zed::DownloadedFileType::GzipTar, "yii2-lsp"),
        };
        let asset_name = format!("yii2-lsp-{target}.{ext}");
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| format!("release {} has no asset {asset_name}", release.version))?;

        let dir = format!("yii2-lsp-{}", release.version);
        let binary = format!("{dir}/{exe}");
        if !fs::metadata(&binary).is_ok_and(|m| m.is_file()) {
            zed::set_language_server_installation_status(id, &zed::LanguageServerInstallationStatus::Downloading);
            zed::download_file(&asset.download_url, &dir, file_type)
                .map_err(|e| format!("failed to download {asset_name}: {e}"))?;
            zed::make_file_executable(&binary)?;
            // Remove older versions.
            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with("yii2-lsp-") && name != dir {
                        let _ = fs::remove_dir_all(entry.path());
                    }
                }
            }
        }
        zed::set_language_server_installation_status(id, &zed::LanguageServerInstallationStatus::None);
        Ok(binary)
    }
}

impl zed::Extension for Yii2Extension {
    fn new() -> Self {
        Yii2Extension { cached_binary: None }
    }

    fn language_server_command(&mut self, id: &LanguageServerId, worktree: &zed::Worktree) -> Result<zed::Command> {
        let settings = LspSettings::for_worktree(SERVER_NAME, worktree).ok();
        let binary = settings.as_ref().and_then(|s| s.binary.as_ref());
        let command = match binary.and_then(|b| b.path.clone()) {
            Some(path) => path,
            None => self.binary_path(id, worktree)?,
        };
        let args = binary.and_then(|b| b.arguments.clone()).unwrap_or_default();
        let mut env: Vec<(String, String)> =
            binary.and_then(|b| b.env.clone()).unwrap_or_default().into_iter().collect();
        env.sort();
        Ok(zed::Command { command, args, env })
    }

    fn language_server_initialization_options(
        &mut self,
        _id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        Ok(LspSettings::for_worktree(SERVER_NAME, worktree).ok().and_then(|s| s.initialization_options))
    }
}

zed::register_extension!(Yii2Extension);
