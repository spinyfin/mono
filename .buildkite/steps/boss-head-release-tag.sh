#!/bin/bash
# Sourced by boss-release.sh, boss-release-decide.sh, boss-release-skip.sh (and
# by its test); defines functions only, no side effects on source.
#
# Cheap already-tagged / R2-manifest skip and pending-mirror check used before
# ci-env.sh builds //tools/release.
# A tag is a Boss release tag when it matches the same version-family rule
# `bin/release prepare` uses: tag_prefix plus patch-counter major.minor.N
# loaded from tools/boss/release.toml.
# Prefix glob `<tag_prefix>*` is the fetch/list step; the u64 digit suffix is
# the filter `counter_for_tag` applies. Tests in boss_head_release_tag_test.sh
# and tools/release/src/version.rs read the same tools/boss/release.toml and
# shared case corpus to keep those two in agreement.

CI_BOSS_RELEASE_REPO="${CI_BOSS_RELEASE_REPO:-}"
CI_BOSS_RELEASE_TAG_PREFIX="${CI_BOSS_RELEASE_TAG_PREFIX:-}"
CI_BOSS_RELEASE_MAJOR_MINOR="${CI_BOSS_RELEASE_MAJOR_MINOR:-}"
CI_BOSS_RELEASE_R2_PUBLIC_URL="${CI_BOSS_RELEASE_R2_PUBLIC_URL:-}"
CI_BOSS_RELEASE_TITLE_PREFIX="${CI_BOSS_RELEASE_TITLE_PREFIX:-}"
CI_BOSS_RELEASE_CHANGE_PATHS="${CI_BOSS_RELEASE_CHANGE_PATHS:-}"

# Kill switches for Boss releases (Buildkite environment variables, both on by
# default).
ci_boss_r2_enabled() {
  [[ "${BOSS_RELEASE_R2:-1}" != "0" ]]
}

ci_boss_github_mirror_enabled() {
  [[ "${BOSS_RELEASE_GITHUB_MIRROR:-1}" != "0" ]]
}

# Refuse to start a release build when both destinations are switched off.
ci_boss_require_release_destination() {
  if ! ci_boss_r2_enabled && ! ci_boss_github_mirror_enabled; then
    echo "ERROR: both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0 are set; at least one release destination must be enabled." >&2
    return 1
  fi
}

