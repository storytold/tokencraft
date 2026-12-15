"""Exercise the production release gate with synthetic GitHub responses."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest


GATE = Path(__file__).resolve().parents[1] / ".github/scripts/check-cloudflare-release-gates.sh"
WORKFLOW = GATE.parents[1] / "workflows/cloudflare-production.yml"
REPOSITORY = "storytold/tokencraft"
REVISION = "a" * 40
ACCOUNT = "b" * 32
IMAGE = f"registry.cloudflare.com/{ACCOUNT}/tokencraft-gateway@sha256:" + "c" * 64


def run(event="push", *, conclusion="success", day=1, **overrides):
    return {
        "id": day,
        "run_attempt": 1,
        "created_at": f"2026-12-{day:02d}T00:00:00Z",
        "head_sha": REVISION,
        "head_branch": "main",
        "head_repository": {"full_name": REPOSITORY},
        "event": event,
        "status": "completed",
        "conclusion": conclusion,
        **overrides,
    }


class CloudflareReleaseGates(unittest.TestCase):
    def evaluate(self, event, *observations):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "observations.json").write_text(json.dumps(observations))
            stub = root / "stub"
            stub.write_text(f"#!{sys.executable}\n" + """\
import json
import os
from pathlib import Path
import sys

root = Path(os.environ['FIXTURE_ROOT'])
counter = root / 'checks'
index = int(counter.read_text()) if counter.exists() else 0
observations = json.loads((root / 'observations.json').read_text())
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
revision = os.environ['RELEASE_REVISION']
repo = os.environ['GITHUB_REPOSITORY']
if tool == 'sleep':
    assert args == ['60'] and index + 1 < len(observations), 'unexpected wait'
    counter.write_text(str(index + 1))
elif tool == 'git':
    assert args == ['ls-remote', '--exit-code', f'https://github.com/{repo}.git', 'refs/heads/main']
    print(observations[index].get('main', revision), 'refs/heads/main')
else:
    prefix = f'repos/{repo}/actions/workflows/'
    assert args[:3] == ['api', '--method', 'GET'] and args[3].startswith(prefix)
    workflow, suffix = args[3].removeprefix(prefix).split('/')
    assert suffix == 'runs' and args[4::2] == ['-f'] * 4
    filters = dict(item.split('=', 1) for item in args[5::2])
    event = filters.pop('event')
    assert filters == {'branch': 'main', 'head_sha': revision, 'per_page': '1'}
    run = observations[index][f'{workflow}/{event}']
    print(json.dumps({'workflow_runs': [run] if run else []}))
