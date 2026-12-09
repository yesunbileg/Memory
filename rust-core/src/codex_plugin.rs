//! Codex plugin dispatch & hooks settings validator (Phase 4).
//!
//! Replaces `plugins/ai-memory/scripts/run.py` with pure-Rust validation of
//! `~/.config/ai-memory/hooks.json` and safe `Command` argument construction.
//! Both Codex manifests invoke the installed `memory-rust-native-discovery`
//! executable on the host PATH with `--codex-plugin-dispatch <mode>`.
//! Installation must expose that native executable on the Codex host PATH;
//! the configured absolute CLI and archive paths remain in the HOME settings.
//! The legacy Python launcher is retained only as a thin compatibility
//! adapter and parity oracle for older installations, not a manifest target.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const HOOKS_SCHEMA: &str = "ai-memory-hooks-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexPluginError {
    InvalidSettings(&'static str),
    InvalidRuntimePath(&'static str),
    InvalidInvocation(&'static str),
}

impl std::fmt::Display for CodexPluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSettings(msg) => write!(f, "invalid settings: {msg}"),
            Self::InvalidRuntimePath(msg) => write!(f, "invalid runtime paths: {msg}"),
            Self::InvalidInvocation(msg) => write!(f, "invalid invocation: {msg}"),
        }
    }
}

