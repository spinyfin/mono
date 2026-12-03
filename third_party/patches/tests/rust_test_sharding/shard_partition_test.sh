#!/bin/bash
# Runs the wrapped rust_test once per shard index and checks the partition.
set -euo pipefail

binary="$1"
total=4
expected=13
out="${TEST_TMPDIR:-$(mktemp -d)}"

for ((i = 0; i < total; i++)); do
  TEST_TOTAL_SHARDS="$total" TEST_SHARD_INDEX="$i" \
    TEST_SHARD_STATUS_FILE="$out/status_$i" \
    "$binary" >"$out/shard_$i.log" 2>&1 || {
    echo "shard $i failed:" >&2
    cat "$out/shard_$i.log" >&2
    exit 1
  }
  [[ -e "$out/status_$i" ]] || {
    echo "shard $i did not touch TEST_SHARD_STATUS_FILE; Bazel would treat the test as unsharded" >&2
    exit 1
  }
  grep -E '^test .* \.\.\. ok$' "$out/shard_$i.log" | awk '{print $2}' | sort >"$out/ran_$i.txt"
  count=$(wc -l <"$out/ran_$i.txt" | tr -d ' ')
  echo "shard $i ran $count tests: $(tr '\n' ' ' <"$out/ran_$i.txt")"
  if ((count == 0 || count >= expected)); then
    echo "shard $i ran $count of $expected tests; sharding is not splitting the suite" >&2
    exit 1
  fi
done

cat "$out"/ran_*.txt | sort >"$out/all.txt"
dups=$(awk 'seen[$0]++' "$out/all.txt")
if [[ -n "$dups" ]]; then
  echo "tests ran in more than one shard: $dups" >&2
  exit 1
fi
actual=$(wc -l <"$out/all.txt" | tr -d ' ')
if ((actual != expected)); then
  echo "shards covered $actual tests, expected $expected" >&2
  exit 1
fi
echo "OK: $total shards cover $expected tests exactly once"
