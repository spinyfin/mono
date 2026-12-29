# Built-in checks

This page documents the built-in check implementations currently registered in the checks binary.

## `bazel-forbidden-deps`

Purpose:

- Enforces transitive Bazel compile-input dependency boundaries with batched
  queries that load only the compile graph.

Why not Bazel `visibility`?

- Visibility only restricts direct edges. With `a -> helper -> forbidden`, both
  edges can be allowed while `a` still compiles against `forbidden`.
- Visibility is granted to packages, not individual targets. A binary and its
  tests often share a package where only the tests may depend on a target.
- Widening visibility is a routine edit. A named rule with a required reason
  makes removing an intentional boundary explicit in review.

Visibility remains the right mechanism for keeping implementation targets
package-internal.

Config keys:

- `rules` (required array)
- `severity` (optional default for rules, default `error`)

Per-rule keys:

- `name` (required unique string)
- `reason` (required non-empty string explaining the boundary)
- `from` (required non-empty array of exact target labels to walk from)
- `forbid` (optional array of matchers that `from` targets must not reach)
- `require` (optional array of matchers that every `from` target must reach)
- `severity` (optional `error|warning|info`)

At least one of `forbid` or `require` must be non-empty.

Matcher forms for `forbid` and `require`:

- Exact label string (e.g. `"//pkg:target"`, `"//pkg"`, or source file
  `"//pkg:src/lib.rs"`): matches both `//pkg` and `//pkg:pkg` forms and folds
  `@@//` / `@//` main-repo prefixes. Must exist in the queried graph.
- Single-package wildcard string (`"//pkg:*"`): matches `//pkg` and any target
  in `//pkg`, not subpackages. Must match at least one target.
- External crate pattern object (`{ external_pattern: "name", allow_unmatched: false }`):
  substring match against external labels (`@repo//...` or `++crate+`).
  Unmatched patterns fail unless `allow_unmatched: true` is set explicitly
  (allowed on `forbid` only).

Traversal and failure semantics:

- Queries all configured roots and exact `forbid`/`require` labels and `//pkg:*`
  packages, expanding only compile attributes with Bazel’s `labels()` function
  in `--output=streamed_jsonproto` queries with `--keep_going` off. Each query
  expands eight levels; remaining inputs start another batch, so depth never
  limits coverage. Renamed or mistyped targets fail loudly. All batches share
  one five-minute deadline. Runfiles-only archives and implicit toolchains are
  not fetched for the graph walk.
- Follows compile inputs only: `deps`, `proc_macro_deps`, `srcs`,
  `compile_data`, `crate`, `crate_root`, and alias `actual`, across every
  `select()` branch and through external aliases. `data` edges are ignored.
- Uses BFS so violations report one shortest path from `from` to the forbidden
  target, alongside the rule name and reason.
- Never passes vacuously: an empty graph, missing `from` target, unmatched
  forbidden/required label or package, unmatched external pattern (unless
  `allow_unmatched: true`), or failed/unavailable `bazel query` fails the check.
- Scope the check entry with `include` in `CHECKS.yaml` to files that can alter
  the dependency graph (`BUILD`, `BUILD.bazel`, `*.bzl`, `MODULE.bazel`,
  `MODULE.bazel.lock`, `.bazelrc` files, Cargo manifests/lockfiles). When none
  of those files change, the check is skipped with no Bazel invocation. Editing
  the `CHECKS.yaml` / `CHECKS.toml` entry that configures the rules still runs
  it: `checkleft run` expands coverage below a changed configuration file, then
  `include` keeps the graph-affecting files. Under `checkleft run --all`, every
  tracked graph-affecting file is in scope and the check evaluates all rules. Push, pull-request CI, and the merge queue all use
  `checkleft run` with this same configuration.

Example:

```yaml
checks:
  - id: bazel-forbidden-deps
    check: bazel-forbidden-deps
    scope: files-including-removed
    include:
      - "BUILD"
      - "BUILD.bazel"
      - "**/BUILD"
      - "**/BUILD.bazel"
      - "**/*.bzl"
      - "MODULE.bazel"
      - "MODULE.bazel.lock"
      - ".bazelrc"
      - ".*.bazelrc"
      - "*.bazelrc"
      - "**/*.bazelrc"
      - "Cargo.toml"
      - "**/Cargo.toml"
      - "Cargo.lock"
      - "**/Cargo.lock"
    config:
      rules:
        - name: cli-no-engine
          reason: "The CLI communicates with the engine over RPC."
          from:
            - "//tools/cli:cli"
          forbid:
            - "//tools/engine:engine"
            - external_pattern: "keyring"
              allow_unmatched: true
          require:
            - "//tools/client:client"
```

## `bazel-policies`

Purpose:

- Flags configured Bazel Starlark policy violations in changed `BUILD`,
  `BUILD.bazel`, `MODULE.bazel`, and supported `.bzl` files.

Config keys:

- `rules` (required array)
- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

Per-rule keys:

- `kind` (required)

Supported rule kinds:

- `forbidden_rule_call`
  - `symbols` (required array of callee names such as `genrule` or `native.genrule`)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)
