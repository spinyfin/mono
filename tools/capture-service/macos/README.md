# Capture helper

`capture-helper` is the signed macOS program that takes a PNG of one window
with ScreenCaptureKit. The [runner](../runner/README.md) starts it for window
capture states. It only ever captures a single window of the process it is told
about: there is no display or whole-desktop mode, so a missing or ambiguous
window is a failure.

It is not used for app-produced capture, which remains Boss's default
(`--capture-to`).

## Command line

```sh
capture-helper preflight
capture-helper capture --pid <pid> (--window-id <n> | --title <exact title>) \
  --output <new file.png> --timeout-ms <1-600000>
```

It prints one JSON object and exits 0 only when `status` is `ok`. A successful
capture reports `window_id`, `width` and `height`. A failure reports `code` and
a `message` saying what to do, and writes no file.

| Code                      | Meaning                                                    |
| ------------------------- | ---------------------------------------------------------- |
| `screen_recording_denied` | The Screen Recording grant is missing.                     |
| `gui_session_unavailable` | No console GUI session, or the screen is locked.           |
| `window_not_found`        | The process has no on-screen window matching the selector. |
| `window_ambiguous`        | More than one window matches.                              |
| `capture_timeout`         | The capture did not finish in time.                        |
| `capture_failed`          | ScreenCaptureKit or writing the PNG failed.                |
| `invalid_request`         | Bad arguments, or the output already exists.               |

The runner adds these codes:

| Code                         | Meaning                                                       |
| ---------------------------- | ------------------------------------------------------------- |
| `capture_helper_unavailable` | No helper is installed or configured.                         |
| `signature_mismatch`         | The installed helper does not have the expected identity.     |
| `driver_failed`              | The driver exited unsuccessfully.                             |
| `driver_not_ready`           | The driver exited without signalling readiness.               |
| `driver_protocol`            | Bad readiness message, or the driver wrote the output itself. |
| `driver_timeout`             | The driver did not signal and exit before the state deadline. |
| `app_exited`                 | The app exited before the capture finished.                   |
| `helper_failed`              | The helper exited without a report.                           |
| `invalid_png`                | The output is not a PNG of the reported size.                 |

## Writing a driver

A driver is a command in the repository being captured. The runner launches the
app, then runs the driver with:

- `CAPTURE_APP_PID`: the app's process id;
- `CAPTURE_STATE`: the name of the wanted state;
- `CAPTURE_CONTROL_PIPE`: a FIFO belonging to this job.

Once the app shows the wanted state, with its window on screen, the driver
writes one line to the pipe and exits 0:

```json
{ "event": "ready", "windows": [{ "identifier": "main", "window_id": 1234 }] }
```

`windows` is needed only when the plan selects a window by identifier.
`window_id` is the CoreGraphics window number (`NSWindow.windowNumber`), so the
app's test API has to expose it. A title selector needs no `windows` list.

[`Fixtures/CaptureFixture.swift`](Fixtures/CaptureFixture.swift) is a small app
that reports its own window numbers.

## Grants each driver mode needs

| Mode                                    | Screen Recording    | Accessibility                                 | Apple Events (Automation)                |
| --------------------------------------- | ------------------- | --------------------------------------------- | ---------------------------------------- |
| App-produced PNG (no driver, no helper) | No                  | No                                            | No                                       |
| Driver using the app's test API         | Yes, for the helper | No                                            | No                                       |
| Driver using Accessibility automation   | Yes, for the helper | Yes, for the driver                           | No                                       |
| Driver using AppleScript                | Yes, for the helper | Only for UI scripting through `System Events` | Yes, for the driver, once per target app |

The helper itself needs neither Accessibility nor Apple Events.

A person grants these in System Settings, under Privacy & Security. Nothing here
prompts for them, and consent dialogs must never be automated. macOS can
attribute a child process's request to the process that launched it, so grant
and verify in the context that will really capture: the helper started by the
installed runner under its LaunchAgent. A grant that works from a terminal
proves nothing about that context.

## Signing

The grant is tied to the helper's designated requirement: the identifier
`com.brianduff.capture-helper` signed by one Developer ID team. Bazel builds it
ad-hoc signed, which the runner rejects. Sign the installed copy with the
repository's Developer ID tooling (see its header for the identity variables):

```sh
bazel build --remote_download_outputs=toplevel //tools/capture-service/macos:capture-helper
cp bazel-bin/tools/capture-service/macos/capture-helper <install path>
chmod u+w <install path>
tools/boss/installer/sign-boss-app.sh sign-tool <install path> com.brianduff.capture-helper
```

Then pass `--capture-helper <install path> --capture-team-id <team id>` to
`capture-runner run-once`. The runner checks the requirement with `codesign`
before it launches the app.

## Tests

`bazel test //tools/capture-service/...` needs no grants and opens no windows.

`bazel test //tools/capture-service/runner:gui_test` drives the real helper
against the fixture app. It is `manual` because it needs an unlocked GUI session
with Screen Recording granted, and it puts windows on that screen. macOS CI
builds it but does not run it. The Bazel build is not Developer ID signed, so
the test replaces the `codesign` check and does not exercise the signing
identity.
