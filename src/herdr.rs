//! Thin wrapper over the herdr CLI (`$HERDR_BIN_PATH`).
//!
//! The CLI is herdr's portable plugin API: every command prints a JSON envelope,
//! `{"result": ...}` on success and `{"error": {...}}` on stderr with a non-zero exit.

use serde_json::Value;
use std::process::Command;

use crate::Result;

pub struct Herdr {
    bin: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub pane_id: String,
    /// idle | working | blocked | done | unknown
    pub status: String,
    /// The agent's live working directory when herdr knows it.
    pub cwd: Option<String>,
    /// What to call the agent in notifications.
    pub label: String,
}

impl Agent {
    /// `idle` and `done` both mean "ready for input" in herdr.
    pub fn is_ready(&self) -> bool {
        is_ready_status(&self.status)
    }
}

/// How a prompt reached the agent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delivery {
    /// `herdr agent prompt`: herdr detected the agent and submitted for it.
    AgentPrompt,
    /// Bracketed paste + Enter, for agents that report their own state.
    Pasted,
}

/// Digits become `0`, so a clock or a counter in a status line is not a change, and
/// trailing spaces are dropped.
pub fn normalize_screen(s: &str) -> String {
    s.lines()
        .map(|l| {
            l.trim_end()
                .chars()
                .map(|c| if c.is_ascii_digit() { '0' } else { c })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

pub fn is_ready_status(status: &str) -> bool {
    matches!(status, "idle" | "done")
}

impl Herdr {
    pub fn from_env() -> Self {
        let bin = std::env::var("HERDR_BIN_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "herdr".to_string());
        Herdr { bin }
    }

    fn call(&self, args: &[&str]) -> Result<Value> {
        let stdout = self.call_text(args)?;
        if stdout.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(stdout.trim()).map_err(|e| {
            format!(
                "`herdr {}` printed something that is not JSON: {e}",
                args.join(" ")
            )
        })
    }

    fn call_text(&self, args: &[&str]) -> Result<String> {
        let out = Command::new(&self.bin)
            .args(args)
            .output()
            .map_err(|e| format!("could not run `{} {}`: {e}", self.bin, args.join(" ")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "`herdr {}` failed ({}): {}",
                args.first().copied().unwrap_or(""),
                out.status,
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The pane's visible screen, for telling whether someone typed into it. None if
    /// herdr cannot say.
    pub fn screen(&self, pane_id: &str) -> Option<String> {
        self.call_text(&[
            "pane", "read", pane_id, "--source", "visible", "--format", "text",
        ])
        .ok()
        .map(|s| normalize_screen(&s))
    }

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let v = self.call(&["agent", "list"])?;
        Ok(parse_agents(&v))
    }

    pub fn agent(&self, pane_id: &str) -> Result<Option<Agent>> {
        Ok(self.agents()?.into_iter().find(|a| a.pane_id == pane_id))
    }

    /// Writes `text` into the agent's input and submits it.
    ///
    /// `agent prompt` knows how to submit to every agent herdr detects itself, and
    /// refuses with `agent_blocked` (sending nothing) at an approval prompt. It refuses
    /// agents that report their own state through `pane report-agent` (third-party
    /// integrations) with `agent_not_ready` ("not an active named agent", seen on
    /// herdr 0.9.5). For those, paste the text as one bracketed paste and press Enter.
    pub fn prompt(&self, pane_id: &str, text: &str) -> Result<Delivery> {
        match self.call(&["agent", "prompt", pane_id, text]) {
            Ok(_) => Ok(Delivery::AgentPrompt),
            Err(e) if e.contains("\"agent_not_ready\"") => {
                let pasted = format!("\u{1b}[200~{text}\u{1b}[201~");
                self.call(&["pane", "send-text", pane_id, &pasted])?;
                // Like herdr's own submission: give the paste a moment to land.
                std::thread::sleep(std::time::Duration::from_millis(150));
                self.call(&["pane", "send-keys", pane_id, "enter"])?;
                Ok(Delivery::Pasted)
            }
            Err(e) => Err(e),
        }
    }

    /// Best effort: a toast must never make the plugin fail.
    pub fn notify(&self, title: &str, body: &str) {
        if let Err(e) = self.call(&["notification", "show", title, "--body", body]) {
            eprintln!("herdr-verify: notification failed: {e}");
        }
    }

    pub fn open_plugin_pane(&self, plugin_id: &str, entrypoint: &str) -> Result<()> {
        self.call(&[
            "plugin",
            "pane",
            "open",
            "--plugin",
            plugin_id,
            "--entrypoint",
            entrypoint,
        ])
        .map(|_| ())
    }
}

/// `herdr agent list` → `{"result":{"agents":[{pane_id, agent_status, cwd, foreground_cwd, ...}]}}`
pub fn parse_agents(v: &Value) -> Vec<Agent> {
    let Some(list) = v.pointer("/result/agents").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|a| {
            let pane_id = a.get("pane_id")?.as_str()?.to_string();
            let status = a
                .get("agent_status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            let s = |k: &str| a.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
            // foreground_cwd follows the agent if it chdir'd (e.g. into a worktree).
            let cwd = s("foreground_cwd").or_else(|| s("cwd")).map(str::to_string);
            let label = s("name")
                .or_else(|| s("display_agent"))
                .or_else(|| s("agent"))
                .unwrap_or("agent")
                .to_string();
            Some(Agent {
                pane_id,
                status,
                cwd,
                label,
            })
        })
        .collect()
}

/// `HERDR_PLUGIN_EVENT_JSON` for `pane.agent_status_changed`:
/// `{"event": "...", "data": {"pane_id": "w6:p3", "agent_status": "done", ...}}`
pub fn parse_status_event(raw: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let data = v.get("data")?;
    let pane = data.get("pane_id")?.as_str()?.to_string();
    let status = data.get("agent_status")?.as_str()?.to_ascii_lowercase();
    Some((pane, status))
}

/// `HERDR_PLUGIN_CONTEXT_JSON` for actions carries `focused_pane_id`.
pub fn focused_pane_from_context(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    v.get("focused_pane_id")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_ignore_clocks_and_trailing_space() {
        assert_eq!(
            normalize_screen("❯   \n  ctx 41% · 03:42  \n\n"),
            normalize_screen("❯\n  ctx 42% · 03:43\n")
        );
        assert_ne!(
            normalize_screen("❯\n  ctx 41%"),
            normalize_screen("❯ fix the\n  ctx 41%")
        );
    }
    use serde_json::json;

    #[test]
    fn parses_agent_list() {
        let v = json!({"result": {"agents": [
            {"pane_id": "w1:p1", "agent_status": "Idle", "cwd": "/a", "foreground_cwd": "/a/wt", "agent": "claude"},
            {"pane_id": "w1:p2", "agent_status": "working", "cwd": "/b", "name": "fixer", "display_agent": "Codex"},
            {"agent_status": "idle"}
        ]}});
        let agents = parse_agents(&v);
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].status, "idle");
        assert_eq!(agents[0].cwd.as_deref(), Some("/a/wt"));
        assert_eq!(agents[0].label, "claude");
        assert_eq!(agents[1].label, "fixer");
        assert!(agents[0].is_ready());
        assert!(!agents[1].is_ready());
    }

    #[test]
    fn parses_status_event() {
        let raw = r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w6:p3","agent_status":"DONE","workspace_id":"w6"}}"#;
        assert_eq!(
            parse_status_event(raw),
            Some(("w6:p3".into(), "done".into()))
        );
        assert_eq!(parse_status_event("{}"), None);
        assert_eq!(parse_status_event("not json"), None);
    }

    #[test]
    fn reads_focused_pane() {
        assert_eq!(
            focused_pane_from_context(r#"{"workspace_id":"w1","focused_pane_id":"w1:p2"}"#),
            Some("w1:p2".into())
        );
        assert_eq!(focused_pane_from_context("{}"), None);
    }
}
