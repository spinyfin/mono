"""Analysis tests for the CI placeholder build identity.

`build_provenance_rs` (pkg.bzl) compiles the real commit identity into the
engine binaries, except that a CI verification build sets
`--//tools/boss/installer:placeholder_build_identity` to compile a constant
instead. Each test below pins the flag (and `--stamp`) itself through
`config_settings`, so its verdict is the same whatever flags the surrounding
invocation, CI included, passes.
"""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(":pkg.bzl", "PLACEHOLDER_BUILD_GIT_SHA")

# Canonical form: the analysis-test machinery resolves these keys from skylib's repository.
_FLAG = str(Label("//tools/boss/installer:placeholder_build_identity"))
_STATUS_FILES = ["stable-status.txt", "volatile-status.txt"]

def _status_inputs(action):
    return [f.basename for f in action.inputs.to_list() if f.basename in _STATUS_FILES]

def _placeholder_impl(ctx):
    env = analysistest.begin(ctx)
    actions = analysistest.target_actions(env)
    asserts.equals(env, 1, len(actions))
    action = actions[0]
    asserts.equals(env, "FileWrite", action.mnemonic)
    asserts.equals(env, [], _status_inputs(action))
    asserts.true(
        env,
        'GIT_SHA: &str = "%s";' % PLACEHOLDER_BUILD_GIT_SHA in action.content,
        "placeholder sha missing from: " + action.content,
    )
    return analysistest.end(env)

def _real_impl(ctx):
    env = analysistest.begin(ctx)
    actions = analysistest.target_actions(env)
    asserts.equals(env, 1, len(actions))
    action = actions[0]
    asserts.equals(env, "BuildProvenanceRs", action.mnemonic)

    # Without the flag the commit sha is still read from the workspace status.
    asserts.equals(env, ["stable-status.txt"], _status_inputs(action))
    return analysistest.end(env)

def _stamp_conflict_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, "cannot be combined with --stamp")
    return analysistest.end(env)

# Flag on, no --stamp: the CI verification configuration.
placeholder_identity_test = analysistest.make(
    _placeholder_impl,
    config_settings = {_FLAG: True, "//command_line_option:stamp": False},
)

# Flag off, no --stamp: a local or developer build.
real_identity_test = analysistest.make(
    _real_impl,
    config_settings = {_FLAG: False, "//command_line_option:stamp": False},
)

# Flag on together with --stamp: a release build must never get the placeholder.
placeholder_with_stamp_fails_test = analysistest.make(
    _stamp_conflict_impl,
    expect_failure = True,
    config_settings = {_FLAG: True, "//command_line_option:stamp": True},
)