impl std::error::Error for CodexPluginError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HooksSettings {
    pub schema: String,
    pub cli: PathBuf,
    pub db: PathBuf,
    #[serde(default)]
    pub account: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginMode {
    Codex,
    Mcp,
}

impl PluginMode {
    pub fn parse(raw: &str) -> Result<Self, CodexPluginError> {
        match raw {
            "codex" => Ok(Self::Codex),
            "mcp" => Ok(Self::Mcp),
            _ => Err(CodexPluginError::InvalidInvocation("unsupported mode")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPlan {
    pub cli: PathBuf,
    pub args: Vec<String>,
}

// Match pathlib's lexical POSIX path rendering; never resolve symlinks
// or collapse parent components (which could change the selected file).
fn runtime_path(value: Option<&serde_json::Value>) -> Result<PathBuf, CodexPluginError> {
    let raw = value
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.contains('\0'))
        .ok_or(CodexPluginError::InvalidRuntimePath("invalid path"))?;
    #[cfg(unix)]
    {
        let prefix = if raw.starts_with("//") && !raw.starts_with("///") {
            "//"
        } else if raw.starts_with('/') {
            "/"
        } else {
            ""
        };
        let tail = raw
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect::<Vec<_>>()
            .join("/");
        Ok(PathBuf::from(format!("{prefix}{tail}")))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(raw).components().collect())
    }
}

/// Parse and validate `hooks.json` and build the exact CLI invocation arguments
/// matching `plugins/ai-memory/scripts/run.py`.
pub fn build_dispatch_plan(
    settings_json: &str,
    mode: PluginMode,
    db_exists: impl Fn(&Path) -> bool,
) -> Result<DispatchPlan, CodexPluginError> {
    let settings: serde_json::Value = serde_json::from_str(settings_json)
        .map_err(|_| CodexPluginError::InvalidSettings("malformed hooks.json"))?;

    if settings.get("schema").and_then(serde_json::Value::as_str) != Some(HOOKS_SCHEMA) {
        return Err(CodexPluginError::InvalidSettings("schema mismatch"));
    }
    let cli = runtime_path(settings.get("cli"))?;
    let db = runtime_path(settings.get("db"))?;
    if !cli.is_absolute() || !db.is_absolute() {
        return Err(CodexPluginError::InvalidRuntimePath(
            "paths must be absolute",
        ));
    }
    if !db_exists(&db) {
        return Err(CodexPluginError::InvalidRuntimePath(
            "db file does not exist",
        ));
    }

    let mut args = vec!["--db".to_string(), db.to_string_lossy().into_owned()];

    match mode {
        PluginMode::Codex => {
            // MCP never reads account; Codex forwards even an empty string
            // verbatim, but execv cannot accept an embedded NUL.
            let account = settings
                .get("account")
                .and_then(serde_json::Value::as_str)
                .filter(|a| !a.contains('\0'))
                .ok_or(CodexPluginError::InvalidSettings(
                    "invalid account for codex mode",
                ))?
                .to_owned();
            args.push("hook".to_string());
            args.push("codex".to_string());
            args.push("--account".to_string());
            args.push(account);
        }
        PluginMode::Mcp => {
            args.push("mcp".to_string());
        }
    }

    Ok(DispatchPlan { cli, args })
}

/// The Python launcher deliberately uses HOME rather than XDG_CONFIG_HOME.
pub const START_FAILURE_MESSAGE: &str =
    "AI Memory could not start. Check config/install_hooks.py settings and paths.";

pub fn load_dispatch_plan(home: &Path, mode: PluginMode) -> Result<DispatchPlan, CodexPluginError> {
    if !home.is_absolute() {
        return Err(CodexPluginError::InvalidRuntimePath(
            "home must be absolute",
        ));
    }
    let settings = std::fs::read_to_string(home.join(".config/ai-memory/hooks.json"))
        .map_err(|_| CodexPluginError::InvalidSettings("could not read hooks.json"))?;
    build_dispatch_plan(&settings, mode, Path::is_file)
}

/// On Unix replace the launcher, keeping stdin/stdout/stderr inherited.
#[cfg(unix)]
pub fn exec_dispatch_plan(
    plan: &DispatchPlan,
) -> Result<std::convert::Infallible, CodexPluginError> {
    use std::os::unix::process::CommandExt as _;
    let _error = std::process::Command::new(&plan.cli)
        .args(&plan.args)
        .exec();
    Err(CodexPluginError::InvalidInvocation(
        "could not exec configured CLI",
    ))
}

/// Dispatch using the same HOME-based settings and inherited process streams
/// as the Python plugin launcher. Failure must not write protocol stdout.
#[cfg(unix)]
pub fn dispatch_from_environment(
    mode: Option<&str>,
) -> Result<std::convert::Infallible, CodexPluginError> {
    let mode = PluginMode::parse(mode.ok_or(CodexPluginError::InvalidInvocation("missing mode"))?)?;
    let home =
        std::env::home_dir().ok_or(CodexPluginError::InvalidRuntimePath("home unavailable"))?;
    let plan = load_dispatch_plan(&home, mode)?;
    exec_dispatch_plan(&plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_codex_and_mcp_plans() {
        let json = r#"{
            "schema": "ai-memory-hooks-v1",
            "cli": "/usr/local/bin/ai-memory",
            "db": "/var/lib/ai-memory/archive.sqlite",
            "account": "work"
        }"#;
        let codex = build_dispatch_plan(json, PluginMode::Codex, |_| true).expect("codex plan");
        assert_eq!(codex.cli, PathBuf::from("/usr/local/bin/ai-memory"));
        assert_eq!(
            codex.args,
            vec![
                "--db",
                "/var/lib/ai-memory/archive.sqlite",
                "hook",
                "codex",
                "--account",
                "work"
            ]
        );

        let mcp = build_dispatch_plan(json, PluginMode::Mcp, |_| true).expect("mcp plan");
        assert_eq!(
            mcp.args,
            vec!["--db", "/var/lib/ai-memory/archive.sqlite", "mcp"]
        );
    }

    #[test]
    fn rejects_relative_paths_and_bad_schema() {
        let bad_schema = r#"{"schema":"v0","cli":"/bin/a","db":"/tmp/b"}"#;
        assert!(matches!(
            build_dispatch_plan(bad_schema, PluginMode::Mcp, |_| true),
            Err(CodexPluginError::InvalidSettings(_))
        ));

        let rel_db = r#"{"schema":"ai-memory-hooks-v1","cli":"/bin/a","db":"relative.db"}"#;
        assert!(matches!(
            build_dispatch_plan(rel_db, PluginMode::Mcp, |_| true),
            Err(CodexPluginError::InvalidRuntimePath(_))
        ));
    }
}
