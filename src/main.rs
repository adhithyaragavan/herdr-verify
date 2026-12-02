//! herdr-verify: when a watched agent finishes a turn, run the project's checks and
//! hand any failure straight back to the agent.

mod check;
mod config;
mod flow;
mod herdr;
mod state;
#[cfg(test)]
mod testutil;

use std::process::ExitCode;

pub type Result<T> = std::result::Result<T, String>;

const USAGE: &str = "usage: herdr-verify <event|toggle|run|open-last|show-last>

Run by herdr from herdr-plugin.toml:
  event       pane.agent_status_changed hook
  toggle      action: watch / unwatch the focused agent
  run         action: run the checks for the focused agent now
  open-last   action: open the last-result popup
  show-last   pane: print the last result";

fn main() -> ExitCode {
    state::augment_path();
    let result = match std::env::args().nth(1).as_deref() {
        Some("event") => flow::on_event(),
        Some("toggle") => flow::toggle(),
        Some("run") => flow::run_now(),
        Some("open-last") => flow::open_last(),
        Some("show-last") => flow::show_last(),
        Some("--version" | "-V") => {
            println!("herdr-verify {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Lands in `herdr plugin log list --plugin adhithyaragavan.verify`.
            eprintln!("herdr-verify: {e}");
            ExitCode::FAILURE
        }
    }
}
