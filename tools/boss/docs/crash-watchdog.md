# Crash watchdog and unexpected-exit diagnostics

If you are reading this because Boss printed

```
boss crash-watchdog: crash handler did not terminate the process within 10s of a
fatal signal (see tools/boss/docs/crash-watchdog.md); killing it now.
```

then Boss crashed, its crash reporter failed to finish handling that crash, and the watchdog terminated the process instead of letting it hang. The app will have died with signal 14 (`SIGALRM`, "Alarm clock"), and macOS will have written a crash report naming the wedged thread. **That report is the interesting artifact** — it shows what the crash handler was stuck on.

## The incident this exists for

On 2026-07-29 Boss v1.0.427 aborted and did not crash. It livelocked: the crash-handler thread spun at 100 % CPU for ~11.5 hours, the main runloop starved, and the engine piled up timed-out RPCs (`send_to_app: timed out waiting for app response`, queue depth 100+, oldest age ~15 minutes) against an app that was alive but useless. A clean crash would have cost minutes; the hang cost most of a day.

A `sample` of the wedged process put every one of 1619 samples on the crash-handler thread in `sentry__enter_signal_handler` → `pthread_equal` → `pthread_self`, reached via `TerminalLoopLog.writeLine` → `-[NSFileHandle writeData:]` → `NSException` → `abort` → signal handler → `google_breakpad::ExceptionHandler::WriteMinidumpWithException` → `sentry__breakpad_backend_callback` → `send_envelope_disk_transport`. `/System/Volumes/Data` had ~4.1 GiB free of 1.8 TiB at the time.

## Root cause

The spin is **upstream, in sentry-native 0.7.8**, which Boss statically links through the prebuilt `GhosttyKit.xcframework` (`ghostty` → `pkg/sentry` → sentry-native 0.7.8; `nm` on `libghostty-internal-fat.a` confirms `_sentry__enter_signal_handler`, `_sentry__block_for_signal_handler` and `_g_in_signal_handler` are all in the shipped archive). `src/sentry_sync.c` in that version reads:

```c
static sig_atomic_t g_in_signal_handler = 0;
static sentry_threadid_t g_signal_handling_thread = { 0 };

bool sentry__block_for_signal_handler(void) {
    while (__sync_fetch_and_add(&g_in_signal_handler, 0)) {
        if (sentry__threadid_equal(sentry__current_thread(),
                                   g_signal_handling_thread)) {
            return false;
        }
        sentry__cpu_relax();
    }
    return true;
}

void sentry__enter_signal_handler(void) {
    sentry__block_for_signal_handler();
    g_signal_handling_thread = sentry__current_thread();
    __sync_fetch_and_or(&g_in_signal_handler, 1);
}

void sentry__leave_signal_handler(void) {
    __sync_fetch_and_and(&g_in_signal_handler, 0);
}
```

Four properties combine badly:

1. The wait is an **unbounded busy-spin**. No timeout, no bounded retry, no give-up path. `sentry__cpu_relax()` does not yield, which is why the thread sat at 100 % CPU rather than idling.
2. Its **only** escape, short of the guard being released, is `pthread_equal(pthread_self(), g_signal_handling_thread)` — the sampled leaf frames.
3. The guard is released **only** by `sentry__leave_signal_handler()`, which is the _last_ statement of `sentry__breakpad_backend_callback` — after the minidump is written, the envelope is serialised, `sentry__capture_envelope` has run the disk transport, and the queue has been dumped. Any failure to reach that line latches `g_in_signal_handler` at 1 for the life of the process.
4. `g_signal_handling_thread` is a plain, non-atomic global, written _before_ the flag is raised and **never reset on leave**. Two threads crashing close together can therefore leave the ownership record pointing at a thread that is not the one holding the guard — after which the true owner fails its own same-thread check and spins on itself.

