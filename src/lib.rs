/// Zed WASM extension for CodeTime.
///
/// Locates (or builds + locates) the native `codetime-lsp` binary.
///
/// ## Binary resolution order
///
/// 1. **Dev auto-build** — if `CODETIME_DEV_PATH` is set in the environment,
///    `cargo build --release -p codetime-lsp` is run against that workspace and
///    the freshly built binary is returned.  Every time Zed restarts the
///    extension the LSP is recompiled automatically — no manual step needed.
///
///    Set it once in PowerShell:
///    ```powershell
///    [System.Environment]::SetEnvironmentVariable(
///        "CODETIME_DEV_PATH",
///        "D:\Dev\EXTENTIONS\zed-codetime",
///        "User"
///    )
///    ```
///
/// 2. **PATH lookup** — `worktree.which("codetime-lsp")` finds a binary
///    installed via `cargo install --path codetime-lsp`.
///
/// 3. **GitHub release download** — production path once releases exist.
use std::{env, fs, path::PathBuf};

use zed_extension_api::{self as zed, process, Command, LanguageServerId, Result, Worktree};

// ── Extension struct ──────────────────────────────────────────────────────────

struct CodetimeExtension {
    cached_binary_path: Option<PathBuf>,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn exe_name() -> String {
    match zed::current_platform() {
        (zed::Os::Windows, _) => "codetime-lsp.exe".to_string(),
        _ => "codetime-lsp".to_string(),
    }
}

/// Strip the spurious leading `/` that the WASM layer adds on Windows
/// (e.g. `/C:/foo` → `C:/foo`).
fn sanitize_path(path: &str) -> String {
    match zed::current_platform() {
        (zed::Os::Windows, _) => path.trim_start_matches('/').to_string(),
        _ => path.to_string(),
    }
}

fn is_absolute_wasm(path: &PathBuf) -> bool {
    let Some(s) = path.to_str() else { return false };
    match zed::current_platform().0 {
        zed::Os::Windows => {
            let b = s.as_bytes();
            (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b[2] == b'\\' || b[2] == b'/'))
                || s.starts_with(r"\\")
        }
        _ => s.starts_with('/'),
    }
}

fn file_exists(path: &PathBuf) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

// ── Binary resolution ─────────────────────────────────────────────────────────

