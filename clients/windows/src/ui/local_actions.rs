//! Allowlisted local shortcut actions (`@ff <id>` and registered voice triggers),
//! 100% OS-neutral and fail-closed.
//!
//! Security model:
//! - Only actions explicitly registered by the user in `local_actions.json` can run.
//! - Arguments are strictly fixed literals from the allowlist; untrusted model or
//!   voice text is NEVER interpolated into command arguments or shell strings.
//! - Shell interpreters (`cmd`, `powershell`, `pwsh`, `sh`, `bash`, `wscript`, etc.)
//!   always require explicit user confirmation (`effective_confirm() == true`),
//!   even if the JSON entry sets `confirm: false`.
//! - Execution is bounded by `timeout_ms` (500..=30_000 ms), output is capped and
//!   secret-redacted before returning to the UI or brain context.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const MAX_ACTIONS: usize = 64;
pub const MAX_ARGS: usize = 32;
pub const MAX_OUTPUT_CHARS: usize = 2_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const MIN_TIMEOUT_MS: u64 = 500;
pub const MAX_TIMEOUT_MS: u64 = 30_000;

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAction {
    /// Short stable identifier (`[a-z0-9_-]{1,40}`), invoked via `@ff <id>`.
    pub id: String,
    /// Human-readable label shown in Settings and confirmation dialogs.
    pub label: String,
    /// Exact phrase triggers (Chinese or English) that match full user utterances.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Executable name or absolute path (invoked directly via `Command::new`, never a shell).
    pub program: String,
    /// Fixed literal arguments (never interpolated from user/model input).
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional working directory.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Ask for user confirmation before running (defaults true; forced true for shells).
    #[serde(default = "default_true")]
    pub confirm: bool,
    /// Hard execution timeout in milliseconds (500..=30_000).
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

impl LocalAction {
    /// True when `program` is a command shell or script host that can execute
    /// arbitrary subcommands; such entries always force `confirm == true`.
    pub fn is_shell_program(&self) -> bool {
        is_shell_executable(&self.program)
    }

    /// Authoritative confirmation requirement (fail-closed for shells).
    pub fn effective_confirm(&self) -> bool {
        self.confirm || self.is_shell_program()
    }

    pub fn clamped_timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty() || id.len() > 40 {
            return Err("action id must be 1..=40 characters".into());
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            return Err(format!(
                "action id '{id}' may only contain lowercase letters, digits, '-' and '_'"
            ));
        }
        if self.label.trim().is_empty() {
            return Err(format!("action '{id}' needs a non-empty label"));
        }
        let prog = self.program.trim();
        if prog.is_empty() || prog.contains('\0') || prog.contains('\n') || prog.contains('\r') {
            return Err(format!("action '{id}' has an invalid program path"));
        }
        if self.args.len() > MAX_ARGS {
            return Err(format!("action '{id}' exceeds {MAX_ARGS} arguments"));
        }
        if self.args.iter().any(|a| a.contains('\0')) {
            return Err(format!("action '{id}' contains NUL byte in arguments"));
        }
        if let Some(ref cwd) = self.cwd
            && (cwd.contains('\0') || cwd.contains('\n') || cwd.contains('\r'))
        {
            return Err(format!("action '{id}' has an invalid working directory"));
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.id = self.id.trim().to_ascii_lowercase();
        self.label = self.label.trim().to_string();
        self.program = self.program.trim().to_string();
        self.triggers = self
            .triggers
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .take(16)
            .collect();
        self.args.truncate(MAX_ARGS);
        self.cwd = self.cwd.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
        self.timeout_ms = self.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        if self.is_shell_program() {
            self.confirm = true;
        }
        self
    }
}

pub fn is_shell_executable(program: &str) -> bool {
    let trimmed = program.trim().trim_matches(|c: char| matches!(c, '"' | '\'')).trim();
    if trimmed.is_empty() {
        return false;
    }
    let last_seg = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    // Strip NTFS Alternate Data Streams (`cmd.exe::$DATA`) and Windows trailing
    // dots/spaces (`cmd.exe.`) that Win32 path normalization ignores.
    let no_ads = last_seg.split(':').next().unwrap_or(last_seg);
    let base = no_ads
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_ascii_lowercase();
    if base.is_empty() {
        return false;
    }
    // Script, package, and installer file extensions always require explicit confirmation.
    if [
        ".bat",
        ".cmd",
        ".ps1",
        ".psm1",
        ".psd1",
        ".vbs",
        ".vbe",
        ".js",
        ".jse",
        ".mjs",
        ".cjs",
        ".ts",
        ".mts",
        ".wsf",
        ".hta",
        ".py",
        ".pyw",
        ".rb",
        ".pl",
        ".php",
        ".sh",
        ".command",
        ".msi",
        ".msp",
        ".msix",
        ".appx",
        ".msc",
        ".cpl",
        ".inf",
        ".reg",
        ".jar",
        ".jnlp",
        ".lnk",
        ".url",
        ".pif",
        ".scr",
        ".com",
        ".appref-ms",
    ]
    .iter()
    .any(|ext| base.ends_with(ext))
    {
        return true;
    }
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    if stem.starts_with("python3.") || stem.starts_with("pythonw3.") {
        return true;
    }
    matches!(
        stem,
        // Shells & script hosts
        "cmd"
            | "powershell"
            | "powershell_ise"
            | "pwsh"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "csh"
            | "tcsh"
            | "nu"
            | "nushell"
            | "wsl"
            | "wscript"
            | "cscript"
            | "mshta"
            | "scriptrunner"
            | "presentationhost"
            // Windows LOLBins & system administration utilities (M4)
            | "rundll32"
            | "regsvr32"
            | "msiexec"
            | "certutil"
            | "bitsadmin"
            | "schtasks"
            | "at"
            | "wmic"
            | "forfiles"
            | "pcalua"
            | "conhost"
            | "wt"
            | "reg"
            | "sc"
            | "net"
            | "net1"
            | "diskpart"
            | "bcdedit"
            | "takeown"
            | "icacls"
            | "cacls"
            | "attrib"
            | "robocopy"
            | "xcopy"
            | "cmdkey"
            | "cmstp"
            | "installutil"
            | "msbuild"
            | "hh"
            | "odbcconf"
            | "mavinject"
            | "verclsid"
            | "control"
            | "vssadmin"
            | "wbadmin"
            | "wevtutil"
            | "pnputil"
            | "dism"
            | "fsutil"
            | "taskkill"
            | "shutdown"
            | "format"
            | "esentutl"
            | "expand"
            | "extrac32"
            | "makecab"
            // Network & remote execution tools
            | "ssh"
            | "scp"
            | "sftp"
            | "curl"
            | "wget"
            | "tar"
            | "ftp"
            | "tftp"
            // Language runtimes, interpreters & package managers capable of arbitrary code execution
            | "python"
            | "python3"
            | "pythonw"
            | "py"
            | "node"
            | "deno"
            | "bun"
            | "ruby"
            | "perl"
            | "php"
            | "lua"
            | "rscript"
            | "java"
            | "javaw"
            | "dotnet"
            | "go"
            | "cargo"
            | "git"
            | "npm"
            | "npx"
            | "pnpm"
            | "yarn"
            | "pip"
            | "pip3"
            | "uv"
            | "uvx"
            | "winget"
            | "choco"
            | "scoop"
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalActionStore {
    #[serde(default)]
    pub actions: Vec<LocalAction>,
}

/// Result of matching a user prompt or voice transcript against registered actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionMatch<'a> {
    /// Matched a registered allowlisted action.
    Matched(&'a LocalAction),
    /// User typed `@ff <unknown>` so we should tell them clearly instead of sending to the VLM.
    UnknownExplicit(String),
    /// Normal task prompt — hand off to the brain planner as usual.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalActionOutcome {
    pub id: String,
    pub label: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub summary: String,
    pub output: String,
}

fn normalize_phrase(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

impl LocalActionStore {
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join("local_actions.json")
    }

    /// Load from disk, silently dropping malformed entries so a bad edit never crashes the UI.
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(parsed) = serde_json::from_str::<LocalActionStore>(&raw) else {
            return Self::default();
        };
        let mut out = Vec::new();
        for item in parsed.actions.into_iter().take(MAX_ACTIONS) {
            let clean = item.sanitized();
            if clean.validate().is_ok() && !out.iter().any(|a: &LocalAction| a.id == clean.id) {
                out.push(clean);
            }
        }
        Self { actions: out }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("local actions dir: {e}"))?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| format!("local actions json: {e}"))?;
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, body).map_err(|e| format!("local actions write: {e}"))?;
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("local actions commit: {e}")
            })?;
        }
        Ok(())
    }

    pub fn upsert(&mut self, action: LocalAction) -> Result<(), String> {
        let clean = action.sanitized();
        clean.validate()?;
        if let Some(slot) = self.actions.iter_mut().find(|a| a.id == clean.id) {
            *slot = clean;
            return Ok(());
        }
        if self.actions.len() >= MAX_ACTIONS {
            return Err(format!("maximum of {MAX_ACTIONS} local actions reached"));
        }
        self.actions.push(clean);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.actions.len();
        self.actions.retain(|a| !a.id.eq_ignore_ascii_case(id.trim()));
        self.actions.len() != before
    }

    /// Match either explicit `@ff <id|label>` syntax or an exact registered voice trigger.
    pub fn match_input(&self, raw: &str) -> ActionMatch<'_> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ActionMatch::None;
        }
        if let Some(rest) = trimmed
            .strip_prefix("@ff")
            .or_else(|| trimmed.strip_prefix("@FF"))
            .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        {
            let target = rest.trim();
            if target.is_empty() {
                return ActionMatch::UnknownExplicit(String::new());
            }
            let target_norm = normalize_phrase(target);
            if let Some(act) = self.actions.iter().find(|a| {
                a.id.eq_ignore_ascii_case(target)
                    || a.label.eq_ignore_ascii_case(target)
                    || (!target_norm.is_empty() && normalize_phrase(&a.label) == target_norm)
                    || a.triggers
                        .iter()
                        .any(|t| !target_norm.is_empty() && normalize_phrase(t) == target_norm)
            }) {
                return ActionMatch::Matched(act);
            }
            return ActionMatch::UnknownExplicit(target.to_string());
        }

        let norm = normalize_phrase(trimmed);
        if norm.is_empty() {
            return ActionMatch::None;
        }
        for act in &self.actions {
            if act.triggers.iter().any(|t| normalize_phrase(t) == norm) {
                return ActionMatch::Matched(act);
            }
        }
        ActionMatch::None
    }

    /// Built-in example actions users can inspect or add with one click (not enabled by default).
    pub fn starter_templates() -> Vec<LocalAction> {
        vec![
            LocalAction {
                id: "open-downloads".into(),
                label: "Open Downloads folder".into(),
                triggers: vec!["打开下载目录".into(), "open downloads".into()],
                program: "explorer.exe".into(),
                args: vec!["shell:Downloads".into()],
                cwd: None,
                confirm: true,
                timeout_ms: 4_000,
            },
            LocalAction {
                id: "open-notepad".into(),
                label: "Launch Notepad".into(),
                triggers: vec!["快捷打开记事本".into(), "quick notepad".into()],
                program: "notepad.exe".into(),
                args: Vec::new(),
                cwd: None,
                confirm: true,
                timeout_ms: 4_000,
            },
            LocalAction {
                id: "open-calc".into(),
                label: "Launch Calculator".into(),
                triggers: vec!["快捷打开计算器".into(), "quick calculator".into()],
                program: "calc.exe".into(),
                args: Vec::new(),
                cwd: None,
                confirm: true,
                timeout_ms: 4_000,
            },
        ]
    }
}

