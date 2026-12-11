"""Add release-equivalent NativeLink verification only to relevant branch builds."""

import os
from pathlib import Path
import sys

from mac_app_build_decision import CannotDecide, Workspace, changed_files, parse_name_status


# Deliberately excludes shared CI scripts and pipeline.yml: editing another
# job must not build NativeLink. The hook exists solely for this selection.
NATIVELINK_FILES = frozenset((
    '.buildkite/hooks/post-checkout',
    '.buildkite/steps/nativelink_pipeline.py',
    '.buildkite/steps/nativelink_verify_source.py',
    '.buildkite/steps/nativelink-release.sh',
    '.buildkite/pipeline-nativelink-release.yml',
    '.buildkite/pipeline-nativelink-verify.yml',
))


def touches_nativelink(path):
    return path.startswith('tools/remote-execution/nativelink/') or path in NATIVELINK_FILES


def changes_for_build(workspace, env):
    # The event's immutable base covers this merge group even if main moves
    # while agents queue. Never use HEAD^: a group may contain multiple PRs.
    base = env.get('BUILDKITE_MERGE_QUEUE_BASE_COMMIT')
    if base:
        workspace.git('fetch', '--no-tags', '--quiet', 'origin', base)
        return parse_name_status(workspace.git(
            'diff', '--name-status', '-z', '--no-renames', base, 'HEAD'))
    if env.get('BUILDKITE_GITHUB_EVENT') == 'merge_group':
        raise CannotDecide('merge group is missing its base commit')
    # PRs, ordinary branches and Trunk construction branches use the same
    # freshly fetched merge-base helper as mac-app-build-decide.
    _, changes = changed_files(workspace, env.get('BUILDKITE_PULL_REQUEST_BASE_BRANCH')
                               or env.get('BUILDKITE_PIPELINE_DEFAULT_BRANCH', 'main'))
    return changes


def extend_pipeline(pipeline, fragment):
    # Preserve all existing conditions and step attributes. A required status
    # cannot succeed until both platforms succeed; no extra status setup is
    # needed in branch protection or either merge queue.
    key = '    key: "checks"\n'
    command = '    command: ".buildkite/steps/checks.sh"\n'
    if pipeline.count(key) != 1 or pipeline.count(command) != 1 or not fragment.startswith('steps:\n'):
        raise ValueError('unexpected NativeLink verification pipeline shape')
    pipeline = pipeline.replace(key, key + '    depends_on:\n'
                                '      - "nativelink-verify-linux"\n'
                                '      - "nativelink-verify-darwin"\n'
                                '    allow_dependency_failure: true\n')
    # Only the reporter runs after failed dependencies. It requires both
    # outcomes to be passed and fails the existing required GitHub status.
    pipeline = pipeline.replace(command, '    command: "bash .buildkite/steps/nativelink-release.sh '
                                'verify-result && .buildkite/steps/checks.sh"\n')
    return pipeline + '\n' + fragment[len('steps:\n'):]


def prepare(root, env, workspace):
    if env.get('BUILDKITE_BRANCH') == env.get('BUILDKITE_PIPELINE_DEFAULT_BRANCH', 'main'):
        return
    try:
        changes = changes_for_build(workspace, env)
    except (CannotDecide, OSError) as error:
        print('Cannot read diff; selecting NativeLink verification: ' + str(error))
    else:
        matches = [change.path for change in changes if touches_nativelink(change.path)]
        if not matches:
            print('NativeLink verification absent: no NativeLink paths changed')
            return
        print('NativeLink verification selected for: ' + ', '.join(matches))
    pipeline = root / '.buildkite/pipeline.yml'
    fragment = root / '.buildkite/pipeline-nativelink-verify.yml'
    pipeline.write_text(extend_pipeline(pipeline.read_text(), fragment.read_text()))


if __name__ == '__main__':
    root = Path(os.environ['BUILDKITE_BUILD_CHECKOUT_PATH'])
    try:
        prepare(root, os.environ, Workspace(str(root)))
    except (CannotDecide, OSError, ValueError) as error:
        # Do not upload ordinary green checks after an unknown decision.
        sys.exit('Cannot select NativeLink verification: ' + str(error))
