#include "include/ProcessExitGuard.h"

#include <stdint.h>
#include <time.h>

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

static kern_return_t handler_installed(int *installed) {
    exception_mask_t masks[EXC_TYPES_COUNT];
    mach_port_t ports[EXC_TYPES_COUNT];
    exception_behavior_t behaviors[EXC_TYPES_COUNT];
    thread_state_flavor_t flavors[EXC_TYPES_COUNT];
    mach_msg_type_number_t count = EXC_TYPES_COUNT;
    kern_return_t result = task_get_exception_ports(mach_task_self(), hardware_mask,
        masks, &count, ports, behaviors, flavors);
    if (result != KERN_SUCCESS) return result;
    exception_mask_t changed = 0;
    for (mach_msg_type_number_t i = 0; i < count; ++i) {
        if (!MACH_PORT_VALID(ports[i])) continue;
        exception_mask_t replaced = masks[i];
        for (mach_msg_type_number_t j = 0; j < saved_count; ++j) {
            if (ports[i] == saved_ports[j]) replaced &= ~saved_masks[j];
        }
        changed |= replaced;
        mach_port_deallocate(mach_task_self(), ports[i]);
    }
    *installed = (changed & hardware_mask) == hardware_mask;
    return KERN_SUCCESS;
}

kern_return_t boss_exception_ports_wait_for_handler(unsigned timeout_ms) {
    if (!have_snapshot) return KERN_FAILURE;
    uint64_t deadline = clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW) +
        (uint64_t)timeout_ms * 1000000;
    for (;;) {
        int installed = 0;
        kern_return_t result = handler_installed(&installed);
        if (result != KERN_SUCCESS || installed) return result;
        if (clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW) >= deadline) return KERN_OPERATION_TIMED_OUT;
        // InstallHandler sets SIGABRT first, then all four task ports. Seeing
        // the replacement ports is the readiness barrier for both handlers.
        // Never sleep with Sentry's lock held or guess readiness from a delay.
        const struct timespec interval = {.tv_nsec = 1000000};
        nanosleep(&interval, NULL);
    }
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
