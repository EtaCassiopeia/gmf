#!/usr/bin/env python3
"""Compare GMF with stock gRPC servers on one Linux machine.

Modes:
  probes    correctness checks (tower ConcurrencyLimit under GMF, connection-permit leak)
  sweep     throughput vs number of client HTTP/2 connections, plus fixed-rate latency
  syscalls  strace syscall counts per request

Server and client are pinned to disjoint CPU sets so the load generator does not
steal cycles from the server. Every server gets the same number of cores.
"""

import argparse
import json
import re
import os
import signal
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

PROTO = "examples/proto/helloworld/helloworld.proto"
IMPORT = "examples/proto"
CALL = "helloworld.Greeter.SayHello"
DATA = '{"name":"world"}'
BIN = Path("target/release")


def servers(server_cpus: str, cores: int) -> dict:
    """name -> (argv, extra env). Every server is limited to `cores` cores."""
    gmf_env = {"GMF_CORES": str(cores)}
    return {
        "gmf-monoio": ([str(BIN / "helloworld-gmf-server")], gmf_env),
        "gmf-tokio": ([str(BIN / "helloworld-gmf-tokio-server")], gmf_env),
        "gmf-tokio-nagle": ([str(BIN / "helloworld-gmf-tokio-server")], {**gmf_env, "GMF_NODELAY": "0"}),
        "tonic": ([str(BIN / "helloworld-tonic-server")], {"TOKIO_WORKER_THREADS": str(cores)}),
        # tonic's own server, one pinned current-thread runtime per core (GMF's topology).
        "tonic-per-core": ([str(BIN / "helloworld-tonic-per-core-server")], {"GMF_CORES": str(cores)}),
        "tonic+tower": (
            [str(BIN / "helloworld-tonic-tower-server")],
            {"TOKIO_WORKER_THREADS": str(cores)},
        ),
        "grpc-go": (["./greeter-go", "-port", "{port}"], {"GOMAXPROCS": str(cores)}),
    }


class Server:
    def __init__(self, name, argv, env, port, cpus, wrap=None, ready_log=None,
                 log_dir=Path("bench-results/logs")):
        self.name, self.port = name, port
        log_dir.mkdir(parents=True, exist_ok=True)
        self.log_path = log_dir / f"{name}-{port}.log"
        argv = [a.replace("{port}", str(port)) for a in argv]
        cmd = (wrap or []) + ["taskset", "-c", cpus] + argv
        full_env = {**os.environ, **env, "GRPC_PORT": str(port)}
        self.log = open(self.log_path, "w")
        self.proc = subprocess.Popen(
            cmd, env=full_env, stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True
        )
        self._wait_listening(ready_log)

    def _wait_listening(self, ready_log):
        deadline = time.time() + 15
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"{self.name} exited at startup, see {self.log_path}")
            if ready_log:
                # Wait for the server's own log line instead of connecting: a test
                # connection would itself take one of the slots being measured.
                if ready_log in self.log_path.read_text():
                    time.sleep(0.3)
                    return
                time.sleep(0.1)
                continue
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=0.2):
                    time.sleep(0.3)
                    return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError(f"{self.name} did not listen on {self.port}")

    def alive(self) -> bool:
        return self.proc.poll() is None

    def stop(self, sig=signal.SIGKILL):
        if self.alive():
            os.killpg(self.proc.pid, sig)
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(self.proc.pid, signal.SIGKILL)
            self.proc.wait()
        self.log.close()
        time.sleep(1)


def ghz(port, client_cpus, *args) -> dict:
    cmd = [
        "taskset", "-c", client_cpus,
        "ghz", "--insecure", "--proto", PROTO, "--import-paths", IMPORT,
        "--call", CALL, "-d", DATA, "--format", "json",
        "--cpus", str(len(client_cpus.split(","))),
        *map(str, args), f"127.0.0.1:{port}",
    ]
    out = subprocess.run(cmd, capture_output=True, text=True)
    try:
        return json.loads(out.stdout)
    except json.JSONDecodeError:
        return {"error": (out.stdout + out.stderr)[-500:]}


# One SayHello request as a gRPC message: 5-byte prefix (not compressed, length 7)
# followed by the protobuf HelloRequest{name: "world"} = 0x0a 0x05 "world".
GRPC_BODY = bytes([0, 0, 0, 0, 7, 0x0A, 0x05]) + b"world"


