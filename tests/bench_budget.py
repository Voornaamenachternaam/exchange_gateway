#!/usr/bin/env python3
"""Fail a benchmark run that regressed past a budget against the stored baseline.

ADDITIONAL_TESTS A5. `cargo bench --save-baseline` records numbers but nothing
compares them, so a 3x slowdown in a hot path stayed green. This compares the
Criterion `estimates.json` medians of the current run with a baseline measured
on the SAME runner in the same job (`--baseline-dir`), because two hosted
runners are not the same machine: comparing an artifact recorded elsewhere made
the gate reject unchanged code (a +118.9% "regression" that passed at -9.1% on
the next attempt of the same commit).

Fail-closed by design:
  * an unreadable or malformed `estimates.json` is an ERROR, never a skip (a
    skipped benchmark cannot fail the gate);
  * a benchmark that disappears from the current run is an ERROR (a deleted
    benchmark would otherwise look like "no regression");
  * a missing baseline is NOT an error: the first run after this lands
    bootstraps it, and the message says so.

Usage:
    bench_budget.py --current-dir DIR [--current-name new]
                    [--baseline-dir DIR] [--baseline-name new]
                    [--max-regression-pct 20] [--min-delta-ns 100]
                    [--status-file FILE] [--dump-baseline FILE]

A `cargo bench --save-baseline NAME` run writes both `<bench>/new/` and
`<bench>/NAME/`, so the same Criterion directory can hold the candidate and the
baseline revision of one job under two names.

Environment: BENCH_MAX_REGRESSION_PCT, BENCH_MIN_DELTA_NS.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import sys

ESTIMATE_NAME = "estimates.json"
DEFAULT_NAME = "new"


class BudgetError(Exception):
    """The inputs cannot be compared, so the gate must stop rather than pass."""


def _median_ns(path):
    try:
        estimate = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise BudgetError(f"cannot read {path}: {error}") from error
    except json.JSONDecodeError as error:
        raise BudgetError(f"{path} is not JSON: {error}") from error
    median = estimate.get("median") if isinstance(estimate, dict) else None
    value = median.get("point_estimate") if isinstance(median, dict) else None
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        raise BudgetError(f"{path} has no numeric median.point_estimate")
    return float(value)


def collect(root, name=DEFAULT_NAME):
    """{benchmark id: median nanoseconds} for every `<id>/<name>/estimates.json`."""
    root = pathlib.Path(root)
    if not root.is_dir():
        raise BudgetError(f"no benchmark artifacts at {root}")
    found = {}
    for path in sorted(root.rglob(f"{name}/{ESTIMATE_NAME}")):
        benchmark = path.parent.parent.relative_to(root).as_posix()
        if benchmark in found:
            raise BudgetError(f"duplicate benchmark id {benchmark!r} under {root}")
        found[benchmark] = _median_ns(path)
    if not found:
        raise BudgetError(f"no `{name}/{ESTIMATE_NAME}` under {root}")
    return found


def compare(baseline, current, max_regression_pct=20.0, min_delta_ns=100.0):
    """Regression messages and informational notes for two collected maps."""
    failures, notes = [], []
    budget = 1.0 + (max_regression_pct / 100.0)
    for benchmark, now in sorted(current.items()):
        before = baseline.get(benchmark)
        if before is None:
            notes.append(f"{benchmark}: new benchmark, no baseline yet ({now:.0f} ns)")
            continue
        if before <= 0:
            raise BudgetError(f"{benchmark}: baseline median is not positive ({before!r})")
        delta = now - before
        if delta >= min_delta_ns and now > before * budget:
            failures.append(
                f"{benchmark}: {before:.0f} ns -> {now:.0f} ns "
                f"({(now / before - 1.0) * 100.0:+.1f}%, budget {max_regression_pct:.0f}%)"
            )
    for benchmark in sorted(set(baseline) - set(current)):
        # A benchmark that vanished looks exactly like "no regression", so it
        # must stop the gate rather than pass silently.
        failures.append(f"{benchmark}: in the baseline but missing from this run (benchmark deleted or renamed)")
    return failures, notes


def summarise(baseline, current, failures, notes, max_regression_pct, status=""):
    lines = [
        f"Benchmark budget: {len(current)} benchmark(s), max regression {max_regression_pct:.0f}%",
    ]
    if status:
        lines.append(f"Baseline source: {status}")
    if not baseline:
        lines.append("No baseline available: this run bootstraps it (nothing to compare).")
    lines.extend(f"note: {note}" for note in notes)
    lines.extend(f"::error::{failure}" for failure in failures)
    compared = {k: current[k] / baseline[k] - 1.0 for k in current if k in baseline}
    if compared:
        name = max(compared, key=compared.__getitem__)
        lines.append(f"worst change: {name} {compared[name] * 100.0:+.1f}%")
    return "\n".join(lines)


def _write(path, mapping):
    pathlib.Path(path).write_text(json.dumps(mapping, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--current-dir", required=True)
    parser.add_argument("--current-name", default=DEFAULT_NAME, help="Criterion baseline name of the candidate")
    parser.add_argument("--baseline-dir", default="")
    parser.add_argument("--baseline-name", default=DEFAULT_NAME, help="Criterion baseline name of the reference")
    parser.add_argument("--max-regression-pct", default=os.environ.get("BENCH_MAX_REGRESSION_PCT", "20"))
    parser.add_argument("--min-delta-ns", default=os.environ.get("BENCH_MIN_DELTA_NS", "100"))
    parser.add_argument("--status-file", default="", help="file holding a note about the baseline download")
    parser.add_argument("--dump-baseline", default="", help="write the current medians as a baseline JSON")
    args = parser.parse_args(argv)

    status = ""
    if args.status_file and pathlib.Path(args.status_file).is_file():
        status = pathlib.Path(args.status_file).read_text(encoding="utf-8").strip()

    try:
        current = collect(args.current_dir, args.current_name)
        baseline = (
            collect(args.baseline_dir, args.baseline_name)
            if args.baseline_dir and pathlib.Path(args.baseline_dir).is_dir()
            else {}
        )
        failures, notes = compare(
            baseline, current, float(args.max_regression_pct), float(args.min_delta_ns)
        )
    except BudgetError as error:
        print(f"::error::benchmark budget cannot be evaluated: {error}", file=sys.stderr)
        return 1
    except ValueError as error:
        print(f"::error::benchmark budget misconfigured: {error}", file=sys.stderr)
        return 1

    print(summarise(baseline, current, failures, notes, float(args.max_regression_pct), status))
    if args.dump_baseline:
        _write(args.dump_baseline, current)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
