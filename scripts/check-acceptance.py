"""Fail closed when a matrix entry, commit or part of the resource report is missing."""
import json
import math
from pathlib import Path
import sys


CELLS = {
    "dotnet-ubuntu-24.04-8.0", "dotnet-ubuntu-24.04-10.0-tls",
    "dotnet-macos-15-10.0", "windows-2025-nuget-dotnet8",
    "node-22.14.0-10.9.2", "node-24.16.0-11.15.0", "node-26.15.1-11.21.3",
    "python-24.3.1-6.2.0", "python-25.3-6.2.0", "python-26.3.1-7.0.0",
}
RESOURCES = {"service-index", "flat", "registration", "search", "npm", "pypi"}


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def check(root, sha):
    found = {p.name.removeprefix("cell-") for p in root.glob("cell-*")}
    require(found == CELLS, f"Missing {sorted(CELLS - found)}, unexpected {sorted(found - CELLS)}")
    for cell in sorted(CELLS):
        require((root / ("cell-" + cell) / "passed.txt").read_text().strip() == sha,
                f"Wrong commit for {cell}")
        print("Passed", cell, sha)

    report = json.loads((root / "bench-results.json").read_text())
    require(report["commit"] == sha, "Benchmark commit mismatch")
    require(report["mode"] == "container (2 vCPU, 1 GiB)" and report["large_mib"] == 200,
            "Unexpected resource profile")
    require(report["clients"] == dict(dotnet="8.0.301", node="v24.16.0", npm="11.15.0",
                                      python="3.14.6", pip="26.3.1", twine="7.0.0"),
            "Unexpected mixed client versions")
    m = report["metadata"]
    require(set(m["by_resource"]) == RESOURCES and m["concurrency"] == 16
            and m["seconds"] >= 14.99 and m["errors"] == 0, "Incomplete metadata load")
    require(m["all"]["requests"] == sum(row["requests"] for row in m["by_resource"].values()),
            "Inconsistent request counts")
    for key, row in [*m["by_resource"].items(), ("all", m["all"])]:
        require(row["requests"] > 0 and 0 < row["p50_ms"] <= row["p95_ms"] <= row["p99_ms"]
                <= row["max_ms"] < math.inf, f"Missing or invalid latency data for {key}")
    for key in ("idle_rss_mib", "loaded_rss_mib", "startup_s", "metadata_cpu_seconds"):
        require(0 < report[key] < math.inf, f"Invalid measurement for {key}")
    for key in ("upload_large", "download_large"):
        t = report[key]
        require(t["samples"] > 0 and 0 < t["before_mib"] <= t["peak_mib"] < math.inf
                and t["seconds"] > 0, f"Incomplete transfer data for {key}")
    print("Mixed publication, private dependencies and measurements passed", sha)


if __name__ == "__main__":
    check(Path(sys.argv[1]), sys.argv[2])
