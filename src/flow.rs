//! What each manifest entry does.

use std::io::BufRead;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use crate::check::{self, FailureReport};
use crate::config::{self, Config};
use crate::herdr::{self, Agent, Herdr};
use crate::state::{self, LastRun, Lock, PaneState};
use crate::Result;

const EXCERPT_MAX_CHARS: usize = 6000;

/// A turn just ended: the agent went from `working` straight to ready.
/// herdr repeats the current status on unrelated metadata changes, and `done -> idle`
/// only means you looked at the pane, so neither of those counts.
pub fn turn_finished(previous: Option<&str>, current: &str) -> bool {
    previous == Some("working") && herdr::is_ready_status(current)
}

/// `[[events]] on = "pane.agent_status_changed"`
pub fn on_event() -> Result<()> {
    let raw = std::env::var("HERDR_PLUGIN_EVENT_JSON").unwrap_or_default();
    let Some((pane_id, status)) = herdr::parse_status_event(&raw) else {
        eprintln!("herdr-verify: ignoring event without pane_id/agent_status: {raw}");
        return Ok(());
    };
    let dir = state::state_dir();

    let mut previous = None;
    let st = state::update(&dir, &pane_id, |s| {
        previous = s.last_status.replace(status.clone());
        if status == "working" && previous.as_deref() != Some("working") {
            s.turns += 1;
        }
    })?;
    if !turn_finished(previous.as_deref(), &status) {
        return Ok(());
    }

    let global = config::load_global(state::config_dir().as_deref())?;
    if !st.watched(global.auto_watch) {
        return Ok(());
    }

    let h = Herdr::from_env();
    // Let a momentary idle flicker settle, then make sure the turn really ended.
    sleep(global.settle);
    let Some(agent) = h.agent(&pane_id)? else {
        return Ok(());
    };
    if !agent.is_ready() {
        eprintln!(
            "herdr-verify: {pane_id} is {} again after settling; skipping",
            agent.status
        );
        return Ok(());
    }
    verify(&h, &dir, &agent, false)
}

/// Action `watch`: toggle watching for the focused agent.
pub fn toggle() -> Result<()> {
    let h = Herdr::from_env();
    let Some(agent) = focused_agent(&h)? else {
        return Ok(());
    };
    let dir = state::state_dir();
    let global = config::load_global(state::config_dir().as_deref())?;
    let st = state::update(&dir, &agent.pane_id, |s| {
        let now = !s.watched(global.auto_watch);
        s.watch = Some(now);
        s.attempts = 0;
        s.fingerprint = None;
        // We may have missed the start of the current turn: assume one is running so
        // the next ready state counts as a finish.
        if agent.status == "working" {
            s.last_status = Some("working".into());
        }
    })?;

    if st.watch == Some(true) {
        let (project, cfg) = project_and_config(&agent)?;
        let what = match cfg.command.or_else(|| config::detect(&project.root)) {
            Some(cmd) => format!("will run `{cmd}` after each turn"),
            None => format!(
                "no check found: add {} with `command = \"...\"`",
                config::REPO_FILE
            ),
        };
        h.notify(
            &format!("verify: watching {}", agent.label),
            &format!("{} · {what}", short_dir(&project.root)),
        );
    } else {
        h.notify(&format!("verify: stopped watching {}", agent.label), "");
    }
    Ok(())
}

/// Action `run`: check the focused agent's project now, whatever its state.
pub fn run_now() -> Result<()> {
    let h = Herdr::from_env();
    let Some(agent) = focused_agent(&h)? else {
        return Ok(());
    };
    let dir = state::state_dir();
    state::update(&dir, &agent.pane_id, |s| s.attempts = 0)?;
    verify(&h, &dir, &agent, true)
}

/// Action `last`: open the popup pane.
pub fn open_last() -> Result<()> {
    let id = std::env::var("HERDR_PLUGIN_ID").unwrap_or_else(|_| state::PLUGIN_ID.into());
    Herdr::from_env().open_plugin_pane(&id, "last")
}

