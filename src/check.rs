//! Running the check command, fingerprinting the working tree, and trimming output
//! into something worth putting in front of an agent.

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration: Duration,
}

/// The user's login shell, so the check sees the same PATH as their terminal
/// (cargo, nvm, pyenv, ...). `$SHELL -lc` works for sh, bash, zsh and fish.
fn shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

/// Runs `command` in `dir`, stdout and stderr interleaved into `log`.
/// On timeout the whole process group gets SIGTERM, then SIGKILL.
pub fn run(command: &str, dir: &Path, log: &Path, timeout: Duration) -> Result<Outcome> {
    let mut file = File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let _ = writeln!(file, "$ {command}\n# in {}\n", dir.display());
    let err_file = file.try_clone().map_err(|e| e.to_string())?;

    let start = Instant::now();
    let mut child = Command::new(shell())
        .arg("-lc")
        .arg(command)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(err_file)
        .env("HERDR_VERIFY", "1")
        // Own process group, so a timeout can stop test runners and their children.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start `{command}` in {}: {e}", dir.display()))?;

    let pgid = child.id();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            kill_group(pgid, "TERM");
            let grace = Instant::now();
            while grace.elapsed() < Duration::from_secs(3) {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                sleep(Duration::from_millis(50));
            }
            kill_group(pgid, "KILL");
            break child.wait().map_err(|e| e.to_string())?;
        }
        sleep(Duration::from_millis(100));
    };

    if timed_out {
        if let Ok(mut f) = fs::OpenOptions::new().append(true).open(log) {
            let _ = writeln!(
                f,
                "\n# herdr-verify: stopped after {}s (timeout_secs)",
                timeout.as_secs()
            );
        }
    }
    Ok(Outcome {
        passed: status.success() && !timed_out,
        exit_code: status.code(),
        timed_out,
        duration: start.elapsed(),
    })
}

