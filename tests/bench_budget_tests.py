"""Tests for `bench_budget` (ADDITIONAL_TESTS A5). Each test names its mutation."""

from __future__ import annotations

import json
import pathlib
import tempfile
import unittest

import bench_budget as bb


def write_estimate(root, benchmark, median_ns, name="new"):
    path = pathlib.Path(root) / benchmark / name / "estimates.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"median": {"point_estimate": median_ns, "confidence_interval": {}}}), encoding="utf-8")
    return path


class CollectTest(unittest.TestCase):
    def test_collects_flat_and_grouped_benchmarks(self):
        # Catches: missing a grouped benchmark (Criterion nests <group>/<fn>).
        with tempfile.TemporaryDirectory() as tmp:
            write_estimate(tmp, "health_p95", 1_000.0)
            write_estimate(tmp, "sync/delta_apply", 2_500.0)
            # Non-`new` directories must not be collected.
            base = pathlib.Path(tmp) / "health_p95" / "base" / "estimates.json"
            base.parent.mkdir(parents=True, exist_ok=True)
            base.write_text("{}", encoding="utf-8")
            self.assertEqual(bb.collect(tmp), {"health_p95": 1_000.0, "sync/delta_apply": 2_500.0})

    def test_malformed_estimate_is_an_error_not_a_skip(self):
        # Catches: swallowing a parse error, which would let the benchmark
        # silently stop gating.
        with tempfile.TemporaryDirectory() as tmp:
            path = write_estimate(tmp, "x", 1.0)
            path.write_text("{not json", encoding="utf-8")
            with self.assertRaises(bb.BudgetError):
                bb.collect(tmp)

    def test_missing_median_is_an_error(self):
        # Catches: reading a missing field as 0 ns (an always-green benchmark).
        with tempfile.TemporaryDirectory() as tmp:
            path = write_estimate(tmp, "x", 1.0)
            path.write_text(json.dumps({"mean": {"point_estimate": 1.0}}), encoding="utf-8")
            with self.assertRaises(bb.BudgetError):
                bb.collect(tmp)

    def test_boolean_median_is_rejected(self):
        # Catches: `isinstance(True, int)` letting a bogus value through.
        with tempfile.TemporaryDirectory() as tmp:
            path = write_estimate(tmp, "x", 1.0)
            path.write_text(json.dumps({"median": {"point_estimate": True}}), encoding="utf-8")
            with self.assertRaises(bb.BudgetError):
                bb.collect(tmp)

    def test_empty_artifact_tree_is_an_error(self):
        # Catches: a run whose bench step never produced output passing as "no
        # regressions".
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(bb.BudgetError):
                bb.collect(tmp)

    def test_missing_directory_is_an_error(self):
        # Catches: an upload path typo turning the gate into a no-op.
        with self.assertRaises(bb.BudgetError):
            bb.collect("/nonexistent/criterion")


class CompareTest(unittest.TestCase):
    def test_regression_past_the_budget_fails(self):
        # Catches: a comparison that never fails (the original defect).
        failures, _ = bb.compare({"a": 1_000.0}, {"a": 1_300.0}, max_regression_pct=20.0)
        self.assertEqual(len(failures), 1)
        self.assertIn("+30.0%", failures[0])

    def test_change_inside_the_budget_passes(self):
        # Catches: failing on noise.
        failures, _ = bb.compare({"a": 1_000.0}, {"a": 1_150.0}, max_regression_pct=20.0)
        self.assertEqual(failures, [])

    def test_improvement_passes(self):
        failures, _ = bb.compare({"a": 1_000.0}, {"a": 500.0}, max_regression_pct=20.0)
        self.assertEqual(failures, [])

    def test_relative_regression_below_the_absolute_floor_is_not_a_failure(self):
        # Catches: a 25% "regression" of a 40 ns microbenchmark failing CI.
        failures, _ = bb.compare({"a": 40.0}, {"a": 50.0}, max_regression_pct=20.0, min_delta_ns=100.0)
        self.assertEqual(failures, [])

    def test_absolute_floor_does_not_hide_a_real_regression(self):
        # Catches: a floor so large it hides a real slowdown.
        failures, _ = bb.compare({"a": 100_000.0}, {"a": 400_000.0}, max_regression_pct=20.0, min_delta_ns=100.0)
        self.assertEqual(len(failures), 1)

    def test_new_benchmark_is_a_note_not_a_failure(self):
        # Catches: a new benchmark failing the gate before it has a baseline.
        failures, notes = bb.compare({"a": 1_000.0}, {"a": 1_000.0, "b": 5_000.0})
        self.assertEqual(failures, [])
        self.assertTrue(any("new benchmark" in note for note in notes))

    def test_vanished_benchmark_fails(self):
        # Catches: a deleted/renamed benchmark looking like "no regression".
        failures, _ = bb.compare({"a": 1_000.0, "gone": 1.0}, {"a": 1_000.0})
        self.assertEqual(len(failures), 1)
        self.assertIn("gone", failures[0])

    def test_non_positive_baseline_is_an_error(self):
        # Catches: division by zero turning into a crash or an infinite budget.
        with self.assertRaises(bb.BudgetError):
            bb.compare({"a": 0.0}, {"a": 1.0})


