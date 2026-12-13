"""Regression checks for the scripted latency report. No GUI or repo required."""
import runpy
from pathlib import Path
import unittest

BENCH = runpy.run_path(str(Path(__file__).with_name("bench-review.py")))


class Trace(unittest.TestCase):
    def setUp(self):
        self.rows = []
        self.targets = [f"c{i}" for i in range(18)]

    def event(self, name, rev="-", value=0):
        self.rows.append(f"JIJI_BENCH,{len(self.rows) * 100},{name},{rev},{value}")

    def draw(self, rev, lines=5):
        self.event("draw-start")
        self.event("paint", rev, lines)
        self.event("scroll-y", rev)
        self.event("draw", "-", 260)

    def stack(self, skip=None, wrong=None):
        self.draw("c0")
        for i, row in enumerate([*range(1, 18), *range(16, 8, -1)]):
            rev = self.targets[row]
            self.event("down" if i < 17 else "up")
            self.event("select", rev, row)
            self.event("shown", rev)
            if skip != i:
                self.draw("c1" if wrong == i else rev)
        result = {}
        BENCH["check_trace"]("\n".join(self.rows), "stack", self.targets, result)
        return result

    def tiny(self, skip_finish=False, skip_paint=False):
        self.draw("c0")
        for _ in range(6):
            for name, i in [("down", 1), ("up", 0)]:
                self.event(name)
                self.event("select", self.targets[i], i)
                self.event("cached", self.targets[i])
                self.event("shown", self.targets[i])
                self.draw(self.targets[i])
        self.event("resize", "-", 1220)
        self.event("render", "-", 1220)
        self.draw("c0")
        self.event("type")
        self.event("find-start", "-", 1)
        self.event("find-end")
        self.draw("c0")
        self.event("find-start", "-", len(BENCH["QUERY"]))
        if not skip_finish:
            self.event("find-end")
        if not skip_paint:
            self.draw("c0")
        result = {}
        BENCH["check_trace"]("\n".join(self.rows), "tiny", self.targets, result)
        return result

    def test_typing_requires_a_full_query_and_a_subsequent_frame(self):
        self.assertEqual(self.tiny()["type_input"], [1200])
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "complete query"):
            self.tiny(skip_finish=True)
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "never painted c0"):
            self.tiny(skip_paint=True)

    def test_overlapping_selections_are_allowed(self):
        self.assertEqual(self.stack(skip=15)["burst_last"], [600, 600])

    def test_missing_last_frame_cannot_use_a_previous_selection(self):
        with self.assertRaisesRegex(RuntimeError, "never painted c17"):
            self.stack(skip=16)

    def test_stale_final_frame_does_not_count(self):
        with self.assertRaisesRegex(RuntimeError, "never painted c9"):
            self.stack(wrong=24)

    def test_dispatch_paints_cannot_leak_into_a_pump_draw(self):
        self.event("paint", "c1", 5)
        self.event("scroll-y", "c1")
        self.event("draw-start")
        self.event("draw", "-", 300)
        self.draw("c2")
        _, frames = BENCH["read_trace"]("\n".join(self.rows), {})
        self.assertEqual([f.rev for f in frames], ["c2"])


if __name__ == "__main__":
    unittest.main()
