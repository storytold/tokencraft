"""Select a release baseline with the candidate's exact migration ledger prefix."""

import argparse
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys


MIGRATIONS = "crates/db/migrations"
DECLARATION = re.compile(
    r"^[ \t]*INSERT\s+INTO\s+(?:public\.)?gateway_schema_compatibility\s*"
    r"\(\s*migration_version\s*,\s*oldest_gateway_schema\s*\)\s*"
    r"VALUES\s*\(\s*(\d+)\s*,\s*(\d+)\s*\)\s*;",
    re.IGNORECASE | re.MULTILINE,
)


@dataclass(frozen=True)
class Migration:
    path: str
    blob: str


# Only the retired pre-launch ledger can take the fresh-install path in CI.
RETIRED_INITIAL = Migration(f"{MIGRATIONS}/0001_initial_schema.sql", "d7accea1d47f5fa604ec98159e3da7cdefefc8c3")


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


def migrations(repo, revision):
    versions = {}
    for row in git(repo, "ls-tree", "-r", revision, "--", MIGRATIONS).splitlines():
        attributes, path = row.split("\t", 1)
        name = PurePosixPath(path).name
        if name.endswith(".sql") and not name.endswith(".down.sql"):
            version = int(name.split("_", 1)[0])
            if version in versions:
                raise ValueError(f"{revision} contains more than one migration for schema {version}")
            versions[version] = Migration(path, attributes.split()[-1])
    return versions


def expected_overlap(repo, revision, pending, baseline):
    compatible = True
    for version, migration in pending.items():
        path = migration.path
        declarations = DECLARATION.findall(git(repo, "show", f"{revision}:{path}"))
        if not declarations:
            compatible = False
            continue
        if len(declarations) != 1:
            raise ValueError(f"{path} must have at most one compatibility declaration")
        declared_version, oldest = map(int, declarations[0])
        if declared_version != version or not 1 <= oldest <= version:
            raise ValueError(f"{path} has an invalid schema compatibility declaration")
        compatible = compatible and oldest <= baseline
    return compatible


def ledger_prefix(candidate, schema):
    return {version: migration for version, migration in candidate.items() if version <= schema}


def select(repo, *, deepen=False, published_revision=None, allow_prelaunch_reset=False):
    revision = git(repo, "rev-parse", "HEAD")
    candidate = migrations(repo, revision)
    if not candidate:
        raise ValueError("The candidate has no database migrations")
    latest = max(candidate)
    initial_only = set(candidate) == {1} and candidate[1].path == f"{MIGRATIONS}/0001_tokencraft.sql"
    if initial_only and not published_revision:
        return revision, 1, True
    if published_revision:
        if not re.fullmatch(r"[0-9a-f]{40}", published_revision):
            raise ValueError("The published revision must be a full Git commit SHA")
        available = subprocess.run(
            ["git", "cat-file", "-e", published_revision + "^{commit}"], cwd=repo, capture_output=True,
        ).returncode == 0
        if not available and deepen:
            git(repo, "fetch", "--no-tags", "--filter=blob:none", "--depth=1", "origin", published_revision)
        published = migrations(repo, published_revision)
        if initial_only and allow_prelaunch_reset and published.get(1) == RETIRED_INITIAL:
            print("The pre-launch ledger requires a fresh database. Rehearsing schema 1 on an empty cluster.",
                  file=sys.stderr)
            return revision, 1, True
        schema = max(published, default=0)
        if schema == 0 or published != ledger_prefix(candidate, schema):
            raise ValueError("The published revision must contain a byte-identical prefix of the candidate migrations")
        pending = {v: p for v, p in candidate.items() if v > schema}
        return published_revision, schema, expected_overlap(repo, revision, pending, schema)

    while True:
        introduced = git(repo, "log", "--first-parent", "--diff-merges=first-parent", "--diff-filter=A", "--no-renames", "--no-patch",
                         "-1", "--format=%H", revision, "--", candidate[latest].path)
        if introduced:
            parents = git(repo, "show", "-s", "--format=%P", introduced).split()
            # In an integration merge, unpublished migrations on the first parent
            # can collide with the published ledger carried by another parent.
            for baseline_revision in parents:
                baseline = migrations(repo, baseline_revision)
                schema = max(baseline, default=0)
                if 0 < schema < latest and baseline == ledger_prefix(candidate, schema):
                    pending = {v: p for v, p in candidate.items() if v > schema}
                    return baseline_revision, schema, expected_overlap(repo, revision, pending, schema)
            if parents:
                raise ValueError("A parent revision must contain a byte-identical prefix of the candidate migrations")
        if not deepen or git(repo, "rev-parse", "--is-shallow-repository") != "true":
            raise ValueError("Could not find the first parent of the latest migration's introduction")
        previous_boundary = git(repo, "rev-parse", "--git-path", "shallow")
        boundary = repo / previous_boundary
        before = boundary.read_bytes()
        # Pull the next slice of commit history for this exact candidate, without tags or bulk blobs.
        git(repo, "fetch",
            "--deepen=32", "--no-tags", "--filter=blob:none", "origin", revision)
        if boundary.is_file() and boundary.read_bytes() == before:
            raise ValueError("Fetching history did not reveal an earlier first parent")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deepen", action="store_true", help="Fetch more of the candidate's history when needed")
    parser.add_argument("--published-revision", help="Full SHA of the destination branch before the candidate")
    parser.add_argument("--allow-prelaunch-reset", action="store_true",
                        help="Rehearse a fresh installation for the pre-launch baseline replacement")
    args = parser.parse_args()
    try:
        revision, schema, overlap = select(Path.cwd(), deepen=args.deepen, published_revision=args.published_revision,
                                           allow_prelaunch_reset=args.allow_prelaunch_reset)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    print(f"revision={revision}\nschema={schema}\noverlap={str(overlap).lower()}")


if __name__ == "__main__":
    main()
