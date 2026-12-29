"""Create a disposable scale-cell build context from committed Git objects."""
from __future__ import annotations

import argparse
import fnmatch
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
EXTRA = {
    "deploy/cloudflare/" + name for name in (
        "gateway-replicas.mjs", "gateway-replicas.test.mjs", "production-worker.mjs",
        "provider-job-state.mjs", "provider-job-state.test.mjs",
    )
}
PRIVATE = {"Dockerfile"} | {
    ".private-scale/scale-" + role + ".mjs"
    for role in ("entrypoint", "fixture", "profile", "runtime")
}


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args], cwd=ROOT)


def stage(target: Path, revision: str) -> None:
    tree = {}
    for item in git("ls-tree", "-r", "-z", revision).split(b"\0"):
        if item:
            meta, name = item.split(b"\t", 1)
            mode, kind, oid = meta.decode().split()
            if kind == "blob" and mode in ("100644", "100755"):
                tree[name.decode()] = (mode, oid)

    # This repository uses an initial deny-all followed by positive allowlist
    # entries. Never copy a local checkout, build cache or untracked file.
    rules = git("show", revision + ":.dockerignore").decode().splitlines()
    names = set()
    for pattern in rules:
        if pattern.startswith("!"):
            if pattern in ("!**", "!*"):
                raise ValueError("A private context requires an explicit allowlist")
            names.update(fnmatch.filter(tree, pattern[1:]))
        elif pattern and not pattern.startswith("#"):
            names.difference_update(fnmatch.filter(names, pattern))
    files = {n: tree[n] for n in names | EXTRA}
    files.update({n: tree["scripts/private-cell/" + n] for n in PRIVATE})
    if target.exists() or target.is_symlink():
        raise FileExistsError(target)
    with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
        context = Path(tmp) / "context"
        context.mkdir(mode=0o700)
        with subprocess.Popen(["git", "cat-file", "--batch"], cwd=ROOT,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as reader:
            for name, (mode, oid) in sorted(files.items()):
                path = Path(name)
                if (path.is_absolute() or ".." in path.parts or
                        set(path.parts) & {".git", "target", "node_modules", "__pycache__"} or
                        path.name.startswith((".env", ".tokencraft")) or
                        path.suffix.lower() in (".pem", ".key", ".p12", ".pfx")):
                    raise ValueError("Unexpected private build input")
                reader.stdin.write((oid + "\n").encode())
                reader.stdin.flush()
                actual, kind, size = reader.stdout.readline().split()
                content = reader.stdout.read(int(size))
                if (actual.decode() != oid or kind != b"blob" or
                        len(content) != int(size) or reader.stdout.read(1) != b"\n"):
                    raise RuntimeError("Incomplete source object")
                dest = context / path
                dest.parent.mkdir(parents=True, exist_ok=True)
                with dest.open("xb") as f:
                    f.write(content)
                dest.chmod(int(mode, 8) & 0o755)
            reader.stdin.close()
            if reader.wait():
                raise RuntimeError("Git object reader failed")
        context.rename(target)
    print(revision)


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", type=Path)
    parser.add_argument("--revision", default="HEAD")
    args = parser.parse_args()
    commit = git("rev-parse", "--verify", "--end-of-options", args.revision + "^{commit}")
    stage(args.target.absolute(), commit.decode().strip())
