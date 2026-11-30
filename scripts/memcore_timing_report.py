#!/usr/bin/env python3
"""Run the three opt-in release workloads serially and retain their measurements."""

import argparse
import json
import os
import platform
import re
import statistics
import subprocess
from pathlib import Path

CASES = (
    "search::tests::impression_benchmark::full_hybrid_search_default_zero_timing_report",
    "near_dup::tests::near_duplicate_raw_pairs_timing_report",
    "store::snapshot_import::tests::snapshot_import_scaling_report",
)


def read_metrics(output):
    metrics = {}
    imports = {}
    families = set()
    for line in output.splitlines():
        if line.startswith("benchmark=full_hybrid_search_default0 "):
            record = dict(field.split("=", 1) for field in line.split())
            metrics["Hybrid search, mean per call"] = float(record["ns_per_call"]) / 1e6
            families.add("search")
        elif line.startswith("{"):
            record = json.loads(line)
            if record.get("benchmark") == "near_duplicate_raw_pairs":
                name = f"Near duplicates, {record['rows']} rows, {record['distribution']}"
                metrics[name] = record["p50_ns"] / 1e6
                families.add("near duplicates")
            elif record.get("report") == "snapshot_import_scaling" and record["mode"] == "timing_off":
                imports.setdefault(record["rows"], []).append(record["import_total_ns"])
                families.add("import")
    if len(families) != len(CASES):
        raise ValueError(f"Missing workload output (found {sorted(families)})")
    for rows, samples in imports.items():
        metrics[f"Snapshot import, {rows} rows"] = statistics.median(samples) / 1e6
    return metrics


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--previous", type=Path)
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    log = args.directory / "workloads.log"
    with log.open("w") as stream:
        subprocess.run(["cargo", "test", "--release", "--locked", "-p", "memcore", "--lib", "--",
                        "--ignored", "--exact", "--test-threads=1", "--show-output", *CASES],
                       stdout=stream, check=True)
    output = log.read_text()
    for case in CASES:
        if f"test {case} ... ok" not in output.splitlines():
            raise ValueError(f"Timing test did not pass: {case}")
    metrics = read_metrics(output)
    host = [platform.system(), platform.machine(), os.getenv("ImageOS", "local")]
    compiler = subprocess.check_output(["rustc", "-V"], text=True).strip()
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    report = {"schema": 1, "commit": sha, "host": host, "rustc": compiler, "metrics_ms": metrics}
    (args.directory / "timings.json").write_text(json.dumps(report, indent=2) + "\n")
    previous = {}
    if args.previous and args.previous.exists():
        candidate = json.loads(args.previous.read_text())
        prior_sha = candidate.get("commit", "")
        comparable = all(candidate.get(k) == report[k] for k in ("schema", "host", "rustc"))
        if comparable and re.fullmatch(r"[0-9a-f]{40}", prior_sha) and prior_sha != sha:
            ancestry = subprocess.run(["git", "merge-base", "--is-ancestor", prior_sha, sha])
            if ancestry.returncode == 0:
                previous = candidate
    baseline = previous.get("metrics_ms", {})
    print(f"Release-mode memcore workloads on {' / '.join(host)} at `{sha[:12]}`.")
    if previous:
        print(f"Compared with `{previous['commit'][:12]}` on the same runner image family and compiler.")
    print("\n| Workload | Time (ms) | Change |\n|---|---:|---:|")
    for name, value in metrics.items():
        prior = baseline.get(name)
        change = f"{(value / prior - 1) * 100:+.1f}%" if prior else "—"
        print(f"| {name} | {value:.3f} | {change} |")


if __name__ == "__main__":
    main()
