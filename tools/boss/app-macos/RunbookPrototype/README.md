# Boss Runbook Prototype

Stand-alone macOS clickable prototype for trying and comparing four workflow designs — and an embedded real GhosttyKit login-shell terminal in three placements — for collaborative human-and-agent runbooks before settling the production design.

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

- **Switch between four workflow designs without losing state or your live shell** (`⌘1`–`⌘4` or the top bar):
  1. **In-Place List** — document-ordered checklist where finished steps fold to one line and urgent or active steps open right in place (defaults terminal to **Beside**).
  2. **Split Workbench** — persistent left step outline (with `All` / `Needs you` / `Agent steps` quick filters) paired with a stable right-hand step workbench (defaults terminal to **Below**).
  3. **Focused Guide** — one active step on stage at a time, with clickable progress pills above (section phases + steps on 40+ step runbooks) and callouts when another step needs approval or fails elsewhere (defaults terminal to **Below**).
  4. **Your Queue vs Agents** — separates **Needs You Now** (approvals, regressions/failed checks, and ready owner turns) from **Agent Work, Cannot Start Yet, and Completed** (defaults terminal to **Drawer**).
- **Try the real GhosttyKit terminal in all three places (`Below`, `Beside`, `Drawer`):**
  - Click **Terminal** (`⌘J`) or **Put in terminal** next to **Copy** on any command.
  - **Types one line, never Return:** **Put in terminal** never sends a line break or other control character. Backslash continuations are joined into one line; any other multi-line block is typed one line at a time with **Put next line (2 of N)**, which waits for you to run the previous line and reach a fresh prompt. A command containing other control or invisible characters is refused. Placeholders you must fill in (`<path-to-exported-cert.p12>`, `BUDGET_AMOUNT=''`, `CONFIRM='<approval-phrase>'`) are called out before you run it.
  - **Asks before typing into a busy shell:** if a program is running, a command is waiting for the rest of its input, an earlier **Put in terminal** line is still at the prompt, or the shell has not reported that it is ready, nothing is typed until you choose **Type it anyway**. Text you typed yourself and have not run is not detected; the command is added after it, still without Return. A small zsh hook in a private per-terminal `ZDOTDIR` reports prompt, continuation and running events (never command text or output), then loads your own startup files. With another shell the state is unknown, so it always asks, including before closing the window.
  - **Auto-check on command completion:** when a command you ran finishes, the step you put it in the terminal from (or the selected step) is re-checked if it is pending, failed or regressed and its prerequisites are met. Steps waiting for approval or with an agent on them are left alone, and an empty Return does nothing. Commands run inside an SSH session are not seen; the check runs when the session ends. The prototype's check is simulated and does not look at the command's exit status.
  - **Private by default + selection-only help:** Agents never use or read your terminal, and terminal output is never saved. Highlight output in the terminal and click **Ask about selection…** (or right-click › **Ask about Selected Output…**) to review and edit the exact excerpt before sending a question.
  - **Remote host session staging:** Switch to `CI worker horza (47 steps)` and click **Open session to horza** to stage `ssh bduff@horza` at your prompt without running it.
  - **Running-command close guard:** Run `sleep 20` in the terminal and click the window's close button to verify the close confirmation prompt.
- **Compare two real runbooks across five starting situations:**
  - `Release Boss iOS to TestFlight` (`tools/boss/docs/runbooks/boss-ios-testflight-release.md`, 10 steps)
  - `Onboard CI worker host horza` (`tools/remote-execution/runbooks/ci-worker-runbook.md`, 47 steps for the `azure-spot` Linux worker)
  - Choose Situations `1` through `5` from the toolbar menu, inspect **Needs Attention** cards in the left **Work Navigator** (or click **Board Card**), and use **Do this for me**, **Do everything you can**, **Check now**, or the **Simulate** (`flask`) menu on any step.

## Settled by the owner's feedback

_(Decisions from owner review revisions on this prototype PR will be recorded here for the final design and implementation to follow.)_

- **2026-12-31 (task update):** Offer a real GhosttyKit login-shell terminal inside the runbook window (private to the owner, never used or scraped by agents, `"Put in terminal"` stages commands without pressing Return with obvious fill-in placeholders, optional automatic step check when a command finishes, selection-only Q&A with explicit preview, remote host session staging, and close confirmation while a command is running).
- **2026-12-31 (recorded in the design, `#5865`):** The owner chose **Split Workbench**. Terminal placement (`Below`, `Beside`, `Drawer`) is still undecided, with `Below` the default. The design treats this prototype as a reference only.