The guard is not only taken on crash entry: `sentry_sync.h` routes `sentry__mutex_lock`, `sentry__mutex_unlock`, `sentry__cond_wait` and `sentry__cond_wait_timeout` through `sentry__block_for_signal_handler()` too. So once the flag is latched, _any_ thread that touches a Sentry mutex joins the spin.

Full disk is the trigger, not the mechanism: it is what made the aborting write fail, what made crash handling unable to complete, and — because Boss has several independent JSONL diagnostics writers, each on its own queue, all of which abort the same way on a failed `FileHandle.write` — what made concurrent aborts likely. The livelock itself is the guard.

### Alternatives considered and rejected

| Hypothesis                                              | Verdict                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Genuine spinlock in the re-entrancy guard               | **Confirmed.** `sentry__block_for_signal_handler` is literally an unbounded spinlock and 100 % of samples are inside it.                                                                                                                                                                                                                                        |
| Disk-full re-entry into the signal handler              | Contributing trigger, not the mechanism. The guard does no I/O; what the full disk did was prevent the handler from ever reaching `sentry__leave_signal_handler()`.                                                                                                                                                                                             |
| Signal delivered to a thread that never clears the flag | Supported, and the reason the latch is permanent — see points 3 and 4 above.                                                                                                                                                                                                                                                                                    |
| Known upstream fix available                            | Partly. sentry-native #1446 ("fix: split inproc handler thread", 2026-02-18, post-0.7.8) added a `g_signal_handler_depth` counter so a _recursive_ crash on the owning thread returns a depth instead of spinning. It does **not** bound the cross-thread wait: current `master` still spins forever there. So upgrading would narrow the window, not close it. |

This is upstream C compiled into a binary-only xcframework. It is neither our code nor our Sentry configuration — Boss never calls `sentry_init`; `ghostty_init` does. Since even fixed upstream offers no bounded-time termination guarantee, Boss enforces one itself.

## What the watchdog does

[`CrashWatchdog`](../app-macos/Sources/CrashWatchdog/CrashWatchdog.swift) chains a handler **in front of** whatever Sentry/Breakpad installed, for `SIGABRT`, `SIGBUS`, `SIGFPE`, `SIGILL`, `SIGSEGV` and `SIGSYS`. On a fatal signal it:

1. arms a kernel `alarm()` deadline (once — a cascade of further crashes must not keep pushing it out);
2. unblocks `SIGALRM` on the current thread, because Darwin's `abort(3)` blocks every signal except `SIGABRT` before raising, and a process-directed `SIGALRM` no other thread can accept would simply stay pending forever;
3. calls the previously installed handler, so crash reporting runs exactly as it did before; and
4. if that handler ever returns, restores the default disposition and re-raises, so the process dies with the signal it actually received.

The bound is a **kernel timer plus a default signal disposition**, deliberately not a watchdog thread. A watchdog thread has to be scheduled, and can be blocked behind whatever wedged the crash handler — a held malloc lock, a spinning peer, a starved runloop. `alarm()` needs nothing from userspace once armed.

Every call the handlers make (`sigaction`, `alarm`, `signal`, `pthread_sigmask`, `write`, `raise`, `_exit`) is on POSIX's async-signal-safe list, and all state they touch is allocated during `install()` and reached through raw pointers, so no Swift global initialiser, allocation, or exclusivity check runs on the crash path.

`install()` is called from `GhosttyBootstrap` after observing Breakpad's hardware exception ports. The ordering is load-bearing: `ghostty_init` starts Sentry on another thread and can return before its handlers exist. Breakpad installs SIGABRT before setting its task ports, so observing the changed ports is the readiness barrier. Installing the watchdog before that would let Breakpad replace it later.

### Scope

The watchdog covers signal-delivered faults. Boss now restores the task-level Mach exception ports from before Ghostty initialization (see below), so Breakpad no longer claims hardware faults through those ports. Hardware faults follow the pre-existing macOS/debugger routing instead. `abort()` — the reported failure mode, and the terminal path of every uncaught `NSException` — delivers `SIGABRT` to the faulting thread and remains covered.

