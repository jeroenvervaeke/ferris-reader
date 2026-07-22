#!/usr/bin/env python3
"""Compare bottleneck aggregates in two ferris-reader TTFR profile records."""

import argparse
import json
from pathlib import Path
from typing import Any


SCHEMA = "ferris-reader.ttfr-profile.v1"


def load_record(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as file:
        record = json.load(file)
    if record.get("schema") != SCHEMA:
        raise SystemExit(f"{path}: expected schema {SCHEMA!r}")
    if len(record.get("runs", [])) < 5:
        raise SystemExit(f"{path}: profile records need at least five runs")
    return record


def stages(record: dict[str, Any]) -> dict[str, dict[str, Any]]:
    return {stage["name"]: stage for stage in record["summary"]["stages"]}


def delta(base: int, candidate: int) -> str:
    difference = candidate - base
    percent = "n/a" if base == 0 else f"{difference / base:+.1%}"
    return f"{difference:+,} ({percent})"


def source(record: dict[str, Any]) -> str:
    commit = record["source"].get("git_commit") or "unknown"
    fingerprint = record["source"].get("tree_fingerprint") or "unknown"
    dirty = " + dirty" if record["source"].get("working_tree_dirty") else ""
    return f"{commit[:12]} / {fingerprint}{dirty}"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    base = load_record(args.base)
    candidate = load_record(args.candidate)
    base_stages = stages(base)
    candidate_stages = stages(candidate)
    names = sorted(
        base_stages.keys() | candidate_stages.keys(),
        key=lambda name: candidate_stages.get(name, {}).get("self_us", {}).get("median", 0),
        reverse=True,
    )

    print("# TTFR profile comparison\n")
    print("| | Base | Candidate |")
    print("| --- | --- | --- |")
    print(f"| File | `{args.base}` | `{args.candidate}` |")
    print(f"| Source | `{source(base)}` | `{source(candidate)}` |")
    print(f"| Cache | {base['configuration']['cache']} | {candidate['configuration']['cache']} |")
    print(f"| Runs | {len(base['runs'])} | {len(candidate['runs'])} |")
    print("\n## Median stage totals\n")
    print("| Stage | Base self (µs) | Candidate self (µs) | Self delta | Inclusive delta |")
    print("| --- | ---: | ---: | ---: | ---: |")
    for name in names:
        base_stage = base_stages.get(name, {})
        candidate_stage = candidate_stages.get(name, {})
        base_self = base_stage.get("self_us", {}).get("median", 0)
        candidate_self = candidate_stage.get("self_us", {}).get("median", 0)
        base_inclusive = base_stage.get("inclusive_us", {}).get("median", 0)
        candidate_inclusive = candidate_stage.get("inclusive_us", {}).get("median", 0)
        print(
            f"| `{name}` | {base_self:,} | {candidate_self:,} | "
            f"{delta(base_self, candidate_self)} | {delta(base_inclusive, candidate_inclusive)} |"
        )


if __name__ == "__main__":
    main()