/// Redact obvious API keys / Bearer tokens from command output before displaying or logging.
pub fn redact_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_OUTPUT_CHARS));
    for line in raw.lines() {
        let mut cleaned = String::with_capacity(line.len());
        let mut next_is_bearer_secret = false;
        for word in line.split_inclusive(char::is_whitespace) {
            let trimmed = word.trim();
            let suffix = &word[trimmed.len()..];
            let redact = (next_is_bearer_secret && trimmed.len() >= 8) || looks_like_secret_token(trimmed);
            next_is_bearer_secret = trimmed
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'))
                .eq_ignore_ascii_case("bearer");
            if redact {
                cleaned.push_str("[REDACTED]");
                cleaned.push_str(suffix);
            } else {
                cleaned.push_str(word);
            }
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&cleaned);
        if out.chars().count() >= MAX_OUTPUT_CHARS {
            break;
        }
    }
    if out.chars().count() > MAX_OUTPUT_CHARS {
        let truncated: String = out.chars().take(MAX_OUTPUT_CHARS).collect();
        format!("{truncated}\u{2026}")
    } else {
        out
    }
}

fn looks_like_secret_token(token: &str) -> bool {
    let t = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'));
    if t.len() < 16 {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "AIza",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "eyJ",
    ];
    if PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    if let Some((_, val)) = t.split_once('=') {
        let low_key = t[..t.len() - val.len()].to_ascii_lowercase();
        if (low_key.contains("key")
            || low_key.contains("token")
            || low_key.contains("secret")
            || low_key.contains("password"))
            && val.len() >= 8
        {
            return true;
        }
    }
    false
}

