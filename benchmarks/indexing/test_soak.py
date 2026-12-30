import tempfile
import unittest
from pathlib import Path

from soak import exceeds_limit, read_run


class StreamingMemory(unittest.TestCase):
    def test_limit_is_inclusive_and_compared_before_rounding(self):
        self.assertFalse(exceeds_limit("pipeline", 512 * 1024))
        self.assertTrue(exceeds_limit("pipeline", 512 * 1024 + 1))
        self.assertTrue(exceeds_limit("errors", 33 * 1024))
        self.assertFalse(exceeds_limit("errors", -1))

    def test_cache_growth_is_advisory(self):
        self.assertFalse(exceeds_limit("cache", 100 * 1024 * 1024))

    def test_drain_and_startup_do_not_hide_or_inflate_the_peak(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "run.csv"
            rows = ["phase,sources,live_bytes,peak_kib", "input,0,500,0"]
            rows += [f"input,{i},{i},0" for i in range(1, 16)]
            path.write_text("\n".join(rows))
            with self.assertRaises(ValueError):
                read_run(path, 16)
            path.write_text("\n".join([*rows, "done,16,1,800"]))
            sample = read_run(path, 16)
            self.assertEqual((sample.warm, sample.peak, sample.rss_kib), (1, 15, 800))
