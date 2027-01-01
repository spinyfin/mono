# Runbook design pictures

HTML mocks of the chosen Split Workbench and of the runbook terminal, for the
design [runbooks-steps-that-check-themselves-and-that-agents-can-do.md](../runbooks-steps-that-check-themselves-and-that-agents-can-do.md).

They show the 8-step TestFlight run at 4 of 8 checked (S5 selected):

| File                                   | What it shows                                                     |
| -------------------------------------- | ----------------------------------------------------------------- |
| `split-workbench-half-done.html`       | Split Workbench: left outline, right S5 workbench, 4 of 8 checked |
| `terminal-below.html`                  | Default Below terminal with S5 command typed and not run          |
| `terminal-command-finished-check.html` | Finished command (exit 0) running S5's real check                 |
| `terminal-type-anyway.html`            | Type Anyway confirmation when another program is in front         |
| `terminal-ask-about-selection.html`    | Ask about selection sheet with editable preview                   |
| `iphone-command-step.html`             | Phase 2 iPhone command step: Copy, no Put in terminal             |

Open any file in a browser. PNGs used in the design and in review attachments
are captured from these files with headless Chrome; they are not committed.

```sh
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
"$CHROME" --headless --disable-gpu --hide-scrollbars --force-device-scale-factor=2 \
  --window-size=1280,860 --screenshot=/tmp/split-workbench-half-done.png \
  "file://$PWD/split-workbench-half-done.html"
```