/// Run a validated allowlisted action with bounded timeout and redacted output capture.
pub fn execute_action(action: &LocalAction) -> LocalActionOutcome {
    if let Err(e) = action.validate() {
        return LocalActionOutcome {
            id: action.id.clone(),
            label: action.label.clone(),
            ok: false,
            exit_code: None,
            timed_out: false,
            summary: format!("Invalid local action: {e}"),
            output: String::new(),
        };
    }

    let mut cmd = Command::new(&action.program);
    cmd.args(&action.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ref cwd) = action.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 /* CREATE_NO_WINDOW */);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return LocalActionOutcome {
                id: action.id.clone(),
                label: action.label.clone(),
                ok: false,
                exit_code: None,
                timed_out: false,
                summary: format!("Failed to start '{}': {e}", action.label),
                output: String::new(),
            };
        }
    };

    let deadline = Instant::now() + action.clamped_timeout();
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }

    let out = child.wait_with_output();
    match out {
        Ok(o) => {
            let code = o.status.code();
            let mut combined = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let err_str = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if !err_str.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&err_str);
            }
            let safe_out = redact_output(&combined);
            let ok = !timed_out && o.status.success();
            let summary = if timed_out {
                format!(
                    "Local action '{}' timed out after {} ms",
                    action.label,
                    action.clamped_timeout().as_millis()
                )
            } else if ok {
                if safe_out.is_empty() {
                    format!("Ran local action '{}'", action.label)
                } else {
                    format!("Ran '{}': {}", action.label, safe_out.lines().next().unwrap_or(""))
                }
            } else {
                format!(
                    "Local action '{}' exited with status {}",
                    action.label,
                    code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into())
                )
            };
            LocalActionOutcome {
                id: action.id.clone(),
                label: action.label.clone(),
                ok,
                exit_code: code,
                timed_out,
                summary,
                output: safe_out,
            }
        }
        Err(e) => LocalActionOutcome {
            id: action.id.clone(),
            label: action.label.clone(),
            ok: false,
            exit_code: None,
            timed_out,
            summary: format!("Local action '{}' failed: {e}", action.label),
            output: String::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_executables_force_confirmation_and_validation_rejects_bad_ids() {
        let ps = LocalAction {
            id: "clean-temp".into(),
            label: "Clean temp".into(),
            triggers: vec!["清理缓存".into()],
            program: r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into(),
            args: vec!["-NoProfile".into(), "-File".into(), "clean.ps1".into()],
            cwd: None,
            confirm: false,
            timeout_ms: 100, // clamped to MIN_TIMEOUT_MS
        };
        assert!(ps.is_shell_program());
        assert!(ps.effective_confirm());
        let clean = ps.sanitized();
        assert!(clean.confirm);
        assert_eq!(clean.timeout_ms, MIN_TIMEOUT_MS);

        let bad = LocalAction {
            id: "bad id!".into(),
            label: "x".into(),
            triggers: vec![],
            program: "notepad.exe".into(),
            args: vec![],
            cwd: None,
            confirm: false,
            timeout_ms: 4_000,
        };
        assert!(bad.validate().is_err());

        // M4: LOLBins, interpreters, and script extensions force confirmation even when confirm=false,
        // including Windows path-normalization tricks (quotes, trailing dots, NTFS ADS).
        for dangerous in [
            "rundll32.exe",
            "regsvr32",
            "msiexec.exe",
            "certutil.exe",
            "bitsadmin.exe",
            "schtasks.exe",
            "msbuild.exe",
            "cmstp.exe",
            "curl.exe",
            "git.exe",
            r"C:\Python313\python.exe",
            r"C:\Python313\python3.13.exe",
            "node.exe",
            r"C:\scripts\deploy.bat",
            r"C:\scripts\run.ps1",
            "cmd.exe.",
            "\"powershell.exe\"",
            "cmd.exe::$DATA",
        ] {
            let act = LocalAction {
                id: "danger".into(),
                label: "Danger".into(),
                triggers: vec![],
                program: dangerous.into(),
                args: vec![],
                cwd: None,
                confirm: false,
                timeout_ms: 4_000,
            };
            assert!(act.is_shell_program(), "expected high-risk program: {dangerous}");
            assert!(act.effective_confirm(), "must force confirm: {dangerous}");
            assert!(act.sanitized().confirm, "sanitized must force confirm: {dangerous}");
        }

        // Omitting `confirm` in JSON defaults to confirm=true (ask first unless explicitly trusted).
        let parsed: LocalAction =
            serde_json::from_str(r#"{"id":"open-np","label":"Notepad","program":"notepad.exe"}"#).unwrap();
        assert!(parsed.confirm && parsed.effective_confirm());
        assert!(LocalActionStore::starter_templates().iter().all(|a| a.confirm));
    }

    #[test]
    fn matches_explicit_at_ff_and_exact_voice_triggers_without_false_positives() {
        let mut store = LocalActionStore::default();
        for t in LocalActionStore::starter_templates() {
            store.upsert(t).unwrap();
        }
        assert!(matches!(
            store.match_input("@ff open-downloads"),
            ActionMatch::Matched(a) if a.id == "open-downloads"
        ));
        assert!(matches!(
            store.match_input("@FF 打开下载目录"),
            ActionMatch::Matched(a) if a.id == "open-downloads"
        ));
        assert!(matches!(
            store.match_input("打开下载目录！"),
            ActionMatch::Matched(a) if a.id == "open-downloads"
        ));
        assert!(matches!(
            store.match_input("@ff nonexistent"),
            ActionMatch::UnknownExplicit(ref s) if s == "nonexistent"
        ));
        // Partial substring inside a longer task must NOT accidentally hijack the planner.
        assert_eq!(
            store.match_input("先打开下载目录再把最新的合同发给张三"),
            ActionMatch::None
        );
    }

    #[test]
    fn redact_output_strips_api_keys_and_key_value_secrets() {
        let raw = "status=ok token=supersecret12345 key=sk-1234567890abcdef12345678 Authorization: Bearer mySecretToken999 done";
        let safe = redact_output(raw);
        assert!(!safe.contains("supersecret12345"));
        assert!(!safe.contains("sk-1234567890abcdef12345678"));
        assert!(!safe.contains("mySecretToken999"));
        assert!(safe.contains("[REDACTED]"));
        assert!(safe.contains("status=ok"));
    }

    #[test]
    fn store_persists_round_trip_and_executes_safe_binary_offline() {
        let dir = std::env::temp_dir().join(format!("freefall-local-actions-{}", std::process::id()));
        let path = LocalActionStore::file_path(&dir);
        let mut store = LocalActionStore::default();
        let (prog, args) = if cfg!(windows) {
            ("where.exe".to_string(), vec!["notepad.exe".to_string()])
        } else {
            ("/bin/echo".to_string(), vec!["hello-freefall".to_string()])
        };
        store
            .upsert(LocalAction {
                id: "ping-echo".into(),
                label: "Echo test".into(),
                triggers: vec!["测试回显".into()],
                program: prog,
                args,
                cwd: None,
                confirm: false,
                timeout_ms: 3_000,
            })
            .unwrap();
        store.save(&path).unwrap();
        let loaded = LocalActionStore::load(&path);
        assert_eq!(loaded.actions.len(), 1);
        let out = execute_action(&loaded.actions[0]);
        assert!(out.ok, "expected success: {out:?}");
        if !cfg!(windows) {
            assert_eq!(out.output, "hello-freefall");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
