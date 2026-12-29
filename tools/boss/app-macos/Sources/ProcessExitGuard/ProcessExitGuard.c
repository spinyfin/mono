#include "include/ProcessExitGuard.h"

#include <errno.h>
#include <execinfo.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int directory_fd = -1;
static pid_t owner_pid;
static char app_version[128];
static char record_name[128];
// Darwin lazily allocates C thread-local storage on first access. Do not use
// TLS before arming the deadline: the exiting thread may hold malloc locks.
_Static_assert(ATOMIC_POINTER_LOCK_FREE == 2, "exit marker must be lock-free");
static _Atomic(pthread_t) expected_thread;

static void record_exit(void) {
    if (getpid() != owner_pid || directory_fd < 0 ||
        atomic_load_explicit(&expected_thread, memory_order_relaxed) == pthread_self()) return;

    // Arm before any libc unwinding, formatting or filesystem work: those may
    // take locks held by another thread. No Foundation/Swift or logging queues.
    struct sigaction action = {0};
    action.sa_handler = SIG_DFL;
    sigemptyset(&action.sa_mask);
    sigaction(SIGALRM, &action, NULL);
    sigset_t signals;
    sigemptyset(&signals);
    sigaddset(&signals, SIGALRM);
    pthread_sigmask(SIG_UNBLOCK, &signals, NULL);
    unsigned prior_alarm = alarm(2);
    if (prior_alarm && prior_alarm < 2) alarm(prior_alarm);

    int fd = openat(directory_fd, record_name,
                    O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd >= 0) {
        char header[512];
        uint64_t thread = 0;
        pthread_threadid_np(NULL, &thread);
        struct timespec now = {0};
        clock_gettime(CLOCK_REALTIME, &now);
        int length = snprintf(header, sizeof(header),
            "unexpected exit\ntime_unix=%lld.%09ld\npid=%d\nversion=%s\nthread=%llu\nmain_thread=%d\n",
            (long long)now.tv_sec, now.tv_nsec, owner_pid, app_version,
            (unsigned long long)thread, pthread_main_np());
        if (length > 0 && (size_t)length < sizeof(header)) write(fd, header, (size_t)length);
        void *frames[64];
        int count = backtrace(frames, 64);
        // Saved return PCs can point exactly at the next symbol after a
        // noreturn exit call. Attribute them to the calling instruction range.
        for (int i = 1; i < count; ++i) frames[i] = (void *)((uintptr_t)frames[i] - 1);
        backtrace_symbols_fd(frames, count, fd);
        fsync(fd);
        close(fd);
        fsync(directory_fd);
    }
    // Leave the deadline armed through the remaining exit handlers: a later
    // handler must not turn a recorded exit into a hung process.
}

int boss_exit_guard_install(const char *directory, const char *version) {
    if (directory_fd >= 0) return EALREADY;
    directory_fd = open(directory, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (directory_fd < 0) return errno;
    owner_pid = getpid();
    snprintf(app_version, sizeof(app_version), "%s", version);
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    snprintf(record_name, sizeof(record_name), "exit-%lld-%ld-%d.txt",
             (long long)now.tv_sec, now.tv_nsec, owner_pid);
    if (atexit(record_exit) != 0) {
        close(directory_fd);
        directory_fd = -1;
        return ENOMEM;
    }
    return 0;
}

void boss_exit_guard_expect_current_thread(void) {
    atomic_store_explicit(&expected_thread, pthread_self(), memory_order_relaxed);
}

// Breakpad's s_exception_mask. Other exception classes are untouched.
static const exception_mask_t hardware_mask = EXC_MASK_BAD_ACCESS |
    EXC_MASK_BAD_INSTRUCTION | EXC_MASK_ARITHMETIC | EXC_MASK_BREAKPOINT;
static exception_mask_t saved_masks[EXC_TYPES_COUNT];
static mach_port_t saved_ports[EXC_TYPES_COUNT];
static exception_behavior_t saved_behaviors[EXC_TYPES_COUNT];
static thread_state_flavor_t saved_flavors[EXC_TYPES_COUNT];
static mach_msg_type_number_t saved_count;
static int have_snapshot;

kern_return_t boss_exception_ports_save(void) {
    if (have_snapshot) return KERN_FAILURE;
    saved_count = EXC_TYPES_COUNT;
    kern_return_t result = task_get_exception_ports(mach_task_self(), hardware_mask,
        saved_masks, &saved_count, saved_ports, saved_behaviors, saved_flavors);
    have_snapshot = result == KERN_SUCCESS;
    return result;
}

kern_return_t boss_exception_ports_restore(void) {
    if (!have_snapshot) return KERN_FAILURE;
    kern_return_t result = task_set_exception_ports(mach_task_self(), hardware_mask,
        MACH_PORT_NULL, EXCEPTION_DEFAULT, THREAD_STATE_NONE);
    for (mach_msg_type_number_t i = 0; i < saved_count; ++i) {
        kern_return_t restored = task_set_exception_ports(mach_task_self(), saved_masks[i],
            saved_ports[i], saved_behaviors[i], saved_flavors[i]);
        if (restored != KERN_SUCCESS) result = restored;
        if (MACH_PORT_VALID(saved_ports[i])) mach_port_deallocate(mach_task_self(), saved_ports[i]);
    }
    have_snapshot = 0;
    return result;
}