def h2load(port, client_cpus, conns, in_flight, duration_s) -> dict:
    """Throughput with h2load (C, nghttp2): far cheaper per request than ghz."""
    body = Path("bench-results/sayhello.bin")
    body.write_bytes(GRPC_BODY)
    threads = min(len(client_cpus.split(",")), conns)
    cmd = [
        "taskset", "-c", client_cpus, "h2load",
        "-D", str(duration_s), "--warm-up-time", "1",
        "-c", str(conns), "-m", str(max(1, in_flight // conns)), "-t", str(threads),
        "-d", str(body), "-H", "content-type: application/grpc", "-H", "te: trailers",
        f"http://127.0.0.1:{port}/helloworld.Greeter/SayHello",
    ]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    rps = re.search(r"finished in [^,]+, ([\d.]+) req/s", out)
    req = re.search(r"requests: (\d+) total, \d+ started, \d+ done, (\d+) succeeded, (\d+) failed", out)
    if not (rps and req):
        return {"rps": 0.0, "succeeded": 0, "failed": 0, "error": out[-500:]}
    return {"rps": float(rps.group(1)), "succeeded": int(req.group(2)), "failed": int(req.group(3))}


def cpu_seconds(pid: int) -> float:
    """utime + stime of the whole process (all threads), from /proc."""
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def summarize(r: dict) -> dict:
    if "error" in r and "rps" not in r:
        return {"rps": 0.0, "p50_ms": None, "p99_ms": None, "ok": 0, "total": 0, "error": r["error"]}
    lat = {int(x["percentage"]): x["latency"] / 1e6 for x in r.get("latencyDistribution") or []}
    codes = r.get("statusCodeDistribution") or {}
    return {
        "rps": r.get("rps", 0.0),
        "p50_ms": lat.get(50),
        "p90_ms": lat.get(90),
        "p99_ms": lat.get(99),
        "ok": codes.get("OK", 0),
        "total": sum(codes.values()),
        "codes": codes,
        "errors": r.get("errorDistribution") or {},
    }


def mode_probes(a, out):
    res = {}

    # 1. tower ConcurrencyLimit wrapped around the service, served by GMF vs tonic.
    for name, binary, env in [
        ("gmf+ConcurrencyLimit", "helloworld-gmf-tower-server", {"GMF_CORES": "1"}),
        ("tonic+ConcurrencyLimit", "helloworld-tonic-tower-server", {"TOKIO_WORKER_THREADS": "1"}),
    ]:
        s = Server(name, [str(BIN / binary)], env, 51000, a.server_cpus.split(",")[0])
        r = summarize(ghz(51000, a.client_cpus, "-n", 200, "-c", 10, "--connections", 1, "-t", "2s"))
        r["server_alive_after"] = s.alive()
        s.stop()
        r["panic_in_log"] = "poll_ready must be called first" in s.log_path.read_text()
        res[name] = r
        print(name, json.dumps(r))

    # 2. Connection permits: open more short-lived connections, one after another,
    #    than max_connections. Each closes before the next opens, so a correct
    #    server never has more than one open and should accept all of them.
    limit, attempts = 20, 40
    for name, binary in [("gmf-tokio", "helloworld-gmf-tokio-server"), ("gmf-monoio", "helloworld-gmf-server")]:
        s = Server(name, [str(BIN / binary)], {"GMF_CORES": "1", "GMF_MAX_CONN": str(limit), "RUST_LOG": "info"}, 51001,
                   a.server_cpus.split(",")[0], ready_log="accepting connections")
        outcome = []
        for _ in range(attempts):
            r = summarize(ghz(51001, a.client_cpus, "-n", 1, "-c", 1, "--connections", 1, "-t", "2s"))
            outcome.append(1 if r["ok"] == 1 else 0)
        s.stop()
        first_fail = outcome.index(0) + 1 if 0 in outcome else None
        res[f"permit-leak/{name}"] = {
            "max_connections": limit, "sequential_connections": attempts,
            "succeeded": sum(outcome), "first_failure_at": first_fail, "pattern": "".join(map(str, outcome)),
        }
        print(name, res[f"permit-leak/{name}"])

    (out / "probes.json").write_text(json.dumps(res, indent=2))


def mode_sweep(a, out):
    cores = len(a.server_cpus.split(","))
    results = {}
    port = 52000
    for name, (argv, env) in servers(a.server_cpus, cores).items():
        if a.only and name not in a.only.split(","):
            continue
        port += 1
        s = Server(name, argv, env, port, a.server_cpus)
        ghz(port, a.client_cpus, "-z", "3s", "-c", 64, "--connections", 4)  # warmup
        entry = {"throughput": {}, "latency": None, "crashed": False}
        for conns in [int(c) for c in a.connections.split(",")]:
            reps = []
            for _ in range(a.reps):
                c0, t0 = cpu_seconds(s.proc.pid), time.time()
                r = h2load(port, a.client_cpus, conns, a.concurrency, a.duration_s)
                c1, t1 = cpu_seconds(s.proc.pid), time.time()
                r["server_cores_busy"] = round((c1 - c0) / (t1 - t0), 2)
                r["server_cpu_us_per_req"] = round((c1 - c0) * 1e6 / max(r["succeeded"], 1), 2)
                reps.append(r)
            med = statistics.median(r["rps"] for r in reps)
            # Latency percentiles under the same load shape, from ghz (h2load has none).
            pct = summarize(ghz(port, a.client_cpus, "-z", f"{a.duration_s}s", "-c", a.concurrency,
                                "--connections", conns))
            entry["throughput"][conns] = {
                "median_rps": med,
                "median_cpu_us_per_req": statistics.median(r["server_cpu_us_per_req"] for r in reps),
                "median_cores_busy": statistics.median(r["server_cores_busy"] for r in reps),
                "runs": reps,
                "ghz": pct,
            }
            print(f"{name:16s} conns={conns:3d} h2load_rps={med:10.0f} "
                  f"cpu_us/req={entry['throughput'][conns]['median_cpu_us_per_req']} "
                  f"cores={entry['throughput'][conns]['median_cores_busy']} "
                  f"ghz_p50={pct['p50_ms']} ghz_p99={pct['p99_ms']}", flush=True)
            if not s.alive():
                entry["crashed"] = True
                break
        # Latency at a fixed, unsaturated rate: what one request costs when nothing queues.
        if s.alive():
            entry["latency"] = summarize(ghz(port, a.client_cpus, "-z", f"{a.duration_s}s", "--rps", a.latency_rps,
                                             "-c", 16, "--connections", 4))
            print(f"{name:12s} latency@{a.latency_rps}rps {entry['latency']}", flush=True)
        s.stop()
        results[name] = entry
    (out / "sweep.json").write_text(json.dumps(results, indent=2))


def mode_syscalls(a, out):
    cores = len(a.server_cpus.split(","))
    n = 20000
    res = {}
    port = 53000
    for name, (argv, env) in servers(a.server_cpus, cores).items():
        port += 1
        trace = out / f"strace-{name}.txt"
        s = Server(name, argv, env, port, a.server_cpus, wrap=["strace", "-f", "-c", "-o", str(trace)])
        r = summarize(ghz(port, a.client_cpus, "-n", n, "-c", 64, "--connections", 4))
        s.stop(signal.SIGINT)  # strace writes its table when interrupted
        calls = {}
        for line in trace.read_text().splitlines():
            parts = line.split()
            # columns: % time, seconds, usecs/call, calls, [errors], syscall
            if len(parts) >= 5 and parts[0][0].isdigit() and parts[-1] != "total":
                calls[parts[-1]] = int(parts[3])
        total = sum(calls.values())
        top = dict(sorted(calls.items(), key=lambda kv: -kv[1])[:8])
        res[name] = {"requests_ok": r["ok"], "total_syscalls": total,
                     "syscalls_per_request": round(total / max(r["ok"], 1), 2), "top": top}
        print(name, res[name], flush=True)
    (out / "syscalls.json").write_text(json.dumps(res, indent=2))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["probes", "sweep", "syscalls"])
    p.add_argument("--server-cpus", default="0,1")
    p.add_argument("--client-cpus", default="2,3")
    p.add_argument("--connections", default="1,2,4,16,64")
    p.add_argument("--concurrency", type=int, default=128)
    p.add_argument("--duration-s", type=int, default=8)
    p.add_argument("--reps", type=int, default=3)
    p.add_argument("--latency-rps", type=int, default=5000)
    p.add_argument("--only", default="")
    p.add_argument("--out", default="bench-results")
    a = p.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    {"probes": mode_probes, "sweep": mode_sweep, "syscalls": mode_syscalls}[a.mode](a, out)


if __name__ == "__main__":
    sys.exit(main())
