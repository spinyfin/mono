"""Partitions the growing app test source set into independent XCTest bundles."""

load("@build_bazel_rules_apple//apple:macos.bzl", "macos_unit_test")
load("@build_bazel_rules_swift//swift:swift.bzl", "swift_library")
load("//tools/test-sandbox:defs.bzl", "XCODE_TEST_ENV")

def app_test_shards(srcs, principal_srcs, linkopts, standalone_srcs = []):
    """Includes every catch-all source exactly once, with shared bundle setup.

    Args:
        srcs: Catch-all test sources, excluding the shared principal.
        principal_srcs: Bundle initialization sources compiled into every shard.
        linkopts: Linker options, including the caller's coverage configuration.
        standalone_srcs: Sources built in dedicated test bundles; keep their slots
            when partitioning so extracting one suite does not reshuffle the others.
    """
    for index in range(4):
        name = "BossTestsShard%d" % (index + 3)
        library = "boss_mac_app_tests_shard%d_lib" % (index + 3)
        sources = [src for src in sorted(srcs)[index::4] if src not in standalone_srcs]
        diff_deps = []
        if ("Tests/BossTests/PRDiffNativeViewTests.swift" in sources or
            "Tests/BossTests/PRFileContentsProviderTests.swift" in sources):
            diff_deps = [
                "//lib/swift/diff-viewer/Sources/DiffModel",
                "//lib/swift/diff-viewer/Sources/DiffViewer",
            ]
        data = []
        if ("Tests/BossTests/TrekPortraitGridTests.swift" in sources or
            "Tests/BossTests/WorkCardStatusTests.swift" in sources):
            data = ["//tools/boss/app-macos/Sources/Resources/TrekIcons:trek_icons"]
        if ("Tests/BossTests/BossCapturePlanTests.swift" in sources or
            "Tests/BossTests/ComponentCaptureTests.swift" in sources):
            data.append("README.md")
        if "Tests/BossTests/OperatorQuestionCardRenderTests.swift" in sources:
            # Read to check every engine question kind has a card renderer.
            data.append("//tools/boss/protocol:src/types/proposal.rs")
        if "Tests/BossTests/CoordinatorInstructionsTests.swift" in sources:
            # Byte-identical goldens vs tools/boss/engine/coordinator-prompt.
            data.append("//tools/boss/engine/coordinator-prompt:testdata")
        swift_library(
            name = library,
            testonly = True,
            srcs = sources + principal_srcs + [
                ":generate_real_opener_scan",
                ":generate_report_only_alert_scan",
            ],
            copts = ["-DTEXTUAL_ENABLE_TEXT_SELECTION", "-DBOSS_BAZEL_TEST_BUILD"],
            linkopts = linkopts,
            module_name = name,
            deps = [":boss_mac_app_lib", "//tools/boss/app-macos/Sources/PaneLayout"] + diff_deps,
            visibility = ["//visibility:private"],
        )
        macos_unit_test(
            name = name,
            size = "small",
            data = data,
            env = XCODE_TEST_ENV,
            infoplists = ["Tests/BossTests/Info.plist"],
            minimum_os_version = "15.0",
            runner = "//tools/test-sandbox:macos_direct_test_runner",
            deps = [":" + library],
            visibility = ["//visibility:private"],
        )

def navigator_performance_test_shards(name, shards, fixture_srcs, principal_srcs, support_srcs, linkopts, partitions = {}):
    """Runs each expensive board scenario in its own small XCTest bundle.

    Args:
        name: Name of the aggregate test suite and prefix for its bundles.
        shards: Dict mapping each scenario suffix to its test source file.
        fixture_srcs: Shared performance fixture sources compiled into every shard.
        principal_srcs: Shared XCTest bundle initialization sources.
        support_srcs: Shared navigator model fixtures.
        linkopts: Linker options, including coverage configuration.
        partitions: Optional scenario partition counts, passed to the test via environment.
    """
    suite_tests = []
    bundles = []
    for scenario, test_src in shards.items():
        count = partitions.get(scenario, 1)
        if count > 1:
            native.test_suite(
                name = name + scenario,
                tests = [":" + name + scenario + "Part%d" % (index + 1) for index in range(count)],
                visibility = ["//visibility:private"],
            )
        for index in range(count):
            suffix = scenario + ("Part%d" % (index + 1) if count > 1 else "")
            bundles.append((suffix, test_src, index, count))
    for scenario, test_src, index, count in bundles:
        bundle = name + scenario
        library = bundle + "_lib"
        suite_tests.append(":" + bundle)
        swift_library(
            name = library,
            testonly = True,
            srcs = principal_srcs + support_srcs + fixture_srcs + [test_src],
            copts = ["-DTEXTUAL_ENABLE_TEXT_SELECTION"],
            linkopts = linkopts,
            module_name = bundle,
            deps = [":boss_mac_app_lib"],
            visibility = ["//visibility:private"],
        )
        macos_unit_test(
            name = bundle,
            size = "small",
            env = dict(
                XCODE_TEST_ENV,
                # SwiftUI compares views with per-type layouts that it builds on
                # the utility queue, and re-renders equal views until they are
                # ready. Build them on first use so work counts do not depend
                # on when that queue runs. The LayoutQueue shard covers this.
                AG_ASYNC_LAYOUTS = "0",
                NAVIGATOR_PERFORMANCE_PARTITION_INDEX = str(index),
                NAVIGATOR_PERFORMANCE_PARTITION_COUNT = str(count),
            ),
            infoplists = ["Tests/BossTests/Info.plist"],
            minimum_os_version = "15.0",
            runner = "//tools/test-sandbox:macos_direct_test_runner",
            deps = [":" + library],
            visibility = ["//visibility:private"],
        )

    native.test_suite(
        name = name,
        tests = suite_tests,
        visibility = ["//visibility:private"],
    )
