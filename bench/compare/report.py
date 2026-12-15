#!/usr/bin/env python3
"""Render bench-results/*.json as Markdown (for the job summary and the artifact)."""

import json
import sys
from pathlib import Path


def load(d: Path, name: str):
    p = d / name
    return json.loads(p.read_text()) if p.exists() else None


def fmt(v):
    if v is None:
        return "-"
    return f"{v:,.2f}" if isinstance(v, float) else f"{v:,}"


def main(d: Path) -> str:
    out = ["# GMF vs stock gRPC servers", ""]
    env = d / "env.txt"
    if env.exists():
        out += ["```", env.read_text().strip(), "```", ""]

    probes = load(d, "probes.json")
    if probes:
        out += ["## Correctness probes", "",
                "| Probe | OK / total | Server alive | Panic in log |", "|---|---|---|---|"]
        for k, v in probes.items():
            if not k.startswith("permit-leak/"):
                out.append(f"| {k} | {v['ok']}/{v['total']} | {v['server_alive_after']} | {v['panic_in_log']} |")
        out += ["", "| Permit leak | max_connections | sequential connections | succeeded | first failure |",
                "|---|---|---|---|---|"]
        for k, v in probes.items():
            if k.startswith("permit-leak/"):
                out.append(f"| {k[len('permit-leak/'):]} | {v['max_connections']} | "
                           f"{v['sequential_connections']} | {v['succeeded']} | {v['first_failure_at'] or 'none'} |")
        out.append("")

    sweep = load(d, "sweep.json")
    if sweep:
        conns = sorted({int(c) for e in sweep.values() for c in e["throughput"]})
        header = "| Server | " + " | ".join(f"{c} conn" for c in conns) + " |"
        rule = "|---|" + "---|" * len(conns)
        out += ["## Throughput (median RPS) vs client HTTP/2 connections", "", header, rule]
        for name, e in sweep.items():
            cells = [fmt(e["throughput"].get(str(c), {}).get("median_rps")) for c in conns]
            out.append(f"| {name}{' (crashed)' if e['crashed'] else ''} | " + " | ".join(cells) + " |")
        out += ["", "## Tail latency under saturation (first run, p99 ms)", "", header, rule]
        for name, e in sweep.items():
            cells = [fmt((e["throughput"].get(str(c), {}).get("runs") or [{}])[0].get("p99_ms")) for c in conns]
            out.append(f"| {name} | " + " | ".join(cells) + " |")
        out += ["", "## Latency at a fixed unsaturated rate", "",
                "| Server | achieved RPS | p50 ms | p90 ms | p99 ms | OK / total |", "|---|---|---|---|---|---|"]
        for name, e in sweep.items():
            lat = e.get("latency")
            if lat:
                out.append(f"| {name} | {fmt(lat['rps'])} | {fmt(lat['p50_ms'])} | {fmt(lat.get('p90_ms'))} | "
                           f"{fmt(lat['p99_ms'])} | {lat['ok']}/{lat['total']} |")
        out.append("")

    sc = load(d, "syscalls.json")
    if sc:
        out += ["## Syscalls per request (strace -f -c)", "",
                "| Server | requests | syscalls / request | top syscalls |", "|---|---|---|---|"]
        for name, v in sc.items():
            top = ", ".join(f"{k} {n:,}" for k, n in list(v["top"].items())[:5])
            out.append(f"| {name} | {v['requests_ok']:,} | {v['syscalls_per_request']} | {top} |")
        out.append("")
    return "\n".join(out)


if __name__ == "__main__":
    print(main(Path(sys.argv[1] if len(sys.argv) > 1 else "bench-results")))