# ci_boss_load_release_config [config_path]
#
# Parses repo, tag_prefix, [version].scheme, [version].major_minor, optional
# [r2].public_url, and change_paths from tools/boss/release.toml. Returns 1 if
# the file is missing, invalid, uses a scheme other than patch-counter with a
# literal major_minor, or has a malformed change_paths array. change_paths is a
# TOML array of quoted strings, one line or wrapped; remaining lines of the
# parse output become CI_BOSS_RELEASE_CHANGE_PATHS (newline-separated).
ci_boss_load_release_config() {
  local config_path="${1:-tools/boss/release.toml}"
  [[ -f "$config_path" ]] || return 1

  local parsed
  parsed="$(awk '
    function trim(s) {
      sub(/^[ \t\r\n]+/, "", s)
      sub(/[ \t\r\n]+$/, "", s)
      return s
    }
    function unquote(s) {
      s = trim(s)
      if (s ~ /^"[^"]*"$/) {
        return substr(s, 2, length(s) - 2)
      }
      return ""
    }
    function parse_array_items(inner,    n, i, p, parts) {
      n = split(inner, parts, ",")
      for (i = 1; i <= n; i++) {
        p = unquote(parts[i])
        if (p == "") {
          if (trim(parts[i]) == "") continue
          exit 1
        }
        paths[++npaths] = p
      }
    }
    {
      line = $0
      sub(/#.*$/, "", line)
      line = trim(line)
      if (line == "") next
      if (in_array) {
        closed = 0
        if (line ~ /\]$/) {
          sub(/\]$/, "", line)
          line = trim(line)
          closed = 1
        }
        if (line != "") parse_array_items(line)
        if (closed) in_array = 0
        next
      }
      if (line ~ /^\[[^][]+\]$/) {
        section = trim(substr(line, 2, length(line) - 2))
        next
      }
      eq = index(line, "=")
      if (eq == 0) next
      key = trim(substr(line, 1, eq - 1))
      rest = trim(substr(line, eq + 1))
      if (section == "" && key == "change_paths") {
        if (rest !~ /^\[/) exit 1
        inner = substr(rest, 2)
        closed = (inner ~ /\]$/)
        if (closed) sub(/\]$/, "", inner)
        inner = trim(inner)
        if (inner != "") parse_array_items(inner)
        if (!closed) in_array = 1
        next
      }
      val = unquote(rest)
      if (section == "" && key == "repo") repo = val
      else if (section == "" && key == "tag_prefix") tag_prefix = val
      else if (section == "" && key == "title_prefix") title_prefix = val
      else if (section == "version" && key == "scheme") scheme = val
      else if (section == "version" && key == "major_minor") major_minor = val
      else if (section == "r2" && key == "public_url") r2_public_url = val
    }
    END {
      if (in_array) exit 1
      if (scheme != "patch-counter" || repo == "" || tag_prefix == "" || major_minor !~ /^[0-9]+\.[0-9]+$/) {
        exit 1
      }
      printf "%s\n%s\n%s\n%s\n%s\n", repo, tag_prefix, major_minor, r2_public_url, title_prefix
      for (i = 1; i <= npaths; i++) printf "%s\n", paths[i]
    }
  ' "$config_path")" || return 1

  local line idx=0
  CI_BOSS_RELEASE_REPO=""
  CI_BOSS_RELEASE_TAG_PREFIX=""
  CI_BOSS_RELEASE_MAJOR_MINOR=""
  CI_BOSS_RELEASE_R2_PUBLIC_URL=""
  CI_BOSS_RELEASE_TITLE_PREFIX=""
  CI_BOSS_RELEASE_CHANGE_PATHS=""
  while IFS= read -r line || [[ -n "$line" ]]; do
    idx=$((idx + 1))
    case "$idx" in
      1) CI_BOSS_RELEASE_REPO="$line" ;;
      2) CI_BOSS_RELEASE_TAG_PREFIX="$line" ;;
      3) CI_BOSS_RELEASE_MAJOR_MINOR="$line" ;;
      4) CI_BOSS_RELEASE_R2_PUBLIC_URL="${line%/}" ;;
      5) CI_BOSS_RELEASE_TITLE_PREFIX="$line" ;;
      *)
        [[ -n "$line" ]] || continue
        if [[ -n "$CI_BOSS_RELEASE_CHANGE_PATHS" ]]; then
          CI_BOSS_RELEASE_CHANGE_PATHS+=$'\n'
        fi
        CI_BOSS_RELEASE_CHANGE_PATHS+="$line"
        ;;
    esac
  done < <(printf '%s\n' "$parsed")
  [[ -n "$CI_BOSS_RELEASE_REPO" && -n "$CI_BOSS_RELEASE_TAG_PREFIX" && -n "$CI_BOSS_RELEASE_MAJOR_MINOR" ]] || return 1
}

# ci_boss_git <repo_dir> <git args...>
#
# Same checkout layout as ci_fetch_boss_tags: a normal git work tree, or a
# jj workspace whose bare store lives at .jj/repo/store/git.
ci_boss_git() {
  local repo_dir="$1"
  shift
  if [[ -d "${repo_dir}/.jj/repo/store/git" && ! -e "${repo_dir}/.git" ]]; then
    env "GIT_DIR=${repo_dir}/.jj/repo/store/git" git "$@"
  else
    git -C "$repo_dir" "$@"
  fi
}

# ci_boss_u64_normalize <digits>
#
# Prints the leading-zero-stripped decimal string when `digits` is a valid u64
# (0..=18446744073709551615), matching Rust's str::parse::<u64>(); returns 1
# otherwise.
ci_boss_u64_normalize() {
  local value="$1"
  [[ "$value" =~ ^[0-9]+$ ]] || return 1
  while [[ "$value" == 0?* ]]; do
    value="${value#0}"
  done
  local len="${#value}"
  if (( len > 20 )); then
    return 1
  elif (( len == 20 )) && [[ "$value" > "18446744073709551615" ]]; then
    return 1
  fi
  printf '%s' "$value"
}

