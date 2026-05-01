use std::{
    collections::HashMap,
    env, fs,
    path::PathBuf,
    process::Command as StdCommand,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use chrono::{DateTime, Local, Timelike};
use clap::Parser;
use os_info;
use rand::Rng;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use tokio::{sync::Mutex, time};
use tower_lsp::{jsonrpc, lsp_types::*, Client as LspClient, LanguageServer, LspService, Server};

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "codetime-lsp", version = env!("CARGO_PKG_VERSION"), about = "CodeTime language server for Zed")]
struct Args {
    #[arg(long, default_value = "https://api.codetime.dev")]
    server: String,
}

// ── Settings ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Settings {
    token: Option<String>,
    /// Where the token came from (for logging only, never logged itself).
    token_source: &'static str,
    server_entrypoint: String,
    /// Optional project name override (set via .zed/settings.json).
    project_name_override: Option<String>,
}

impl Settings {
    fn new(default_server: String) -> Self {
        let (token, token_source) = if let Ok(t) = env::var("CODETIME_TOKEN") {
            if !t.is_empty() {
                (Some(t), "CODETIME_TOKEN env var")
            } else {
                Self::from_file()
            }
        } else {
            Self::from_file()
        };

        Self {
            token,
            token_source,
            server_entrypoint: default_server,
            project_name_override: None,
        }
    }

    fn from_file() -> (Option<String>, &'static str) {
        for p in token_file_candidates() {
            if let Ok(s) = fs::read_to_string(&p) {
                let s = s.trim().to_string();
                if !s.is_empty() {
                    return (Some(s), "config file");
                }
            }
        }
        (None, "none")
    }
}

// ── Token helpers ─────────────────────────────────────────────────────────────

fn token_file_candidates() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(cfg) = dirs::config_dir() {
        v.push(cfg.join("codetime").join("token"));
    }
    if let Some(home) = dirs::home_dir() {
        v.push(home.join(".codetime").join("token"));
    }
    v
}

fn mask_token(t: &str) -> String {
    if t.len() <= 8 {
        return "*".repeat(t.len());
    }
    format!("{}…{}", &t[..4], &t[t.len() - 4..])
}

// ── API payload ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EventPayload {
    project: String,
    language: String,
    relative_file: String,
    absolute_file: String,
    editor: String,
    platform: String,
    event_time: u64,
    event_type: String,
    platform_arch: String,
    git_origin: String,
    git_branch: String,
    operation_type: String,
}

// ── Debounce state ────────────────────────────────────────────────────────────

struct CurrentFile {
    uri: String,
    timestamp: DateTime<Local>,
}

// ── Server struct ─────────────────────────────────────────────────────────────

struct CodetimeServer {
    lsp_client: LspClient,
    http_client: Client,
    settings: Arc<ArcSwap<Settings>>,
    current_file: Mutex<CurrentFile>,
    file_languages: Mutex<HashMap<String, String>>,
    project_root: ArcSwap<String>,
    project_name: ArcSwap<String>,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn platform_info() -> (String, String) {
    let info = os_info::get();

    let os_name = match info.os_type() {
        os_info::Type::Windows => {
            // Distinguish Windows 10 vs 11 by build number (>= 22000 = Win 11)
            let build = info
                .version()
                .to_string()
                .split('.')
                .nth(2)
                .and_then(|b| b.parse::<u32>().ok())
                .unwrap_or(0);
            if build >= 22000 {
                "Windows 11".to_string()
            } else {
                "Windows 10".to_string()
            }
        }
        os_info::Type::Macos => format!("macOS {}", info.version()),
        t => format!("{t} {}", info.version()),
    };

    // Match Node.js os.arch() naming convention used by the VS Code extension
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    };

    (os_name, arch.to_string())
}

fn git_run(args: &[&str], cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    StdCommand::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn git_origin(root: &str) -> String {
    git_run(&["remote", "get-url", "origin"], root)
}
fn git_branch(root: &str) -> String {
    git_run(&["rev-parse", "--abbrev-ref", "HEAD"], root)
}

fn operation_type(event_type: &str) -> &'static str {
    match event_type {
        "fileCreated" | "fileEdited" | "fileAddedLine" | "fileRemoved" | "fileSaved" => "write",
        _ => "read",
    }
}

fn relative_path(absolute: &str, root: &str) -> String {
    if root.is_empty() {
        return absolute.to_string();
    }
    let abs = absolute.replace('\\', "/");
    let root = root.trim_end_matches(['/', '\\']).replace('\\', "/");
    abs.strip_prefix(&root)
        .map(|r| r.trim_start_matches('/').to_string())
        .unwrap_or_else(|| absolute.to_string())
}

