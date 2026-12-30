"""Keep the required GitHub check in sync with all jobs in the PR workflow."""

import json
import unittest
from pathlib import Path

import yaml

GITHUB = Path(__file__).resolve().parents[1] / ".github"


class MergeGateTests(unittest.TestCase):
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
