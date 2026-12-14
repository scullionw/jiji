"""Regression checks for the scripted latency report. No GUI or repo required."""
import runpy
import tempfile
from pathlib import Path
import unittest

BENCH = runpy.run_path(str(Path(__file__).with_name("bench-review.py")))
REPLAY = runpy.run_path(str(Path(__file__).with_name("replay-review.py")))["replay"]
MEDIA = runpy.run_path(str(Path(__file__).with_name("test-media.py")))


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

    def tiny(self, skip_finish=False, skip_paint=False, repeated=None, back=True, initial=None):
        if initial is None:
            self.draw("c0")
        else:
            self.event("paint", initial, 4)
            self.event("scroll-y", initial)
        for _ in range(6):
            for name, i in [("down", 1), ("up", 0)]:
                self.event(name)
                self.event("select", self.targets[i], i)
                self.event("cached", self.targets[i])
                self.event("shown", self.targets[i])
                self.draw(self.targets[i])
        if repeated is not None:
            self.event("expand")
            self.draw("c0")
            self.event("wrap")
            self.event("wrap-start", "c0")
            self.event("wrap-end", "c0", 1200)
            self.draw("c0")
        self.event("resize", "-", 1220)
        self.event("render", "-", 1220)
        if repeated is not None:
            self.event("wrap-start", "c0")
            self.event("wrap-end", "c0", 1550)
        self.draw("c0")
        self.event("type")
        self.event("find-start", "-", 1)
        result = {}
        if repeated is not None:
            self.event("find-end", value=repeated)
            self.draw("c0")
            if back:
                self.event("find-hit", value=repeated)
                self.draw("c0")
            BENCH["check_trace"]("\n".join(self.rows), "repeated", self.targets, result)
        else:
            self.event("find-end")
            self.draw("c0")
            self.event("find-start", "-", len(BENCH["QUERY"]))
            if not skip_finish:
                self.event("find-end")
            if not skip_paint:
                self.draw("c0")
            BENCH["check_trace"]("\n".join(self.rows), "tiny", self.targets, result)
        return result

    def test_clock_reports_real_intervals_and_keeps_late_ticks(self):
        self.event("clock-periodic", value=120)
        self.event("tick", value=10)
        self.draw("c0")
        self.event("tick", value=17)
        self.event("tick", value=59000)
        timings = {}
        trace = "\n".join(self.rows)
        BENCH["check_clock"](trace, "periodic", 120, timings)
        self.assertEqual(timings["tick_interval"], [500, 100])
        self.assertEqual(timings["tick_without_draw"], [100])
        self.assertEqual(timings["tick_late"], [10, 17, 59000])
        for bad in ("", trace.replace("clock-periodic", "clock-timer"),
                    trace.replace(",120", ",60"), trace.replace(",59000", ",-1"),
                    "\n".join(self.rows[1:]), trace + "\n" + self.rows[-1]):
            with self.assertRaises(RuntimeError):
                BENCH["check_clock"](bad, "periodic", 120, {})

    def test_media_needs_two_ready_images_and_text_in_one_frame(self):
        for row, rev in enumerate(["abc", "def"]):
            if row:
                self.event("down")
                self.event("select", rev, row)
            self.event("paint-start", rev, 2)
            self.event("image-painted", rev, 0)
            self.event("image-painted", rev, 1)
            self.event("paint", rev, 2)
        trace = "\n".join(self.rows)
        targets = ["abc01234", "def05678"]
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            path = directory / "media-0.log"
            path.write_text(trace)
            report = {"targets": targets, "samples": [{"peak_MiB": None, "input_to_both_sides_us": [500]}]}
            MEDIA["replay"](report, directory)
            for invalid in (trace.replace("image-painted,def,1", "image-painted,abc,1"),
                            trace.replace("image-painted,def,1", "image-painted,def,0"),
                            trace.replace("paint,def,2", "paint,def,0"),
                            trace.replace("select,def,1", "select,abc,1")):
                path.write_text(invalid)
                with self.assertRaises(RuntimeError):
                    MEDIA["replay"](report, directory)
            path.write_text(trace.replace("900,paint", "910,paint"))
            with self.assertRaisesRegex(ValueError, "measurements"):
                MEDIA["replay"](report, directory)

    def test_first_color_requires_a_matching_completed_paint(self):
        self.event("grammar-start", value=4)
        self.event("grammar-start", value=2)
        self.event("grammar-ready", value=2)
        self.event("grammar-ready", value=4)
        self.event("paint-start", "c0", 3)
        self.event("syntax", "c1", 3)
        self.event("paint", "c0", 3)
        self.event("syntax", "c0", 3)
        self.event("paint-start", "c0", 3)
        self.event("paint", "c0", 3)
        self.event("paint-start", "c0", 3)
        self.event("syntax", "c0", 3)
        self.event("paint", "c0", 3)
        values = {}
        events, _ = BENCH["read_trace"]("\n".join(self.rows), values)
        self.assertEqual(values["grammar_build"], [100, 300])
        self.assertIsNone(BENCH["syntax_paint"](events, "c0", end=1200))
        self.assertIsNone(BENCH["syntax_paint"](events, "c1"))
        self.assertEqual(BENCH["syntax_paint"](events, "c0"), 1200)

    def test_native_startup_accounts_for_a_paint_without_claiming_a_pumped_draw(self):
        timings = self.tiny(initial="c0")
        self.assertEqual(timings["first_text_paint"], [0])
        self.assertNotIn("first_content", timings)
        self.assertNotIn("first_draw", timings)
        self.assertEqual(len(timings["cached_draw"]), 6)
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "never painted c0"):
            self.tiny(initial="c1")

    def test_wrap_and_resize_need_new_layouts_on_the_right_revision(self):
        timings = self.tiny(repeated=BENCH["REPEATED"])
        self.assertEqual(timings["wrap_layout"], [100])
        self.assertEqual(timings["resize_layout"], [100])
        for height in (1200, 1550):
            trace = "\n".join(self.rows).replace(f"wrap-end,c0,{height}", f"wrap-end,c1,{height}")
            with self.assertRaisesRegex(RuntimeError, "continuation rows"):
                BENCH["check_trace"](trace, "repeated", self.targets, {})

    def test_common_find_needs_every_hit_and_can_step_to_the_end(self):
        hits = BENCH["REPEATED"]
        self.assertEqual(self.tiny(repeated=hits)["type_input"], [600])
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "counted"):
            self.tiny(repeated=hits - 1)
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "final match"):
            self.tiny(repeated=hits, back=False)

    def test_replay_checks_raw_samples_percentiles_and_the_trace_set(self):
        raw = self.tiny()
        raw.update(fresh_first=[230], first=[170, 135], peak_MiB=[111000])
        summary = {stage: BENCH["summarize"](values) for stage, values in raw.items()}
        report = {"tiny": {
            "jump": False, "raw": raw, "summary_ms": summary,
            "samples_us": {"fresh": [{"first": 230}], "warm": [{"first": 170}, {"first": 135}],
                           "targets": self.targets},
        }}
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            with self.assertRaisesRegex(ValueError, "no desktop traces"):
                REPLAY(report, directory)
            path = directory / "tiny-0.csv"
            trace = "\n".join(self.rows)
            path.write_text(trace)
            self.assertEqual(REPLAY(report, directory), 1)
            raw["first"][0] = 1
            with self.assertRaisesRegex(ValueError, "raw values differ"):
                REPLAY(report, directory)
            raw["first"][0] = 170
            summary["cached_draw"]["p95"] += 1
            interactions = []
            with self.assertRaisesRegex(ValueError, "summary differs"):
                REPLAY(report, directory, interactions=interactions)
            self.assertFalse(interactions)
            summary["cached_draw"] = BENCH["summarize"](raw["cached_draw"])
            # Corrupt one cached return only. Changing every draw also
            # invalidates type_draw and makes the first error hash-dependent.
            before, marker, after = trace.partition(",up,-,0")
            self.assertTrue(marker)
            path.write_text(before + marker + after.replace(",draw,-,260", ",draw,-,360", 1))
            with self.assertRaisesRegex(ValueError, "cached_draw"):
                REPLAY(report, directory)
            path.write_text(trace)
            (directory / "other.csv").write_text(trace)
            with self.assertRaisesRegex(ValueError, "Unexpected traces"):
                REPLAY(report, directory)

    def test_interactions_link_only_verified_inputs_to_their_trace(self):
        raw = self.tiny()
        raw.update(fresh_first=[230], first=[170])
        report = {"tiny": {
            "jump": False, "raw": raw,
            "summary_ms": {k: BENCH["summarize"](v) for k, v in raw.items()},
            "samples_us": {"fresh": [{"first": 230}], "warm": [{"first": 170}],
                           "targets": self.targets},
        }}
        rows = []
        with self.assertRaisesRegex(ValueError, "trace directory"):
            REPLAY(report, None, interactions=rows)
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            (directory / "tiny-0.csv").write_text("\n".join(self.rows))
            self.assertEqual(REPLAY(report, directory, interactions=rows), 1)
        self.assertEqual([r["stage"] for r in rows], ["cached_input"] * 6
                         + ["resize_input", "type_input"])
        self.assertEqual([r["total_us"] for r in rows[:6]], raw["cached_input"])
        self.assertTrue(all(r["trace"] == "tiny-0.csv" for r in rows))
        self.assertTrue(all(r["tick_to_draw_start_us"] is None for r in rows))
        resize, search = rows[-2:]
        self.assertEqual(resize["marker"], "render")
        self.assertIsNone(resize["draw_us"])
        self.assertEqual(resize["total_us"], raw["resize_input"][0])
        self.assertEqual(search["marker"], "find-end")
        self.assertEqual(search["to_marker_us"], 800)
        self.assertEqual(search["to_draw_start_us"], 900)
        self.assertEqual(search["total_us"], raw["type_input"][0])

    def test_click_breakdown_keeps_clock_gaps_and_the_budgeted_interval(self):
        for hold, stage in [(0, "jump_total"), (60, "jump_input")]:
            self.rows.clear()
            self.draw("c2")
            self.event("press", value=hold)
            self.event("read", "c0")
            self.event("release")
            self.event("request", "c0")
            self.event("shown", "c0")
            self.event("tick")
            self.draw("c0", 0)
            self.event("tick")
            self.event("render")
            self.draw("c0")
            timings, rows = {}, []
            BENCH["check_jump"]("\n".join(self.rows), "rename", ["c0", "c2"], timings,
                                hold, details=rows)
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["stage"], stage)
            self.assertEqual(rows[0]["start_us"], 600 if hold else 400)
            self.assertEqual(rows[0]["to_marker_us"], 200 if hold else 400)
            self.assertEqual(rows[0]["tick_to_draw_start_us"], 200)
            self.assertEqual(rows[0]["draw_us"], 260)
            self.assertEqual(rows[0]["total_us"], timings[stage][0])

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

    def test_burst_can_use_a_read_that_arrived_in_render(self):
        self.stack()
        rows = [row.split(",")[2:] for row in self.rows]
        i = len(rows) - 5
        rows[i], rows[i + 1] = rows[i + 1], rows[i]
        rows.insert(i + 2, ["paint-start", "c9", "5"])
        self.rows.clear()
        for row in rows:
            self.event(*row)
        timings = {}
        BENCH["check_trace"]("\n".join(self.rows), "stack", self.targets, timings)
        self.assertEqual(timings["burst_last"], [600, 700])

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

    def jump(self, cached=False, prefetch=False, miss=False):
        self.draw("c2")
        if prefetch:
            self.event("read", "c0")
        self.event("release")
        if not prefetch:
            self.event("read", "c0")
        if cached:
            self.event("cached", "c0")
        self.event("shown", "c0")
        self.draw("c0", 0)  # Waiting for rename matching.
        self.draw("c2" if miss else "c0")
        result = {}
        BENCH["check_jump"]("\n".join(self.rows), "rename", ["c0", "c2"], result)
        return result

    def test_a_worker_used_during_render_must_arrive_before_paint(self):
        for late in (False, True):
            self.rows.clear()
            self.draw("c2")
            self.event("release")
            self.event("read", "c0")
            self.event("draw-start")
            if not late:
                self.event("shown", "c0")
            self.event("paint-start", "c0", 5)
            if late:
                self.event("shown", "c0")
            self.event("paint", "c0", 5)
            self.event("scroll-y", "c0")
            self.event("draw", "-", 490)
            result = {}
            if late:
                with self.assertRaisesRegex(RuntimeError, "never drew"):
                    BENCH["check_jump"]("\n".join(self.rows), "wide", ["c0", "c2"], result)
            else:
                BENCH["check_jump"]("\n".join(self.rows), "wide", ["c0", "c2"], result)
                self.assertEqual(result["jump_input"], [700])
                self.assertEqual(result["jump_draw"], [490])

    def test_click_prepares_only_after_press_and_selects_only_on_release(self):
        def run(*, early=False, stale=False, cached=True, hold=60):
            self.rows.clear()
            self.draw("c2")
            if early:
                self.event("read", "c0")
            self.event("press", value=60)
            if not early:
                self.event("read", "c0")
            if stale:
                self.event("shown", "c0")
            self.event("release")
            self.event("request", "c0")
            if cached:
                self.event("cached", "c0")
            self.event("shown", "c0")
            self.draw("c0", 0)
            self.draw("c0")
            result = {}
            BENCH["check_jump"]("\n".join(self.rows), "wide", ["c0", "c2"], result, hold)
            return result

        for cached in (True, False):
            row = run(cached=cached)
            self.assertEqual(row["jump_hold"], [200])
            self.assertEqual(row["jump_total"][0], 200 + row["jump_input"][0])
        with self.assertRaisesRegex(RuntimeError, "fresh read"):
            run(early=True)
        with self.assertRaisesRegex(RuntimeError, "only on release"):
            run(stale=True)
        with self.assertRaisesRegex(RuntimeError, "requested click duration"):
            run(hold=0)

    def test_uncached_jump_waits_for_paired_content(self):
        self.assertEqual(self.jump(), {"jump_install": [200], "jump_draw": [260], "jump_input": [1000]})
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "never drew"):
            self.jump(miss=True)

    def test_uncached_jump_rejects_cache_hits_and_reads_started_before_input(self):
        with self.assertRaisesRegex(RuntimeError, "fresh read"):
            self.jump(cached=True)
        self.rows.clear()
        with self.assertRaisesRegex(RuntimeError, "fresh read"):
            self.jump(prefetch=True)


if __name__ == "__main__":
    unittest.main()
