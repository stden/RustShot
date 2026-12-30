"""Keep the required GitHub check in sync with all jobs in the PR workflow."""

import json
import unittest
from pathlib import Path

import yaml

GITHUB = Path(__file__).resolve().parents[1] / ".github"


class MergeGateTests(unittest.TestCase):
    def test_pr_mutations_use_the_base_diff_and_full_runs_are_separate(self) -> None:
        ci = yaml.safe_load((GITHUB / "workflows/ci.yml").read_text(encoding="utf-8"))
        check = ci["jobs"]["mutants"]
        self.assertIn("mutants", ci["jobs"]["all-checks-passed"]["needs"])
        self.assertEqual(check["uses"], "./.github/workflows/mutations.yml")
        self.assertEqual(check["if"], "github.event_name == 'pull_request'")
        workflow = yaml.safe_load((GITHUB / "workflows/mutations.yml").read_text(encoding="utf-8"))
        triggers = workflow["on"]
        self.assertIn("workflow_call", triggers)
        self.assertIn("workflow_dispatch", triggers)
        self.assertEqual(triggers["push"]["branches"], ["main"])
        job = workflow["jobs"]["mutations"]
        self.assertFalse(job.get("continue-on-error"))
        self.assertFalse(job["strategy"]["fail-fast"])
        self.assertEqual(job["strategy"]["matrix"]["shard"], list(range(8)))
        self.assertIn({"shard": "windows"}, job["strategy"]["matrix"]["include"])
        self.assertIn("windows-latest", job["runs-on"])
        self.assertIn("capture_window_hwnd", job["env"]["WINDOWS_MUTANTS"])
        steps = job["steps"]
        self.assertEqual(steps[0]["with"]["fetch-depth"], 0)
        run = next(s for s in steps if "cargo mutants " in s.get("run", ""))
        self.assertEqual(run["env"]["BASE_SHA"], "${{ github.event.pull_request.base.sha }}")
        self.assertIn('if [[ "$GITHUB_EVENT_NAME" == pull_request ]]', run["run"])
        self.assertIn('git diff --no-color "$BASE_SHA" HEAD', run["run"])
        self.assertIn('--in-diff "$RUNNER_TEMP/changes.diff"', run["run"])
        self.assertIn('--shard "$SHARD/8"', run["run"])
        self.assertIn('--re "$WINDOWS_MUTANTS"', run["run"])
        self.assertIn('--exclude-re "$WINDOWS_MUTANTS"', run["run"])
        self.assertFalse(run.get("continue-on-error"))

    def test_gate_requires_every_job(self) -> None:
        workflow = yaml.safe_load((GITHUB / "workflows/ci.yml").read_text(encoding="utf-8"))
        jobs = workflow["jobs"]
        gate = jobs.pop("all-checks-passed")
        self.assertCountEqual(gate["needs"], jobs.keys())
        self.assertEqual(gate["if"], "always() && github.event_name == 'pull_request'")
        for job in jobs.values():
            self.assertFalse(job.get("continue-on-error"))

    def test_required_check_name_matches_workflow(self) -> None:
        workflow = yaml.safe_load((GITHUB / "workflows/ci.yml").read_text(encoding="utf-8"))
        ruleset = json.loads((GITHUB / "main-ruleset.json").read_text(encoding="utf-8"))
        rules = {rule["type"]: rule for rule in ruleset["rules"]}
        checks = rules["required_status_checks"]["parameters"]
        self.assertTrue(checks["strict_required_status_checks_policy"])
        self.assertIn(
            workflow["jobs"]["all-checks-passed"]["name"],
            [check["context"] for check in checks["required_status_checks"]],
        )


if __name__ == "__main__":
    unittest.main()
