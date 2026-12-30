use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

/// All state lives in one directory; `UPKEEP_HOME` overrides it (tests, portable setups).
pub fn root() -> PathBuf {
    // Tests never touch the real data directory (they used to append fake runs to the user's log).
    if cfg!(test) {
        return std::env::temp_dir().join(format!("upkeep-test-{}", std::process::id()));
    }
    match std::env::var("UPKEEP_HOME") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config/upkeep"),
    }
}

pub fn path(file: &str) -> PathBuf {
    root().join(file)
}

pub const CONFIG: &str = "config.json";
pub const HISTORY: &str = "history.jsonl";
pub const SNAPSHOT: &str = "last-scan.json";
pub const SLOW_CACHE: &str = "slow-scan.json";
/// Locked while something is being installed or undone.
pub const LOCK: &str = "run.lock";
/// Shared by app installs while they work: one can outlive an Upkeep that crashed.
pub const APPS_LOCK: &str = "apps.lock";
/// Updates of the run in progress: left behind only by a crash.
pub const JOURNAL: &str = "run.json";
pub const LOG: &str = "upkeep.log";
pub const SOURCE: &str = "source-dir";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub disabled_providers: Vec<String>,
    /// Update ids ("homebrew:node") or bare names never offered.
    pub excluded: Vec<String>,
    /// Run updates concurrently: each starts as soon as what it depends on is done, and
    /// downloads start ahead of installs. Steps sharing a tool's lock never overlap.
    pub parallel: bool,
    /// Most updates at once. 0 = automatic, from CPU cores and current load.
    pub jobs: usize,
    /// `brew update` before checking. Refreshes metadata only, installs nothing.
    pub refresh_indexes: bool,
    /// `--no-refresh`: for this run only, never saved.
    #[serde(skip)]
    pub no_refresh: bool,
    /// Read Sparkle appcasts (HTTPS) of self-updating apps.
    pub check_appcasts: bool,
    /// Per-operation timeout in seconds.
    pub command_timeout: u64,
    /// Rebuild Upkeep on launch when its sources/upstream changed.
    pub auto_self_update: bool,
    /// Remove `com.apple.quarantine` from apps Homebrew just upgraded, so macOS doesn't ask
    /// "downloaded from the internet" on first launch. Off by default: it skips that Gatekeeper check.
    pub strip_quarantine: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            disabled_providers: vec![],
            excluded: vec![],
            parallel: true,
            jobs: 0,
            refresh_indexes: true,
            no_refresh: false,
            check_appcasts: true,
            command_timeout: 1800,
            auto_self_update: true,
            strip_quarantine: false,
        }
    }
}

impl Config {
    /// Missing file -> defaults. Corrupt file -> error: never silently overwrite user settings.
    pub fn load() -> Result<Config, String> {
        let p = path(CONFIG);
        match std::fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        write_atomic(CONFIG, &serde_json::to_string_pretty(self).unwrap())
    }

    pub fn is_excluded(&self, id: &str, name: &str) -> bool {
        self.excluded.iter().any(|e| e == id || e == name)
    }

    pub fn enabled(&self, provider: &str) -> bool {
        !self.disabled_providers.iter().any(|p| p == provider)
    }
}

pub fn write_atomic(file: &str, data: &str) -> Result<(), String> {
    let dir = root();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{file}.tmp"));
    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, dir.join(file))).map_err(|e| format!("{file}: {e}"))
}

/// Persistent log of every command Upkeep runs that changes something.
pub fn log(msg: &str) {
    let _ = std::fs::create_dir_all(root());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path(LOG)) {
        // One write per line: parallel steps log at once and must not interleave mid-line.
        let _ = f.write_all(format!("{} {msg}\n", fmt_time(now())).as_bytes());
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Local time "2026-11-05 18:33".
pub fn fmt_time(secs: u64) -> String {
    if secs == 0 {
        return "never".into();
    }
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

pub fn ago(secs: u64) -> String {
    if secs == 0 {
        return "never".into();
    }
    let d = now().saturating_sub(secs);
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", d / 60),
        3600..86400 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_for_this_run_is_not_saved() {
        let json = serde_json::to_string(&Config { no_refresh: true, ..Default::default() }).unwrap();
        assert!(json.contains("\"refresh_indexes\":true") && !json.contains("no_refresh"));
        assert!(!serde_json::from_str::<Config>(&json).unwrap().no_refresh);
    }

    #[test]
    fn partial_config_keeps_defaults() {
        let c: Config = serde_json::from_str(r#"{"parallel": false, "excluded": ["homebrew:node"]}"#).unwrap();
        assert!(!c.parallel);
        assert!(c.refresh_indexes);
        assert_eq!(c.command_timeout, 1800);
        assert!(c.is_excluded("homebrew:node", "node"));
        assert!(!c.is_excluded("npm:node", "nodemon"));
    }

    #[test]
    fn corrupt_config_is_an_error() {
        assert!(serde_json::from_str::<Config>("{nope").is_err());
    }
}
