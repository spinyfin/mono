"""Tripwire for statically named attention kinds at production write sites.

The runtime guard handles dynamic inputs. This scan checks literals (including
literals behind constants/local bindings) without maintaining a second kind list.
Bazel supplies the engine's transitive Rust inputs, including producer crates.
"""

import os
from pathlib import Path
import re
import sys

# Kind argument positions, excluding a method receiver. Free functions that
# take a connection have the same positions except the two resolve helpers.
KIND_ARGUMENT = {
    "record_start_failure": 4,  # dispatch wrapper: (kind, title)
    "upsert_work_item_attention": 1,
    "upsert_refreshing_work_item_attention": 1,
    "upsert_refreshing_work_item_attention_in_tx": 2,
    "upsert_external_tracker_attention": 1,
    "upsert_execution_attention": 1,
    "upsert_execution_attention_in_tx": 2,
    "reraise_open_work_item_attention": 1,
    "reraise_open_execution_attention": 1,
    "resolve_work_item_attention_kind": 1,
    "resolve_external_tracker_attention": 1,
    "resolve_attention_kind_for_execution": 1,
    "resolve_open_work_item_attention_kind": 0,
    "resolve_attention_kind_in_tx": 2,
    "resolve_work_attention_kind_in_tx": 2,
}
TOKEN = re.compile(
    r"'(?:\\.|[^'\\])'|"
    r'//[^\n]*|/\*.*?\*/|(?:br|r)(?P<hashes>\#*)".*?"(?P=hashes)|'
    r'"(?:\\.|[^"\\])*"|[A-Za-z_][A-Za-z_0-9]*|[^\s]', re.S
)


def tokens(source):
    result = [m.group() for m in TOKEN.finditer(source)
              if not m.group().startswith(("//", "/*"))]
    # Skip cfg(test) items, including modules and imports. Production functions
    # after an inline test module must still be scanned.
    i = 0
    while i < len(result):
        if result[i:i + 7] == ["#", "[", "cfg", "(", "test", ")", "]"]:
            end = i + 7
            while end < len(result) and result[end] not in ("{", ";"):
                end += 1
            if end < len(result) and result[end] == "{":
                end = matching(result, end)
            del result[i:end + 1]
        else:
            i += 1
    return result


def matching(ts, start):
    pairs = {"(": ")", "[": "]", "{": "}"}
    stack = [pairs[ts[start]]]
    for i in range(start + 1, len(ts)):
        if ts[i] in pairs:
            stack.append(pairs[ts[i]])
        elif ts[i] == stack[-1]:
            stack.pop()
            if not stack:
                return i
    raise AssertionError(f"Unclosed delimiter near {ts[start:start + 10]}")


def arguments(ts, start):
    end = matching(ts, start)
    parts, begin, i = [], start + 1, start + 1
    while i < end:
        if ts[i] in ("(", "[", "{"):
            i = matching(ts, i)
        elif ts[i] == ",":
            parts.append(ts[begin:i])
            begin = i + 1
        i += 1
    if begin < end:
        parts.append(ts[begin:end])
    return parts


def literal(token):
    if token.startswith('"'):
        return token[1:-1]
    if token.startswith('r') and '"' in token:
        return token.split('"', 1)[1].rsplit('"', 1)[0]
    return None


def bindings(ts):
    values = {}
    for i, token in enumerate(ts[:-2]):
        if token not in ("const", "let", "static"):
            continue
        name = ts[i + 1]
        j = i + 2
        while j < len(ts) and ts[j] not in ("=", ";", "{"):
            j += 1
        if j + 1 < len(ts) and ts[j] == "=":
            value_token = ts[j + 1]
            if value_token == "(" and j + 2 < len(ts):
                value_token = ts[j + 2]  # a (kind, title) local binding
            value = literal(value_token)
            if value is not None:
                values.setdefault(name, set()).add(value)
    return values