impl CodetimeExtension {
    fn resolve_binary(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<PathBuf, String> {
        // ── 1. Dev auto-build ─────────────────────────────────────────────────
        // If CODETIME_DEV_PATH is set, always (re-)build the LSP from source.
        // This means every extension restart picks up your latest code.
        let dev_path = worktree
            .shell_env()
            .into_iter()
            .find(|(k, _)| k == "CODETIME_DEV_PATH")
            .map(|(_, v)| v);

        if let Some(ref src) = dev_path {
            let binary = self.build_from_source(src, language_server_id)?;
            self.cached_binary_path = Some(binary.clone());
            return Ok(binary);
        }

        // ── 2. Cached path (only used when not in dev-build mode) ────────────
        if let Some(ref p) = self.cached_binary_path {
            if file_exists(p) {
                return Ok(p.clone());
            }
        }

        // ── 3. PATH lookup ───────────────────────────────────────────────────
        if let Some(path) = worktree.which(&exe_name()) {
            let path = PathBuf::from(&path);
            self.cached_binary_path = Some(path.clone());
            return Ok(path);
        }

        // ── 4. GitHub release download ───────────────────────────────────────
        self.download_from_github(language_server_id)
    }

    /// Run `cargo build --release -p codetime-lsp` in `src_dir` and return
    /// the path to the resulting binary.
    ///
    /// Uses `--manifest-path` so cargo doesn't need a working-directory change.
    fn build_from_source(
        &self,
        src_dir: &str,
        language_server_id: &LanguageServerId,
    ) -> Result<PathBuf, String> {
        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        // Normalise path separator (WASM on Windows may see forward-slash paths).
        let src_dir = sanitize_path(src_dir);
        let manifest = format!("{src_dir}/Cargo.toml");

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::Downloading, // repurposed as "building"
        );

        let output = process::Command::new("cargo")
            .args([
                "build",
                "--release",
                "-p",
                "codetime-lsp",
                "--manifest-path",
                &manifest,
            ])
            .output()
            .map_err(|e| {
                format!(
                    "Failed to invoke cargo — is Rust installed?\n\
                     CODETIME_DEV_PATH={src_dir}\n\
                     Error: {e}"
                )
            })?;

        let success = output.status == Some(0);

        if !success {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "cargo build failed (exit {:?}):\n{stderr}",
                output.status
            ));
        }

        // The binary lands at <workspace>/target/release/codetime-lsp[.exe]
        let exe = exe_name();
        let binary = PathBuf::from(format!("{src_dir}/target/release/{exe}"));

        if !file_exists(&binary) {
            return Err(format!(
                "Build succeeded but binary not found at: {}",
                binary.display()
            ));
        }

        zed::make_file_executable(binary.to_str().unwrap())?;
        Ok(binary)
    }

    // ── GitHub fallback ───────────────────────────────────────────────────────

    fn download_from_github(
        &mut self,
        language_server_id: &LanguageServerId,
    ) -> Result<PathBuf, String> {
        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        let release = zed::latest_github_release(
            // TODO: replace with your actual GitHub repo once you publish releases.
            "your-github-user/zed-codetime",
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )
        .map_err(|e| {
            format!(
                "codetime-lsp not found.\n\n\
                 For development, set CODETIME_DEV_PATH to your checkout:\n\
                 \t[System.Environment]::SetEnvironmentVariable(\"CODETIME_DEV_PATH\", \"C:\\path\\to\\zed-codetime\", \"User\")\n\n\
                 Or install the binary manually:\n\
                 \tcargo install --path codetime-lsp\n\n\
                 GitHub release download also failed: {e}"
            )
        })?;

        let target = self.target_triple()?;
        let exe = exe_name();
        let asset_name = format!("codetime-lsp-{target}.zip");

        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| {
                format!(
                    "No release asset `{asset_name}`. Available: {}",
                    release
                        .assets
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;

        let version_dir = format!("codetime-lsp-{}", release.version);
        let binary_path = PathBuf::from(&version_dir).join(&exe);

        if !file_exists(&binary_path) {
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );

            zed::download_file(
                &asset.download_url,
                &version_dir,
                zed::DownloadedFileType::Zip,
            )
            .map_err(|e| format!("Failed to download `{asset_name}`: {e}"))?;

            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if name.starts_with("codetime-lsp-") && name != version_dir {
                            fs::remove_dir_all(entry.path()).ok();
                        }
                    }
                }
            }
        }

        zed::make_file_executable(binary_path.to_str().unwrap())?;
        self.cached_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }

    fn target_triple(&self) -> Result<&'static str, String> {
        Ok(match zed::current_platform() {
            (zed::Os::Mac, zed::Architecture::Aarch64) => "aarch64-apple-darwin",
            (zed::Os::Mac, zed::Architecture::X8664) => "x86_64-apple-darwin",
            (zed::Os::Linux, zed::Architecture::Aarch64) => "aarch64-unknown-linux-gnu",
            (zed::Os::Linux, zed::Architecture::X8664) => "x86_64-unknown-linux-gnu",
            (zed::Os::Windows, zed::Architecture::X8664) => "x86_64-pc-windows-msvc",
            (os, arch) => return Err(format!("Unsupported platform: {os:?} / {arch:?}")),
        })
    }
}

// ── zed::Extension impl ───────────────────────────────────────────────────────

impl zed::Extension for CodetimeExtension {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Command> {
        let binary_path = self.resolve_binary(language_server_id, worktree)?;

        let command = if is_absolute_wasm(&binary_path) {
            sanitize_path(binary_path.to_str().unwrap())
        } else {
            let abs = env::current_dir()
                .map_err(|e| format!("cannot get cwd: {e}"))?
                .join(&binary_path);
            sanitize_path(abs.to_str().unwrap())
        };

        Ok(Command {
            command,
            args: vec![],
            env: worktree.shell_env(),
        })
    }
}

zed::register_extension!(CodetimeExtension);
