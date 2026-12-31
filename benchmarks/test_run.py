import io
import json
import tempfile
import unittest
from pathlib import Path

import run
from summary import summarize


class Baseline(unittest.TestCase):
    def test_content_windows_ignore_other_events(self):
        log = io.BytesIO(
            b"0 local-content bytes=12\n1 unrelated bytes=8\n2 local-content bytes=4\n"
        )
        self.assertEqual(run.content_counts(log), {"backend_bytes": 16, "backend_reads": 2})
        self.assertEqual(run.content_counts(log), {"backend_bytes": 0, "backend_reads": 0})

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
        report = json.loads((root / "results/local.json").read_text())
        self.assertIn("\n".join(summarize(report)), (root / "README.md").read_text())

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
