"""Starlark fixture exercising hunk-only syntax highlighting."""

load("@build_bazel_rules_swift//swift:swift.bzl", "swift_library")

# Helper macros for building grammar libraries.

def declare_grammar_bundle(name, srcs, deps = [], visibility = None):
    """Declares a compiled grammar target with standard flags.

    Multi-line double-quoted docstring spanning several lines.
    Includes Starlark-like lines:
        def ignored_rule(target):
            return target

    Args:
        name: Target name for the grammar bundle.
        srcs: Source files compiled into the library.
        deps: Dependencies required by the grammar target.
        visibility: Optional Bazel visibility override.
    """
    common_copts = [
        "-swift-version",
        "6",
        "-strict-concurrency=complete",
    ]
    resolved_visibility = visibility if visibility != None else ["//visibility:private"]
    swift_library(
        name = name,
        srcs = srcs,
        copts = common_copts,
        deps = deps,
        visibility = resolved_visibility,
    )

def format_license_notice(component):
    """Formats a license notice using a multi-line template.

    Args:
        component: Component name to prefix the notice with.

    Returns:
        Formatted license notice string.
    """

    # Multi-line triple-quoted string literal in Starlark.
    template = """
    Third-party grammar component notice
    if enabled:
        return True
    Bundled for redistribution.
    """
    return component + ": " + template.strip()

def collect_query_files(languages, prefix):
    """Maps language names to their embedded highlight query targets.

    Args:
        languages: List of language names to map.
        prefix: Target prefix for highlight query labels.

    Returns:
        Dictionary mapping query keys to target label lists.
    """
    outputs = {}
    for lang in languages:
        if not lang:
            continue
        key = lang + "Highlights"
        outputs[key] = [prefix + ":" + lang + "_highlights"]
    return outputs

SINGLE_QUOTED_TEMPLATE = '''
if enabled:
    return True
load("//ignored:rule.bzl", "ignored_rule")
'''

def single_quoted_notice():
    return SINGLE_QUOTED_TEMPLATE.strip()
