"""Run with: python3 -m unittest discover -s tests/manual"""
import unittest

from compare_behavior import compare, render


def result(score=1.0, refused=0, status="Done"):
    return {
        "score": score,
        "status": status,
        "tool_calls": 10,
        "tool_errors": refused,
        "caught": {"policy": {"path_jail": refused}} if refused else {},
        "tokens": {"prompt": 1000},
    }


def results(make):
    return {(f"T{task}", round_): make(task, round_) for task in range(8) for round_ in (1, 2)}


def verdicts(report):
    return {metric["name"]: metric["verdict"] for metric in report["metrics"]}


class CompareTest(unittest.TestCase):
    def test_a_build_equals_itself(self):
        runs = results(lambda task, round_: result(score=task / 8, refused=task % 3))
        self.assertEqual(compare(runs, runs)["verdict"], "no clear difference")

    def test_more_refused_calls_are_flagged_when_the_score_is_level(self):
        base = results(lambda task, round_: result())
        candidate = results(lambda task, round_: result(refused=3 if task % 4 else 0))
        report = compare(base, candidate)
        self.assertEqual(report["verdict"], "WORSE")
        self.assertEqual(verdicts(report)["refused calls"], "WORSE")
        self.assertEqual(verdicts(report)["score"], "no clear difference")

    def test_a_gain_does_not_hide_a_loss(self):
        base = results(lambda task, round_: result(score=0.2))
        candidate = results(lambda task, round_: result(score=0.9, refused=4))
        report = compare(base, candidate)
        self.assertEqual(verdicts(report)["score"], "better")
        self.assertEqual(report["verdict"], "WORSE")

    def test_an_endpoint_failure_is_reported_not_scored(self):
        base = results(lambda task, round_: result())
        candidate = dict(base)
        candidate["T0", 1] = result(score=0.0, status="Error")
        report = compare(base, candidate)
        self.assertEqual(report["pairs"], 15)
        self.assertEqual(report["verdict"], "incomplete comparison")
        self.assertIn("0 base, 1 candidate", render(report, ("a", "b")))

    def test_survivor_bias_is_not_an_improvement(self):
        base = results(lambda task, round_: result(score=0.5))
        candidate = results(lambda task, round_: result(score=1.0, status="Done" if task < 2 else "Error"))
        report = compare(base, candidate)
        self.assertEqual(report["verdict"], "incomplete comparison")
        self.assertEqual(report["finished"], [16, 4])
        self.assertEqual(report["attempts"], [16, 16])
        self.assertIn("16/16 base, 4/16 candidate", render(report, ("a", "b")))

    def test_nothing_in_common(self):
        report = compare({("A", 1): result()}, {("B", 1): result()})
        self.assertEqual(report["verdict"], "nothing to compare")
        self.assertIn("2 missing", render(report, ("a", "b")))


if __name__ == "__main__":
    unittest.main()
