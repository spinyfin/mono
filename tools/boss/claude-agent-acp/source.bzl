"""Hermetic ACP source and npm lockfile extraction shared by both adapters."""

def download_source(ctx, url, sha256, strip_prefix, patches, typecheck_packages, package_filter, test_dir):
    """Fetch patched source and the selected locked packages without install scripts.

    Args:
        ctx: Repository context with a build_file attribute.
        url: Upstream source archive URL.
        sha256: Source archive digest.
        strip_prefix: Source archive root.
        patches: Ordered patch labels.
        typecheck_packages: Development packages needed by the typecheck target.
        package_filter: Predicate receiving path, package and typecheck selection.
        test_dir: Upstream test directory excluded from production typechecking.
    """
    ctx.download_and_extract(url = url, sha256 = sha256, stripPrefix = strip_prefix, type = "tar.gz")
    for patch in patches:
        ctx.patch(patch, strip = 1)
    lock = json.decode(ctx.read("package-lock.json"))
    for path, package in lock["packages"].items():
        if not path or not package_filter(path, package, path in typecheck_packages):
            continue

        # Keep nested node_modules paths and require the lock's URL and integrity.
        ctx.download_and_extract(
            url = package["resolved"],
            integrity = package["integrity"],
            output = path,
            stripPrefix = path.rsplit("/", 1)[-1] if path.startswith("node_modules/@types/") else "package",
        )
    ctx.file("tsconfig.boss.json", json.encode({
        "extends": "./tsconfig.json",
        "exclude": ["node_modules", "dist", test_dir, "src/**/*.test.ts"],
    }))
    ctx.file("BUILD.bazel", ctx.read(ctx.attr.build_file))