""")
            stub.chmod(0o700)
            for name in ("gh", "git", "sleep"):
                (root / name).symlink_to(stub)
            output = root / "output"
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", FIXTURE_ROOT=directory,
                       GITHUB_EVENT_NAME=event, GITHUB_REPOSITORY=REPOSITORY,
                       GITHUB_OUTPUT=str(output), RELEASE_REVISION=REVISION)
            result = subprocess.run(["bash", GATE], env=env, capture_output=True, text=True, timeout=8)
            return result, output.read_text() if output.exists() else ""

    def test_automatic_release_uses_the_triggering_container_run_and_requires_both_other_push_checks(self):
        result, gate = self.evaluate("workflow_run", {"ci.yml/push": run(), "release-cutover.yml/push": run()})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gate, "current=true\n")

    def test_manual_release_uses_newer_cutover_and_container_dispatch_runs(self):
        result, gate = self.evaluate("workflow_dispatch", {
            "ci.yml/push": run(),
            "release-cutover.yml/push": run(conclusion="failure"),
            "release-cutover.yml/workflow_dispatch": run("workflow_dispatch", day=2),
            "container-smoke.yml/push": None,
            "container-smoke.yml/workflow_dispatch": run("workflow_dispatch", day=2, run_attempt=3),
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gate, "container_run_id=2\ncontainer_run_attempt=3\ncurrent=true\n")

    def test_manual_release_requires_positive_container_run_and_attempt_ids(self):
        for metadata in ({"id": "2"}, {"run_attempt": 0}, {"run_attempt": None}):
            with self.subTest(metadata=metadata):
                result, gate = self.evaluate("workflow_dispatch", {
                    "ci.yml/push": run(), "release-cutover.yml/push": run(), "release-cutover.yml/workflow_dispatch": None,
                    "container-smoke.yml/push": run(**metadata), "container-smoke.yml/workflow_dispatch": None,
                })
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Missing verified container run identity", result.stderr)
                self.assertEqual(gate, "")

    def test_package_build_requires_the_verified_image_before_building_or_using_wrangler(self):
        workflow = WORKFLOW.read_text().split("      - name: Build and validate the production package\n", 1)[1]
        build = textwrap.dedent(workflow.split("        run: |\n", 1)[1].split("      - name:", 1)[0])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            release = root / "gateway-release"
            release.mkdir()
            (release / "published-gateway.json").write_text(json.dumps({"image": IMAGE, "source_revision": REVISION}))
            npm = root / "npm"
            npm.write_text("#!/bin/sh\nprintf 'reached frontend install\\n'\nexit 42\n")
            npm.chmod(0o700)
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", RUNNER_TEMP=directory,
                       CLOUDFLARE_ACCOUNT_ID=ACCOUNT, NEEDS_IMAGE="true", RELEASE_REVISION=REVISION,
                       TOKENCRAFT_GATEWAY_SOURCE_REVISION=REVISION)

            def build_image(image):
                return subprocess.run(["bash", "-c", build], env=dict(env, GATEWAY_IMAGE=image),
                                      cwd=WORKFLOW.parents[2], capture_output=True, text=True, timeout=10)

            rejected = build_image(IMAGE[:-1] + "d")
            self.assertEqual(rejected.returncode, 1)
            self.assertIn("differs from the image published by Container smoke", rejected.stderr)
            self.assertNotIn("reached frontend install", rejected.stdout)
            for image in (IMAGE, ""):
                verified = build_image(image)
                self.assertEqual(verified.returncode, 42, verified.stderr)
                self.assertIn("reached frontend install", verified.stdout)

    def test_manual_release_stops_when_ci_or_the_latest_container_check_fails(self):
        failed, gate = self.evaluate("workflow_dispatch", {"ci.yml/push": run(conclusion="failure")})
        self.assertEqual(failed.returncode, 1)
        self.assertIn("ci.yml concluded failure", failed.stdout)
        self.assertEqual(gate, "")

        failed, gate = self.evaluate("workflow_dispatch", {
            "ci.yml/push": run(), "release-cutover.yml/push": run(), "release-cutover.yml/workflow_dispatch": None,
            "container-smoke.yml/push": run(),
            "container-smoke.yml/workflow_dispatch": run("workflow_dispatch", day=2, conclusion="failure"),
        })
        self.assertEqual(failed.returncode, 1)
        self.assertIn("container-smoke.yml concluded failure", failed.stdout)
        self.assertEqual(gate, "")

    def test_waits_for_pending_evidence_and_checks_that_main_stays_current(self):
        pending = {"ci.yml/push": run(status="in_progress", conclusion=None), "release-cutover.yml/push": None}
        result, gate = self.evaluate("workflow_run", pending, {"ci.yml/push": run(), "release-cutover.yml/push": run()})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gate, "current=true\n")

        newer, gate = self.evaluate("workflow_run", pending, {"main": "b" * 40})
        self.assertEqual(newer.returncode, 0, newer.stderr)
        self.assertIn("A newer commit is already on main", newer.stdout)
        self.assertEqual(gate, "")

    def test_rejects_workflow_results_for_other_revisions_events_branches_or_repositories(self):
        for wrong_run in (run(head_sha="b" * 40), run("pull_request"), run(head_branch="topic"),
                          run(head_repository={"full_name": "fork/tokencraft"})):
            with self.subTest(wrong_run=wrong_run):
                result, gate = self.evaluate("workflow_dispatch", {"ci.yml/push": wrong_run})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Unexpected release check run", result.stderr)
                self.assertEqual(gate, "")


if __name__ == "__main__":
    unittest.main()