## Tuning

`BOSS_CRASH_WATCHDOG_SECONDS` overrides the grace period, in whole seconds. Read once at install. Values are clamped to `[1, 600]`: `0` would _cancel_ the `alarm()` rather than shorten it, and anything past ten minutes recreates the incident. Unset, empty, and unparseable values fall back to the 10-second default, which is roughly an order of magnitude more than writing a minidump plus an envelope takes for a multi-GB-RSS process.

Raising it is reasonable if a legitimate crash report is being cut short (you would see the watchdog message on a crash that _was_ being reported successfully). Lowering it below a couple of seconds risks pre-empting a merely slow crash handler.

## Tests

- `//tools/boss/app-macos/Tests/CrashWatchdog:crash_watchdog_livelock_test` is the reproduction. It injects sentry-native 0.7.8's spin loop as the prior `SIGABRT` handler in a real subprocess and asserts three things: unguarded, that process hangs (so a broken reproduction cannot silently turn the real assertion green); guarded, it dies by `SIGALRM` inside the grace, having still entered the prior handler; and with a well-behaved prior handler it dies immediately by `SIGABRT`, without the watchdog involved.
- `//tools/boss/app-macos/Tests/CrashWatchdog:CrashWatchdogTests` covers the pure parts — grace clamping and the reserved-disposition filter.

## Unexpected `exit()` calls

On December 29, 2026, Boss 1.0.1711 disappeared with a background thread entering the system exit handler, without a crash report, Ghostty dump, or confirmed-quit update handoff. The trigger remains unknown. Disassembly of 1.0.1715 suggested Breakpad's `ExceptionHandler::WaitForMessage`: when `exc_server` rejects a Mach message, it calls `exit(1)`. A message not naming the current task bypasses minidump generation first. An ordinary child fault is not proof of this trigger: a valid exception message can decode successfully even when its callback returns `KERN_FAILURE`.

The regression harness links Boss's pinned Ghostty archive and reproduces that exact route with an intentionally unknown MIG message id and a nonmatching task. It observes status 1 and a backtrace naming `WaitForMessage`. This confirms the bundled failure path, **not** the origin of the incident's message or the behavior of the older incident binary.

### Durable records

[`ProcessExitGuard`](../app-macos/Sources/ProcessExitGuard/ProcessExitGuard.c) installs an `atexit` callback at the app entry point, before app/model construction. Unexpected calls to `exit()` (including returning from main) write a unique, mode-0600 file in Boss's application support directory, under `diagnostics/unexpected-exits/exit-<launch-time>-<pid>.txt`. It contains exit time as Unix seconds/nanoseconds, pid, full app version, thread id, whether this is the main thread, and up to 64 stack frames from the exiting thread. Symbolized frames include image addresses/offsets; stripped symbols require the matching binary/dSYM for further symbolication. Saved return addresses are adjusted into the caller's instruction range so a non-returning call at a function boundary is not attributed to the next symbol.

Installation opens the directory and copies metadata ahead of time. The callback uses C/POSIX APIs, no Swift/Foundation, logger, dispatch queue, or app lock. Before unwinding or I/O it arms a two-second kernel `SIGALRM` with default disposition and unblocks it on the exiting thread; an already shorter alarm is retained. This bounds even a stuck unwinder, symbolizer, filesystem call, or later exit handler. The deadline stays armed through exit. Completed records and their directory are flushed; a deadline or I/O failure can leave a partial or missing record. Failure to install is reported to the unified log under `exit-diagnostics`.

Confirmed quit is marked only in `applicationWillTerminate`; the startup update swap and the `bossctl update` restart are marked only immediately before their committed `exit(0)`. The marker is a lock-free reference to the terminating thread: a simultaneous background exit is still unexpected. A requested or cancelled quit does not suppress records. Capture mode does not install the recorder; isolated app instances write beside their explicit socket instead of production support state. Forked children cannot write a record for their parent.

