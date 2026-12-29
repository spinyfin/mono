#include "tools/boss/app-macos/Sources/ProcessExitGuard/include/ProcessExitGuard.h"
#include "ghostty.h"

#include <mach/ndr.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// External and not tail-called so dladdr/backtrace_symbols_fd can name it.
__attribute__((noinline)) void *background_exit_caller(void *unused) {
    (void)unused;
    exit(23);
}

static void stuck_exit_handler(void) {
    for (;;) pause();
}

static void *delayed_ghostty_init(void *argv) {
    // Force the ordering that failed in CI: the main thread reaches the
    // readiness check while the asynchronous backend has not installed yet.
    const struct timespec delay = {.tv_nsec = 100000000};
    nanosleep(&delay, NULL);
    if (ghostty_init(1, argv) != GHOSTTY_SUCCESS) _exit(97);
    return NULL;
}

static mach_port_t hardware_port(void) {
    exception_mask_t masks[EXC_TYPES_COUNT];
    mach_port_t ports[EXC_TYPES_COUNT];
    exception_behavior_t behaviors[EXC_TYPES_COUNT];
    thread_state_flavor_t flavors[EXC_TYPES_COUNT];
    mach_msg_type_number_t count = EXC_TYPES_COUNT;
    if (task_get_exception_ports(mach_task_self(), EXC_MASK_BAD_ACCESS,
        masks, &count, ports, behaviors, flavors) != KERN_SUCCESS) abort();
    mach_port_t result = MACH_PORT_NULL;
    for (unsigned i = 0; i < count; ++i) {
        if (MACH_PORT_VALID(ports[i])) {
            if (!result) result = ports[i];
            else mach_port_deallocate(mach_task_self(), ports[i]);
        }
    }
    return result;
}

static void send_unhandled_message(mach_port_t port) {
    // Breakpad's ExceptionMessage layout, with an unknown MIG message id and
    // no task matching this process. It skips the dump, then exc_server rejects
    // the id. This deliberately reproduces a route, not the unknown incident.
    struct {
        mach_msg_header_t header;
        mach_msg_body_t body;
        mach_msg_port_descriptor_t thread;
        mach_msg_port_descriptor_t task;
        NDR_record_t ndr;
        exception_type_t exception;
        mach_msg_type_number_t code_count;
        integer_t code[2];
    } message = {0};
    message.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
    message.header.msgh_remote_port = port;
    message.header.msgh_size = sizeof(message);
    message.header.msgh_id = 99999;
    message.exception = EXC_BAD_ACCESS;
    if (mach_msg(&message.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
        sizeof(message), 0, MACH_PORT_NULL, 1000, MACH_PORT_NULL) != KERN_SUCCESS) abort();
}

static void receive_unhandled_message(mach_port_t port) {
    struct {
        mach_msg_header_t header;
        char payload[512];
    } message;
    if (mach_msg(&message.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0,
        sizeof(message), port, 1000, MACH_PORT_NULL) != KERN_SUCCESS ||
        message.header.msgh_id != 99999) abort();
}

