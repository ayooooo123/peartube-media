#!/usr/bin/env python3
"""Regression tests for deckard-bench/bench.py report output."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import bench

GOOD_MD5 = ",".join(["0" * 32] * 16)
BAD_MD5 = ",".join(["1" * 32] * 16)


def decode_run(fps, cpu_ms, rss_kb, pss_kb, md5=GOOD_MD5):
    return {
        "exit": 0,
        "ms": 1000.0,
        "fps": fps,
        "frames": 90,
        "decoded": 90,
        "cpu_ms": cpu_ms,
        "peak_rss_kb": rss_kb,
        "peak_pss_kb": pss_kb,
        "md5": md5,
        "load1": 1.0,
    }


def decode_results(pt_md5=BAD_MD5):
    runs = {
        "pt": [decode_run(60.0, 500.0, 50 * 1024, 40 * 1024) for _ in range(3)],
        "deckard": [decode_run(30.0, 1000.0, 100 * 1024, 80 * 1024) for _ in range(3)],
        "stock": [decode_run(30.0, 1000.0, 100 * 1024, 80 * 1024) for _ in range(3)],
    }
    # One rep differs; without the check all four rows would PASS at 2x.
    runs["pt"][1]["md5"] = pt_md5
    case = {
        "id": "decode/test.mkv",
        "metric": "decode",
        "mode": "decode",
        "file": "test.mkv",
        "arg": 90,
        "rtt": False,
    }
    return {
        "meta": {
            "cpu": "test cpu",
            "nproc": 1,
            "n": 3,
            "measured_commit": "0" * 40,
            "measured_dirty": False,
            "warmup_frames": 17,
            "md5_frames": 16,
            "files": {
                "test.mkv": {
                    "width": 1920,
                    "height": 1080,
                    "depth": 8,
                    "codec": "h264",
                    "fps": 30,
                }
            },
        },
        "runs": {"decode/test.mkv": {"case": case, "runs": runs}},
    }


class ReportVoidTest(unittest.TestCase):
    def test_md5_mismatch_voids_decode_and_memory_rows(self):
        with tempfile.TemporaryDirectory() as work:
            results = Path(work) / "results.json"
            results.write_text(json.dumps(decode_results()))
            bench.report(work)
            lines = (Path(work) / "scoreboard.md").read_text().splitlines()

            for metric in (
                "decode (fps)",
                "CPU-s / min (s)",
                "peak RSS (MiB)",
                "peak PSS (MiB)",
            ):
                matching = [line for line in lines if line.startswith(f"| {metric} |")]
                self.assertEqual(len(matching), 1, metric)
                cols = [cell.strip() for cell in matching[0].strip("|").split("|")]
                verdict = cols[6]
                self.assertIn("VOID", verdict, f"{metric}: {verdict}")
                self.assertNotIn("PASS", verdict, f"{metric}: {verdict}")

            summary_header = next(
                i for i, line in enumerate(lines) if line.startswith("| metric | rows | PASS |")
            )
            summary = {}
            for line in lines[summary_header + 2 :]:
                if not line.startswith("| "):
                    break
                cols = [cell.strip() for cell in line.strip("|").split("|")]
                summary[cols[0]] = (cols[1], cols[2], cols[3])
            for metric in ("decode", "CPU-s / min", "peak RSS", "peak PSS"):
                rows, passes, geomean = summary[metric]
                self.assertEqual((rows, passes), ("1", "0"), metric)
                self.assertIn(geomean, ("-", "–"), metric)


if __name__ == "__main__":
    unittest.main()
