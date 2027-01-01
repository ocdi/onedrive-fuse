import io
import json
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import desktop
import git_stage
import run
from summary import summarize


class Baseline(unittest.TestCase):
    def test_git_drain_waits_for_buffered_touch(self):
        calls = []
        buffered = True

        def run(*args):
            nonlocal buffered
            calls.append(args[-1])
            if args[-1] == "sync-now":
                buffered = False
            elif not buffered and len(calls) == 3:
                return b"1 unsynced file(s)"
            return b"0 unsynced file(s)"

        with patch("git_stage.time.sleep") as sleep:
            git_stage.drain(run, Path("fixture"), "pilvora", "immediate")
        sleep.assert_called_once()
        self.assertEqual(calls, ["status", "sync-now", "status"] * 2)

    def test_git_staging_counts_only_activity_inside_window(self):
        log = io.BytesIO(b"0 upload committed\n")
        log.seek(0, 2)
        start = log.tell()
        log.write(b"1 directory refreshed entries=1\n2 upload pending\n3 upload committed\n")
        log.seek(start)
        self.assertEqual(
            git_stage.activity(log),
            {"directory_refreshes": 1, "uploads_completed": 1, "uploads_started": 1},
        )

    def test_git_staging_verifies_native_index_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as tmp:
            for workload in ("reuse", "new"):
                sample = git_stage.sample(Path(tmp), None, "native", workload, 3, 0)
                self.assertEqual(sample["during_add"]["uploads_started"], 0)
                self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_content_windows_ignore_other_events(self):
        log = io.BytesIO(
            b"0 local-content bytes=12\n1 unrelated bytes=8\n2 local-content bytes=4\n"
        )
        self.assertEqual(run.content_counts(log), {"backend_bytes": 16, "backend_reads": 2})
        self.assertEqual(run.content_counts(log), {"backend_bytes": 0, "backend_reads": 0})

    def test_split_event_counted_once_after_newline(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "events"
            path.write_bytes(b"0 local-content bytes=4\n1 local-content bytes=16384")
            with path.open("rb") as log:
                self.assertEqual(run.content_counts(log), {"backend_bytes": 4, "backend_reads": 1})
                self.assertEqual(run.content_counts(log)["backend_reads"], 0)
                with path.open("ab") as writer:
                    writer.write(b"\n")
                self.assertEqual(
                    run.content_counts(log), {"backend_bytes": 16384, "backend_reads": 1}
                )
                self.assertEqual(run.content_counts(log)["backend_reads"], 0)

    def test_interrupted_visit_stops_private_session(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            subprocess.Popen(["sleep", "3"], start_new_session=True) as session,
            patch("desktop.subprocess.Popen", return_value=session),
            patch("desktop.time.sleep", side_effect=KeyboardInterrupt),
            self.assertRaises(KeyboardInterrupt),
        ):
            desktop.visit(Path(tmp), Path(tmp), "never")
        self.assertEqual(session.returncode, -signal.SIGKILL)

    def test_started_requests_and_completed_payloads_are_separate(self):
        log = io.BytesIO(
            b"0 local-request list delay_ms=250\n1 local-request read_range delay_ms=250\n"
            b"2 local-request read_range delay_ms=250\n3 local-content bytes=16\n"
        )
        self.assertEqual(
            run.content_counts(log),
            {"backend_bytes": 16, "backend_reads": 1, "requests": {"list": 1, "read_range": 2}},
        )

    def test_fixtures_refuse_existing_directory(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(FileExistsError):
            run.fixtures(Path(tmp))

    def test_cleanup_refuses_to_walk_mountpoint(self):
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / "mnt" / "marker"
            marker.parent.mkdir()
            marker.touch()
            with self.assertRaises(OSError):
                run.cleanup(Path(tmp))
            self.assertTrue(marker.exists())

    def test_guide_matches_recorded_runs(self):
        root = Path(__file__).parent
        for name in ("local", "parallel"):
            report = json.loads((root / f"results/{name}.json").read_text())
            self.assertIn("\n".join(summarize(report)), (root / "README.md").read_text())

    def test_parallel_summary_separates_limits_and_rejects_incomplete_groups(self):
        sample = {
            "delay_ms": 250,
            "readers": 24,
            "limit": None,
            "batch_ms": 1000,
            "cold_ms": 1200,
            "cached_ms": 0.1,
            "list_ms": 251,
        }
        samples = [sample, {**sample, "limit": 5, "cold_ms": 251}]
        rows = list(summarize({"repetitions": 1, "samples": samples}))
        self.assertEqual(len(rows), 4)
        self.assertIn("| 24 | — | 0.10 | 1200", rows[2])
        self.assertIn("| 24 | 5 | 0.10 | 251", rows[3])
        with self.assertRaises(ValueError):
            list(summarize({"repetitions": 2, "samples": samples}))

    def test_summary_keeps_repeat_separate_and_missing_distinct_from_zero(self):
        def sample(phase, ms):
            return {"workload": "list", "phase": phase, "elapsed_ms": ms, "backend_bytes": 0}

        runs = [[sample("first", n), sample("repeat", 1)] for n in (10, 2, 3)]
        lines = list(summarize({"repetitions": 3, "pilvora": runs}))
        self.assertIn("| list | first | — | 3.000 (2.000–10.000) | 0 |", lines)
        self.assertIn("| list | repeat | — | 1.000 (1.000–1.000) | 0 |", lines)

    def test_missing_sample_fails(self):
        with self.assertRaises(ValueError):
            list(
                summarize(
                    {
                        "repetitions": 2,
                        "local": [[{"workload": "list", "phase": "first", "elapsed_ms": 1}], []],
                    }
                )
            )


if __name__ == "__main__":
    unittest.main()