- `forbidden_package_default_visibility`
  - `values` (required array of forbidden `package(default_visibility=...)` strings)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)
- `required_package_feature`
  - `when_calling` (required array of rule/macro callee names that trigger the requirement)
  - `feature` (required string literal that must appear in `package(features = [...])`)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)

Example:

```yaml
checks:
  - id: bazel-policies
    check: bazel-policies
    config:
      rules:
        - kind: forbidden_rule_call
          symbols:
            - genrule
            - native.genrule
          message: Do not add genrules.
          remediation: Use a dedicated rule or a checked-in macro with narrower semantics.

        - kind: forbidden_package_default_visibility
          values:
            - //visibility:public
```

Notes:

- `forbidden_rule_call` is AST-backed and matches direct call syntax, not macro expansion.
- `forbidden_package_default_visibility` and `required_package_feature` only apply to build files.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.

## `bazelrc-policies`

Purpose:

- Flags configured Bazel rc policy violations in changed `.bazelrc` files and
  their imported rc fragments.

Config keys:

- `rules` (required array)
- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

Per-rule keys:

- `kind` (required)

Supported rule kinds:

- `required_flag`
  - `commands` (required array of Bazel command scopes)
  - `flag` (required flag name without leading dashes)
  - `value` (optional exact required value)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)
- `forbidden_flag`
  - `commands` (required array of Bazel command scopes)
  - `flag` (required flag name without leading dashes)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)

Example:

```yaml
checks:
  - id: bazelrc-policies
    check: bazelrc-policies
    config:
      rules:
        - kind: required_flag
          commands: [build]
          flag: downloader_config
          value: /etc/bazel/downloader.cfg

        - kind: forbidden_flag
          commands: [build, test]
          flag: remote_download_all
```

Notes:

- This check parses rc declarations rather than computing full effective flag expansion.
- `common` and Bazel command inheritance are honored for matching unconditional rules.
- Config-scoped entries such as `build:ci` are parsed but ignored by the initial rule set.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.

## `bazelversion-policies`

Purpose:

- Flags configured `.bazelversion` policy violations in changed repository-root `.bazelversion` files.

Config keys:

- `rules` (required array)
- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

Per-rule keys:

- `kind` (required)

Supported rule kinds:

- `allowed_version_patterns`
  - `patterns` (required array of allowed glob-style patterns)
  - `message` (optional string)
  - `severity` (optional `error|warning|info`)
  - `remediation` (optional string)

Example:

```yaml
checks:
  - id: bazelversion-policies
    check: bazelversion-policies
    config:
      rules:
        - kind: allowed_version_patterns
          patterns:
            - channel:live
            - channel:alpha
            - 8.*
```

Notes:

- The check reads the trimmed `.bazelversion` contents and matches them against glob-style patterns such as `channel:*` or `8.*`.
- Only changed repository-root `.bazelversion` files are evaluated.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.

## `code-patterns`

Purpose:

- Flags configured language-aware code patterns in changed source files.

Config keys:

- `lang` (required, currently only `java`) — selects the parser. Each `lang` value also defines an explicit default path scope (the check's definition scope): `java` → `**/*.java`. Further narrow with the framework check-entry `include` key; it intersects this default rather than replacing it.
- `rules` (required array)
- `message` (optional default for rules)
- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

Per-rule keys:

- `nocall` (required string pattern)
- `message` (optional string)
- `severity` (optional `error|warning|info`)
- `remediation` (optional string)

Java `nocall` syntax:

- `<fully.qualified.Type>#<method>()`

Example:

```yaml
checks:
  - id: blocking-java-calls
    check: code-patterns
    config:
      lang: java
      message: Blocking wait without timeout.
      remediation: Use a timeout-bearing API or propagate the async result instead of blocking.
      rules:
        - nocall: java.util.concurrent.Future#get()
        - nocall: com.linkedin.parseq.Task#await()
        - nocall: com.linkedin.parseq.Task#get()
```

Notes:

- The initial implementation is Java-only and matches zero-argument instance method calls.
- Java matching is AST-backed with best-effort local type resolution, not raw text matching.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.

## `format/prettier`

Purpose:

- Flags changed web/config files that are not [Prettier](https://prettier.io)-formatted (`*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`, `*.json`, `*.css`, `*.scss`, `*.less`, `*.html`, `*.vue`, `*.md`, `*.markdown`, `*.yaml`, `*.yml`, `*.graphql`, `*.gql`).

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `prettier --list-different --ignore-unknown <file>` per changed file and emits one finding per file that needs reformatting.
- Prettier discovers the **repo's own** configuration (`.prettierrc` / `prettier.config.*`) and `.prettierignore` relative to the repo root — checkleft imposes no formatting options of its own.

Tool provisioning and version pinning:

- By default Prettier is provisioned via `npx --yes prettier@<version>`, pinned to **3.8.4**. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: format/prettier
    policy:
      severity: error
    config:
      needs:
        prettier:
          npm:
            version: "3.9.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.prettier.bazel: "<label>"`, or at an explicit path with `needs.prettier.path: "<path>"` — no change to the bundled definition required.

Notes:

- Each fixable finding's remediation leads with ``Run `checkleft fix` to apply this automatically.``, followed by ``If `checkleft fix` cannot resolve it, run `prettier --write <file>` to auto-format.``
- A file Prettier has no parser for is skipped (`--ignore-unknown`) rather than reported as an error.
- Findings take the configured policy severity, which defaults to `error` when unset (like the other format checks). Set `[checks.policy].severity: warning` for a non-blocking instance.
- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `format/biome`

Purpose:

- Flags changed files that are not [Biome](https://biomejs.dev)-formatted. [Biome](https://biomejs.dev) is a single fast Rust tool covering both formatting and linting — a quick alternative to Prettier. The formatter applies to the file types Biome formats: `*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`, `*.json`, `*.jsonc`, `*.css`, `*.graphql`, `*.gql`. (Biome 2.5.0 does not format HTML or Markdown, so those are not included.)

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `biome format --files-ignore-unknown=true --reporter=json <files>` over the changed files in one batch invocation (Biome is fast and accepts the whole set at once) and emits one finding per file that needs reformatting. The invocation runs in format-CHECK mode — it never writes files.
- Biome discovers the **repo's own** `biome.json` / `biome.jsonc` relative to the repo root (invocations run with cwd = repo root). With no config, Biome uses its built-in defaults; checkleft imposes no formatting options of its own.
- `--files-ignore-unknown=true` skips any file Biome has no formatter for instead of erroring (the analogue of Prettier's `--ignore-unknown`).

Tool provisioning and version pinning:

- By default Biome is provisioned via `npx --yes @biomejs/biome@<version>`, pinned to **2.5.0**. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain. `format/biome` and `lint/biome` share the same pinned `@biomejs/biome` binding.
- Pinning also stabilises the JSON reporter: Biome warns that the json reporter is unstable **across** releases, which the version pin neutralises for the pinned 2.5.0 shape.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: format/biome
    policy:
      severity: error
    config:
      needs:
        biome:
          npm:
            version: "2.6.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.biome.bazel: "<label>"`, or at an explicit path with `needs.biome.path: "<path>"` — no change to the bundled definition required.

Notes:

- Each fixable finding's remediation leads with ``Run `checkleft fix` to apply this automatically.``, followed by ``If `checkleft fix` cannot resolve it, run `<biome invocation> format --write <file>` to auto-format`` (the invocation prefix tracks whatever `needs` binding resolved, including any per-repo version override).
- Findings take the configured policy severity, which defaults to `error` when unset (like the other format checks). Set `[checks.policy].severity: warning` for a non-blocking instance.
- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `format/oxc`

Purpose:

- Flags changed files that are not [oxfmt](https://oxc.rs)-formatted. oxfmt is the formatter from the [Oxc](https://oxc.rs) toolchain (the same project as oxlint) — a fast Rust formatter. The check applies to the file types oxfmt formats reliably at the pinned version: `*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`, `*.json`, `*.jsonc`, `*.json5`, `*.css`, `*.scss`, `*.less`, `*.html`, `*.vue`, `*.md`, `*.markdown`, `*.mdx`, `*.yaml`, `*.yml`, `*.toml`, `*.graphql`, `*.gql`.

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `oxfmt --list-different <file>` per changed file (CHECK mode — it never writes the file) and emits one finding per file that needs reformatting.
- oxfmt discovers the **repo's own** configuration (`.oxfmtrc.json` / `.oxfmtrc.jsonc`, etc.) and `.gitignore` / `.prettierignore` relative to the repo root (invocations run with cwd = repo root). With no config, oxfmt uses its built-in defaults; checkleft imposes no formatting options of its own.

Language scope — verified, not advertised:

- oxfmt is early-stage (pre-1.0). Each language above was verified against the pinned release by formatting representative and complex samples (markdown with tables/frontmatter/code-fences, YAML with anchors/merge-keys/multiline, HTML with embedded `<script>`, Vue single-file components) and confirming the output is correct and idempotent (a second format pass reports clean). Languages oxfmt does **not** yet handle are deliberately excluded so the check never claims coverage it doesn't have: notably `.svelte` and `.astro` (the pinned oxfmt does not recognise them).
- Because oxfmt is pre-1.0 and ships frequently, the version pin is load-bearing: re-verify the formatted-language set when bumping it.

Tool provisioning and version pinning:

- By default oxfmt is provisioned via `npx --yes oxfmt@<version>`, pinned to **0.55.0** (the latest stable at authoring time; an operator-confirmed pin is pending). oxfmt is distributed as the standalone `oxfmt` npm package with an `oxfmt` binary. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: format/oxc
    policy:
      severity: error
    config:
      needs:
        oxfmt:
          npm:
            version: "0.56.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.oxfmt.bazel: "<label>"`, or at an explicit path with `needs.oxfmt.path: "<path>"` — no change to the bundled definition required.

Notes:

- Each fixable finding's remediation leads with ``Run `checkleft fix` to apply this automatically.``, followed by ``If `checkleft fix` cannot resolve it, run `<oxfmt invocation> --write <file>` to auto-format`` (the invocation prefix tracks whatever `needs` binding resolved, including any per-repo version override).
- A file oxfmt cannot parse exits with an operational error (exit 2) and is reported as a per-file **error** finding rather than masquerading as clean; other files in the changeset are unaffected.
- Findings take the configured policy severity, which defaults to `error` when unset (like the other format checks). Set `[checks.policy].severity: warning` for a non-blocking instance.
- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `lint/js`

Purpose:

- Flags ESLint violations in changed JS/TS source files (`*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`).

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `eslint --no-config-lookup --config <config_file> --format json` over the changed files in one batch invocation and converts the JSON output to findings.
- ESLint severity is preserved: severity 2 (error) maps to a checkleft `error` finding; severity 1 (warning) maps to a `warning` finding.
- `--no-config-lookup` prevents ESLint from discovering any config file from the filesystem — only the path you specify via `config_file` is applied.

Required config — `config_file`:

- `config_file` **must** be set in the check's `config:` block. There is no default — omitting it produces a clear runtime error rather than accidentally linting with an auto-discovered or default config.

Minimal CHECKS config:

```yaml
checks:
  - id: lint/js
    config:
      config_file: "eslint.config.js"
```

Tool provisioning and version pinning:

- By default ESLint is provisioned via `npx --yes eslint@<version>`, pinned to **10.5.0**. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: lint/js
    config:
      config_file: "eslint.config.js"
      needs:
        eslint:
          npm:
            version: "10.6.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.eslint.bazel: "<label>"`, or at an explicit path with `needs.eslint.path: "<path>"` — no change to the bundled definition required.

Notes:

- ESLint is invoked in batch mode (once per changed-file set, not once per file), which is more efficient for large changesets.
- Each finding includes the rule ID (e.g. `no-unused-vars: 'x' is defined but never used.`). Parse errors without a rule ID appear as the raw ESLint message.
- ESLint's per-finding severity is preserved end-to-end: severity 2 (error) produces a checkleft `error` finding; severity 1 (warning) produces a `warning` finding. No policy configuration is needed to get this distinction.
- To make all findings non-blocking (warnings), set `policy.severity: warning`. This overrides every finding's severity regardless of what ESLint reported. To keep errors blocking while making warnings non-blocking, configure two instances — one with no severity override (errors block, warnings are advisory) and one with `severity: warning` using a separate ESLint config that only enables warning-level rules:

```yaml
checks:
  - id: lint/js-errors
    check: lint/js
    config:
      config_file: "eslint.config.js"
  - id: lint/js-warnings
    check: lint/js
    config:
      config_file: "eslint.config.warnings.js"
    policy:
      severity: warning
```

- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `lint/biome`

Purpose:

- Flags [Biome](https://biomejs.dev) lint violations in changed JS/TS source files (`*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`). Biome is a single fast Rust tool covering both linting and formatting — a quick alternative to ESLint.

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `biome lint --files-ignore-unknown=true --reporter=json <files>` over the changed files in one batch invocation and converts the JSON diagnostics to findings (file path, 1-based line/column, rule category, severity, and message). The invocation runs in lint-CHECK mode — it never writes fixes.
- Biome's per-diagnostic severity is preserved: `error`/`fatal` map to a checkleft `error` finding, `warning` to `warning`, and `information`/`hint` to `info`. Each finding's message is prefixed with the rule category (e.g. `lint/suspicious/noDoubleEquals: Using == may be unsafe ...`).

Config — none required:

- **Unlike `lint/js`, `lint/biome` requires no config key.** Biome is zero-config by design: it ships a built-in `recommended` rule set and auto-discovers the repo's own `biome.json` / `biome.jsonc` (invocations run with cwd = repo root) to refine it. With no `biome.json` present, it lints with Biome's recommended defaults; with one present, it is picked up automatically. (ESLint 9+ has no built-in defaults and so forces `lint/js` to make `config_file` mandatory — Biome does not.)

Tool provisioning and version pinning:

- By default Biome is provisioned via `npx --yes @biomejs/biome@<version>`, pinned to **2.5.0**. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain. `lint/biome` and `format/biome` share the same pinned `@biomejs/biome` binding.
- Pinning also stabilises the JSON reporter: Biome warns that the json reporter is unstable **across** releases, which the version pin neutralises for the pinned 2.5.0 shape.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: lint/biome
    config:
      needs:
        biome:
          npm:
            version: "2.6.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.biome.bazel: "<label>"`, or at an explicit path with `needs.biome.path: "<path>"` — no change to the bundled definition required.

Notes:

- Biome is invoked in batch mode (once per changed-file set, not once per file), which is more efficient for large changesets.
- Each fixable finding's remediation leads with ``Run `checkleft fix` to apply this automatically.``, followed by ``For error and warning findings, `checkleft fix` applies Biome's safe auto-fixes. If the violation remains afterward, fix it manually, or suppress it with a justified `// biome-ignore lint: <reason>` comment.`` `checkleft fix` only ever acts on `Error`/`Warning` findings — an `Info` finding (Biome's `information`/`hint` severities) never gets the leading bullet, since `checkleft fix` will not touch it.
- Biome's per-finding severity is preserved end-to-end, so no policy configuration is needed to get the error/warning/info distinction. To make all findings non-blocking, set `policy.severity: warning`, which overrides every finding's severity regardless of what Biome reported.
- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `lint/oxc`

Purpose:

- Flags [oxlint](https://oxc.rs) violations in changed JS/TS source files and framework single-file components (`*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`, `*.vue`, `*.svelte`, `*.astro`). oxlint is the linter from the [Oxc](https://oxc.rs) toolchain — an extremely fast Rust linter, a quick alternative to ESLint. For `.vue` / `.svelte` / `.astro` it lints the embedded `<script>` (confirmed against the pinned release). oxlint is JS/TS only — there is no markdown/CSS/YAML linting (that is the formatter's job; see [format/oxc](#formatoxc)).

Implementation:

- This is a declarative check (`runtime: declarative-v1`), not built-in Rust code. It runs `oxlint --format=json --no-error-on-unmatched-pattern <files>` over the changed files in one batch invocation and converts the JSON diagnostics to findings (file path, 1-based line/column, rule code, severity, and message). The invocation runs in lint-CHECK mode — it never writes fixes.
- oxlint's per-diagnostic severity is preserved: `error` maps to a checkleft `error` finding, `warning` to `warning`, and anything else to `info`. Each finding's message is prefixed with the rule code (e.g. `eslint(no-debugger): ...`); diagnostics without a rule code (such as parse errors) fall back to an `oxlint:` prefix.
- `--no-error-on-unmatched-pattern` makes an all-ignored file set a no-op (clean exit) instead of a hard error — the analogue of Prettier's `--ignore-unknown`.

Config — none required:

- **Unlike `lint/js`, `lint/oxc` requires no config key.** oxlint is zero-config by design: it ships a built-in default rule set (the `correctness` category) and auto-discovers the repo's own `.oxlintrc.json` / nested configs (invocations run with cwd = repo root) to refine it. With no `.oxlintrc.json` present, it lints with oxlint's defaults; with one present, it is picked up automatically. (ESLint 9+ has no built-in defaults and so forces `lint/js` to make `config_file` mandatory — oxlint does not.)

Tool provisioning and version pinning:

- By default oxlint is provisioned via `npx --yes oxlint@<version>`, pinned to **1.70.0** (the latest stable at authoring time; an operator-confirmed pin is pending). oxlint is distributed as the standalone `oxlint` npm package with an `oxlint` binary. The version is part of the npm package spec, so npx runs exactly that release regardless of any globally-installed copy — a reproducible tool without a separate Bazel JS toolchain.
- oxlint is 1.x/stable, so the JSON reporter shape used by the transform is reliable across patch releases.
- Re-pin the version per repo through the `needs` binding (the package name is inherited from the default `npm` binding):

```yaml
checks:
  - id: lint/oxc
    config:
      needs:
        oxlint:
          npm:
            version: "1.71.0"
```

- checkleft provisions Node **24.8.0** in its cache and verifies its SHA-256 before running the pinned npm package. No host Node/npx or PATH fallback is used; provisioning failures are errors. A repo with a hermetic Bazel JS toolchain can instead point the binding at a Bazel target with `needs.oxlint.bazel: "<label>"`, or at an explicit path with `needs.oxlint.path: "<path>"` — no change to the bundled definition required.

Notes:

- oxlint is invoked in batch mode (once per changed-file set, not once per file), which is more efficient for large changesets.
- Each fixable finding's remediation leads with ``Run `checkleft fix` to apply this automatically.``, followed by ``For error and warning findings, `checkleft fix` applies oxlint's auto-fixable violations. If the violation remains afterward, fix it manually, or suppress it with a justified `// oxlint-disable-next-line <rule>` comment.`` `checkleft fix` only ever acts on `Error`/`Warning` findings — an `Info` finding (oxlint severities other than `error`/`warning`) never gets the leading bullet, since `checkleft fix` will not touch it.
- oxlint's per-finding severity is preserved end-to-end, so no policy configuration is needed to get the error/warning/info distinction. To make all findings non-blocking, set `policy.severity: warning`, which overrides every finding's severity regardless of what oxlint reported.
- See [needs version pinning](external-check-package-contract.md#declarative-mode-fields) for the full `needs` binding schema.

## `md/link-integrity`

Purpose:

- Validates internal markdown links in changed `*.md` files anywhere in the repo.

Config keys:

- None.

Notes:

- External URLs (`http`, `https`, `mailto`, `tel`) and same-page anchors are ignored.
- Image links (`![alt](target)`) are skipped.
- Severity is `warning`.
- Runs as an embedded WASM check with `whole_repo` access so it can verify targets anywhere in the repo.

## `md/doc-structure`

Purpose:

- Flags Markdown that will render as a single wall-of-text paragraph even though it looks fine in the editor. Markdown folds consecutive single-newline lines into one paragraph, so metadata lines and long framing prose glued together with no blank line collapse into one block when rendered.
- Rule 1: a line matching `metadata_prefixes` (e.g. `Date:`, `Task:`, `Verdict:`) is flagged when it is part of a multi-line paragraph block instead of standing alone (blank-line-separated) or as a list item.
- Rule 2: the first paragraph immediately after the document's H1 is flagged when it exceeds `max_first_paragraph_chars`.

Scoping (framework keys on the check entry, not inside `config:`):

- `include` (optional array of glob strings) — this check ships with no default repo scope beyond its intrinsic `.md` gate; each consuming repo enables it for the doc trees it wants gated (e.g. `docs/investigations/**/*.md`, `docs/designs/**/*.md`).
- `exclude` (optional array of glob strings)

Config keys:

- `metadata_prefixes` (optional array of strings, default `["Date", "Task", "Verdict"]`)
- `max_first_paragraph_chars` (optional integer, default `600`)
- `severity` (optional `error|warning|info`, default `error`)

Notes:

- Only applies to files with a `.md` extension (intrinsic subject matter; further narrowed by the framework `include` / `exclude` on the check entry).
- The metadata rule ignores fenced code blocks delimited by backticks or tildes, including an unclosed fence through the end of the file. Prose before and after a fence is still checked.
- The opening-paragraph check is skipped when the block right after the H1 is not prose (a heading, list, table, blockquote, or code fence) — it only measures an actual lead-in paragraph.
- Forward-looking by design: it only evaluates changed files in the current diff, so it never flags pre-existing docs that aren't being touched.

## `file/size`

Purpose:

- Flags files exceeding a max line count. Only triggers when the file grew in the current change — pre-existing oversized files that did not grow are not flagged.

Config keys:

- `max_lines` (optional integer, default `500`)
- `exclude_files` (optional array of glob strings; `exclude_globs` is a supported alias — legacy in-`config` position, still honored)

Notes:

- Findings default to `warning`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.
- There is only one bundled check for file size. The `check: file/size` field in CHECKS config lets you create a named instance (e.g. `id: my-size-limit`) of the same underlying implementation — this is the aliasing feature, not a separate check.
- For new configuration, prefer the framework-level `exclude` key (sibling to `config:`) over `exclude_files` inside `config:`. Both are equivalent and enforced by the framework; see [Excluding files from checks](checks-config.md#excluding-files-from-checks).

## `checkleft/no-check-level-file-scoping`

Purpose:

- Guards checkleft's own check sources against re-implementing check-level file scoping in the check's config struct. Deciding "is this file a target of this check at all" is the framework's job via the check-entry `include` / `exclude` keys; a check must not ship a top-level config field that answers the same question.
- Parses each in-scope source with `syn`, resolves the type deserialized at the config doorway (`CheckInput::config` for WASM guests; `try_into` of a `&toml::Value` configure parameter for built-ins), and applies a name denylist to that struct's top-level fields only — so nested finer-axis selectors such as `rules[].include` stay legal by construction.
- Matches effective serde **config keys** (Rust ident, `rename`, `alias`, container `rename_all`), not bare identifiers alone.
- Guest surface denylist includes the framework spellings `include` / `applies_to`; built-in surface omits those two so deliberate framework-key pass-throughs (e.g. `DocStructureConfig`) remain legal by rule definition.

Config keys: none.

Source surfaces (framework `include` on the check entry):

- `tools/checkleft/checks/**/src/lib.rs` (WASM guest checks)
- `tools/checkleft/src/checks/**/*.rs` (built-in Rust checks; sibling `tests.rs` modules are skipped)

See [Configuring checks — Checks must not answer "is this file in scope" themselves](checks-config.md#checks-must-not-answer-is-this-file-in-scope-themselves).

## `change/file-count`

Purpose:

- Flags a changeset when it touches more **non-deleted** files than `max_files`.
- Complements `file/size` (per-file line limits): this check limits **how many files** a single change may touch, not how large any one file is.

Config keys:

- `max_files` (optional integer, default `50`)

Example:

```yaml
checks:
  - id: change/file-count
    config:
      max_files: 30
    policy:
      severity: error
      allow_bypass: true
```

Notes:

- Runs as an embedded WASM check (preinstalled bundle), same packaging path as `file/size`.
- Counts only non-deleted changed files (`added` / `modified` / `renamed`). Pure deletions do not inflate the count.
- Uses the same changed-file universe checkleft already builds for change detection — not a separate `git`/`gh` integration.
- Emits a single locationless finding with the actual count, configured max, a recommendation to break the work into smaller tasks/PRs, and a pointer to the legitimate bypass when the large surface is intentional.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`. Directive name: `BYPASS_CHANGE_FILE_COUNT`.
- Bypass is for rare, intentional large surfaces (coordinated renames, unsplittable generated trees). Do not raise the silent default or use bypass for convenience dumps.
- **No-op under `checkleft run --all`.** Whole-repo mode lists every tracked file as modified (no real PR-sized change), so a file-count ceiling would always fire on any real tree. Like `policy.changed_lines_only` under `--all`, this check skips when the changeset is a full-repo scan (`ChangeSet.whole_repo`). PR-scoped / base-ref runs still enforce `max_files`.

## `proto/breaking`

Purpose:

- Fails a change when a `.proto` file it modifies is not backward compatible with the same file at the change's **base revision** — the base checkleft already computes for every change-scoped check.
- Enforces the protobuf evolution rules a fleet of independently upgraded peers depends on, each reported as a finding at the line in the new file:
  - field numbers are permanent: no number reuse, and no type, cardinality (`repeated` / `optional` / implicit), name, oneof-membership or `json_name` change on an existing number;
  - a removed field or enum value must `reserved` both its number and its name, and an existing reservation is never dropped;
  - no enum value renumbering or renaming;
  - no message, enum, service or RPC removal or rename;
  - no package or syntax change;
  - no change to an existing RPC's request type, response type or streaming mode.

Config keys: none.

Example:

```yaml
checks:
  - id: proto/breaking
    scope: files-including-removed
    include:
      - "tools/boss/protocol-spoke/proto/**/*.proto"
    policy:
      severity: error
```

Notes:

- Runs as an embedded WASM check (preinstalled bundle). It parses each file in-process with `protox-parse`, a pure-Rust protobuf parser, so it needs no `protoc`, no `buf` and no network. Same-file field and RPC type references resolve in their declaration scopes to canonical names, so equivalent qualifications are compatible and nested shadowing is detected. Imported types resolve too (below); a reference that nothing covered explains is an explicit error.
- **Imported types.** A type declared in an imported file is identified by its canonical name and the file that declares it, at both revisions:
  - Repointing a field or RPC at a different type is a violation, and so is an import change that alters what an unchanged name means. The same name coming from a different declaring file is a violation too; renaming the declaring file within the change is followed.
  - **An imported file must itself be covered** by this check instance's effective configuration (enabled, with `include` / `exclude` applied, including nested `CHECKS.yaml` overrides next to the imported file). Otherwise it is not read and references into it fail. This includes `google/protobuf/*` unless those files are in scope.
  - An import path is matched under each ancestor directory of the importing file (the include root must be one of them). A path matching two files is an error, as is an imported file that does not parse or a type declared twice.
  - `import public` is followed transitively; a plain import does not re-export what it imports. Changing a file so a type it re-exported through `import public` is no longer re-exported or comes from a different declaring file is reported on the changed file (renames within the change are followed).
  - While any import is unavailable, a relative name that it could shadow is an error too. Fully qualify it (`.pkg.Type`) or bring the import into scope.
  - Imported base content is read for every declared import, whether or not the change touched the imported file. A change that touches only an imported file does not recheck the files that import it, so a new declaration (or new `import public` re-export) there that shadows a name in an unchanged importer is not detected unless the importer changes in the same change.
- **Opt-in by scope.** The check has no file filter of its own; scope it with the framework's `include` globs to the protocol directories that declare a compatibility contract. Nothing happens for `.proto` files elsewhere.
- A file that is **new** in the change passes: there is nothing for it to be compatible with. A **renamed** file is compared with the content of its old path.
- A modified file whose base-revision content is **unavailable** on a change run is an **error finding**, never a silent pass. checkleft deepens shallow checkouts to reach the merge base itself, so a missing base means the comparison could not be made and the gate says so.
- A removed definition has no line in the new file; its finding sits on the definition that used to contain it (the enclosing message, enum or service, or the `package` statement for a top-level one).
- With `scope: files-including-removed`, deletions and renames leaving the configured include scope are compared against an empty schema. Removed definitions are reported at line 1 of the old path.
- A schema check proves only that the schema grows compatibly. It does not replace tests that run an old peer against a new one.
- **No-op under `checkleft run --all`.** Whole-repo mode lists every tracked file as modified against no base revision, so there is nothing to compare; like `change/file-count`, the check returns no findings when `ChangeSet.whole_repo` is set.

## `forbidden-imports-deps`

Purpose:

- Flags line-level matches for forbidden import/dependency regex patterns.

Config keys:

- `rules` (required array)

Per-rule keys:

- `pattern` (required regex string)
- `message` (required string)
- `include` (optional array of repo-root-relative globs; `include_globs` is a supported alias) — finer-axis rule selection when rules in one instance genuinely need different path scopes. Prefer the check-entry framework `include` key when every rule shares one scope.
- `exclude_files` (optional array of globs; `exclude_globs` is a supported alias) — per-rule negative selection. Matches config-dir-relative paths (via `strip_prefix` of the CHECKS file directory); this coordinate is intentional-or-legacy and is not the framework `exclude` key.
- `severity` (optional `error|warning|info`)
- `remediation` (optional string)

Top-level defaults:

- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

## `forbidden-paths`

Purpose:

- Flags changed file paths matching rule-scoped forbidden globs.

Config keys:

- `rules` (required array)
- `exclude_globs` (optional array of glob strings)
- `severity` (optional `error|warning|info`, default `error`)
- `remediation` (optional string)

Per-rule keys:

- `remediation` (required string)
- `when` (required array of `added|modified|deleted|renamed`)
- `patterns` (required array of glob strings)

Notes:

- Rules match repository-relative paths, so filename policies can use patterns like `**/*.swp` or `**/package-lock.json`.
- Findings default to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass`.

## `file/ifchange`

Purpose:

- Enforces `LINT.IfChange` / `LINT.ThenChange` contracts so linked files or linked blocks change together.
- Requires companion changes when a glob-matched surface changes (policy-declared couplings).

**1. In-source markers** (code-declared):

```text
LINT.IfChange
LINT.IfChange(label)
LINT.ThenChange(path)
LINT.ThenChange(path:label)
LINT.ThenChange(fileA, fileB)
LINT.ThenChange(fileA:region, fileB)
```

- Directives should live on their own lines inside normal source comments
  (`//`, `#`, `--`, `;`, `/* */`, `* `, `<!-- -->`).
- `ThenChange(path)` requires any change to the linked file.
- `ThenChange(path:label)` requires a touched `LINT.IfChange(label)` block in the
  linked file.
- `ThenChange(fileA, fileB)` — comma-separated list of targets; every listed target
  must be changed. Targets can be file paths or `path:label` block references and can
  be mixed freely (e.g. `ThenChange(schema.rs, docs/api.md:endpoints)`).
- When a multi-target `ThenChange` is violated, a separate finding is emitted for each
  unmet target, naming only that specific target, so each finding is independently
  actionable.
- Enforced even when a marked region is deleted or its markers are removed (via
  base-revision content).

**2. Config globs** (policy-declared):

```yaml
- id: api-surface-docs # local policy label (drives findings/bypass/severity)
  check: file/ifchange
  config:
    trigger_globs: ["backend/blob/src/v3/**"]
    required_globs: ["docs/backend.md", "docs/product-specs/**"]
    message: "Potential backend API surface change without docs update."
    remediation: "Update docs/backend.md or a relevant product spec in this PR."
```

If any changed (non-deleted) file matches `trigger_globs` but no changed file matches
`required_globs`, every trigger file is flagged. For multiple couplings in one instance,
use a `couplings` array, each entry carrying its own
`trigger_globs` / `required_globs` / `message` / `remediation`.

Config keys:

- `trigger_globs` (optional, array of glob strings) — flat single-coupling trigger set.
- `required_globs` (optional, array of glob strings) — required when `trigger_globs` is set.
- `message` (optional string)
- `remediation` (optional string)
- `couplings` (optional array of `{ trigger_globs, required_globs, message?, remediation? }`)

Notes:

- Severity defaults to `error`. Override per instance with `[checks.policy].severity`.
- Enable bypass per instance with `[checks.policy].allow_bypass` (see
  [Bypass mechanism](bypass.md)).
- The in-source marker scan (part 1 above) runs unconditionally over every
  changed file whenever `file/ifchange` has _any_ enabled instance in
  `CHECKS.yaml` — it ignores that instance's `trigger_globs` / `required_globs`
  / `couplings` config entirely. "No instance config block" means "always
  active", not "no `CHECKS.yaml` entry": checkleft has no default check set
  (config resolution starts empty and only `CHECKS.yaml`-listed checks run —
  see `base_resolution()` / `apply_local_config()` in
  `tools/checkleft/src/config.rs`), so marker enforcement is entirely
  contingent on some `file/ifchange` instance being enabled. Consequences:
  a bare `- id: file/ifchange` instance is the durable way to guarantee marker
  enforcement independent of any glob-coupling instance; if marker scanning
  instead piggybacks on a glob-coupling instance, deleting that instance
  silently disables marker scanning too, and marker violations report under
  that instance's id (inheriting its `allow_bypass` setting). "checkleft run:
  no findings" only proves marker enforcement happened if an instance is
  actually enabled.

## `rust-test-rule-coverage`

Purpose:

- Requires new Rust test files to be in packages with a Bazel `rust_test(...)` rule.

Config keys:

- None.

Severity:

- `error` by default; can be overridden per instance with `[checks.policy].severity`.

## `todo-expiry`

Purpose:

- Requires `TODO`/`FIXME` comments to include owner and date metadata.

Config keys:

- `required_pattern` (optional regex string)
- `severity` (optional `error|warning|info`, default `warning`)
- `remediation` (optional string)

Default accepted format:

```text
TODO(@owner,YYYY-MM-DD): ...
FIXME(@owner,YYYY-MM-DD): ...
```

## `typo`

Purpose:

- Flags configured terminology typos in changed files.

Config keys:

- `rules` (required array)

Per-rule keys:

- `typo` (required string)
- `canonical` (required string)
- `kind` (optional `word|substring`, default `word`)
- `guidance` (optional string)

Severity:

- `error`.

## `workflow-action-version`

Purpose:

- Enforces configured `uses:` action version pins in GitHub workflow files.

Config keys:

- `rules` (required array of `{ action, version }`)
- `severity` (optional `error|warning|info`, default `error`)
- `remediation` (optional string)

## `workflow-run-patterns`

Purpose:

- Flags GitHub workflow `run:` scripts that match configured regex rule patterns.

Config keys:

- `rules` (required array)

Per-rule keys:

- `pattern` (required regex string)
- `message` (required string)
- `must_include` (optional array of string tokens)
- `severity` (optional `error|warning|info`)
- `remediation` (optional string)

Top-level defaults:

- `severity` (optional default for rules, default `error`)
- `remediation` (optional default for rules)

## `workflow-shell-strict`

Purpose:

- Requires multi-line workflow `run:` scripts to begin with `set -euo pipefail`.

Config keys:

- None.

Severity:

- `error`.