class NamedBaselineTest(unittest.TestCase):
    """The same-runner A/B: one Criterion tree, two `--save-baseline` names."""

    def test_two_names_in_one_tree_are_collected_separately(self):
        # Catches: reading `new` for the candidate, which the baseline run of the
        # same job overwrites - the comparison would then be baseline vs baseline.
        with tempfile.TemporaryDirectory() as tmp:
            write_estimate(tmp, "a", 1_000.0, name="candidate")
            write_estimate(tmp, "a", 500.0, name="baseline")
            write_estimate(tmp, "a", 999.0, name="new")
            self.assertEqual(bb.collect(tmp, "candidate"), {"a": 1_000.0})
            self.assertEqual(bb.collect(tmp, "baseline"), {"a": 500.0})

    def test_a_missing_named_baseline_is_an_error_not_a_bootstrap(self):
        # Catches: the baseline run silently producing nothing, which would turn
        # the gate into "no baseline, nothing compared" and always pass.
        with tempfile.TemporaryDirectory() as tmp:
            write_estimate(tmp, "a", 1_000.0, name="candidate")
            with self.assertRaises(bb.BudgetError):
                bb.collect(tmp, "baseline")

    def test_cli_compares_the_two_names(self):
        # Catches: the flags being accepted but ignored.
        with tempfile.TemporaryDirectory() as tmp:
            write_estimate(tmp, "a", 2_000.0, name="candidate")
            write_estimate(tmp, "a", 1_000.0, name="baseline")
            self.assertEqual(
                bb.main(["--current-dir", tmp, "--current-name", "candidate",
                         "--baseline-dir", tmp, "--baseline-name", "baseline"]),
                1,
            )
            self.assertEqual(
                bb.main(["--current-dir", tmp, "--current-name", "candidate",
                         "--baseline-dir", tmp, "--baseline-name", "baseline",
                         "--max-regression-pct", "150"]),
                0,
            )

    def test_cli_fails_when_the_named_baseline_is_absent(self):
        # Catches: an absent named baseline being read as an empty baseline.
        with tempfile.TemporaryDirectory() as tmp:
            write_estimate(tmp, "a", 1_000.0, name="candidate")
            self.assertEqual(
                bb.main(["--current-dir", tmp, "--current-name", "candidate",
                         "--baseline-dir", tmp, "--baseline-name", "baseline"]),
                1,
            )


class CliTest(unittest.TestCase):
    def test_exit_codes_and_bootstrap_message(self):
        # Catches: a missing baseline failing the first run after this lands.
        with tempfile.TemporaryDirectory() as cur:
            write_estimate(cur, "a", 1_000.0)
            self.assertEqual(bb.main(["--current-dir", cur]), 0)
            with tempfile.TemporaryDirectory() as base:
                write_estimate(base, "a", 500.0)
                self.assertEqual(bb.main(["--current-dir", cur, "--baseline-dir", base]), 1)
                self.assertEqual(
                    bb.main(["--current-dir", cur, "--baseline-dir", base, "--max-regression-pct", "150"]), 0
                )

    def test_missing_current_artifacts_exit_non_zero(self):
        # Catches: a bench step that produced nothing exiting 0.
        self.assertEqual(bb.main(["--current-dir", "/nonexistent/criterion"]), 1)

    def test_dump_baseline_writes_the_collected_map(self):
        # Catches: a baseline that cannot be bootstrapped from a real run.
        with tempfile.TemporaryDirectory() as cur, tempfile.TemporaryDirectory() as out:
            write_estimate(cur, "a", 1_234.0)
            target = pathlib.Path(out) / "baseline.json"
            self.assertEqual(bb.main(["--current-dir", cur, "--dump-baseline", str(target)]), 0)
            self.assertEqual(json.loads(target.read_text(encoding="utf-8")), {"a": 1_234.0})


if __name__ == "__main__":
    unittest.main()
