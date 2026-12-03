#!/bin/sh
# Stands in for the pinned claude-agent-acp on platforms it is not published
# for, so the live coordinator chat tests fail with the reason instead of
# picking up whatever adapter the host happens to have installed.
echo "claude-agent-acp: the pinned standalone adapter is only available for macOS; run the live coordinator chat tests on a Mac" >&2
exit 127
