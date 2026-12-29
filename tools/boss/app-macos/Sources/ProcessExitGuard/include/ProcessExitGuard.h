#ifndef BOSS_PROCESS_EXIT_GUARD_H
#define BOSS_PROCESS_EXIT_GUARD_H

#include <mach/mach.h>

// Install once, before starting other threads. Directory must already exist.
int boss_exit_guard_install(const char *directory, const char *version);
// Marks the terminating thread only: a background exit during confirmed
// main-thread shutdown is still unexpected. Call only when quit is confirmed,
// or a startup swap commits; only one thread can be marked at a time.
void boss_exit_guard_expect_current_thread(void);

// Save before ghostty_init. Ghostty starts Sentry asynchronously: wait for its
// task ports before restoring them and chaining CrashWatchdog after SIGABRT.
// The bounded wait uses only Mach queries, never Sentry's initialization lock.
// A timeout leaves the snapshot intact so the caller can retry.
// Restore pre-existing handlers (including a debugger). Does not touch signals.
kern_return_t boss_exception_ports_save(void);
kern_return_t boss_exception_ports_wait_for_handler(unsigned timeout_ms);
kern_return_t boss_exception_ports_restore(void);

#endif
