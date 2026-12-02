//! Per-pane state under `$HERDR_PLUGIN_STATE_DIR`, plus file locks.
//!
//! herdr runs every event hook on its own thread and waits for none of them, so two
//! status events for one pane can be handled at the same time. Every read-modify-write
//! of a pane's state goes through `update`, which holds a short lock.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use crate::Result;

pub const PLUGIN_ID: &str = "adhithyaragavan.verify";

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneState {
    /// Some(true/false) once you used the watch action; None follows `auto_watch`.
    #[serde(default)]
    pub watch: Option<bool>,
    #[serde(default)]
    pub last_status: Option<String>,
    /// Consecutive failed runs.
    #[serde(default)]
    pub attempts: u32,
    /// Working-tree fingerprint at the last run.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// How many turns this agent has started (each change into `working`). A check
    /// compares it before and after running, to tell whether its result is stale.
    #[serde(default)]
    pub turns: u64,
}

impl PaneState {
    pub fn watched(&self, auto_watch: bool) -> bool {
        self.watch.unwrap_or(auto_watch)
    }
}

/// What the "show last result" popup prints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastRun {
    pub pane_id: String,
    pub agent: String,
    pub dir: String,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub log: String,
    pub finished_unix: u64,
    pub outcome: String,
}

/// State for the current herdr session. Pane ids (`w1:p1`) restart in every session
/// while the plugin state dir is shared by all of them, so each session gets its own
/// folder: watching `w1:p1` in one session must not watch `w1:p1` in another.
pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("HERDR_PLUGIN_STATE_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state/herdr/plugins").join(PLUGIN_ID));
    let dir = base.join("sessions").join(safe_id(&session_name(
        std::env::var("HERDR_SESSION").ok().as_deref(),
        std::env::var("HERDR_SOCKET_PATH").ok().as_deref(),
    )));
    let _ = fs::create_dir_all(dir.join("panes"));
    let _ = fs::create_dir_all(dir.join("logs"));
    dir
}

/// `HERDR_SESSION` when herdr sets it (seen on 0.9.5), else the session named by the
/// socket path (`.../sessions/<name>/herdr.sock`), else `default`.
pub fn session_name(session: Option<&str>, socket: Option<&str>) -> String {
    if let Some(s) = session.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    socket
        .map(Path::new)
        .and_then(|p| {
            let parent = p.parent()?;
            let grand = parent.parent()?;
            (grand.file_name()? == "sessions").then(|| parent.file_name())?
        })
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "default".into())
}

pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("HERDR_PLUGIN_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home().join(".config/herdr/plugins/config").join(PLUGIN_ID)))
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Pane ids look like `w4:p5`; keep file names boring.
pub fn safe_id(pane_id: &str) -> String {
    pane_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn pane_file(dir: &Path, pane_id: &str) -> PathBuf {
    dir.join("panes").join(format!("{}.json", safe_id(pane_id)))
}

pub fn log_file(dir: &Path, pane_id: &str) -> PathBuf {
    dir.join("logs").join(format!("{}.log", safe_id(pane_id)))
}

pub fn run_lock_file(dir: &Path, pane_id: &str) -> PathBuf {
    dir.join("panes")
        .join(format!("{}.run.lock", safe_id(pane_id)))
}

pub fn load(dir: &Path, pane_id: &str) -> PaneState {
    fs::read_to_string(pane_file(dir, pane_id))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Locked read-modify-write of one pane's state. Returns the state after `f`.
pub fn update(dir: &Path, pane_id: &str, f: impl FnOnce(&mut PaneState)) -> Result<PaneState> {
    let lock_path = dir.join("panes").join(format!("{}.lock", safe_id(pane_id)));
    let _lock = Lock::acquire(&lock_path, Duration::from_secs(10), Duration::from_secs(5))
        .ok_or_else(|| format!("timed out waiting for {}", lock_path.display()))?;
    let mut st = load(dir, pane_id);
    f(&mut st);
    let json = serde_json::to_vec_pretty(&st).map_err(|e| e.to_string())?;
    write_atomic(&pane_file(dir, pane_id), &json)?;
    Ok(st)
}

pub fn save_last_run(dir: &Path, run: &LastRun) -> Result<()> {
    let json = serde_json::to_vec_pretty(run).map_err(|e| e.to_string())?;
    write_atomic(&dir.join("last.json"), &json)
}

pub fn load_last_run(dir: &Path) -> Option<LastRun> {
    serde_json::from_str(&fs::read_to_string(dir.join("last.json")).ok()?).ok()
}

/// A lock file created with O_EXCL. A lock older than `stale` is assumed to belong to
/// a crashed process and is taken over. Released on drop.
pub struct Lock(PathBuf);

impl Lock {
    pub fn try_acquire(path: &Path, stale: Duration) -> Option<Lock> {
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id());
                    return Some(Lock(path.to_path_buf()));
                }
                Err(_) => {
                    let age = fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| SystemTime::now().duration_since(t).ok());
                    match age {
                        Some(age) if age > stale => {
                            let _ = fs::remove_file(path);
                        }
                        // Vanished between the two calls: just retry.
                        None if !path.exists() => {}
                        _ => return None,
                    }
                }
            }
        }
        None
    }

    pub fn acquire(path: &Path, stale: Duration, wait: Duration) -> Option<Lock> {
        let start = std::time::Instant::now();
        loop {
            if let Some(l) = Lock::try_acquire(path, stale) {
                return Some(l);
            }
            if start.elapsed() >= wait {
                return None;
            }
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// herdr starts plugin commands with the PATH its server was launched with, which
/// may miss Homebrew, cargo and friends. Add the usual places (lowest priority).
pub fn augment_path() {
    let home = home();
    let extra = [
        home.join(".cargo/bin"),
        home.join(".local/bin"),
        home.join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut parts: Vec<PathBuf> = std::env::split_paths(&current).collect();
    for p in extra {
        if !parts.contains(&p) {
            parts.push(p);
        }
    }
    if let Ok(joined) = std::env::join_paths(parts) {
        std::env::set_var("PATH", joined);
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn safe_ids() {
        assert_eq!(safe_id("w4:p5"), "w4_p5");
        assert_eq!(safe_id("../../x"), "______x");
    }

    #[test]
    fn session_names() {
        assert_eq!(session_name(Some("verify-test"), None), "verify-test");
        let named = "/Users/x/.config/herdr/sessions/work/herdr.sock";
        assert_eq!(session_name(None, Some(named)), "work");
        assert_eq!(session_name(Some(" "), Some(named)), "work");
        assert_eq!(
            session_name(None, Some("/Users/x/.config/herdr/herdr.sock")),
            "default"
        );
        assert_eq!(session_name(None, None), "default");
    }

    #[test]
    fn update_round_trips() {
        let t = TempDir::new("state");
        fs::create_dir_all(t.path().join("panes")).unwrap();
        let st = update(t.path(), "w1:p1", |s| {
            s.last_status = Some("working".into());
            s.attempts = 2;
        })
        .unwrap();
        assert_eq!(st.attempts, 2);
        assert_eq!(load(t.path(), "w1:p1"), st);
        assert!(!st.watched(false));
        assert!(st.watched(true));
    }

    #[test]
    fn lock_is_exclusive_and_released() {
        let t = TempDir::new("lock");
        let p = t.path().join("x.lock");
        let a = Lock::try_acquire(&p, Duration::from_secs(60)).unwrap();
        assert!(Lock::try_acquire(&p, Duration::from_secs(60)).is_none());
        drop(a);
        assert!(Lock::try_acquire(&p, Duration::from_secs(60)).is_some());
    }

    #[test]
    fn stale_lock_is_taken_over() {
        let t = TempDir::new("stale");
        let p = t.path().join("x.lock");
        fs::write(&p, "123").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(Lock::try_acquire(&p, Duration::from_millis(10)).is_some());
    }
}
