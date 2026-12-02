//! Settings and check-command detection.
//!
//! Two optional TOML files, same keys, the repo file wins:
//!   1. `<plugin config dir>/config.toml`  (your defaults for every repo)
//!   2. `<repo>/.herdr-verify.toml`        (per project, can be committed)
//!
//! A repo file can say *what* to run. It can never turn watching on: only you can,
//! with the `watch` action or `auto_watch` in your own config.

use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Result;

pub const REPO_FILE: &str = ".herdr-verify.toml";

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub command: Option<String>,
    pub timeout_secs: Option<u64>,
    pub max_attempts: Option<u32>,
    pub excerpt_lines: Option<usize>,
    pub settle_ms: Option<u64>,
    pub skip_unchanged: Option<bool>,
    pub notify_on_pass: Option<bool>,
    /// Only honoured in your own config.toml, ignored in a repo file.
    pub auto_watch: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub command: Option<String>,
    pub timeout: Duration,
    /// Consecutive failed fixes before the plugin stops prompting the agent.
    pub max_attempts: u32,
    pub excerpt_lines: usize,
    /// Wait this long after a turn ends and re-check the agent is still ready,
    /// so a brief idle flicker mid-turn does not start a run.
    pub settle: Duration,
    pub skip_unchanged: bool,
    pub notify_on_pass: bool,
    pub auto_watch: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            command: None,
            timeout: Duration::from_secs(600),
            max_attempts: 3,
            excerpt_lines: 60,
            settle: Duration::from_millis(1500),
            skip_unchanged: true,
            notify_on_pass: true,
            auto_watch: false,
        }
    }
}

impl Config {
    fn apply(&mut self, f: &FileConfig, trusted: bool) {
        if let Some(c) = f
            .command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            self.command = Some(c.to_string());
        }
        if let Some(v) = f.timeout_secs {
            self.timeout = Duration::from_secs(v.max(1));
        }
        if let Some(v) = f.max_attempts {
            self.max_attempts = v;
        }
        if let Some(v) = f.excerpt_lines {
            self.excerpt_lines = v.clamp(5, 400);
        }
        if let Some(v) = f.settle_ms {
            self.settle = Duration::from_millis(v);
        }
        if let Some(v) = f.skip_unchanged {
            self.skip_unchanged = v;
        }
        if let Some(v) = f.notify_on_pass {
            self.notify_on_pass = v;
        }
        if trusted {
            if let Some(v) = f.auto_watch {
                self.auto_watch = v;
            }
        }
    }
}

fn read_file(path: &Path) -> Result<Option<FileConfig>> {
    match fs::read_to_string(path) {
        Ok(s) => toml::from_str(&s)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Your own config.toml only (used before we know which repo is involved).
pub fn load_global(config_dir: Option<&Path>) -> Result<Config> {
    let mut cfg = Config::default();
    if let Some(dir) = config_dir {
        if let Some(f) = read_file(&dir.join("config.toml"))? {
            cfg.apply(&f, true);
        }
    }
    Ok(cfg)
}

pub fn load(config_dir: Option<&Path>, project: &Project) -> Result<Config> {
    let mut cfg = load_global(config_dir)?;
    if let Some(path) = &project.repo_config {
        if let Some(f) = read_file(path)? {
            cfg.apply(&f, false);
        }
    }
    Ok(cfg)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// Where the check command runs.
    pub root: PathBuf,
    pub repo_config: Option<PathBuf>,
}

/// Walk up from the agent's cwd, never past the git top level:
/// the nearest `.herdr-verify.toml` wins, otherwise the nearest directory with a
/// recognised project file, otherwise the git root, otherwise the cwd itself.
pub fn find_project(cwd: &Path) -> Project {
    let mut first_manifest: Option<PathBuf> = None;
    let mut git_root: Option<PathBuf> = None;
    for dir in cwd.ancestors() {
        let cfg = dir.join(REPO_FILE);
        if cfg.is_file() {
            return Project {
                root: dir.to_path_buf(),
                repo_config: Some(cfg),
            };
        }
        if first_manifest.is_none() && detect(dir).is_some() {
            first_manifest = Some(dir.to_path_buf());
        }
        if dir.join(".git").exists() {
            git_root = Some(dir.to_path_buf());
            break;
        }
    }
    let root = first_manifest
        .or(git_root)
        .unwrap_or_else(|| cwd.to_path_buf());
    Project {
        root,
        repo_config: None,
    }
}

/// Guess the check command from the files in `dir`. Returns None when nothing
/// is recognised, so the plugin asks for a `.herdr-verify.toml` instead of guessing wildly.
pub fn detect(dir: &Path) -> Option<String> {
    let has = |name: &str| dir.join(name).is_file();
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();

    for justfile in ["justfile", "Justfile", ".justfile"] {
        if has(justfile) {
            let text = read(justfile);
            for recipe in ["ci", "check", "test"] {
                if has_recipe(&text, recipe) {
                    return Some(format!("just {recipe}"));
                }
            }
        }
    }
    if has("Cargo.toml") {
        return Some("cargo test".into());
    }
    if has("package.json") {
        if let Some(cmd) = node_test(&read("package.json"), dir) {
            return Some(cmd);
        }
    }
    if has("go.mod") {
        return Some("go test ./...".into());
    }
    if has("pytest.ini") || has("conftest.py") || read("pyproject.toml").contains("[tool.pytest") {
        return Some(if has("uv.lock") {
            "uv run pytest -q".into()
        } else {
            "pytest -q".into()
        });
    }
    if has("Makefile") && has_recipe(&read("Makefile"), "test") {
        return Some("make test".into());
    }
    None
}

/// A justfile / Makefile recipe header: `name:` or `name arg:` at column 0.
fn has_recipe(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.strip_prefix(name) else {
            return false;
        };
        // `name:` but not `name:=` (a just variable), or `name args...:`
        (rest.starts_with(':') && !rest.starts_with(":="))
            || (rest.starts_with(' ') && rest.contains(':') && !rest.contains(":="))
    })
}

