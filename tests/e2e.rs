//! End to end against a fake `herdr` binary: the plugin binary is driven exactly the
//! way herdr drives it (env vars + argv), and the fake records every CLI call.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const FAKE_HERDR: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
printf '%s\n' "$*" >> "$dir/calls.log"
case "$1 $2" in
  "agent list") cat "$dir/agents.json" ;;
  "agent prompt")
    # Real herdr 0.9.5 answers this for agents that report their own state.
    if [ -f "$dir/refuse_prompt" ]; then
      echo "{\"error\":{\"code\":\"agent_not_ready\",\"message\":\"agent $3 is not an active named agent\"},\"id\":\"cli:agent:prompt\"}" >&2
      exit 1
    fi
    printf '%s' "$4" > "$dir/prompt.txt"; echo '{"result":{"type":"ok"}}' ;;
  "pane read") cat "$dir/screen.txt" ;;
  "pane send-text") printf '%s' "$4" > "$dir/pasted.txt"; echo '{"result":{"type":"ok"}}' ;;
  *) echo '{"result":{"type":"ok"}}' ;;
esac
"#;

struct Env {
    root: PathBuf,
    repo: PathBuf,
}

impl Env {
    fn new(tag: &str, repo_config: &str) -> Env {
        let root =
            std::env::temp_dir().join(format!("herdr-verify-e2e-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["fake", "state", "config", "repo"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let fake = root.join("fake/herdr");
        fs::write(&fake, FAKE_HERDR).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("config/config.toml"), "settle_ms = 0\n").unwrap();

        let repo = root.join("repo");
        git(&repo, &["init", "-q"]);
        fs::write(repo.join(".herdr-verify.toml"), repo_config).unwrap();
        let env = Env { root, repo };
        env.set_agents(&[("w1:p1", "idle"), ("w1:p2", "idle")]);
        env.set_screen("> \n  ctx 12%");
        env
    }

    fn set_agents(&self, agents: &[(&str, &str)]) {
        let rows: Vec<String> = agents
            .iter()
            .map(|(id, st)| {
                format!(
                    r#"{{"pane_id":"{id}","agent_status":"{st}","cwd":"{}","agent":"claude"}}"#,
                    self.repo.display()
                )
            })
            .collect();
        fs::write(
            self.root.join("fake/agents.json"),
            format!(r#"{{"result":{{"agents":[{}]}}}}"#, rows.join(",")),
        )
        .unwrap();
    }

    /// What `herdr pane read` prints for every pane.
    fn set_screen(&self, text: &str) {
        fs::write(self.root.join("fake/screen.txt"), text).unwrap();
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) {
        let out = self.command(args, extra).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr-verify"));
        cmd.args(args)
            // Running `cargo test` inside a herdr pane must not leak the real session in.
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env("HERDR_BIN_PATH", self.root.join("fake/herdr"))
            .env("HERDR_PLUGIN_STATE_DIR", self.root.join("state"))
            .env("HERDR_PLUGIN_CONFIG_DIR", self.root.join("config"))
            .env("HERDR_PLUGIN_ID", "adhithyaragavan.verify")
            .env("SHELL", "/bin/sh")
            .envs(extra.iter().copied());
        cmd
    }

    fn status_event(pane: &str, status: &str) -> String {
        format!(
            r#"{{"event":"pane_agent_status_changed","data":{{"pane_id":"{pane}","agent_status":"{status}","workspace_id":"w1"}}}}"#
        )
    }

    /// A status event handled in the background, the way herdr runs hooks: it does
    /// not wait for one hook to end before starting the next.
    fn status_in_background(&self, pane: &str, status: &str) -> std::process::Child {
        let ev = Env::status_event(pane, status);
        self.command(
            &["event"],
            &[
                ("HERDR_PLUGIN_EVENT_JSON", &ev),
                ("HERDR_SESSION", "default"),
            ],
        )
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
    }

    fn status(&self, pane: &str, status: &str) {
        self.status_in("default", pane, status);
    }

    fn status_in(&self, session: &str, pane: &str, status: &str) {
        let ev = Env::status_event(pane, status);
        self.run(
            &["event"],
            &[("HERDR_PLUGIN_EVENT_JSON", &ev), ("HERDR_SESSION", session)],
        );
    }

    /// One finished turn: working, then ready.
    fn turn(&self, pane: &str) {
        self.turn_in("default", pane);
    }

    fn turn_in(&self, session: &str, pane: &str) {
        self.status_in(session, pane, "working");
        self.status_in(session, pane, "done");
    }

    fn action(&self, action: &str, pane: &str) {
        self.action_in("default", action, pane);
    }

    fn action_in(&self, session: &str, action: &str, pane: &str) {
        let ctx = format!(r#"{{"workspace_id":"w1","focused_pane_id":"{pane}"}}"#);
        self.run(
            &[action],
            &[
                ("HERDR_PLUGIN_CONTEXT_JSON", &ctx),
                ("HERDR_SESSION", session),
            ],
        );
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.root.join("fake/calls.log")).unwrap_or_default()
    }

    fn prompts(&self) -> usize {
        self.calls()
            .lines()
            .filter(|l| l.starts_with("agent prompt"))
            .count()
    }

    fn last_prompt(&self) -> String {
        fs::read_to_string(self.root.join("fake/prompt.txt")).unwrap_or_default()
    }

    fn notified(&self, title: &str) -> bool {
        self.calls()
            .lines()
            .any(|l| l.starts_with(&format!("notification show {title}")))
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) {
    assert!(Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap()
        .success());
}

const FAILS_UNTIL_FIXED: &str = r#"command = "test -f fixed || { echo 'assertion failed: left == right'; exit 1; }"
"#;

#[test]
fn full_loop_fail_send_fix_pass() {
    let e = Env::new("loop", FAILS_UNTIL_FIXED);

    // Nothing happens for a pane you are not watching.
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 0);

    e.action("toggle", "w1:p1");
    assert!(
        e.notified("verify: watching claude"),
        "calls:\n{}",
        e.calls()
    );

    // A finished turn runs the check; the failure goes back to the agent.
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 1);
    let p = e.last_prompt();
    assert!(p.contains("assertion failed: left == right"), "{p}");
    assert!(p.contains("1 of 3"), "{p}");
    assert!(e.notified("verify: failed"));

    // Repeated or seen-only status changes are not finished turns, even when the
    // code changed in between (so the unchanged-code skip cannot hide a bug here).
    fs::write(e.repo.join("notes.txt"), "wip").unwrap();
    e.status("w1:p1", "done");
    e.status("w1:p1", "idle");
    assert_eq!(e.prompts(), 1);

    // The next real turn does check that change: second failure.
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 2);
    assert!(e.last_prompt().contains("2 of 3"));