fn kill_group(pgid: u32, signal: &str) {
    let _ = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg("--")
        .arg(format!("-{pgid}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A hash of the git working tree: HEAD, the status, the diff, and the size and mtime
/// of untracked files. None outside a git repo (then every finished turn is checked).
pub fn fingerprint(dir: &Path) -> Option<String> {
    let git = |args: &[&str]| -> Option<Vec<u8>> {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    git(&["rev-parse", "--is-inside-work-tree"])?;

    let mut h = DefaultHasher::new();
    git(&["rev-parse", "HEAD"]).unwrap_or_default().hash(&mut h);
    git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"]).hash(&mut h);
    git(&["diff", "--no-ext-diff", "--binary"]).hash(&mut h);
    git(&["diff", "--no-ext-diff", "--binary", "--cached"]).hash(&mut h);
    let untracked = git(&["ls-files", "--others", "--exclude-standard", "-z"]).unwrap_or_default();
    for name in untracked
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .take(5000)
    {
        name.hash(&mut h);
        if let Ok(meta) = fs::metadata(dir.join(String::from_utf8_lossy(name).as_ref())) {
            meta.len().hash(&mut h);
            meta.modified().ok().hash(&mut h);
        }
    }
    Some(format!("{:016x}", h.finish()))
}

/// Removes ANSI escape sequences and resolves carriage-return redraws
/// (progress bars) to the final text of each line.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: ESC [ params... final byte in @..~
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... BEL or ESC \
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.lines()
        .map(|line| line.rsplit('\r').find(|seg| !seg.is_empty()).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The last `lines` lines of the log, cleaned, at most `max_chars` characters.
pub fn excerpt(log: &Path, lines: usize, max_chars: usize) -> String {
    let raw = fs::read(log).unwrap_or_default();
    let text = strip_ansi(&String::from_utf8_lossy(&raw));
    let all: Vec<&str> = text.lines().collect();
    // Skip the "$ command / # in dir" header `run` writes: the prompt already names
    // the command, and the directory only costs the agent context.
    let body = if all.first().is_some_and(|l| l.starts_with("$ ")) {
        all.iter()
            .position(|l| l.is_empty())
            .map_or(all.len(), |i| i + 1)
    } else {
        0
    };
    // Drop trailing blank lines so the excerpt ends on real output.
    let end = all
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |i| i + 1)
        .max(body);
    let start = end.saturating_sub(lines).max(body);
    let mut tail = all[start..end].join("\n");
    if tail.chars().count() > max_chars {
        let skip = tail.chars().count() - max_chars;
        tail = format!("[…]{}", tail.chars().skip(skip).collect::<String>());
    }
    tail
}

pub struct FailureReport<'a> {
    pub command: &'a str,
    pub outcome: &'a Outcome,
    pub attempt: u32,
    pub max_attempts: u32,
    pub excerpt: &'a str,
    pub log: &'a Path,
}

/// The prompt that goes back to the agent. Short, factual, one clear ask.
pub fn failure_prompt(r: &FailureReport) -> String {
    let what = if r.outcome.timed_out {
        format!("timed out after {}s", r.outcome.duration.as_secs())
    } else {
        match r.outcome.exit_code {
            Some(code) => format!("failed with exit code {code}"),
            None => "was killed by a signal".to_string(),
        }
    };
    format!(
        "[herdr-verify] After your last turn, `{cmd}` {what} (automatic check {n} of {max}).\n\
         Fix the cause, then stop. Do not weaken or skip the check. If the failure is what \
         the user asked for, say so and stop without changing anything.\n\n\
         Last lines of output:\n```text\n{excerpt}\n```\nFull log: {log}",
        cmd = r.command,
        n = r.attempt,
        max = r.max_attempts,
        excerpt = r.excerpt,
        log = r.log.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn strips_colors_osc_and_redraws() {
        let s = "\u{1b}[1;31merror\u{1b}[0m: boom\n\u{1b}]0;title\u{7}ok\n10%\r50%\r100%\n";
        assert_eq!(strip_ansi(s), "error: boom\nok\n100%");
    }

    #[test]
    fn excerpt_keeps_the_tail() {
        let t = TempDir::new("excerpt");
        let log = t.path().join("x.log");
        let body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        fs::write(&log, body + "\n\n").unwrap();
        let e = excerpt(&log, 3, 10_000);
        assert_eq!(e, "line 98\nline 99\nline 100");
        let short = excerpt(&log, 3, 8);
        assert!(short.starts_with("[…]") && short.ends_with("line 100"));
    }

    #[test]
    fn runs_and_reports_exit_codes() {
        std::env::set_var("SHELL", "/bin/sh");
        let t = TempDir::new("run");
        let log = t.path().join("run.log");
        let ok = run("echo hi", t.path(), &log, Duration::from_secs(10)).unwrap();
        assert!(ok.passed);
        assert!(fs::read_to_string(&log).unwrap().contains("hi"));

        let header_free = excerpt(&log, 50, 1000);
        assert_eq!(
            header_free, "hi",
            "run's own header is not part of the excerpt"
        );

        let bad = run(
            "echo oops >&2; exit 3",
            t.path(),
            &log,
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(!bad.passed);
        assert_eq!(bad.exit_code, Some(3));
        assert!(excerpt(&log, 10, 1000).contains("oops"));
    }

    #[test]
    fn times_out_and_kills_children() {
        std::env::set_var("SHELL", "/bin/sh");
        let t = TempDir::new("timeout");
        let log = t.path().join("run.log");
        let started = Instant::now();
        let o = run(
            "sleep 30 & sleep 30",
            t.path(),
            &log,
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(o.timed_out && !o.passed);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn fingerprint_tracks_changes() {
        let t = TempDir::new("fp");
        assert_eq!(fingerprint(t.path()), None, "not a repo");
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(t.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success())
        };
        git(&["init", "-q"]);
        let a = fingerprint(t.path()).unwrap();
        assert_eq!(fingerprint(t.path()).unwrap(), a, "stable");
        t.write("new.txt", "x");
        let b = fingerprint(t.path()).unwrap();
        assert_ne!(a, b, "untracked file counts");
        t.write("new.txt", "longer");
        assert_ne!(fingerprint(t.path()).unwrap(), b, "untracked edit counts");
    }

    #[test]
    fn prompt_mentions_command_attempt_and_log() {
        let o = Outcome {
            passed: false,
            exit_code: Some(101),
            timed_out: false,
            duration: Duration::from_secs(4),
        };
        let p = failure_prompt(&FailureReport {
            command: "cargo test",
            outcome: &o,
            attempt: 1,
            max_attempts: 3,
            excerpt: "test foo ... FAILED",
            log: Path::new("/tmp/x.log"),
        });
        assert!(p.contains("`cargo test` failed with exit code 101"));
        assert!(p.contains("1 of 3"));
        assert!(p.contains("test foo ... FAILED"));
        assert!(p.contains("/tmp/x.log"));
    }
}