/// Pane `last`: print the most recent result and wait for Enter.
pub fn show_last() -> Result<()> {
    let dir = state::state_dir();
    match state::load_last_run(&dir) {
        None => println!("verify has not run anything yet.\n\nFocus an agent and use “verify: watch / unwatch this agent”."),
        Some(r) => {
            let mark = if r.passed { "PASSED" } else { "FAILED" };
            let ago = state::now_unix().saturating_sub(r.finished_unix);
            println!("{mark}  `{}`  in {}", r.command, r.dir);
            println!(
                "agent {} ({}) · {:.1}s · {} · {}s ago\n",
                r.agent,
                r.pane_id,
                r.duration_ms as f64 / 1000.0,
                r.outcome,
                ago
            );
            println!("{}", check::excerpt(Path::new(&r.log), 200, 60_000));
            println!("\nFull log: {}", r.log);
        }
    }
    println!("\nPress Enter to close.");
    let _ = std::io::stdin().lock().lines().next();
    Ok(())
}

fn focused_agent(h: &Herdr) -> Result<Option<Agent>> {
    let ctx = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").unwrap_or_default();
    let pane = herdr::focused_pane_from_context(&ctx).or_else(|| {
        std::env::var("HERDR_PANE_ID")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let Some(pane) = pane else {
        h.notify("verify", "No focused pane.");
        return Ok(None);
    };
    match h.agent(&pane)? {
        Some(a) => Ok(Some(a)),
        None => {
            h.notify("verify", "Focus a pane running a coding agent first.");
            Ok(None)
        }
    }
}

fn project_and_config(agent: &Agent) -> Result<(config::Project, Config)> {
    let cwd = agent
        .cwd
        .clone()
        .ok_or_else(|| format!("herdr reports no working directory for {}", agent.pane_id))?;
    let project = config::find_project(Path::new(&cwd));
    let cfg = config::load(state::config_dir().as_deref(), &project)?;
    Ok((project, cfg))
}

fn short_dir(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Run the check for `agent` and act on the result.
fn verify(h: &Herdr, dir: &Path, agent: &Agent, forced: bool) -> Result<()> {
    let pane = agent.pane_id.as_str();
    let (project, cfg) = match project_and_config(agent) {
        Ok(v) => v,
        Err(e) => {
            h.notify("verify: config error", &e);
            return Err(e);
        }
    };
    let Some(command) = cfg
        .command
        .clone()
        .or_else(|| config::detect(&project.root))
    else {
        h.notify(
            "verify: nothing to run",
            &format!(
                "{}: add {} with `command = \"...\"`",
                short_dir(&project.root),
                config::REPO_FILE
            ),
        );
        return Ok(());
    };

    let log = state::log_file(dir, pane);
    let lock_path = state::run_lock_file(dir, pane);
    let mut forced = forced;
    let mut round = 0;
    // A turn can start while the check runs (seen by hand on herdr 0.9.5: a quick turn
    // started and ended inside a 20 s check). Then:
    //   agent busy now            -> drop the result; that turn's end checks again
    //   idle, code unchanged      -> the result still describes the code: keep it
    //   idle, code changed        -> the result is stale: check again (that turn's own
    //                                finish event was skipped as "already running")
    let (outcome, fp, start_turns, _run_lock, screen_before) = loop {
        round += 1;
        let before = state::load(dir, pane);
        if !forced && before.attempts > cfg.max_attempts {
            eprintln!(
                "herdr-verify: {pane} paused after {} failed checks",
                before.attempts
            );
            return Ok(());
        }
        let fp = if cfg.skip_unchanged {
            check::fingerprint(&project.root)
        } else {
            None
        };
        if !forced && fp.is_some() && fp == before.fingerprint {
            eprintln!("herdr-verify: {pane}: no code changes since the last check; skipping");
            return Ok(());
        }
        let Some(run_lock) = Lock::try_acquire(&lock_path, cfg.timeout + Duration::from_secs(60))
        else {
            eprintln!("herdr-verify: a check is already running for {pane}");
            return Ok(());
        };

        // The agent is idle, so its screen should not change until someone types.
        let screen_before = h.screen(pane);
        let outcome = check::run(&command, &project.root, &log, cfg.timeout)?;
        let turns_now = state::load(dir, pane).turns;
        if turns_now == before.turns {
            break (outcome, fp, turns_now, run_lock, screen_before);
        }
        if !matches!(h.agent(pane)?, Some(a) if a.is_ready()) {
            eprintln!("herdr-verify: {pane}: a new turn is running; result dropped");
            return Ok(());
        }
        if fp.is_some() && check::fingerprint(&project.root) == fp {
            eprintln!("herdr-verify: {pane}: a turn ran during the check but changed no code; result kept");
            break (outcome, fp, turns_now, run_lock, screen_before);
        }
        drop(run_lock);
        if round < 3 {
            eprintln!("herdr-verify: {pane}: code changed during the check; checking again");
            forced = false;
            continue;
        }
        eprintln!("herdr-verify: {pane}: code keeps changing during checks; result dropped");
        return Ok(());
    };

    let mut previous_failures = 0;
    let st: PaneState = state::update(dir, pane, |s| {
        s.fingerprint = fp.clone();
        previous_failures = s.attempts;
        s.attempts = if outcome.passed { 0 } else { s.attempts + 1 };
    })?;

    let secs = outcome.duration.as_secs_f64();
    let place = format!("{} · {}", agent.label, short_dir(&project.root));
    let mut record = LastRun {
        pane_id: pane.to_string(),
        agent: agent.label.clone(),
        dir: project.root.display().to_string(),
        command: command.clone(),
        passed: outcome.passed,
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        duration_ms: outcome.duration.as_millis(),
        log: log.display().to_string(),
        finished_unix: state::now_unix(),
        outcome: String::new(),
    };

    if outcome.passed {
        record.outcome = "passed".into();
        state::save_last_run(dir, &record)?;
        if previous_failures > 0 {
            h.notify(
                "verify: fixed",
                &format!("{place} · `{command}` passes after {previous_failures} failed check(s)"),
            );
        } else if cfg.notify_on_pass {
            h.notify(
                "verify: passed",
                &format!("{place} · `{command}` · {secs:.1}s"),
            );
        }
        return Ok(());
    }

    if st.attempts > cfg.max_attempts {
        record.outcome = format!("failed, paused after {} attempts", cfg.max_attempts);
        state::save_last_run(dir, &record)?;
        h.notify(
            "verify: paused",
            &format!(
                "{place} · still failing after {} fixes. Use “verify: run checks now” to resume.",
                cfg.max_attempts
            ),
        );
        return Ok(());
    }

    let excerpt = check::excerpt(&log, cfg.excerpt_lines, EXCERPT_MAX_CHARS);
    let prompt = check::failure_prompt(&FailureReport {
        command: &command,
        outcome: &outcome,
        attempt: st.attempts,
        max_attempts: cfg.max_attempts,
        excerpt: &excerpt,
        log: &log,
    });

    // Only write into the agent's input if it is still waiting for input: never into
    // a turn you started meanwhile, never at an approval prompt.
    let new_turn = state::load(dir, pane).turns != start_turns;
    let not_sent = match h.agent(pane)? {
        Some(a) if a.is_ready() && new_turn => Some("a new turn started meanwhile"),
        // herdr reports an agent as idle while you type a prompt without sending it,
        // and `agent prompt` would add to your draft and submit both (seen on 0.9.5).
        Some(a) if a.is_ready() && screen_changed(h, pane, screen_before.as_deref()) => {
            Some("the pane changed during the check, so you may be typing there")
        }
        Some(a) if a.is_ready() => match h.prompt(pane, &prompt) {
            Ok(how) => {
                eprintln!("herdr-verify: sent failure to {pane} via {how:?}");
                None
            }
            Err(e) => {
                eprintln!("herdr-verify: could not send to {pane}: {e}");
                Some("herdr refused to deliver it (see the plugin log)")
            }
        },
        Some(_) => Some("the agent was busy"),
        None => Some("the agent is gone"),
    };
    let progress = format!("{} of {}", st.attempts, cfg.max_attempts);
    let (outcome, body) = match not_sent {
        None => (
            format!("failed, sent to agent ({progress})"),
            format!("{place} · `{command}` failed, sent to the agent ({progress})"),
        ),
        Some(why) => (
            format!("failed, not sent: {why}"),
            format!("{place} · `{command}` failed. Not sent: {why}."),
        ),
    };
    record.outcome = outcome;
    state::save_last_run(dir, &record)?;
    h.notify("verify: failed", &body);
    Ok(())
}

fn screen_changed(h: &Herdr, pane: &str, before: Option<&str>) -> bool {
    match (before, h.screen(pane)) {
        (Some(before), Some(now)) => before != now,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::turn_finished;

    #[test]
    fn only_working_to_ready_is_a_finish() {
        assert!(turn_finished(Some("working"), "idle"));
        assert!(turn_finished(Some("working"), "done"));
        assert!(
            !turn_finished(Some("done"), "idle"),
            "you looked at the pane"
        );
        assert!(!turn_finished(Some("idle"), "idle"), "repeated status");
        assert!(!turn_finished(Some("working"), "blocked"));
        assert!(!turn_finished(Some("blocked"), "idle"));
        assert!(!turn_finished(None, "idle"), "first event we ever see");
    }
}