/// Map Zed LSP language IDs to the VS Code equivalents that codetime.dev expects.
/// Zed often uses short/extension-style IDs ("tsx", "jsx") while VS Code uses
/// descriptive names ("typescriptreact", "javascriptreact").
fn normalize_language(id: &str) -> String {
    match id {
        // TypeScript / JavaScript
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        // Shell variants
        "bash" | "sh" | "zsh" => "shellscript",
        // C / C++
        "cpp" | "c++" => "cpp",
        // C#
        "csharp" | "c#" => "csharp",
        // Objective-C
        "objective-c" => "objective-c",
        "objective-cpp" => "objective-cpp",
        // Markup / data
        "html" | "htm" => "html",
        "markdown" | "md" => "markdown",
        "yml" => "yaml",
        // Docker
        "dockerfile" => "dockerfile",
        "docker-compose" => "dockercompose",
        // Ruby / Rails
        "rb" => "ruby",
        "erb" => "erb",
        // Python
        "py" => "python",
        // Rust
        "rs" => "rust",
        // Go
        "go" => "go",
        // Java / Kotlin
        "kt" | "kts" => "kotlin",
        // Swift
        "swift" => "swift",
        // PHP
        "php" => "php",
        // Terraform
        "tf" | "tfvars" => "terraform",
        // SQL
        "sql" => "sql",
        // Anything else: pass through as-is
        other => other,
    }
    .to_string()
}

fn url_to_path(url: &Url) -> String {
    url.to_file_path()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| url.path().to_string())
}

fn guess_language(path: &str) -> String {
    let ext = PathBuf::from(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "rs" => "Rust",
        "ts" => "TypeScript",
        "tsx" => "TSX",
        "js" | "jsx" => "JavaScript",
        "py" => "Python",
        "go" => "Go",
        "rb" => "Ruby",
        "java" => "Java",
        "cs" => "CSharp",
        "cpp" | "cc" | "cxx" => "C++",
        "c" | "h" => "C",
        "kt" | "kts" => "Kotlin",
        "swift" => "Swift",
        "php" => "PHP",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "md" => "Markdown",
        "sh" | "bash" | "zsh" => "Shell Script",
        "lua" => "Lua",
        "zig" => "Zig",
        "ex" | "exs" => "Elixir",
        "elm" => "Elm",
        "hs" => "Haskell",
        "ml" | "mli" => "OCaml",
        "dart" => "Dart",
        "vue" => "Vue.js",
        "svelte" => "Svelte",
        "nix" => "Nix",
        "tf" => "Terraform",
        "proto" => "Proto",
        "sql" => "SQL",
        "r" => "R",
        "scala" => "Scala",
        "clj" | "cljs" => "Clojure",
        "erl" | "hrl" => "Erlang",
        "fs" | "fsi" => "FSharp",
        "gleam" => "Gleam",
        "nim" => "Nim",
        "cr" => "Crystal",
        "d" => "D",
        "jl" => "Julia",
        "ps1" => "PowerShell",
        "xml" => "XML",
        _ => "unknown",
    }
    .to_string()
}

// ── Duration helpers ─────────────────────────────────────────────────────────

/// Minutes elapsed since local midnight — the "Today" window.
fn minutes_since_midnight() -> u64 {
    let now = Local::now();
    now.hour() as u64 * 60 + now.minute() as u64
}

/// Format a raw minute count into a human-readable English string.
/// e.g. 154 → "2 hours 34 minutes", 45 → "45 minutes", 0 → "< 1 minute"
fn format_duration(total_minutes: u64) -> String {
    let hours = total_minutes / 60;
    let mins = total_minutes % 60;
    match (hours, mins) {
        (0, 0) => "< 1 minute".to_string(),
        (0, m) => format!("{m} minute{}", if m == 1 { "" } else { "s" }),
        (h, 0) => format!("{h} hour{}", if h == 1 { "" } else { "s" }),
        (h, m) => format!(
            "{h} hour{} {m} minute{}",
            if h == 1 { "" } else { "s" },
            if m == 1 { "" } else { "s" },
        ),
    }
}

// ── Core event logic ──────────────────────────────────────────────────────────

impl CodetimeServer {
    async fn log(&self, level: MessageType, msg: impl Into<String>) {
        self.lsp_client.log_message(level, msg.into()).await;
    }