    // A turn that changed no code is not re-checked.
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 2);

    // The agent "fixes" it: the next turn passes and says so.
    fs::write(e.repo.join("fixed"), "yes").unwrap();
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 2);
    assert!(e.notified("verify: fixed"), "calls:\n{}", e.calls());

    // The other agent was never watched.
    e.turn("w1:p2");
    assert_eq!(e.calls().lines().filter(|l| l.contains("w1:p2")).count(), 0);

    // Unwatch: no more runs.
    e.action("toggle", "w1:p1");
    assert!(e.notified("verify: stopped watching claude"));
    fs::remove_file(e.repo.join("fixed")).unwrap();
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 2);
}

#[test]
fn stops_after_max_attempts_and_run_resumes() {
    let e = Env::new(
        "attempts",
        &format!("{FAILS_UNTIL_FIXED}max_attempts = 1\n"),
    );
    e.action("toggle", "w1:p1");

    e.turn("w1:p1");
    assert_eq!(e.prompts(), 1);

    // Agent changed something but it still fails: paused, nothing sent.
    fs::write(e.repo.join("attempt.txt"), "1").unwrap();
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 1);
    assert!(e.notified("verify: paused"));

    // Paused panes are not re-run on later turns.
    fs::write(e.repo.join("attempt.txt"), "2").unwrap();
    e.turn("w1:p1");
    assert_eq!(
        e.calls()
            .lines()
            .filter(|l| l.starts_with("notification show verify: paused"))
            .count(),
        1
    );

    // "run checks now" resumes and sends again.
    e.action("run", "w1:p1");
    assert_eq!(e.prompts(), 2);
}

#[test]
fn never_types_into_a_busy_agent() {
    let e = Env::new("busy", FAILS_UNTIL_FIXED);
    e.action("toggle", "w1:p1");
    // The status event says done, but by the time we look again the user started
    // a new turn: nothing may be sent.
    e.set_agents(&[("w1:p1", "working")]);
    e.turn("w1:p1");
    assert_eq!(e.prompts(), 0);

    // Blocked at an approval prompt: the forced run still checks, but sends nothing.
    e.set_agents(&[("w1:p1", "blocked")]);
    e.action("run", "w1:p1");
    assert_eq!(e.prompts(), 0);
    assert!(e.notified("verify: failed"));
    assert!(e.calls().contains("agent was busy"));
}

#[test]
fn pastes_into_agents_that_report_their_own_state() {
    let e = Env::new("paste", FAILS_UNTIL_FIXED);
    fs::write(e.root.join("fake/refuse_prompt"), "").unwrap();
    e.action("toggle", "w1:p1");
    e.turn("w1:p1");

    let pasted = fs::read_to_string(e.root.join("fake/pasted.txt")).unwrap();
    assert!(
        pasted.starts_with("\u{1b}[200~[herdr-verify]"),
        "{pasted:?}"
    );
    assert!(pasted.ends_with("\u{1b}[201~"), "{pasted:?}");
    assert!(pasted.contains("assertion failed: left == right"));
    let calls = e.calls();
    assert!(
        calls.lines().any(|l| l == "pane send-keys w1:p1 enter"),
        "calls:\n{calls}"
    );
    assert!(
        calls.contains("sent to the agent (1 of 3)"),
        "calls:\n{calls}"
    );
}

