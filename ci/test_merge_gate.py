"""Keep the required GitHub check in sync with all jobs in the PR workflow."""

import json
import re
import unittest
from pathlib import Path

import yaml

GITHUB = Path(__file__).resolve().parents[1] / ".github"
SRC = GITHUB.parent / "src"
WINDOWS_ONLY_MODULE = re.compile(r"#\[cfg\(windows\)\]\s*mod (\w+);")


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

    def test_linux_mutation_shards_exclude_windows_only_modules_by_file(self) -> None:
        # cargo-mutants 27.1.0 applies no name regex to "delete field" mutants,
        # so --exclude-re alone leaks them from cfg(windows) modules into Linux shards.
        modules = [
            name
            for root in ("main.rs", "lib.rs")
            for name in WINDOWS_ONLY_MODULE.findall((SRC / root).read_text(encoding="utf-8"))
        ]
        self.assertIn("settings_dialog", modules)
        workflow = yaml.safe_load((GITHUB / "workflows/mutations.yml").read_text(encoding="utf-8"))
        run = next(s for s in workflow["jobs"]["mutations"]["steps"] if "cargo mutants " in s.get("run", ""))
        windows, linux = run["run"].split('if [[ "$RUNNER_OS" == Windows ]]; then', 1)[1].split("else", 1)
        for module in modules:
            self.assertIn(f"--exclude src/{module}.rs", linux)
            self.assertNotIn(f"src/{module}.rs", windows)

    def test_mutation_shards_route_windows_items_and_keep_portable_code_on_linux(self) -> None:
        workflow = yaml.safe_load((GITHUB / "workflows/mutations.yml").read_text(encoding="utf-8"))
        windows = re.compile(workflow["jobs"]["mutations"]["env"]["WINDOWS_MUTANTS"])
        for name in (
            "autorun_key", "sync_autorun", "open_directory", "open_directory_with",
            "open_screenshot_directory_win32", "<impl Drop for WindowBitmap>::drop",
            "capture_active_window_win32", "record_loop_win32", "choose_sink_writer",
            "capture_recording_frame", "media_buffer_len", "wait_for_encoder",
            "join_encoder", "queue_capture", "capture_frames", "resolved_monitor_attributes",
        ):
            self.assertRegex(f"replace {name} with ()", windows)
        for name in (
            "sync_autorun_with_handlers", "open_screenshot_directory", "capture_active_window_platform",
            "record_loop", "get_cursor_position", "validate_window_capture_rect", "capture_fallback_into",
        ):
            self.assertNotRegex(f"replace {name} with ()", windows)
        self.assertRegex("src/gdi.rs:13:5: replace get_cursor_position", windows)
        self.assertRegex("delete match arm WindowEvent::KeyboardInput{event, ..}", windows)
        self.assertNotRegex("delete match arm WindowEvent::CursorMoved{position, ..}", windows)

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