    /// Fetch today's coding time from the API and log it at INFO level.
    async fn fetch_and_log_duration(&self) {
        let settings = self.settings.load_full();

        let token = match &settings.token {
            Some(t) if !t.is_empty() => t.clone(),
            _ => return, // no token yet – silently skip
        };

        let today_minutes = minutes_since_midnight();
        let url = format!(
            "{}/v3/users/self/minutes?minutes={today_minutes}",
            settings.server_entrypoint
        );

        match self
            .http_client
            .get(&url)
            .bearer_auth(&token)
            .header("User-Agent", "CodeTime Client/Zed")
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(body) => {
                        if let Some(mins) = body.get("minutes").and_then(|v| v.as_u64()) {
                            let text = format_duration(mins);
                            self.log(
                                MessageType::INFO,
                                format!("CodeTime today: {text}  ({mins} min)"),
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        self.log(
                            MessageType::WARNING,
                            format!("[duration] failed to parse response: {e}"),
                        )
                        .await;
                    }
                }
            }
            Ok(resp) if resp.status().as_u16() == 401 => {
                self.log(MessageType::WARNING, "[duration] 401 – token invalid")
                    .await;
            }
            Ok(resp) => {
                self.log(
                    MessageType::WARNING,
                    format!("[duration] API returned {}", resp.status()),
                )
                .await;
            }
            Err(e) => {
                self.log(
                    MessageType::WARNING,
                    format!("[duration] request failed: {e}"),
                )
                .await;
            }
        }
    }

    async fn handle_event(&self, url: &Url, language: Option<String>, event_type: &str) {
        let absolute_file = url_to_path(url);
        let is_write = matches!(
            event_type,
            "fileSaved" | "fileCreated" | "fileAddedLine" | "fileRemoved"
        );

        // ── Debounce ─────────────────────────────────────────────────────────
        const DEBOUNCE_SECS: i64 = 120;
        let should_send = {
            let cf = self.current_file.lock().await;
            let elapsed = (Local::now() - cf.timestamp).num_seconds();
            let same = absolute_file == cf.uri;

            if is_write {
                self.log(
                    MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=write"),
                )
                .await;
                true
            } else if !same {
                self.log(
                    MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=file_changed"),
                )
                .await;
                true
            } else if elapsed >= DEBOUNCE_SECS {
                self.log(MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=interval_elapsed elapsed={elapsed}s")).await;
                true
            } else if event_type == "fileEdited" && rand::thread_rng().gen_bool(0.10) {
                self.log(MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=random_sample elapsed={elapsed}s")).await;
                true
            } else {
                self.log(
                    MessageType::LOG,
                    format!(
                        "[debounce] SKIP   event={event_type} same_file={same} elapsed={elapsed}s"
                    ),
                )
                .await;
                false
            }
        };

        if !should_send {
            return;
        }

        // ── Update debounce state ────────────────────────────────────────────
        {
            let mut cf = self.current_file.lock().await;
            cf.uri = absolute_file.clone();
            cf.timestamp = Local::now();
        }

        // ── Language ─────────────────────────────────────────────────────────
        let lang = language
            .map(|l| normalize_language(&l)) // normalize whatever came from the caller
            .or_else(|| {
                // Synchronous try_lock – it's OK to fall through to the heuristic.
                // Values stored in the cache are already normalised.
                self.file_languages
                    .try_lock()
                    .ok()
                    .and_then(|m| m.get(&absolute_file).cloned())
            })
            .unwrap_or_else(|| guess_language(&absolute_file));

        // ── Settings / token ─────────────────────────────────────────────────
        let settings = self.settings.load_full();

        let token = match &settings.token {
            Some(t) if !t.is_empty() => t.clone(),
            _ => {
                self.log(MessageType::WARNING,
                    "CodeTime: no token – set CODETIME_TOKEN, add to lsp initialization_options, or write to ~/.config/codetime/token").await;
                return;
            }
        };

        // ── Build payload ────────────────────────────────────────────────────
        let root = self.project_root.load_full().as_ref().clone();
        // Use override from .zed/settings.json if set, otherwise fall back to
        // the folder name. Mirror VS Code by appending " (Workspace)".
        let base_name = settings
            .project_name_override
            .clone()
            .unwrap_or_else(|| self.project_name.load_full().as_ref().clone());
        let project = format!("{base_name}");
        let rel = relative_path(&absolute_file, &root);
        let origin = git_origin(&root);
        let branch = git_branch(&root);
        let (platform, platform_arch) = platform_info();
        let op_type = operation_type(event_type).to_string();
        let event_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        self.log(
            MessageType::LOG,
            format!("[git] origin={:?}  branch={:?}", origin, branch),
        )
        .await;

        let payload = EventPayload {
            project,
            language: lang,
            relative_file: rel.clone(),
            absolute_file,
            editor: "Zed".to_string(),
            platform,
            event_time,
            event_type: event_type.to_string(),
            platform_arch,
            git_origin: origin,
            git_branch: branch,
            operation_type: op_type,
        };

        // ── Log full payload ─────────────────────────────────────────────────
        let payload_json = serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|e| format!("<serialisation error: {e}>"));
        self.log(
            MessageType::LOG,
            format!(
                "[http] POST {}/v3/users/event-log\n{payload_json}",
                settings.server_entrypoint
            ),
        )
        .await;

        // ── Send ─────────────────────────────────────────────────────────────
        let url_str = format!("{}/v3/users/event-log", settings.server_entrypoint);

        match self
            .http_client
            .post(&url_str)
            .bearer_auth(&token)
            .header("User-Agent", "CodeTime Client/Zed")
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let body = resp
                    .text()
                    .await
                    .unwrap_or_else(|e| format!("<body read error: {e}>"));

                if status.is_success() {
                    self.log(MessageType::LOG, format!("[http] {status} OK  body={body}"))
                        .await;
                } else if status.as_u16() == 401 {
                    self.log(
                        MessageType::ERROR,
                        format!("[http] {status} Unauthorized – check your token. body={body}"),
                    )
                    .await;
                } else {
                    self.log(
                        MessageType::WARNING,
                        format!("[http] {status}  body={body}"),
                    )
                    .await;
                }
            }
            Err(e) => {
                self.log(MessageType::ERROR, format!("[http] request failed: {e}"))
                    .await;
            }
        }
    }
}