#[test]
fn watching_is_per_herdr_session() {
    // Pane ids restart in every session; found live when a test session's `w1:p1`
    // would have watched `w1:p1` in the default session too.
    let e = Env::new("sessions", FAILS_UNTIL_FIXED);
    e.action_in("verify-test", "toggle", "w1:p1");

    e.turn_in("default", "w1:p1");
    assert_eq!(e.prompts(), 0, "same pane id, other session: not watched");

    e.turn_in("verify-test", "w1:p1");
    assert_eq!(e.prompts(), 1);
}

#[test]
fn explains_when_there_is_nothing_to_run() {
    let e = Env::new("nothing", "max_attempts = 2\n");
    e.action("toggle", "w1:p1");
    assert!(
        e.calls().contains("no check found"),
        "calls:\n{}",
        e.calls()
    );
    e.turn("w1:p1");
    assert!(e.notified("verify: nothing to run"));
    assert_eq!(e.prompts(), 0);
}

#[test]
fn ignores_malformed_events() {
    let e = Env::new("malformed", FAILS_UNTIL_FIXED);
    e.run(&["event"], &[("HERDR_PLUGIN_EVENT_JSON", "{not json")]);
    e.run(&["event"], &[]);
    assert_eq!(e.calls(), "");
}

/// Decides at the start, then takes long enough for a whole turn to fit inside.
const SLOW_CHECK: &str = r#"command = "if test -f fixed; then sleep 1.5; else sleep 1.5; echo 'assertion failed: slow'; exit 1; fi"
"#;

/// Runs a slow check in the background for a finished turn, does `during` while it
/// runs, then waits for it and returns what the plugin logged.
fn with_slow_check(e: &Env, during: impl FnOnce()) -> String {
    e.action("toggle", "w1:p1");
    e.status("w1:p1", "working");
    let bg = e.status_in_background("w1:p1", "done");
    std::thread::sleep(std::time::Duration::from_millis(400));
    during();
    let out = bg.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn drops_the_result_when_a_new_turn_is_running() {
    let e = Env::new("stale-busy", SLOW_CHECK);
    let log = with_slow_check(&e, || {
        e.set_agents(&[("w1:p1", "working")]);
        e.status("w1:p1", "working");
    });
    assert_eq!(e.prompts(), 0, "log:\n{log}");
    assert!(!e.notified("verify: failed"), "calls:\n{}", e.calls());
    assert!(log.contains("result dropped"), "log:\n{log}");

    // When that turn ends, it gets its own check, even though it changed no code: a
    // dropped result must not count as checked, or the failure would never be reported.
    e.set_agents(&[("w1:p1", "idle")]);
    e.status("w1:p1", "done");
    assert_eq!(e.prompts(), 1);
}

#[test]
fn checks_again_when_a_turn_changed_code_during_the_check() {
    let e = Env::new("stale-changed", SLOW_CHECK);
    // A whole turn inside the check that fixes the code. Its own finish event finds
    // the check still running, so the running check must look again.
    let log = with_slow_check(&e, || {
        e.status("w1:p1", "working");
        fs::write(e.repo.join("fixed"), "").unwrap();
        e.status("w1:p1", "done");
    });
    assert_eq!(e.prompts(), 0, "the stale failure was sent. log:\n{log}");
    assert!(log.contains("checking again"), "log:\n{log}");
    assert!(e.notified("verify: passed"), "calls:\n{}", e.calls());
}

#[test]
fn keeps_the_result_when_a_turn_changed_no_code() {
    let e = Env::new("stale-same", SLOW_CHECK);
    // A question such as "list the files": the failure still describes the code.
    let log = with_slow_check(&e, || {
        e.status("w1:p1", "working");
        e.status("w1:p1", "done");
    });
    assert_eq!(e.prompts(), 1, "log:\n{log}");
    assert!(e.last_prompt().contains("assertion failed: slow"));
    assert!(log.contains("result kept"), "log:\n{log}");
}

#[test]
fn never_sends_into_a_draft() {
    let e = Env::new("draft", SLOW_CHECK);
    // Found by hand on herdr 0.9.5: herdr reports Claude Code as idle while you type,
    // and `agent prompt` added the failure to the draft and submitted both.
    let log = with_slow_check(&e, || e.set_screen("> this is my unsent draft\n  ctx 12%"));
    assert_eq!(e.prompts(), 0, "log:\n{log}");
    assert!(
        e.calls().contains("you may be typing there"),
        "calls:\n{}",
        e.calls()
    );
}

#[test]
fn a_status_line_clock_is_not_a_draft() {
    let e = Env::new("clock", SLOW_CHECK);
    let log = with_slow_check(&e, || e.set_screen("> \n  ctx 13%"));
    assert_eq!(e.prompts(), 1, "log:\n{log}");
}
