"""Regression tests for comparisons. No external checkout or Cargo build required."""
from pathlib import Path
import runpy
import unittest

compare = runpy.run_path(str(Path(__file__).with_name("compare-review.py")))


def make_rows():
    for packed in (False, True):
        for handle in ("fresh", "retained"):
            first = ("jiji", "jayjay") if packed == (handle == "fresh") else ("jayjay", "jiji")
            for operation in ("stats", "preview"):
                pairs = []
                for i, name in enumerate(first, 1):
                    ns = i * 1_000_000
                    pair = {"first": name, "i": i}
                    for app in ("jiji", "jayjay"):
                        if operation == "stats":
                            pair[app] = {"ns": ns, "totals": [200, 200, 200]}
                        else:
                            pair[app] = {"ns": ns, "list_ns": 90, "files": 200,
                                         "commit": "a" * 40, "path": "after", "old": "before"}
                            if app == "jayjay":
                                pair[app]["blob_ns"] = 123
                    pairs.append(pair)
                yield {"case": "rename", "handle": handle, "operation": operation,
                       "packed": packed, "pairs": pairs}


class Comparison(unittest.TestCase):
    def setUp(self):
        self.rows = list(make_rows())

    def verify(self):
        return compare["verify"](self.rows, ["rename"], 2)

    def test_counts_and_nearest_rank(self):
        series = self.verify()["rename", False, "stats", "fresh"]
        self.assertEqual(compare["summary"](series, "jiji"), "1.500 / 2.000")

    def test_counts_must_be_complete_for_both_readers(self):
        self.rows[-2]["pairs"][1]["jayjay"]["totals"][1] -= 1
        with self.assertRaisesRegex(ValueError, "jayjay counted"):
            self.verify()

    def test_order_must_alternate(self):
        self.rows[0]["pairs"][1]["first"] = self.rows[0]["pairs"][0]["first"]
        with self.assertRaisesRegex(ValueError, "out-of-order"):
            self.verify()

    def test_reject_missing_and_duplicate_series(self):
        self.rows.pop()
        with self.assertRaisesRegex(ValueError, "Missing series"):
            self.verify()
        self.rows.append(self.rows[0])
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            self.verify()

    def test_reject_mixed_builds(self):
        self.rows[1]["heads"] = {"jiji": "0" * 40, "jayjay": "1" * 40}
        with self.assertRaisesRegex(ValueError, "Source revisions differ"):
            self.verify()

    def test_previews_must_agree_across_iterations_and_readers(self):
        self.rows[-1]["pairs"][1]["jiji"]["old"] = "unrelated"
        with self.assertRaisesRegex(ValueError, "different revision or file"):
            self.verify()

    def test_timing_order(self):
        self.rows[1]["pairs"][0]["jayjay"]["blob_ns"] = 89
        with self.assertRaisesRegex(ValueError, "inconsistent preview timings"):
            self.verify()


if __name__ == "__main__":
    unittest.main()
