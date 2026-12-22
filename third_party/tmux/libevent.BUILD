load("@rules_cc//cc:cc_library.bzl", "cc_library")

package(default_visibility = ["//visibility:private"])

cc_library(
    name = "libevent_core",
    testonly = True,
    srcs = [
        "buffer.c",
        "bufferevent.c",
        "bufferevent_filter.c",
        "bufferevent_pair.c",
        "bufferevent_ratelim.c",
        "bufferevent_sock.c",
        "event.c",
        "evmap.c",
        "evthread.c",
        "evutil.c",
        "evutil_rand.c",
        "evutil_time.c",
        "kqueue.c",
        "listener.c",
        "log.c",
        "poll.c",
        "select.c",
        "signal.c",
    ] + glob([
        "*-internal.h",
        "compat/sys/*.h",
    ]),
    hdrs = glob([
        "include/*.h",
        "include/event2/*.h",
    ]),
    copts = [
        "-std=gnu99",
        "-w",
    ],
    includes = [
        "compat",
        "include",
    ],
    linkstatic = True,
    target_compatible_with = ["@platforms//os:osx"],
    textual_hdrs = ["arc4random.c"],
    visibility = ["@tmux_source//:__pkg__"],
    deps = ["@@//third_party/tmux:libevent_config"],
)