// ── LSP impl ──────────────────────────────────────────────────────────────────

#[tower_lsp::async_trait]
impl LanguageServer for CodetimeServer {
    async fn initialize(&self, params: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        // ── Apply initialization_options ──────────────────────────────────────
        if let Some(opts) = params.initialization_options {
            let mut s = (**self.settings.load()).clone();

            if let Some(token) = opts.get("token").and_then(Value::as_str) {
                if !token.is_empty() {
                    s.token = Some(token.to_string());
                    s.token_source = "lsp initialization_options";
                }
            }
            if let Some(ep) = opts.get("serverEntrypoint").and_then(Value::as_str) {
                if !ep.is_empty() {
                    s.server_entrypoint = ep.trim_end_matches('/').to_string();
                }
            }
            if let Some(name) = opts.get("projectName").and_then(Value::as_str) {
                if !name.is_empty() {
                    s.project_name_override = Some(name.to_string());
                }
            }
            self.settings.swap(Arc::new(s));
        }

        // ── Resolve project ───────────────────────────────────────────────────
        let root: Option<String> = params
            .workspace_folders
            .as_deref()
            .and_then(|f| f.first())
            .map(|f| url_to_path(&f.uri))
            .or_else(|| params.root_uri.as_ref().map(url_to_path));

        if let Some(root) = root {
            let name = PathBuf::from(&root)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            self.project_root.swap(Arc::new(root.clone()));
            self.project_name.swap(Arc::new(name.clone()));
            self.log(
                MessageType::LOG,
                format!("[init] project={name:?}  root={root:?}"),
            )
            .await;
        }

        // ── Log settings summary (token masked) ───────────────────────────────
        let s = self.settings.load();
        self.log(
            MessageType::LOG,
            format!(
                "[init] server={:?}  token_source={:?}  token={}  project_name_override={:?}",
                s.server_entrypoint,
                s.token_source,
                s.token
                    .as_deref()
                    .map(mask_token)
                    .unwrap_or_else(|| "<none>".into()),
                s.project_name_override,
            ),
        )
        .await;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: env!("CARGO_PKG_NAME").to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.log(
            MessageType::INFO,
            format!("CodeTime LSP v{} ready", env!("CARGO_PKG_VERSION")),
        )
        .await;

        let s = self.settings.load();
        if s.token.is_none() {
            self.log(
                MessageType::WARNING,
                "CodeTime: no token – events will not be sent. \
                 Set via lsp.codetime.initialization_options, CODETIME_TOKEN env var, \
                 or ~/.config/codetime/token",
            )
            .await;
        } else {
            self.log(
                MessageType::INFO,
                format!("CodeTime: token loaded from {}", s.token_source),
            )
            .await;
        }

        // ── Fetch today's duration immediately, then every 60 s ────────────────
        // Clone the fields the background task needs. Because `settings` is
        // Arc<ArcSwap<>> it always reflects the latest token / server config.
        let lsp = self.lsp_client.clone();
        let http = self.http_client.clone();
        let setts = Arc::clone(&self.settings);

        tokio::spawn(async move {
            // Helper that borrows the cloned handles – avoids repeating the
            // fetch logic inline.
            let fetch = |settings: Arc<Settings>| {
                let http = http.clone();
                let lsp = lsp.clone();
                async move {
                    let token = match &settings.token {
                        Some(t) if !t.is_empty() => t.clone(),
                        _ => return,
                    };

                    let today_mins = minutes_since_midnight();
                    let url = format!(
                        "{}/v3/users/self/minutes?minutes={today_mins}",
                        settings.server_entrypoint
                    );

                    match http
                        .get(&url)
                        .bearer_auth(&token)
                        .header("User-Agent", "CodeTime Client/Zed")
                        .send()
                        .await
                    {
                        Ok(resp) if resp.status().is_success() => {
                            if let Ok(body) = resp.json::<serde_json::Value>().await {
                                if let Some(mins) = body.get("minutes").and_then(|v| v.as_u64()) {
                                    lsp.log_message(
                                        MessageType::INFO,
                                        format!(
                                            "CodeTime today: {}  ({mins} min)",
                                            format_duration(mins)
                                        ),
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(resp) if resp.status().as_u16() == 401 => {
                            lsp.log_message(MessageType::WARNING, "[duration] 401 – token invalid")
                                .await;
                        }
                        Ok(resp) => {
                            lsp.log_message(
                                MessageType::WARNING,
                                format!("[duration] API returned {}", resp.status()),
                            )
                            .await;
                        }
                        Err(e) => {
                            lsp.log_message(
                                MessageType::WARNING,
                                format!("[duration] request failed: {e}"),
                            )
                            .await;
                        }
                    }
                }
            };

            // Run immediately on start-up…
            fetch(setts.load_full()).await;

            // …then every 60 seconds.
            let mut interval = time::interval(time::Duration::from_secs(60));
            interval.tick().await; // consume the first (immediate) tick
            loop {
                interval.tick().await;
                fetch(setts.load_full()).await;
            }
        });
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        self.log(MessageType::INFO, "CodeTime LSP shutting down")
            .await;
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        let raw_lang = &params.text_document.language_id;
        let lang = normalize_language(raw_lang);

        self.log(
            MessageType::LOG,
            format!("[did_open] file={path:?}  lang_raw={raw_lang:?}  lang={lang:?}"),
        )
        .await;

        // Store the already-normalised ID so all subsequent lookups are consistent.
        self.file_languages.lock().await.insert(path, lang.clone());
        self.handle_event(&params.text_document.uri, Some(lang), "activateFileChanged")
            .await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        let has_new_line = params
            .content_changes
            .first()
            .map(|c| c.text.contains('\n') || c.text.contains('\r'))
            .unwrap_or(false);
        let event_type = if has_new_line {
            "fileAddedLine"
        } else {
            "fileEdited"
        };

        self.log(
            MessageType::LOG,
            format!(
                "[did_change] file={path:?}  event={event_type}  changes={}",
                params.content_changes.len()
            ),
        )
        .await;

        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(&params.text_document.uri, lang, event_type)
            .await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        self.log(MessageType::LOG, format!("[did_save] file={path:?}"))
            .await;

        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(&params.text_document.uri, lang, "fileSaved")
            .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        self.log(MessageType::LOG, format!("[did_close] file={path:?}"))
            .await;
        self.file_languages.lock().await.remove(&path);
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let settings = Settings::new(args.server);

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(|lsp_client| {
        Arc::new(CodetimeServer {
            lsp_client,
            http_client: Client::new(),
            settings: Arc::new(ArcSwap::from_pointee(settings)),
            current_file: Mutex::new(CurrentFile {
                uri: String::new(),
                timestamp: Local::now(),
            }),
            file_languages: Mutex::new(HashMap::new()),
            project_root: ArcSwap::from_pointee(String::new()),
            project_name: ArcSwap::from_pointee(String::new()),
        })
    });

    Server::new(stdin, stdout, socket).serve(service).await;
}