def violations(sources):
    registry = sources["storage-values/src/attention_kinds.rs"]
    declared = set(re.findall(r'\b\w+\s*=\s*"([a-z_0-9]+)"\s*,\s*ClearedBy::', registry))
    assert declared, "Missing attention registry declarations"
    parsed = {}
    for path, source in sources.items():
        try:
            parsed[path] = tokens(source)
        except AssertionError as error:
            raise AssertionError(f"{path}: {error}") from error
    constants = {}
    for ts in parsed.values():
        for name, values in bindings(ts).items():
            # Local variables are resolved only inside their source file.
            if name.isupper():
                constants.setdefault(name, set()).update(values)
    errors = []
    sites = 0
    for path, ts in parsed.items():
        if "/tests/" in path or path.endswith(("/tests.rs", "_tests.rs")):
            continue
        local = bindings(ts)
        calls = dict(KIND_ARGUMENT)
        # Sink adapters often wrap a DB method in a closure whose first
        # parameter is kind. Follow those wrappers to their constant inputs.
        for i in range(len(ts) - 6):
            if ts[i] == "let" and ts[i + 2:i + 6] == ["=", "|", "kind", ":"]:
                end_params = ts.index("|", i + 4)
                body = end_params + 1
                if ts[body] == "{" and any(t in KIND_ARGUMENT for t in ts[body:matching(ts, body)]):
                    calls[ts[i + 1]] = 0
        expressions = []
        for i, token in enumerate(ts[:-1]):
            if token in calls and ts[i + 1] == "(" and (i == 0 or ts[i - 1] != "fn"):
                args = arguments(ts, i + 1)
                position = calls[token]
                if token.startswith("reraise_") and (i == 0 or ts[i - 1] != "."):
                    position += 1  # bare connection-taking helper
                if position < len(args):
                    expr = args[position]
                    if token == "record_start_failure" and expr[:1] == ["("]:
                        expr = arguments(expr, 0)[0]
                    expressions.append((token, expr))
            if token == "CreateAttentionItemInput" and ts[i + 1:i + 5] == [":", ":", "builder", "("]:
                j = matching(ts, i + 4) + 1
                while ts[j:j + 1] == ["."] and ts[j + 2:j + 3] == ["("]:
                    if ts[j + 1] == "kind":
                        expressions.append(("CreateAttentionItemInput::builder", arguments(ts, j + 2)[0]))
                    j = matching(ts, j + 2) + 1
            if token in ("CreateAttentionItemInput", "StartFailureAttention", "RunAttention") and ts[i + 1] == "{":
                for field in arguments(ts, i + 1):
                    if field[:2] == ["kind", ":"]:
                        expressions.append((token, field[2:]))
        for entry, expr in expressions:
            sites += 1
            values = set()
            j = 0
            while j < len(expr):
                token = expr[j]
                # Conditions can contain diagnostic strings unrelated to the
                # returned kind (e.g. reason.starts_with("prefix")).
                if token == "(" and j > 0 and expr[j - 1] not in ("from", "Some"):
                    j = matching(expr, j) + 1
                    continue
                j += 1
                value = literal(token)
                if value is not None:
                    values.add(value)
                else:
                    values.update(local.get(token, constants.get(token, set())))
            for kind in values - declared:
                errors.append(f"{path}: {entry} uses unregistered kind {kind!r}")
    return errors, sites


def verify_scanner(sources):
    # Raw byte strings can intentionally contain incomplete JSON. Their
    # delimiters must not hide the production write after a test module.
    prefix = r'''
        #[cfg(test)]
        mod tests {
            const PARTIAL: &[u8] = br#"{"unclosed": ["#;
            const QUOTED: &[u8] = br##""# } ])"##;
        }
        const PAYLOAD: &[u8] = br#"["#;
    '''
    # Negative controls must detect both new literals and constants, across
    # create, upsert, re-raise and resolve, without changing the registry.
    for call in (
        'db.create_attention_item(CreateAttentionItemInput { kind: "new_unknown".to_owned() });',
        'CreateAttentionItemInput::builder().work_item_id(id).kind("new_unknown").build();',
        'db.upsert_work_item_attention(id, "new_unknown", "title", "body");',
        'db.reraise_open_execution_attention(id, r#"new_unknown"#);',
        'reraise_open_work_item_attention(conn, id, "new_unknown");',
        'db.resolve_work_item_attention_kind(id, NEW_KIND);',
        'let raise = |kind: &str| { db.upsert_external_tracker_attention(id, kind, title, body); }; raise(NEW_KIND);',
        'self.record_start_failure(owner, execution, worker, repo, ("new_unknown", "Title"), error);',
        'resolve_work_attention_kind_in_tx(conn, None, "new_unknown");',
    ):
        mutated = {"storage-values/src/attention_kinds.rs": sources["storage-values/src/attention_kinds.rs"]}
        mutated["core/src/regression.rs"] = prefix + 'const NEW_KIND: &str = "new_unknown"; fn regression() {' + call + '}'
        errors, _ = violations(mutated)
        assert any("new_unknown" in error for error in errors), call


def main():
    root = Path(os.environ["TEST_SRCDIR"]) / os.environ.get("TEST_WORKSPACE", "_main") / "tools/boss"
    sources = {}
    for parent, _, files in os.walk(root, followlinks=True):
        for name in files:
            if name.endswith(".rs"):
                path = Path(parent) / name
                key = path.relative_to(root).as_posix()
                sources[key.removeprefix("engine/")] = path.read_text()
    for required in ("core", "completion", "work-db", "storage-values", "dispatch", "app"):
        assert any(path.startswith(required + "/") for path in sources), f"Missing {required} sources"
    errors, sites = violations(sources)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    assert sites > 0, "No attention call sites scanned"
    verify_scanner(sources)
    print(f"OK: scanned {sites} attention write sites across {len(sources)} Rust inputs; negative controls rejected.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
