# Checking against a real herdr

`cargo test` covers the logic against a fake `herdr`. This file records what has also been
checked against a real herdr server, and what is still open.

## Checked live: herdr 0.9.5, macOS arm64, 2026-12-03

Setup: a headless server in a throwaway session (`herdr --session verify-test server`), the
plugin linked from this checkout, and a small Rust repo with one test. The "agent" was a
script that reports its state with `herdr pane report-agent` and reads its terminal the way
agent UIs do: raw mode, bracketed paste, Enter submits. It fixes the code when it gets a
`[herdr-verify]` message and breaks it when asked to.

| Check | Result |
| --- | --- |
| `plugin link` accepts the manifest, including the `pane.agent_status_changed` hook | ✅ no warnings |
| `watch` action gets the focused pane from herdr's context | ✅ |
| A finished turn (working → idle) triggers `cargo test` | ✅ |
| The failure reaches the agent as **one** message, newlines and code fence intact | ✅ 30 newlines, 1,174 chars, one turn |
| The agent fixes it, the next turn passes, attempts reset | ✅ |
| A turn that changes no code is skipped | ✅ |
| Rapid working/idle flicker does not start runs | ✅ 23 flips in a row, all skipped by the settle check |
| A 90 s check inside the event hook is not killed | ✅ hook ran 91.7 s, exit 0 |
| `cargo` is found when the server starts with `PATH=/usr/bin:/bin` and no `SHELL` | ✅ |
| `last` action opens the popup | ⚠️ herdr accepted it (exit 0), but a headless server has no screen to draw it on |

### Found live and fixed (each has a test in `tests/e2e.rs`)

1. **`herdr agent prompt` refuses agents that report their own state.** herdr answers
   `agent_not_ready: agent w1:p1 is not an active named agent`, even after
   `herdr agent rename`. This covers third-party integrations such as dcode and Vibe. The
   plugin now falls back to one bracketed paste plus Enter. Known upstream:
   [herdrdev/herdr#4732](https://github.com/herdrdev/herdr/issues/4732).
   (`pastes_into_agents_that_report_their_own_state`)
2. **State leaked across herdr sessions.** Pane ids restart in every session, but the
   plugin state folder is shared, so watching `w1:p1` in one session watched `w1:p1` in all
   of them. State now lives under `sessions/<HERDR_SESSION>/`. (`watching_is_per_herdr_session`)
3. When sending failed, the toast said "the agent was busy". It now gives the real reason.
4. **A whole turn can fit inside one check.** Found by hand with Claude Code and a 20 s
   check: a quick turn started and ended while the check ran. Its own finish event was
   skipped ("already running"), and when the check ended the agent was idle, so the result
   was sent without regard to that turn. The plugin now counts turns, and when one ran
   during the check:
   - the agent is busy again: the result is dropped, and that turn's end checks again
     (`drops_the_result_when_a_new_turn_is_running`);
   - the turn changed code: the result is stale, so it checks again on the current code
     (`checks_again_when_a_turn_changed_code_during_the_check`);
   - the turn changed no code (a question such as "list the files"): the result still
     describes the code, so it is kept (`keeps_the_result_when_a_turn_changed_no_code`).
5. **`agent prompt` submits your unsent draft along with the failure.** Found by hand with
   Claude Code: during a check, "this is my unsent draft" was typed but not sent. herdr
   still reported the agent as `idle`, and `herdr agent prompt` added the failure after the
   draft and pressed Enter, so both went out as one message. The plugin now reads the pane's
   visible screen (`herdr pane read --source visible`) before the check and again before
   sending. An idle agent's screen does not change, so if it did, nothing is sent and the
   toast says why. Digits are ignored, so a clock or context counter in a status line does
   not block sending. An idle Claude Code screen read 8 s apart was identical. Known
   upstream as a limitation of `agent prompt`:
   [herdrdev/herdr#4001](https://github.com/herdrdev/herdr/issues/4001). This guard is a
   best-effort check: typing in the moment between the last read and the send is not caught.
   (`never_sends_into_a_draft`, `a_status_line_clock_is_not_a_draft`)

## Still open: needs you at the keyboard

These need a real Claude Code session. That means answering Claude Code's own
folder-trust and permission prompts, which is yours to do, not the plugin's or mine.

- [x] **Claude Code via `agent prompt`.** Checked by hand on 2026-12-03: Claude Code was asked
      to change `add` to `left - right` without touching the test. When its turn ended,
      `cargo test` failed and the failure went through `agent prompt` as one message
      (the log shows `via AgentPrompt`). Claude replied that the only ways to pass would go
      against the user's instructions, and asked which way to go. It neither weakened the
      test nor reverted the change. Its reply changed no code, so the next check was
      skipped, with no loop.
- [x] **The popup draws** in a real terminal. Checked by hand on 2026-12-03 (`prefix+shift+l`).
- [x] **A turn during the check, by hand** (finding 4). Checked on 2026-12-03 with Claude Code
      and `command = "sleep 20; cargo test"`. Claude changed `add` to subtract; while that check
      ran, the next prompt changed it back. The log says `a new turn is running; result dropped`,
      no failure was sent, and the check after the second turn passed. A dropped result is not
      recorded as checked, so the next turn is checked even if it changes nothing.
- [x] **Typing during the check, after fix 5.** Checked on 2026-12-03 with Claude Code: a turn
      changed code with the test still failing, and a draft was typed during the 20 s check.
      Nothing was sent, the draft was left as typed, and the toast said "Not sent: the pane
      changed during the check, so you may be typing there".
