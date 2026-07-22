#!/usr/bin/env python3
"""Compare two ferris-reader.ttfr.v1 benchmark records."""

import argparse
import json
from pathlib import Path
from typing import Any


SCHEMA = "ferris-reader.ttfr.v1"


def load_record(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as file:
        record = json.load(file)
    if record.get("schema") != SCHEMA:
        raise SystemExit(f"{path}: expected schema {SCHEMA!r}")
    if len(record.get("runs", [])) < 5:
        raise SystemExit(f"{path}: TTFR records need at least five runs")
    return record


def nested(record: dict[str, Any], *keys: str) -> int:
    value: Any = record
    for key in keys:
        value = value[key]
    if not isinstance(value, int):
        raise TypeError(f"{'.'.join(keys)} is not an integer")
    return value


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

    print("# TTFR comparison\n")
    print("| | Base | Candidate |")
    print("| --- | --- | --- |")
    print(f"| File | `{args.base}` | `{args.candidate}` |")
    print(f"| Source | `{source(base)}` | `{source(candidate)}` |")
    print(
        "| Cache | "
        f"{base['configuration']['cache']} | "
        f"{candidate['configuration']['cache']} |"
    )
    print(f"| Runs | {len(base['runs'])} | {len(candidate['runs'])} |")

    rows = [
        ("TTFR readable", ("summary", "readable", "elapsed_ms", "median")),
        ("TTFR complete", ("summary", "complete", "elapsed_ms", "median")),
        ("Open", ("summary", "phases_ms", "open", "median")),
        ("Target", ("summary", "phases_ms", "target", "median")),
        ("Images", ("summary", "phases_ms", "images", "median")),
        ("Present (cumulative)", ("summary", "phases_ms", "present", "median")),
        ("Readable SD read", ("summary", "readable", "sd_read_ms", "median")),
        ("Readable SD write", ("summary", "readable", "sd_write_ms", "median")),
        ("Readable SD metadata", ("summary", "readable", "sd_metadata_ms", "median")),
        ("Complete SD read", ("summary", "complete", "sd_read_ms", "median")),
        ("Complete SD write", ("summary", "complete", "sd_write_ms", "median")),
        ("Complete SD metadata", ("summary", "complete", "sd_metadata_ms", "median")),
    ]
    print("\n## Median timings\n")
    print("| Metric | Base (ms) | Candidate (ms) | Candidate − base |")
    print("| --- | ---: | ---: | ---: |")
    for label, keys in rows:
        base_value = nested(base, *keys)
        candidate_value = nested(candidate, *keys)
        print(
            f"| {label} | {base_value:,} | {candidate_value:,} | "
            f"{delta(base_value, candidate_value)} |"
        )


if __name__ == "__main__":
    main()
