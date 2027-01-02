# Boss Runbook Prototype

Stand-alone macOS clickable prototype for collaborative human-and-agent runbooks using Split Workbench, with an embedded real GhosttyKit login-shell terminal in three placements.

It runs as its own private Bazel target with zero engine, network, or account dependencies, and never reads or touches `~/Library/Application Support/Boss/`. Interactive UI state is persisted across launches in `~/Library/Application Support/RunbookPrototype/state-v1.json` (never persisting terminal contents) and can be cleared at any time from the **Reset** menu in the toolbar.

## Commands

```sh
# Launch the interactive Mac app (with real GhosttyKit login shell)
bazel run -c opt //tools/boss/app-macos/RunbookPrototype:runbook_prototype

# Run hermetic behavioural verification
bazel test //tools/boss/app-macos/RunbookPrototype:prototype_test

# Export 2x Retina light/dark screenshots and attachments.tsv
bazel run -c opt //tools/boss/app-macos/RunbookPrototype:runbook_prototype -- --capture /tmp/runbook-prototype-captures
```

## What to try

- **Split Workbench:** a persistent left step outline with `All` / `Needs you` / `Agent steps` filters and a stable right-hand workbench.
- **Try the real GhosttyKit terminal in all three places (`Below`, `Beside`, `Drawer`):**
  - Click **Terminal** (`⌘J`) or **Put in terminal** next to **Copy** on any command.
  - **Types one line, never Return:** **Put in terminal** never sends a line break or other control character. Backslash continuations are joined into one line; any other multi-line block is typed one line at a time with **Put next line (2 of N)**, which waits for you to run the previous line and reach a fresh prompt. A command containing other control or invisible characters is refused. Placeholders you must fill in (`<path-to-exported-cert.p12>`, `BUDGET_AMOUNT=''`, `CONFIRM='<approval-phrase>'`) are called out before you run it.
  - **Asks before typing into a busy shell:** if a program is running, a command is waiting for the rest of its input, an earlier **Put in terminal** line is still at the prompt, nothing is typed until you choose **Type it anyway**. Text you typed yourself and have not run is not detected; the command is added after it, still without Return. A small zsh hook in a private per-terminal `ZDOTDIR` reports prompt, continuation and running events (never command text or output), then loads your own startup files. If the shell never reports a ready prompt, nothing is typed: the banner offers **Copy**, with no typing override. Closing an unknown shell still asks.
  - **Auto-check on command completion:** when a command you ran finishes successfully, the step you put it in the terminal from (or the selected step) is re-checked if it is pending, failed or regressed and its prerequisites are met. A multi-line command checks its step only after its last line succeeds. Steps waiting for approval or with an agent on them are left alone, and an empty Return does nothing. Commands run inside an SSH session are not seen; the check runs when the session ends. A nonzero exit code is shown and leaves the step open; it marks a step failed only when that step's command was put in the terminal, and never replaces a "was true" record. Only exit code zero triggers the visibly labelled **Simulated check**; this prototype does not verify real setup.
  - **Private by default + selection-only help:** Agents never use or read your terminal, and terminal output is never saved. Highlight output in the terminal and click **Ask about selection…** (or right-click › **Ask about Selected Output…**) to review and edit the exact excerpt before sending a question.
  - **Remote host session staging:** Switch to `CI worker horza (47 steps)` and click **Open session to horza** to stage `ssh bduff@horza` at your prompt without running it.
  - **Running-command close guard:** Run `sleep 20` in the terminal and click the window's close button to verify the close confirmation prompt.
- **Compare two real runbooks across five starting situations:**
  - `Release Boss iOS to TestFlight` (`tools/boss/docs/runbooks/boss-ios-testflight-release.md`, 10 steps)
  - `Onboard CI worker host horza` (`tools/remote-execution/runbooks/ci-worker-runbook.md`, 47 steps for the `azure-spot` Linux worker)
  - Choose Situations `1` through `5` from the toolbar menu, inspect **Needs Attention** cards in the left **Work Navigator** (or click **Board Card**), and use **Do this for me**, **Do everything you can**, **Check now**, or the **Simulate** (`flask`) menu on any step.

## Settled by the owner's feedback

The workflow walkthrough is complete. Terminal placement remains open; Below is the default, with Beside and Drawer still available.

- **2026-12-31 (task update):** Offer a real GhosttyKit login-shell terminal inside the runbook window (private to the owner, never used or scraped by agents, `"Put in terminal"` stages commands without pressing Return with obvious fill-in placeholders, optional automatic step check when a command finishes, selection-only Q&A with explicit preview, remote host session staging, and close confirmation while a command is running).
- **2026-12-31:** After trying all four designs, the owner chose **Split Workbench**: “split workbench feels like the best option. Let’s use this as the design.” It is now the only design; the switcher and Cmd-1 through Cmd-4 shortcuts have been removed. Terminal placement (`Below`, `Beside`, `Drawer`) is still undecided, with `Below` the default. The design treats this prototype as a reference only.