This is an `exit()` diagnostic, not a replacement for crash reporting. `_exit`, `_Exit`, fatal signals, `SIGKILL`, and power loss do not run `atexit`. Nor can this callback observe an earlier exit handler that never reaches it; callbacks run in reverse registration order. Fatal-signal hangs remain the watchdog's responsibility. Files are small and unique per launch and retained for diagnosis; there is no automatic deletion.

### Mach exception routing

Immediately before `ghostty_init`, Boss snapshots the task ports for Breakpad's four hardware exception masks: bad access, bad instruction, arithmetic, and breakpoint. Ghostty initializes Sentry asynchronously; returning from `ghostty_init` does not mean Breakpad has installed its handlers. Boss queries the task ports until all four masks have valid replacement ports. The query releases every acquired send right and never takes Sentry's initialization lock. It sleeps one millisecond between queries and stops after five seconds so a failed backend cannot hang app startup.

After that wait, Boss restores the saved masks, ports, behaviors and flavors, including null/default routing and any pre-existing debugger handler, and releases the snapshot's send rights. Other exception classes and thread-level ports are untouched. Save, readiness and restoration failures are logged with their Mach return codes. Setup is best effort on failure: a backend that installs after the five-second deadline can replace the restored ports or watchdog. Such a failure is explicitly reported, not treated as successful detachment.

The startup race was observed in the subprocess regression: the pre-restoration lookup returned no Breakpad port even though `ghostty_init` had returned success. The pinned [Ghostty initialization code](https://github.com/ghostty-org/ghostty/blob/71c2d68eb40d4e51d30d94e46e7b0c305aa4407f/src/crash/sentry.zig) launches `sentry-init`; [Breakpad's installer](https://github.com/getsentry/breakpad/blob/eb28e7ed9c1c1e1a717fa34ce0178bf471a6311f/src/client/mac/handler/exception_handler.cc) installs SIGABRT and then the task ports. An immediate restore without this readiness check can be undone by the initializer later.

New children therefore inherit the restored task ports, not Breakpad's receiver. Hardware faults follow macOS crash reporting (or an attached debugger) and **no longer produce Breakpad `.ghosttycrash` dumps through these task ports**. Breakpad's receiver is deliberately not destroyed: its SIGABRT path uses it for explicit minidump requests. The SIGABRT disposition is unchanged, and `CrashWatchdog.install()` still chains after Ghostty initialization. This removes routing to the receiver; it cannot revoke a send right already held elsewhere or fix Breakpad's decoder. Ghostty initialization runs before terminal children are created.

### Subprocess regression coverage

`bazel test //tools/boss/app-macos/Tests/ProcessExitGuard:process_exit_test` exercises real subprocesses for:

- a background-thread `exit(23)` with a record identifying `background_exit_caller` and process/thread/version/time metadata;
- confirmed quit, committed startup swap, and capture exclusion with no record, plus a background exit during main-thread confirmed quit that still records;
- a stuck later exit callback terminated by the two-second alarm after recording;
- the bundled Breakpad decoder's rejected-message exit before restoration;
- restored default routing, inherited child routing, preservation of an existing exception port, and unchanged SIGABRT disposition. The same invalid message sent through the restored custom port cannot reach Breakpad.
- deliberately delayed Ghostty initialization: readiness cannot succeed before the backend replaces the saved ports; an unchanged valid debugger port is insufficient;
- a missing backend: the readiness deadline returns a timeout, preserves the saved snapshot for retry/restoration, and leaves default routing intact;
- delivery of the invalid message from both the parent and a forked child to the restored custom receive port, proving routing without assuming port names are identical across tasks.

The existing `crash_watchdog_livelock_test` separately verifies SIGABRT chaining and its bounded termination guarantee.
