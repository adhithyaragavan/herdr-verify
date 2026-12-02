# herdr-verify

A [herdr](https://herdr.dev) plugin. When an agent you're watching finishes a turn,
herdr-verify runs the project's checks. If they fail, it sends the failure straight
back to the agent, and it keeps doing that until the checks pass or a retry limit is reached.

<!-- TODO: demo GIF: agent breaks a test → toast "verify: failed" → agent fixes it → toast "verify: fixed" -->

```
agent finishes a turn ─▶ code changed? ─▶ run checks ─▶ pass ─▶ toast "passed" / "fixed"
                              │ no                        │
                              ▼                           ▼ fail
                            skip              agent still waiting for input?
                                                 │ yes             │ no
                                                 ▼                 ▼
                                   send output tail as a prompt   toast only
                                   (at most N times, then pause)
```

You don't have to copy test output into the agent, and no extra pane is needed. Each
agent is watched only when you turn watching on for it.

## Install

Needs herdr 0.9.5 or later, macOS or Linux, and `cargo`, because installing builds the binary.

```bash
herdr plugin install adhithyaragavan/herdr-verify
```

Bind the actions in `~/.config/herdr/config.toml` (these keys are free in herdr's defaults; `prefix+v` is split), then run `herdr server reload-config`:

```toml
[[keys.command]]
key = "prefix+shift+v"
type = "plugin_action"
command = "adhithyaragavan.verify.watch"
description = "verify: watch / unwatch this agent"

[[keys.command]]
key = "prefix+shift+k"
type = "plugin_action"
command = "adhithyaragavan.verify.run"
description = "verify: run checks now"

[[keys.command]]
key = "prefix+shift+l"
type = "plugin_action"
command = "adhithyaragavan.verify.last"
description = "verify: show last result"
```

## Use

1. Focus an agent pane and press `prefix+shift+v`. A toast confirms what will run, for example
   `will run cargo test after each turn`.
2. Work as usual. Every time that agent finishes a turn **and the code changed**, the
   check runs:
   - **Pass:** a `verify: passed` toast. You get `verify: fixed` if it had been failing.
   - **Fail:** the end of the output goes back to the agent as a prompt, and you get a
     `verify: failed` toast. The agent fixes the problem, its turn ends, the check runs again, and so on.
   - **Still failing after `max_attempts` fixes:** a `verify: paused` toast, and nothing more
     is sent. Press `prefix+shift+k` to run it again and resume.
3. `prefix+shift+l` opens a popup with the last result and its output.

## What it runs

It uses the first match below, searching from the agent's working directory up to the git root:

| Found | Runs |
| --- | --- |
| `.herdr-verify.toml` with `command` | that command |
| `justfile` with a `ci`, `check` or `test` recipe | `just ci` / `just check` / `just test` |
| `Cargo.toml` | `cargo test` |
| `package.json` with a real `test` script | `npm test` (or `pnpm` / `yarn` / `bun run`, by lockfile) |
| `go.mod` | `go test ./...` |
| `pytest.ini`, `conftest.py`, or `[tool.pytest]` in `pyproject.toml` | `pytest -q` (`uv run pytest -q` with `uv.lock`) |
| `Makefile` with a `test:` target | `make test` |

The command runs through your login shell (`$SHELL -lc`), so it sees the same `PATH`
as your terminal. It also gets `HERDR_VERIFY=1`.

## Configure

Both files are optional and take the same keys. The repo file overrides yours.

- Yours: `$(herdr plugin config-dir adhithyaragavan.verify)/config.toml`
- Per project: `.herdr-verify.toml` at the project root (commit it)

```toml
command = "cargo clippy -- -D warnings && cargo test"  # default: detected, see above
timeout_secs = 600      # a run that takes longer is stopped and counts as a failure
max_attempts = 3        # failed fixes in a row before pausing
excerpt_lines = 60      # how much output the agent gets
skip_unchanged = true   # skip turns that didn't change the git working tree
notify_on_pass = true   # toast on every pass, not only on "fixed"
settle_ms = 1500        # wait, then re-check the agent is really done (your config only)
auto_watch = false      # watch every agent without the action (your config only)
```

**A repo can choose *what* runs, but never *whether* it runs.** Only you turn
watching on, with the action or with `auto_watch` in your own config. A
`.herdr-verify.toml` in a cloned repo cannot start anything by itself. Once you watch an
agent, its project's check command runs as you, just as if you had typed it.

## How it decides

- **A turn has finished** when herdr's `pane.agent_status_changed` goes from `working` to
  `idle` or `done`. Repeated statuses don't count, and neither does `done → idle`, which
  only means you looked at the pane. Then it waits `settle_ms` and asks herdr again, so a
  brief idle flicker mid-turn doesn't start a run.
- **Code changed** means a different hash of `HEAD`, `git status`, the staged and unstaged
  diff, and the size and modification time of untracked files. Outside a git repo, every
  finished turn is checked.
- **Sending** happens only if the agent is still `idle` or `done` right before sending. It
  never writes into a turn you've started since, and never at an approval prompt. It also
  never writes into a prompt you're typing: herdr reports the agent as idle while you type,
  so the plugin compares the pane's screen from before the check with the screen just before
  sending, ignoring digits. If it changed, you get a toast instead
  ([herdrdev/herdr#4001](https://github.com/herdrdev/herdr/issues/4001)). For
  agents herdr detects itself (Claude Code, Codex, …) it uses `herdr agent prompt`. Agents
  added by a third-party integration report their own state, and herdr 0.9.5 refuses
  `agent prompt` for those (`agent_not_ready`). For them it pastes the message as one
  bracketed paste and presses Enter
  ([herdrdev/herdr#4732](https://github.com/herdrdev/herdr/issues/4732)).
- **A turn during the check.** If the agent starts another turn while the check runs, the
  result is dropped while that turn is still going. If that turn already ended and changed
  code, it checks again. If it changed no code, the result still holds and is sent.
- One run at a time per agent. Each run gets its own process group, so a timeout also stops
  child processes such as test workers.
- State is kept per herdr session, because pane ids like `w1:p1` restart in every session.

Each agent's latest run is logged in
`~/.local/state/herdr/plugins/adhithyaragavan.verify/sessions/<session>/logs/<pane>.log`,
and the popup shows the exact path. Errors from the plugin itself are in
`herdr plugin log list --plugin adhithyaragavan.verify`.

## Compared with similar plugins

- [herdr-green](https://github.com/natori-hrj/herdr-green) runs tests when an agent finishes
  and shows a pass/fail badge. It does not talk to the agent.
- [herdr-testrun](https://github.com/shindakun/herdr-testrun) runs tests in a pane and sends
  failures to the agent when you press a key.
- herdr-verify closes the loop without a pane or a keypress, and stays out of the way:
  it skips turns that changed no code, never sends to a busy agent, and pauses after a set
  number of failed fixes.

## Develop

```bash
cargo test                        # unit tests + end-to-end tests against a fake herdr
cargo clippy --all-targets -- -D warnings
cargo build --release
herdr plugin link "$PWD"          # link skips the build step; rebuild after changes
```

`tests/e2e.rs` runs the real binary the way herdr does (event JSON in the environment, a
fake `herdr` on `HERDR_BIN_PATH` that records every call). It covers the whole loop:
fail, send, skip when nothing changed, fix, pass, pause, resume, never sending to a busy
or blocked agent, the paste fallback, keeping sessions apart, and turns that start while a
check is running (run as concurrent processes, as herdr runs hooks). [TESTING.md](TESTING.md)
records what has been checked against a real herdr.

## License

MIT
