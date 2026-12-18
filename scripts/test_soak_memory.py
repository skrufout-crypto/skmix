import unittest

from soak_memory import HOUR, MIB, sen, series, steps


class SoakMath(unittest.TestCase):
    def test_outlier_and_warmup_do_not_move_a_flat_plateau(self):
        points = {i: 9 * MIB for i in range(HOUR, HOUR * 2 + 1, 600)}
        points[0] = 0
        points[HOUR + 1200] += 18 * MIB
        self.assertEqual(sen(points, HOUR, HOUR * 2), 0)

    def test_uneven_intervals_include_negative_slopes(self):
        for rate in (-1.5, 0.5, 1, 1.25):
            data = {t: MIB * (22 + rate * t / HOUR) for t in (0, 60, 1200, 3000, HOUR)}
            self.assertAlmostEqual(sen(data, 0, HOUR), rate)

    def test_missing_or_duplicate_samples_are_not_zero_filled(self):
        for times in ((10, 30), (10, 20, 20, 30)):
            with self.assertRaises(ValueError):
                series([{"second": t, "b": 15} for t in times], "b", [10, 20, 30])

    def test_step_is_strict_and_keeps_sign_and_event_offset(self):
        changes = list(steps({"int": {1: MIB, 2: MIB//2, 3: 2*MIB, 4: 0}},
                             [(2.75, "cut", 2), (7, "rate", 6000)]))
        self.assertEqual([x["delta_mib"] for x in changes], [1.5, -2])
        self.assertEqual(changes[0]["lag_s"], 0.25)
        self.assertEqual(changes[0]["events_in_interval"], 1)


if __name__ == "__main__":
    unittest.main()