fn node_test(package_json: &str, dir: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(package_json).ok()?;
    let script = v.pointer("/scripts/test")?.as_str()?;
    if script.contains("no test specified") {
        return None;
    }
    let pm = if dir.join("pnpm-lock.yaml").is_file() {
        "pnpm test"
    } else if dir.join("yarn.lock").is_file() {
        "yarn test"
    } else if dir.join("bun.lock").is_file() || dir.join("bun.lockb").is_file() {
        "bun run test"
    } else {
        "npm test"
    };
    Some(pm.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn detects_common_projects() {
        let t = TempDir::new("detect");
        assert_eq!(detect(t.path()), None);

        t.write("Cargo.toml", "[package]\nname='x'");
        assert_eq!(detect(t.path()).as_deref(), Some("cargo test"));

        t.write("justfile", "set shell := ['bash']\nci:\n    cargo clippy\n");
        assert_eq!(detect(t.path()).as_deref(), Some("just ci"));
    }

    #[test]
    fn node_needs_a_real_test_script() {
        let t = TempDir::new("node");
        t.write(
            "package.json",
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        );
        assert_eq!(detect(t.path()), None);
        t.write("package.json", r#"{"scripts":{"test":"vitest run"}}"#);
        assert_eq!(detect(t.path()).as_deref(), Some("npm test"));
        t.write("pnpm-lock.yaml", "");
        assert_eq!(detect(t.path()).as_deref(), Some("pnpm test"));
    }

    #[test]
    fn recipe_matching() {
        assert!(has_recipe("test:\n\tgo test", "test"));
        assert!(has_recipe("test *ARGS:\n  x", "test"));
        assert!(!has_recipe("test := 'x'", "test"));
        assert!(!has_recipe("tests:\n", "test"));
        assert!(!has_recipe("  test:\n", "test"));
    }

    #[test]
    fn repo_file_wins_and_cannot_enable_watching() {
        let t = TempDir::new("cfg");
        let global = t.path().join("global");
        fs::create_dir_all(&global).unwrap();
        fs::write(
            global.join("config.toml"),
            "max_attempts = 5\nnotify_on_pass = false\n",
        )
        .unwrap();

        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(
            repo.join(REPO_FILE),
            "command = 'just ci'\nmax_attempts = 2\nauto_watch = true\n",
        )
        .unwrap();

        let p = find_project(&repo.join("sub"));
        assert_eq!(p.root, repo);
        let cfg = load(Some(&global), &p).unwrap();
        assert_eq!(cfg.command.as_deref(), Some("just ci"));
        assert_eq!(cfg.max_attempts, 2);
        assert!(!cfg.notify_on_pass);
        assert!(
            !cfg.auto_watch,
            "a repo must not be able to turn watching on"
        );
    }

    #[test]
    fn stops_at_git_root() {
        let t = TempDir::new("gitroot");
        t.write("Cargo.toml", ""); // outside the repo: must not be picked
        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("a/b")).unwrap();
        let p = find_project(&repo.join("a/b"));
        assert_eq!(p.root, repo);
        assert_eq!(p.repo_config, None);
    }

    #[test]
    fn rejects_unknown_keys() {
        let t = TempDir::new("bad");
        t.write(REPO_FILE, "comand = 'typo'\n");
        let p = Project {
            root: t.path().into(),
            repo_config: Some(t.path().join(REPO_FILE)),
        };
        assert!(load(None, &p).unwrap_err().contains("comand"));
    }
}
