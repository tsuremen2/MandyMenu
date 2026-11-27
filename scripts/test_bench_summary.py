"""CPU-only tests: python -B -m unittest discover -s scripts -p 'test_*.py'."""
import importlib.util
import io
from pathlib import Path
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("bench_summary", Path(__file__).with_name("bench-summary.py"))
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)


def frames(times):
    return [{**dict.fromkeys(bench.COLUMNS, 0), "frame_ms": t, "draws": 8} for t in times]


class SummaryTests(unittest.TestCase):
    def test_matches_rust_quantiles_and_elapsed_fps(self):
        s = bench.summarize(frames([10, 20, 30, 40]))
        self.assertEqual((s["mean_ms"], s["median_ms"], s["p90_ms"], s["fps"]), (25, 25, 37, 40))
        self.assertAlmostEqual(s["p99_ms"], 39.7)
        self.assertEqual(s["draws"], 8)
        self.assertEqual(bench.summarize(frames([20]))["p99_ms"], 20)

    def test_bootstrap_preserves_pairs_and_weights_runs_equally(self):
        a = bench.summarize(frames([10] * 100))
        b = bench.summarize(frames([15] * 5))
        c = bench.summarize(frames([100] * 2))
        d = bench.summarize(frames([105] * 20))
        result = bench.paired_bootstrap([(a, b), (c, d)], 300, 42)
        self.assertEqual(result["mean_ms"], {"difference": 5, "ci95": [5, 5]})
        self.assertEqual(result, bench.paired_bootstrap([(a, b), (c, d)], 300, 42))
        self.assertIsNone(bench.paired_bootstrap([(a, b)])["mean_ms"]["ci95"])

    def test_bootstrap_has_nonzero_interval_for_varying_run_differences(self):
        a = bench.summarize(frames([10]))
        pairs = [(a, bench.summarize(frames([t]))) for t in [8, 12, 16, 20]]
        result = bench.paired_bootstrap(pairs, 1000, 7)["mean_ms"]
        self.assertEqual(result["difference"], 4)
        self.assertLess(result["ci95"][0], 4)
        self.assertGreater(result["ci95"][1], 4)

    def read(self, text, flip=False):
        with patch.object(Path, "open", return_value=io.StringIO(text)):
            return bench.read_frames("frames.csv", flip=flip)

    def test_flip_exact_pairs_settling_and_skipped_windows(self):
        data = [(0, "A", 8), (0, "A", 12), (1, "B", 8), (2, "A", 14),
                (3, "B", 16), (4, "A", 22), (5, "S", 1000), (6, "A", 40), (7, "B", 50)]
        fs = [{**frames([t])[0], "window": w, "side": s, "preparing_ms": t / 2}
              for w, s, t in data]
        result = bench.flip_summary(fs, 1000, 0)
        self.assertEqual(result["windows"], {"A": 4, "B": 3})
        self.assertEqual((result["pairs"], result["settling"]), (2, 1))
        self.assertEqual([p["mean_ms"] for p in result["pair_differences"]], [-4, -2])
        self.assertEqual(result["sides"]["A"]["mean_ms"], 19.2)
        self.assertEqual(result["sides"]["A"]["median_ms"], 14)
        self.assertEqual(result["sides"]["B"]["frames"], 3)
        d = result["B_minus_A"]
        self.assertEqual((d["mean_ms"], d["median_ms"], d["preparing_ms"]), (-3, -3, -1.5))
        self.assertAlmostEqual(d["percent"], -200 / 9)
        self.assertEqual(d["ci95_ms"], [-4, -2])
        self.assertEqual(result, bench.flip_summary(fs, 1000, 0))
        self.assertIsNone(bench.flip_summary(fs[:4])["B_minus_A"]["ci95_ms"])
        self.assertIsNone(bench.flip_summary(fs[:2])["B_minus_A"])
        with patch("sys.stdout", new_callable=io.StringIO) as out:
            bench.print_flip({**bench.flip_summary(fs[:4]), "switches": None, "window": None, "settle": None})
            self.assertIn("unavailable: need >=2 pairs", out.getvalue())

    def test_flip_requires_columns_but_old_csv_still_reads(self):
        header = ",".join(bench.COLUMNS)
        row = "1,1700000000,16,1,2,3,4,5,6,7,8,9,10"
        old = header + "\n" + row + "\n"
        self.assertEqual(self.read(old)[0]["frame_ms"], 16)
        for extra in ("", ",window"):
            with self.assertRaisesRegex(ValueError, "side and window"):
                self.read(header + extra + "\n" + row + "\n", flip=True)
        new = header + ",side,window\n" + row + ",B,1\n"
        self.assertEqual(self.read(new, flip=True)[0]["window"], 1)
        self.assertEqual(self.read(new)[0]["side"], "B")
        for suffix in (",X,1", ",B,nan", ",B,-1", ",A,1", ",B,1.5"):
            with self.assertRaises(ValueError):
                self.read(header + ",side,window\n" + row + suffix + "\n", flip=True)

    def test_flip_cli_json_and_manifest_settings(self):
        fs = [{**frames([10])[0], "window": w, "side": "A" if w % 2 == 0 else "B"} for w in range(5)]
        with patch.object(bench, "read_frames", return_value=fs), \
                patch.object(Path, "exists", return_value=True), \
                patch.object(Path, "read_text", return_value='{"environment":{"VICTORY_FLIP":"upload_pipe:3:0.5"}}'), \
                patch("sys.stdout", new_callable=io.StringIO) as out:
            bench.main(["--flip", "F-001.csv", "--json", "--bootstrap", "10"])
            result = bench.json.loads(out.getvalue())
        self.assertEqual(result["pairs"], 2)
        self.assertEqual((result["switches"], result["window"], result["settle"]), ("VICTORY_UPLOAD_PIPE", 3, 0.5))

    def test_reads_csv_and_rejects_partial_or_nonfinite_rows(self):
        header = ",".join(bench.COLUMNS) + "\n"
        row = "1,1700000000,16,1,2,3,4,5,6,7,8,9,10\n"
        self.assertEqual(self.read(header + row)[0]["frame_ms"], 16)
        self.assertEqual(self.read(header + row)[0]["guard_faults"], 10)
        for text in ["", header, header + "1,2\n", header + row + row,
                     header + row.replace(",16,", ",nan,"), header + row.replace(",16,", ",0,"),
                     header + row.replace(",16,", ",-1,"), header + row.rstrip() + ",extra\n"]:
            with self.assertRaises(ValueError):
                self.read(text)

    def test_directory_pairs_require_matching_completed_runs(self):
        def matched_glob(path, pattern):
            label = "A" if pattern.startswith("A") else "B"
            return [path / (label + "-001.csv"), path / (label + "-001-gpu-passes.csv"),
                    path / (label + "-notes.csv")]

        with patch.object(Path, "glob", matched_glob), patch.object(Path, "exists", return_value=False):
            with self.assertRaisesRegex(ValueError, "completion marker"):
                bench.directory_pairs("experiment")
        with patch.object(Path, "glob", matched_glob), patch.object(Path, "exists", return_value=True), \
                patch.object(Path, "read_text", return_value='{"complete": true}'):
            self.assertEqual(bench.directory_pairs("experiment"),
                             [(Path("experiment/A-001.csv"), Path("experiment/B-001.csv"))])
        with patch.object(Path, "glob", lambda path, pattern: [path / "A-001.csv"] if pattern.startswith("A") else []):
            with self.assertRaisesRegex(ValueError, "unmatched"):
                bench.directory_pairs("experiment")


if __name__ == "__main__":
    unittest.main()
