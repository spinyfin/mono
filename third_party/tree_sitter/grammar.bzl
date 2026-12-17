"""Bazel macros and rules for building pinned tree-sitter grammars and embedding resources."""

load("@build_bazel_rules_swift//swift:swift_interop_hint.bzl", "swift_interop_hint")
load("@rules_cc//cc:cc_library.bzl", "cc_library")

_DEFAULT_VISIBILITY = [
    "@@//third_party/tree_sitter:__pkg__",
]

def tree_sitter_grammar(
        name,
        module_name,
        header,
        src_dir = "src",
        has_scanner = True,
        extra_hdrs = [],
        textual_hdrs = [],
        queries = ["queries/highlights.scm"],
        export_license = True):
    """Declares a C tree-sitter grammar library with Swift interop and exported queries.

    Intended to be called from external grammar repositories defined via `http_archive`.

    Args:
        name: Target name for the grammar `cc_library`.
        module_name: Clang/Swift module name exposed via `swift_interop_hint`.
        header: Public C header declaring the `tree_sitter_<lang>` entry point.
        src_dir: Directory containing generated `parser.c`, optional `scanner.c`, and `tree_sitter/*.h`.
        has_scanner: Whether `src_dir/scanner.c` exists and should be compiled.
        extra_hdrs: Additional private headers required to compile the scanner or parser.
        textual_hdrs: Source files `#include`d directly by C sources (for example YAML schema tables).
        queries: Query files exported from the grammar archive.
        export_license: Whether to export the repository's root `LICENSE` file.
    """
    interop_name = name + "_swift_interop"
    swift_interop_hint(
        name = interop_name,
        module_name = module_name,
    )

    c_srcs = [src_dir + "/parser.c"]
    if has_scanner:
        c_srcs.append(src_dir + "/scanner.c")

    # Tree-sitter generated parsers include `"tree_sitter/parser.h"` (and
    # `"tree_sitter/alloc.h"`, `"tree_sitter/array.h"`) from their own `src/`
    # directory. Keep those private in `srcs` so only the grammar's entry-point
    # header is exposed in the generated Clang module map.
    private_hdrs = native.glob([
        src_dir + "/tree_sitter/*.h",
    ]) + extra_hdrs

    cc_library(
        name = name,
        srcs = c_srcs + private_hdrs,
        hdrs = [header],
        aspect_hints = [":" + interop_name],
        copts = [
            "-std=c11",
            "-fPIC",
            # Upstream generated parsers and scanners can trigger harmless
            # warnings under strict host defaults; keep third-party C builds quiet.
            "-Wno-unused-but-set-variable",
            "-Wno-unused-parameter",
            "-Wno-unused-variable",
            "-Wno-sign-compare",
        ],
        includes = [src_dir],
        linkstatic = True,
        textual_hdrs = textual_hdrs,
        visibility = _DEFAULT_VISIBILITY,
    )

    exported = list(queries)
    if export_license:
        exported.append("LICENSE")
    if exported:
        native.exports_files(exported, visibility = _DEFAULT_VISIBILITY)

def _tree_sitter_embedded_swift_impl(ctx):
    out = ctx.outputs.out
    args = ctx.actions.args()
    args.add("--output", out.path)

    query_file_by_label = {}
    inputs = []
    for lbl, target in zip(ctx.attr.query_file_labels, ctx.attr.query_files):
        files = target.files.to_list()
        query_file_by_label[lbl] = files
        inputs.extend(files)

    for key in sorted(ctx.attr.queries.keys()):
        paths = []
        for lbl in ctx.attr.queries[key]:
            for f in query_file_by_label[lbl]:
                paths.append(f.path)
        args.add("--query", key + "=" + ",".join(paths))

    for comp, target in zip(ctx.attr.license_keys, ctx.attr.license_files):
        files = target.files.to_list()
        if len(files) != 1:
            fail("License entry %r must resolve to exactly one file, got %d" % (comp, len(files)))
        inputs.append(files[0])
        args.add("--license", comp + "=" + files[0].path)

    ctx.actions.run(
        executable = ctx.executable._generator,
        arguments = [args],
        inputs = inputs,
        outputs = [out],
        mnemonic = "TreeSitterEmbedSwift",
        progress_message = "Generating embedded tree-sitter Swift resources %{output}",
    )
    return [DefaultInfo(files = depset([out]))]

_tree_sitter_embedded_swift = rule(
    implementation = _tree_sitter_embedded_swift_impl,
    attrs = {
        "queries": attr.string_list_dict(mandatory = True),
        "query_file_labels": attr.string_list(mandatory = True),
        "query_files": attr.label_list(allow_files = True, mandatory = True),
        "license_keys": attr.string_list(mandatory = True),
        "license_files": attr.label_list(allow_files = True, mandatory = True),
        "out": attr.output(mandatory = True),
        "_generator": attr.label(
            default = Label("//third_party/tree_sitter:embed_swift"),
            executable = True,
            cfg = "exec",
        ),
    },
    doc = "Generates a Swift source file embedding tree-sitter queries and upstream licences.",
)

def tree_sitter_embedded_swift(name, out, queries, licenses, visibility = None):
    """Generates a Swift source file embedding tree-sitter queries and upstream licences.

    Args:
        name: Target name.
        out: Output Swift filename.
        queries: Dict mapping Swift constant name to an ordered list of `.scm` labels to concatenate.
        licenses: Dict mapping component name to its upstream licence file label.
        visibility: Optional Bazel visibility list.
    """
    unique_query_labels = []
    seen = {}
    for key in sorted(queries.keys()):
        for lbl in queries[key]:
            if lbl not in seen:
                seen[lbl] = True
                unique_query_labels.append(lbl)

    license_keys = sorted(licenses.keys())
    license_files = [licenses[k] for k in license_keys]

    _tree_sitter_embedded_swift(
        name = name,
        out = out,
        queries = queries,
        query_file_labels = unique_query_labels,
        query_files = unique_query_labels,
        license_keys = license_keys,
        license_files = license_files,
        visibility = visibility,
    )
