"""Collect a reproducible, bounded sample of merged three-line-context hunks."""

import argparse
import difflib
import json
import pathlib
import re
import subprocess


def make_patch(old, new, path):
    return "".join(difflib.unified_diff(
        old.splitlines(keepends=True), new.splitlines(keepends=True),
        fromfile="a/" + path, tofile="b/" + path, n=3,
    ))


def collect(root, revision):
    def jj(*args):
        return subprocess.run(
            ["jj", "-R", str(root), *args], check=True, capture_output=True, text=True
        ).stdout

    corpus = []
    for language, extension in [("rust", "rs"), ("swift", "swift"), ("python", "py"), ("starlark", "bzl")]:
        revisions = jj(
            "log", "-r", f'ancestors({revision}, 400) & files(glob:"**/*.{extension}")',
            "--no-graph", "-T", 'commit_id ++ " " ++ description.first_line() ++ "\\n"',
        ).splitlines()
        count = 0
        for entry in revisions:
            sha, title = entry.split(" ", 1)
            pr = re.search(r"\(#(\d+)\)$", title)
            if not pr:
                continue
            paths = jj("diff", "-r", sha, "--name-only").splitlines()
            for path in paths:
                if not path.endswith("." + extension):
                    continue
                try:
                    old = jj("file", "show", "-r", sha + "-", str(root / path))
                    new = jj("file", "show", "-r", sha, str(root / path))
                except subprocess.CalledProcessError:
                    continue  # Added/deleted files have no hidden context.
                patch = make_patch(old, new, path)
                hunks = re.findall(r"^@@ .* @@", patch, re.MULTILINE)
                chosen = list(range(min(len(hunks), 3, 8 - count)))
                if not chosen or not old.endswith("\n") or not new.endswith("\n"):
                    continue
                corpus.append(dict(language=language, commit=sha, pr=int(pr[1]), path=path,
                                   old=old, new=new, patch=patch, hunks=chosen))
                count += len(chosen)
                if count == 8:
                    break
            if count == 8:
                break
        if count != 8:
            raise RuntimeError(f"Only found {count} usable {language} hunks")
    return corpus


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--benchmark-dir", type=pathlib.Path)
    args = parser.parse_args()
    corpus = collect(args.root.resolve(), args.revision)
    args.output.write_text(json.dumps(corpus))
    if args.benchmark_dir:
        patches = []
        for index, sample in enumerate(corpus):
            path = f"{index}/" + sample["path"]
            base = args.benchmark_dir / "base" / path
            base.parent.mkdir(parents=True, exist_ok=True)
            base.write_text(sample["old"])
            patches.append(make_patch(sample["old"], sample["new"], path))
        (args.benchmark_dir / "benchmark.patch").write_text("".join(patches))
    print(f"Collected {sum(len(item['hunks']) for item in corpus)} hunks in {len(corpus)} files")


if __name__ == "__main__":
    main()