int main(int argc, char **argv) {
    if (argc != 3) return 90;
    const char *mode = argv[1];
    if (!strcmp(mode, "bounded")) atexit(stuck_exit_handler);
    if (strcmp(mode, "capture") && boss_exit_guard_install(argv[2], "exit-test-version")) return 91;
    if (!strcmp(mode, "quit") || !strcmp(mode, "startup-swap")) {
        boss_exit_guard_expect_current_thread();
        return 0;
    }
    if (!strcmp(mode, "capture")) return 0;
    if (!strcmp(mode, "background") || !strcmp(mode, "bounded") || !strcmp(mode, "quit-background")) {
        if (!strcmp(mode, "quit-background")) boss_exit_guard_expect_current_thread();
        pthread_t thread;
        if (pthread_create(&thread, NULL, background_exit_caller, NULL)) return 92;
        pthread_join(thread, NULL);
        return 93;
    }
    // Remove inherited debugger ports only in this disposable test subprocess.
    if (task_set_exception_ports(mach_task_self(), EXC_MASK_BAD_ACCESS,
        MACH_PORT_NULL, EXCEPTION_DEFAULT, THREAD_STATE_NONE) != KERN_SUCCESS) return 94;
    mach_port_t sentinel = MACH_PORT_NULL;
    if (!strcmp(mode, "preserve")) {
        if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &sentinel) != KERN_SUCCESS ||
            mach_port_insert_right(mach_task_self(), sentinel, sentinel, MACH_MSG_TYPE_MAKE_SEND) != KERN_SUCCESS ||
            task_set_exception_ports(mach_task_self(), EXC_MASK_BAD_ACCESS, sentinel,
                                     EXCEPTION_DEFAULT, THREAD_STATE_NONE) != KERN_SUCCESS) return 95;
    }
    if (boss_exception_ports_save() != KERN_SUCCESS) return 96;
    // An unchanged snapshot must never be mistaken for a ready backend, even
    // when it contains a valid pre-existing debugger port. Timeout keeps it
    // available for the subsequent successful wait and restoration.
    if (boss_exception_ports_wait_for_handler(0) != KERN_OPERATION_TIMED_OUT) return 104;
    if (!strcmp(mode, "backend-absent")) {
        if (boss_exception_ports_wait_for_handler(20) != KERN_OPERATION_TIMED_OUT ||
            boss_exception_ports_restore() != KERN_SUCCESS ||
            hardware_port() != MACH_PORT_NULL) return 107;
        boss_exit_guard_expect_current_thread();
        return 0;
    }
    pthread_t initializer;
    int delayed = !strcmp(mode, "delayed-init");
    if (delayed) {
        if (pthread_create(&initializer, NULL, delayed_ghostty_init, argv)) return 105;
    } else {
        // Only argv[0]: harness modes are not Ghostty CLI options.
        if (ghostty_init(1, argv) != GHOSTTY_SUCCESS) return 97;
    }
    if (boss_exception_ports_wait_for_handler(5000) != KERN_SUCCESS) return 106;
    mach_port_t breakpad = hardware_port();
    if (!MACH_PORT_VALID(breakpad) || breakpad == sentinel) return 98;
    if (delayed) pthread_join(initializer, NULL);
    struct sigaction before, after;
    sigaction(SIGABRT, NULL, &before);
    if (!strcmp(mode, "breakpad-before")) {
        send_unhandled_message(breakpad);
        for (;;) pause();
    }
    if (boss_exception_ports_restore() != KERN_SUCCESS) return 99;
    sigaction(SIGABRT, NULL, &after);
    if (before.sa_sigaction != after.sa_sigaction || before.sa_flags != after.sa_flags) return 100;
    mach_port_t restored = hardware_port();
    if (restored != sentinel) return 101;
    if (MACH_PORT_VALID(restored)) {
        // The same invalid message now goes to the pre-existing handler's
        // receive queue, never Breakpad. Boss must stay alive.
        send_unhandled_message(restored);
        receive_unhandled_message(sentinel);
        mach_port_deallocate(mach_task_self(), restored);
    }
    // A new child must not inherit the Breakpad route either.
    pid_t child = fork();
    if (child == 0) {
        mach_port_t inherited = hardware_port();
        if (MACH_PORT_VALID(inherited) != MACH_PORT_VALID(sentinel)) _exit(102);
        // Port names are task-local, so compare routing by delivery rather
        // than comparing the child's name with the parent's integer name.
        if (MACH_PORT_VALID(inherited)) send_unhandled_message(inherited);
        _exit(0);
    }
    int status;
    if (child < 0 || waitpid(child, &status, 0) != child || status != 0) return 103;
    if (MACH_PORT_VALID(sentinel)) receive_unhandled_message(sentinel);
    mach_port_deallocate(mach_task_self(), breakpad);
    boss_exit_guard_expect_current_thread();
    puts("restored ports; SIGABRT unchanged; child route verified");
    return 0;
}