# ci_boss_u64_gt <a> <b>
#
# Compares two normalized u64 decimal strings without bash signed 64-bit
# arithmetic overflow.
ci_boss_u64_gt() {
  local a="$1" b="$2"
  (( ${#a} > ${#b} )) || { (( ${#a} == ${#b} )) && [[ "$a" > "$b" ]]; }
}

# ci_boss_release_tag_matches <tag> [prefix] [major.minor]
#
# Returns 0 when `tag` is in the Boss patch-counter version family.
ci_boss_release_tag_matches() {
  local tag="$1"
  local prefix="${2:-${CI_BOSS_RELEASE_TAG_PREFIX}}"
  local major_minor="${3:-${CI_BOSS_RELEASE_MAJOR_MINOR}}"
  local suffix n
  [[ -n "$prefix" && -n "$major_minor" ]] || return 1
  [[ "$tag" == "${prefix}"* ]] || return 1
  suffix="${tag#"$prefix"}"
  [[ "$suffix" == "${major_minor}."* ]] || return 1
  n="${suffix#"${major_minor}."}"
  ci_boss_u64_normalize "$n" >/dev/null
}

# ci_boss_tag_counter <tag> [prefix] [major.minor]
#
# Prints the normalized u64 counter for a matching version-family tag.
ci_boss_tag_counter() {
  local tag="$1"
  local prefix="${2:-${CI_BOSS_RELEASE_TAG_PREFIX}}"
  local major_minor="${3:-${CI_BOSS_RELEASE_MAJOR_MINOR}}"
  local suffix n
  ci_boss_release_tag_matches "$tag" "$prefix" "$major_minor" || return 1
  suffix="${tag#"$prefix"}"
  n="${suffix#"${major_minor}."}"
  ci_boss_u64_normalize "$n"
}

# ci_boss_head_release_tag [repo_dir]
#
# Prints the highest version-family tag pointing at HEAD, or returns 1 when
# HEAD carries none. Listing uses the tag_prefix glob; filtering uses
# ci_boss_release_tag_matches.
ci_boss_head_release_tag() {
  local repo_dir="${1:-.}"
  local prefix="${CI_BOSS_RELEASE_TAG_PREFIX}"
  local major_minor="${CI_BOSS_RELEASE_MAJOR_MINOR}"
  local tag norm best="" best_n=""

  [[ -n "$prefix" && -n "$major_minor" ]] || return 1

  while IFS= read -r tag || [[ -n "$tag" ]]; do
    [[ -n "$tag" ]] || continue
    norm="$(ci_boss_tag_counter "$tag" "$prefix" "$major_minor")" || continue
    if [[ -z "$best_n" ]] || ci_boss_u64_gt "$norm" "$best_n"; then
      best="$tag"
      best_n="$norm"
    fi
  done < <(ci_boss_git "$repo_dir" tag --points-at HEAD --list "${prefix}*" || true)

  if [[ -n "$best" ]]; then
    printf '%s' "$best"
    return 0
  fi
  return 1
}

# ci_boss_resume_draft_enabled
#
# Matches tools/release/src/main.rs: RELEASE_RESUME_DRAFT=1, falling back to
# CHECKLEFT_RESUME_DRAFT=1 when RELEASE_RESUME_DRAFT is unset.
ci_boss_resume_draft_enabled() {
  local val=""
  if [[ -n "${RELEASE_RESUME_DRAFT+x}" ]]; then
    val="$RELEASE_RESUME_DRAFT"
  else
    val="${CHECKLEFT_RESUME_DRAFT:-}"
  fi
  [[ "$val" == "1" ]]
}

# Last successful TSV listing from ci_boss_github_family_release_rows.
CI_BOSS_RELEASE_ROWS=""
CI_BOSS_RELEASE_ROWS_FETCHED_REPO=""
# Stderr captured from the last failed ci_boss_github_family_release_rows call.
CI_BOSS_GH_STDERR=""

# ci_boss_github_family_release_rows [repo]
#
# Stores TSV rows `tag<TAB>draft` for every GitHub Release in `repo` into
# CI_BOSS_RELEASE_ROWS (`draft` is `true` or `false`). Uses `gh api --paginate`
# rather than `/releases/latest`, which would pick a non-Boss family such as
# checkleft. On gh failure, returns 1 and stores captured stderr in
# CI_BOSS_GH_STDERR. Globals are used so the values survive the call; a
# command substitution would run this function in a subshell and drop them.
ci_boss_github_family_release_rows() {
  local repo="${1:-${CI_BOSS_RELEASE_REPO}}"
  local listing status=0
  CI_BOSS_RELEASE_ROWS=""
  CI_BOSS_RELEASE_ROWS_FETCHED_REPO=""
  CI_BOSS_GH_STDERR=""
  [[ -n "$repo" ]] || return 1
  # Merge stderr into the capture: a failed `gh` prints nothing on stdout, so
  # the captured text is the error. Avoids a temp file in the CI sandbox.
  listing="$(gh api "repos/${repo}/releases" --paginate -X GET -F per_page=100 \
    --jq '.[] | [.tag_name, (.draft|tostring), ((.body // "") as $body | if ($body | contains("<!-- release-tool:")) then ([$body | capture("<!-- release-tool:[^\n>]* tag=(?<tag>[^ \n]+)").tag][0] // .name // "") else "" end)] | @tsv' 2>&1)" || status=$?
  if (( status != 0 )); then
    CI_BOSS_GH_STDERR="$listing"
    return 1
  fi
  CI_BOSS_RELEASE_ROWS="$listing"
  CI_BOSS_RELEASE_ROWS_FETCHED_REPO="$repo"
  return 0
}

ci_boss_load_github_rows_if_needed() {
  local repo="${1:-${CI_BOSS_RELEASE_REPO}}"
  if [[ -n "$repo" && "$CI_BOSS_RELEASE_ROWS_FETCHED_REPO" == "$repo" ]]; then
    return 0
  fi
  ci_boss_github_family_release_rows "$repo"
}

# Last successful TSV listing (`tag<TAB>commit`, newest first) from
# ci_boss_r2_manifest_rows, plus cached URL and error detail.
CI_BOSS_R2_MANIFEST_ROWS=""
CI_BOSS_R2_MANIFEST_FETCHED_URL=""
CI_BOSS_R2_ERROR=""

# ci_boss_r2_manifest_rows [public_url]
#
# Reads `boss/latest.json` from R2's public origin without credentials.
# HTTP 404 means "nothing shipped yet" (empty CI_BOSS_R2_MANIFEST_ROWS, exit 0).
# Any other HTTP status, transport error, or invalid manifest sets
# CI_BOSS_R2_ERROR and returns 1.
ci_boss_r2_manifest_rows() {
  local public_url="${1:-${CI_BOSS_RELEASE_R2_PUBLIC_URL}}"
  public_url="${public_url%/}"
  CI_BOSS_R2_MANIFEST_ROWS=""
  CI_BOSS_R2_MANIFEST_FETCHED_URL=""
  CI_BOSS_R2_ERROR=""
  if [[ -z "$public_url" ]]; then
    return 0
  fi

  local url="${public_url}/boss/latest.json"
  local body_file err_file http_code status=0 parsed=""
  body_file="$(mktemp "${TMPDIR:-/tmp}/boss-r2-manifest.XXXXXX")"
  err_file="$(mktemp "${TMPDIR:-/tmp}/boss-r2-err.XXXXXX")"

  http_code="$(curl -sS --connect-timeout 15 --max-time 30 \
    -H "Cache-Control: no-cache" \
    -o "$body_file" -w '%{http_code}' "$url" 2>"$err_file")" || status=$?
  if (( status != 0 )); then
    CI_BOSS_R2_ERROR="$(tr '\n' ' ' < "$err_file" | sed 's/[[:space:]]*$//')"
    [[ -n "$CI_BOSS_R2_ERROR" ]] || CI_BOSS_R2_ERROR="curl exit ${status}"
    rm -f "$body_file" "$err_file"
    return 1
  fi
  if [[ "$http_code" == "404" ]]; then
    rm -f "$body_file" "$err_file"
    CI_BOSS_R2_MANIFEST_FETCHED_URL="$public_url"
    return 0
  fi
  if [[ "$http_code" != "200" ]]; then
    CI_BOSS_R2_ERROR="HTTP ${http_code}"
    rm -f "$body_file" "$err_file"
    return 1
  fi

  parsed="$(python3 -c '
import json, re, sys

def parse_version(v):
    if not isinstance(v, str):
        raise ValueError("missing version")
    parts = v.split(".")
    if len(parts) != 3 or any(not p.isdigit() or (len(p) > 1 and p.startswith("0")) for p in parts):
        raise ValueError(f"invalid version {v!r}")
    return tuple(int(p) for p in parts)

with open(sys.argv[1], "rb") as f:
    data = json.load(f)
if not isinstance(data, dict) or data.get("schema_version") != 1 or data.get("product") != "boss":
    raise ValueError("unsupported R2 manifest")
releases = data.get("releases")
if not isinstance(releases, list):
    raise ValueError("manifest releases must be a list")
rows = []
seen = set()
for r in releases:
    if not isinstance(r, dict):
        raise ValueError("manifest release entry must be an object")
    v = parse_version(r.get("version"))
    ver = r["version"]
    if ver in seen:
        raise ValueError(f"duplicate version {ver}")
    seen.add(ver)
    tag = r.get("tag")
    if tag != f"boss-v{ver}":
        raise ValueError(f"invalid tag {tag!r}")
    commit = r.get("commit")
    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-fA-F]{40}", commit):
        raise ValueError(f"invalid commit for {tag}")
    rows.append((v, tag, commit))
rows.sort(key=lambda item: item[0], reverse=True)
for _, tag, commit in rows:
    print(f"{tag}\t{commit}")
' "$body_file" 2>"$err_file")" || status=$?
  if (( status != 0 )); then
    CI_BOSS_R2_ERROR="$(tr '\n' ' ' < "$err_file" | sed 's/[[:space:]]*$//')"
    [[ -n "$CI_BOSS_R2_ERROR" ]] || CI_BOSS_R2_ERROR="invalid R2 manifest JSON"
    rm -f "$body_file" "$err_file"
    return 1
  fi
  rm -f "$body_file" "$err_file"
  CI_BOSS_R2_MANIFEST_ROWS="$parsed"
  CI_BOSS_R2_MANIFEST_FETCHED_URL="$public_url"
  return 0
}

ci_boss_load_r2_manifest_if_needed() {
  local public_url="${1:-${CI_BOSS_RELEASE_R2_PUBLIC_URL}}"
  public_url="${public_url%/}"
  if [[ -z "$public_url" ]]; then
    CI_BOSS_R2_MANIFEST_ROWS=""
    return 0
  fi
  if [[ "$CI_BOSS_R2_MANIFEST_FETCHED_URL" == "$public_url" ]]; then
    return 0
  fi
  ci_boss_r2_manifest_rows "$public_url"
}

# ci_boss_select_latest_published_family_tag
#
# Reads TSV rows `tag<TAB>draft` from stdin and prints the highest published
# (draft == false) version-family tag. Returns 1 when none match.
ci_boss_select_latest_published_family_tag() {
  local tag draft norm best="" best_n=""
  local prefix="${CI_BOSS_RELEASE_TAG_PREFIX}"
  local major_minor="${CI_BOSS_RELEASE_MAJOR_MINOR}"
  [[ -n "$prefix" && -n "$major_minor" ]] || return 1
  while IFS=$'\t' read -r tag draft _ || [[ -n "$tag" ]]; do
    [[ -n "$tag" ]] || continue
    [[ "$draft" == "false" ]] || continue
    norm="$(ci_boss_tag_counter "$tag" "$prefix" "$major_minor")" || continue
    if [[ -z "$best_n" ]] || ci_boss_u64_gt "$norm" "$best_n"; then
      best="$tag"
      best_n="$norm"
    fi
  done
  if [[ -n "$best" ]]; then
    printf '%s' "$best"
    return 0
  fi
  return 1
}

# ci_boss_select_latest_r2_family_entry
#
# Reads TSV rows `tag<TAB>commit` from stdin and prints `tag<TAB>commit` for
# the highest matching version-family release. Returns 1 when none match.
ci_boss_select_latest_r2_family_entry() {
  local tag commit norm best_tag="" best_commit="" best_n=""
  local prefix="${CI_BOSS_RELEASE_TAG_PREFIX}"
  local major_minor="${CI_BOSS_RELEASE_MAJOR_MINOR}"
  [[ -n "$prefix" && -n "$major_minor" ]] || return 1
  while IFS=$'\t' read -r tag commit || [[ -n "$tag" ]]; do
    [[ -n "$tag" ]] || continue
    norm="$(ci_boss_tag_counter "$tag" "$prefix" "$major_minor")" || continue
    if [[ -z "$best_n" ]] || ci_boss_u64_gt "$norm" "$best_n"; then
      best_tag="$tag"
      best_commit="$commit"
      best_n="$norm"
    fi
  done
  if [[ -n "$best_tag" ]]; then
    printf '%s\t%s' "$best_tag" "$best_commit"
    return 0
  fi
  return 1
}

# ci_boss_r2_manifest_contains_tag <tag>
#
# Returns 0 when `tag` is listed in CI_BOSS_R2_MANIFEST_ROWS.
ci_boss_r2_manifest_contains_tag() {
  local want="$1" tag commit
  while IFS=$'\t' read -r tag commit || [[ -n "$tag" ]]; do
    [[ -n "$tag" ]] || continue
    if [[ "$tag" == "$want" ]]; then
      return 0
    fi
  done < <(printf '%s\n' "$CI_BOSS_R2_MANIFEST_ROWS")
  return 1
}

# ci_boss_row_draft_for_tag <tag>
#
# Reads TSV rows `tag<TAB>draft` from stdin and prints the draft flag for
# `tag` (`true` or `false`). Prints nothing when `tag` is absent.
ci_boss_row_draft_for_tag() {
  local want="$1" tag draft found=""
  while IFS=$'\t' read -r tag draft _ || [[ -n "$tag" ]]; do
    if [[ "$tag" == "$want" ]]; then
      found="$draft"
    fi
  done
  printf '%s' "$found"
}

# Highest released version across GitHub published releases and the R2 manifest.
CI_BOSS_LATEST_RELEASED_TAG=""
CI_BOSS_LATEST_RELEASED_SHA=""

# ci_boss_select_latest_released_tag_and_sha [repo_dir]
#
# Combines CI_BOSS_RELEASE_ROWS (GitHub published) and CI_BOSS_R2_MANIFEST_ROWS
# (R2 manifest) by picking the higher version counter. Populates
# CI_BOSS_LATEST_RELEASED_TAG and CI_BOSS_LATEST_RELEASED_SHA; returns 1 when
# neither source has a release.
ci_boss_select_latest_released_tag_and_sha() {
  local repo_dir="${1:-.}"
  local gh_tag="" gh_n="" r2_entry="" r2_tag="" r2_sha="" r2_n=""
  CI_BOSS_LATEST_RELEASED_TAG=""
  CI_BOSS_LATEST_RELEASED_SHA=""

  gh_tag="$(printf '%s\n' "$CI_BOSS_RELEASE_ROWS" | ci_boss_select_latest_published_family_tag || true)"
  if [[ -n "$gh_tag" ]]; then
    gh_n="$(ci_boss_tag_counter "$gh_tag" || true)"
  fi
  r2_entry="$(printf '%s\n' "$CI_BOSS_R2_MANIFEST_ROWS" | ci_boss_select_latest_r2_family_entry || true)"
  if [[ -n "$r2_entry" ]]; then
    r2_tag="${r2_entry%%$'\t'*}"
    r2_sha="${r2_entry#*$'\t'}"
    r2_n="$(ci_boss_tag_counter "$r2_tag" || true)"
  fi

  if [[ -n "$gh_n" && -n "$r2_n" ]]; then
    if ci_boss_u64_gt "$gh_n" "$r2_n"; then
      CI_BOSS_LATEST_RELEASED_TAG="$gh_tag"
      CI_BOSS_LATEST_RELEASED_SHA="$(ci_boss_git "$repo_dir" rev-list -n 1 "$gh_tag" 2>/dev/null || true)"
    else
      CI_BOSS_LATEST_RELEASED_TAG="$r2_tag"
      CI_BOSS_LATEST_RELEASED_SHA="$r2_sha"
    fi
    return 0
  elif [[ -n "$r2_n" ]]; then
    CI_BOSS_LATEST_RELEASED_TAG="$r2_tag"
    CI_BOSS_LATEST_RELEASED_SHA="$r2_sha"
    return 0
  elif [[ -n "$gh_n" ]]; then
    CI_BOSS_LATEST_RELEASED_TAG="$gh_tag"
    CI_BOSS_LATEST_RELEASED_SHA="$(ci_boss_git "$repo_dir" rev-list -n 1 "$gh_tag" 2>/dev/null || true)"
    return 0
  fi
  return 1
}

# ci_boss_r2_has_pending_github_drafts
#
# Returns 0 when any release listed in CI_BOSS_R2_MANIFEST_ROWS is still a
# draft on GitHub, including an untagged draft that `bin/release mirror` can
# reattach to it: the third release-row column is the tag the draft's claim
# names, or its title when the claim names none. Untagged drafts the mirror
# would not match (another product's, say) do not count.
ci_boss_r2_has_pending_github_drafts() {
  [[ -n "$CI_BOSS_R2_MANIFEST_ROWS" ]] || return 1
  local r2_tag r2_commit draft title
  while IFS=$'\t' read -r r2_tag r2_commit || [[ -n "$r2_tag" ]]; do
    [[ -n "$r2_tag" ]] || continue
    draft="$(printf '%s\n' "$CI_BOSS_RELEASE_ROWS" | ci_boss_row_draft_for_tag "$r2_tag")"
    if [[ "$draft" == "true" ]]; then
      return 0
    fi
    [[ -z "$draft" ]] || continue
    title="${CI_BOSS_RELEASE_TITLE_PREFIX} ${r2_tag#"$CI_BOSS_RELEASE_TAG_PREFIX"}"
    if ci_boss_has_untagged_draft_for "$r2_tag" "$title"; then
      return 0
    fi
  done < <(printf '%s\n' "$CI_BOSS_R2_MANIFEST_ROWS")
  return 1
}

# ci_boss_has_untagged_draft_for <tag> <title>
ci_boss_has_untagged_draft_for() {
  local gh_tag gh_draft attaches_to
  while IFS=$'\t' read -r gh_tag gh_draft attaches_to || [[ -n "$gh_tag" ]]; do
    if [[ "$gh_draft" == "true" && "$gh_tag" == untagged-* ]] \
      && [[ "$attaches_to" == "$1" || "$attaches_to" == "$2" ]]; then
      return 0
    fi
  done < <(printf '%s\n' "$CI_BOSS_RELEASE_ROWS")
  return 1
}

# ci_boss_queue_pending_github_mirror [config_path]
#
# Called by boss-release-decide.sh BEFORE boss-release-skip.sh so scheduled
# builds keep retrying the GitHub mirror even when HEAD has nothing new to
# release. Never fails the caller on transient read/upload errors.
ci_boss_queue_pending_github_mirror() {
  local config_path="${1:-tools/boss/release.toml}"
  ci_boss_github_mirror_enabled || return 0
  ci_boss_load_release_config "$config_path" || return 0
  [[ -n "$CI_BOSS_RELEASE_R2_PUBLIC_URL" ]] || return 0

  if ! ci_boss_load_r2_manifest_if_needed; then
    echo "warning: could not read R2 manifest to check for pending GitHub mirrors (${CI_BOSS_R2_ERROR})" >&2
    return 0
  fi
  [[ -n "$CI_BOSS_R2_MANIFEST_ROWS" ]] || return 0

  if ! ci_boss_load_github_rows_if_needed "${CI_BOSS_RELEASE_REPO}"; then
    echo "warning: could not list GitHub releases to check for pending GitHub mirrors (${CI_BOSS_GH_STDERR})" >&2
    return 0
  fi

  if ci_boss_r2_has_pending_github_drafts; then
    local step_key="boss-release-github-mirror-catchup"
    if buildkite-agent step get id --step "$step_key" >/dev/null 2>&1; then
      echo "GitHub mirror catch-up step is already queued in this build"
    elif ! BOSS_RELEASE_MIRROR_STEP_KEY="$step_key" \
      buildkite-agent pipeline upload .buildkite/pipeline-boss-release-mirror.yml; then
      echo "warning: could not queue GitHub mirror catch-up step; a later build will retry" >&2
    fi
  fi
}

# Log line `bin/release prepare` prints for SkipReason::AlreadyReleased.
# Keep in lockstep with tools/release/src/decision.rs and commands.rs.
ci_boss_already_released_skip_message() {
  local tag="$1"
  printf 'release skipped: HEAD is already %s — re-releasing the same commit is a no-op' "$tag"
}

# Log line `bin/release prepare` prints for SkipReason::NoRelevantChanges.
# Keep in lockstep with tools/release/src/decision.rs and commands.rs.
ci_boss_no_relevant_changes_skip_message() {
  local tag="$1"
  printf 'release skipped: no release-affecting changes since %s' "$tag"
}

# ci_boss_path_matches_change_path <changed> <release_path>
#
# Same prefix rule as should_skip in tools/release/src/decision.rs: trim a
# trailing slash from the configured path, then require an exact match or a
# child path (`release_path/`).
ci_boss_path_matches_change_path() {
  local changed="$1"
  local release_path="${2%/}"
  [[ "$changed" == "$release_path" || "$changed" == "$release_path"/* ]]
}

# ci_boss_changes_affect_release <changed_paths newline-separated>
#
# Returns 0 when any changed path matches CI_BOSS_RELEASE_CHANGE_PATHS.
ci_boss_changes_affect_release() {
  local changed="$1"
  local changed_path release_path
  while IFS= read -r changed_path || [[ -n "$changed_path" ]]; do
    [[ -n "$changed_path" ]] || continue
    while IFS= read -r release_path || [[ -n "$release_path" ]]; do
      [[ -n "$release_path" ]] || continue
      if ci_boss_path_matches_change_path "$changed_path" "$release_path"; then
        return 0
      fi
    done < <(printf '%s\n' "${CI_BOSS_RELEASE_CHANGE_PATHS}")
  done < <(printf '%s\n' "$changed")
  return 1
}

# ci_boss_try_skip_no_relevant_changes
#
# For a scheduled untagged HEAD, skip when git diff against the latest
# released commit (higher of GitHub published and R2 manifest releases[0])
# touches no configured change_paths. Fail open (return without exiting) on a
# gh error, a missing released tag, or a git failure. Exits 0, skipping the
# caller, when the run is a no-op.
ci_boss_try_skip_no_relevant_changes() {
  local changed
  if ! ci_boss_load_github_rows_if_needed "${CI_BOSS_RELEASE_REPO}"; then
    ci_boss_early_skip_not_taken "gh error: ${CI_BOSS_GH_STDERR}"
    return 0
  fi
  if ! ci_boss_select_latest_released_tag_and_sha .; then
    ci_boss_early_skip_not_taken "no published family release"
    return 0
  fi
  if [[ -z "$CI_BOSS_LATEST_RELEASED_SHA" ]]; then
    ci_boss_early_skip_not_taken "could not resolve ${CI_BOSS_LATEST_RELEASED_TAG}"
    return 0
  fi
  if ! changed="$(ci_boss_git . diff --name-only "${CI_BOSS_LATEST_RELEASED_SHA}..HEAD")"; then
    ci_boss_early_skip_not_taken "git diff failed"
    return 0
  fi
  if ci_boss_changes_affect_release "$changed"; then
    return 0
  fi
  echo "$(ci_boss_no_relevant_changes_skip_message "$CI_BOSS_LATEST_RELEASED_TAG")"
  exit 0
}

# One-line fall-through reason when a HEAD family tag exists (or an R2/config
# read fails) and the cheap skip is not taken. Callers still proceed to
# `bin/release prepare`.
ci_boss_early_skip_not_taken() {
  echo "release early-skip not taken: $*" >&2
}
