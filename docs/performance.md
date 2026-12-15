# Performance Report: GMF vs tonic, tonic + tower, and grpc-go

This report compares GMF with the stock Rust and Go gRPC servers on the same Linux machine, explains where the difference comes from, and lists where GMF is *not* faster. Everything here can be reproduced with `.github/workflows/compare.yml` (see [Reproducing](#reproducing)).

## Summary

On a 2-core budget, with a trivial unary handler:

| | GMF (monoio) | GMF (tokio) | tonic | tonic + tower | grpc-go |
|---|---|---|---|---|---|
| Requests/s, 4 client connections | 327,136 | **338,436** | 158,668 | 152,980 | 160,342 |
| Requests/s, 1 client connection | **168,880** | 165,264 | 101,540 | 95,996 | 135,974 |
| Server CPU per request, 4 connections | 5.4 µs | 5.7 µs | 13.9 µs | 14.4 µs | 13.7 µs |
| Syscalls per request | **0.38** | 0.58 | 1.35 | 1.38 | 1.26 |
| `futex` calls per 20,000 requests | 4 | 2 | 4,320 | 4,933 | 4,939 |
| p99 at a fixed 5,000 req/s | 1.03 ms | 0.94 ms | 0.87 ms | 0.89 ms | 0.89 ms |

- With enough client connections, GMF serves **~2.1× tonic's throughput at ~2.4× less CPU per request**.
- The gain comes from **thread-per-core scheduling, not from io_uring**: GMF on tokio/epoll is as fast as GMF on monoio/io_uring.
- **Most of the gain is the topology, not GMF's transport.** Running stock `tonic::transport::Server` on one pinned current-thread runtime per core closes 73–94% of the CPU-per-request gap to GMF (see [Topology or transport?](#topology-or-transport)).
- **One HTTP/2 connection is served by one core.** GMF still beat tonic on one connection here, but it used only 0.75 of its 2 cores.
- tower middleware (LoadShed + ConcurrencyLimit + Timeout) costs tonic **3–5%**.

## Method

| | |
|---|---|
| Machine | GitHub `ubuntu-24.04` runner, 4 vCPU (2 cores × SMT), Intel Xeon 6975P-C, kernel 7.0, io_uring enabled |
| CPU budget | every server pinned to CPUs 0–1 (`taskset`); the load generator pinned to CPUs 2–3 |
| Server threads | GMF `num_cores(2)`; tonic `TOKIO_WORKER_THREADS=2`; Go `GOMAXPROCS=2` |
| Handler | `SayHello`, returns `"Hello {name}!"` |
| Throughput | `h2load` (nghttp2), 128 streams in flight spread over N connections, 8 s per run, median of 3 runs |
| Latency percentiles | `ghz`, same in-flight count, and a separate fixed-rate run at 5,000 req/s |
| Server CPU | `utime + stime` of the server process from `/proc/<pid>/stat`, divided by completed requests |
| Syscalls | `strace -f -c` over 20,000 requests, 64 in flight over 4 connections |

Servers compared:

| Name | What it is |
|---|---|
| `gmf-monoio` | `MonoioServer`: one monoio runtime per core, io_uring |
| `gmf-tokio` | `TokioServer`: one current-thread tokio runtime per core, epoll |
| `tonic` | `tonic::transport::Server` on the multi-threaded tokio runtime |
| `tonic+tower` | the same, with `LoadShed`, a global `ConcurrencyLimit(4096)` and a 5 s timeout |
| `grpc-go` | `google.golang.org/grpc` v1.67.1 with the same handler |
| `tonic-per-core` | unmodified `tonic::transport::Server`, one copy per core: a pinned thread with a current-thread tokio runtime and its own `SO_REUSEPORT` listener, fed through `serve_with_incoming` (added in a later run, see [Topology or transport?](#topology-or-transport)) |

Two harness choices matter for the results:

- **Throughput is measured with h2load, not ghz.** With ghz as the load generator, every server measured ~22k req/s at every connection count. On a different runner type, all five dropped together to ~12k. A result that follows the client machine is measuring the client: ghz runs a full Go gRPC client per request and saturated its 2 cores first. h2load sends a pre-encoded gRPC request and is cheap enough to saturate the servers.
- **Every server gets the same cores.** Without pinning, GMF defaults to the number of *physical* cores (2 on this runner), while tokio and Go use every logical CPU, including the ones the load generator needs.

## Results

### Throughput vs number of client connections

Median requests/s over 3 runs:

| Server | 1 conn | 2 conn | 4 conn | 16 conn | 64 conn |
|---|---|---|---|---|---|
| gmf-monoio | 168,880 | 198,824 | 327,136 | 332,238 | 234,173 |
| gmf-tokio | 165,264 | 273,560 | 338,436 | 326,782 | 240,031 |
| tonic | 101,540 | 159,723 | 158,668 | 148,994 | 133,875 |
| tonic+tower | 95,996 | 154,135 | 152,980 | 145,823 | 130,929 |
| grpc-go | 135,974 | 159,923 | 160,342 | 133,175 | 114,568 |

Server CPU per request (µs):

| Server | 1 conn | 2 conn | 4 conn | 16 conn | 64 conn |
|---|---|---|---|---|---|
| gmf-monoio | 4.97 | 4.91 | 5.43 | 6.77 | 9.60 |
| gmf-tokio | 5.11 | 5.68 | 5.74 | 6.89 | 9.37 |
| tonic | 18.15 | 13.52 | 13.86 | 14.94 | 16.77 |
| tonic+tower | 19.61 | 14.02 | 14.38 | 15.28 | 17.15 |
| grpc-go | 15.02 | 13.72 | 13.74 | 16.41 | 18.49 |

Server cores busy (out of 2):

| Server | 1 conn | 2 conn | 4 conn | 16 conn | 64 conn |
|---|---|---|---|---|---|
| gmf-monoio | 0.74 | 0.87 | 1.58 | 1.99 | 1.99 |
| gmf-tokio | 0.75 | 1.40 | 1.72 | 1.99 | 1.99 |
| tonic | 1.63 | 1.92 | 1.95 | 1.97 | 1.99 |
| grpc-go | 1.82 | 1.94 | 1.95 | 1.94 | 1.88 |

### Latency

At a fixed 5,000 req/s (16 workers, 4 connections), all servers are within noise of each other:

| Server | p50 | p90 | p99 |
|---|---|---|---|
| gmf-monoio | 0.16 ms | 0.26 ms | 1.03 ms |
| gmf-tokio | 0.15 ms | 0.24 ms | 0.94 ms |
| tonic | 0.17 ms | 0.27 ms | 0.87 ms |
| tonic+tower | 0.17 ms | 0.28 ms | 0.89 ms |
| grpc-go | 0.18 ms | 0.30 ms | 0.89 ms |

Under saturation (128 in flight, ghz), the p99 at 64 connections is 12.5 ms for GMF tokio, 12.9 ms for GMF monoio, 15.2 ms for tonic and 14.9 ms for grpc-go. Before `TCP_NODELAY` was enabled, GMF's p99 was 41 ms at the fixed rate and 44 ms under saturation; see [Nagle's algorithm](#nagles-algorithm).

### Syscalls

20,000 requests, 64 in flight over 4 connections:

| Server | Syscalls / request | Main syscalls |
|---|---|---|
| gmf-monoio | 0.38 | `io_uring_enter` 7,263 |
| gmf-tokio | 0.58 | `writev` 5,049, `recvfrom` 3,615, `epoll_wait` 2,457 |
| tonic | 1.35 | `writev` 13,482, `futex` 4,320, `epoll_wait` 3,763, `recvfrom` 3,426 |
| tonic+tower | 1.38 | same mix as tonic |
| grpc-go | 1.26 | `read` 6,072, `nanosleep` 5,171, `futex` 4,939, `write` 4,003 |

These counts reproduced within a few percent on a second runner type (Azure, Xeon Platinum 8573C).

## Why GMF is faster

All the servers share most of the work: HTTP/2 framing (hyper or Go's `http2`), protobuf decoding, and the handler. What differs is where a request runs and how many threads touch it.

```mermaid
sequenceDiagram
    participant K as Kernel socket
    participant W0 as Core 0
    participant W1 as Core 1
    Note over K,W1: tonic on multi-threaded tokio
    K->>W0: readable (epoll)
    W0->>W0: read, parse HTTP/2 frames
    W0->>W1: spawn stream task (may be stolen)
    W1->>W1: run handler, encode response
    W1->>W0: wake the connection task (futex if parked)
    W0->>K: writev
    Note over K,W1: GMF, thread-per-core
    K->>W0: readable (epoll or io_uring completion)
    W0->>W0: read, parse, run handler, encode
    W0->>K: one writev for many streams
```

**1. No cross-core hand-offs.** hyper spawns a task for every HTTP/2 stream. On tonic's multi-threaded runtime that task can run on another worker, and waking it, or waking the connection task back, is a cross-thread signal. When the target thread is parked, the signal is a `futex` syscall. tonic made 4,320 `futex` calls for 20,000 requests and grpc-go made 4,939. GMF made 2 (tokio) and 4 (monoio), all at startup. In GMF every task spawned on a core stays on that core (`spawn_local`), so no other thread ever needs waking.

**2. Better write batching.** Because the stream tasks of a connection run on the same core as the connection, their responses are ready when the connection is next polled and go out in one `writev`. tonic issued 2.7× as many `writev` calls for the same requests.

**3. No contended cache lines.** A task that moves between cores takes its waker, its reference counts and the connection's buffers with it, and the cache lines holding them move between cores too. On one core they stay in that core's L1/L2. This does not show up as a syscall, but it is part of the CPU-per-request gap (5.4 µs vs 13.9 µs at 4 connections).

**4. Less machinery per request.** `tonic::transport::Server` wraps each service in its own layers: gRPC timeout parsing, error recovery and per-connection service clones. GMF hands the tonic service straight to hyper. This accounts for the smaller part of the gap; see the next section.

**What io_uring adds.** monoio cuts syscalls from 0.58 to 0.38 per request compared with GMF on tokio: reads, writes and accepts are submitted and reaped through `io_uring_enter`. But CPU per request is the same (4.97 vs 5.11 µs at 1 connection), so syscalls were not the bottleneck in this test. monoio-compat also copies data between hyper's borrowed buffers and io_uring's owned buffers, which gives back part of the saving. io_uring should matter more with larger payloads, more connections per core, or features GMF does not use yet (registered buffers, multishot receive, `SQPOLL`).

## Topology or transport?

GMF changes two things at once: the topology (one pinned single-threaded runtime per core, `SO_REUSEPORT`, every task local) and the transport (GMF's accept loop and hyper glue instead of `tonic::transport::Server`). To separate them, a later run added `tonic-per-core`. It is tonic's unmodified server, run as one copy per core with GMF's topology. Its source is `examples/src/helloworld-tonic/per_core_server.rs`.

That run landed on a different runner type (AMD EPYC 9V74, Azure), so its absolute numbers are not comparable with the tables above. Compare within the table.

Requests/s (median of 3):

| Server | 1 conn | 2 conn | 4 conn | 16 conn | 64 conn |
|---|---|---|---|---|---|
| tonic | 109,137 | 131,035 | 120,641 | 102,613 | 77,275 |
| tonic-per-core | 125,184 | 162,240 | 195,008 | 173,517 | 116,204 |
| gmf-tokio | 134,592 | 196,544 | 217,280 | 208,523 | 143,409 |

Server CPU per request (µs), and the share of the tonic → GMF difference that the topology alone removes:

| Server | 1 conn | 2 conn | 4 conn | 16 conn | 64 conn |
|---|---|---|---|---|---|
| tonic | 17.12 | 16.70 | 18.52 | 21.90 | 29.12 |
| tonic-per-core | 6.89 | 6.94 | 11.53 | 12.97 | 19.35 |
| gmf-tokio | 6.23 | 5.72 | 9.08 | 10.79 | 15.68 |
| **explained by topology** | **94%** | **89%** | **74%** | **80%** | **73%** |

Syscalls per request: tonic 1.25 (3,520 `futex`), tonic-per-core **0.63 (2 `futex`)**, gmf-tokio 0.62 (2 `futex`). tonic-per-core also issues the same number of `writev` calls as GMF (5,123 vs 5,162, against tonic's 14,025).

So:

- **The topology is most of the win.** Moving tonic's own server to one runtime per core removes the cross-core wake-ups and the write fragmentation completely, and with them three-quarters or more of the extra CPU per request. Its p99 under saturation is as good as GMF's (19.5 ms vs 20.3 ms at 64 connections; tonic 23.3 ms).
- **GMF's transport is worth another 8–23% throughput** (1.1–1.2× tonic-per-core), from skipping tonic's per-request layers.
- **tonic-per-core keeps everything tonic offers.** Because it is tonic's own server, it calls `poll_ready`, accepts tower layers through `Server::layer`, supports TLS, keepalive, graceful shutdown with GOAWAY and multiple services. GMF lacks all of these today. It also has the same one-connection-per-core limit (0.76 cores busy at 1 connection), because that comes from the topology.

## Where GMF is not faster

**One connection uses one core.** `SO_REUSEPORT` assigns each connection to one core for its whole life, and all streams of that connection run there. gRPC clients usually multiplex all their calls over one or a few connections. At 1 connection GMF used 0.75 of its 2 cores, while tonic and grpc-go spread one connection's streams over both. GMF still served more requests on one core than tonic did on two, but on a machine with many cores and few clients most of GMF's cores would sit idle.

**The kernel's hash is not a load balancer.** At 2 connections, GMF monoio used only 0.87 cores: both connections hashed to the same core. GMF tokio, in the same run, got 1.40. With few connections the balance depends on luck.

**Many connections with little traffic each.** At 64 connections (2 requests in flight per connection), GMF dropped 30% from its peak and CPU per request rose from ~5.5 to ~9.5 µs. Each read, write and poll carries less work, and per-connection overhead dominates. tonic and grpc-go dropped too (16% and 29% from their peaks), from a lower base.

**Light load.** Below saturation all servers have the same latency. Thread-per-core changes how much CPU a request costs, not how long an idle server takes to answer.

## Nagle's algorithm

The first comparison run showed GMF with a 41 ms p99 at 5,000 req/s, against 0.87 ms for tonic. GMF did not set `TCP_NODELAY` on accepted sockets. HTTP/2 writes a response as several small frames. With Nagle's algorithm on, a small segment waits until the previous one is acknowledged, and Linux clients delay ACKs by up to 40 ms. The median was unaffected, which is why throughput and average-latency benchmarks never showed it. It also explains the 45 ms p99 for GMF (tokio) in the older [benchmark results](benchmarking.md#shared-ci-github-actions-2-core-200-concurrency-100k-requests).

GMF now enables `TCP_NODELAY` by default, as tonic does. `GmfServerBuilder::tcp_nodelay(false)` turns it off. The benchmark keeps a `gmf-tokio-nagle` control (`GMF_NODELAY=0`) to show the difference in the same run:

| GMF tokio at 5,000 req/s | achieved req/s | p50 | p90 | p99 |
|---|---|---|---|---|
| Nagle on (old default) | 4,264 | 0.16 ms | 0.61 ms | 41.31 ms |
| `TCP_NODELAY` (new default) | 5,000 | 0.15 ms | 0.24 ms | 0.94 ms |

## Correctness probes

The workflow also runs two checks that are not about speed:

| Probe | Result |
|---|---|
| GMF serving a service wrapped in tower's `ConcurrencyLimit` | 0 of 206 requests succeed. GMF calls `Service::call` without `poll_ready`, and `ConcurrencyLimit` panics when called without a reserved permit. |
| tonic with the same layer | 200 of 200 succeed |
| GMF with `max_connections = 20`, 40 connections opened one after another | connections 1–20 succeed and 21–40 are refused, although at most one is open at a time: a closed connection does not give back its permit |

Both are known issues in GMF, not in the harness. Until they are fixed, tower layers that depend on `poll_ready` (`ConcurrencyLimit`, `RateLimit`, `Buffer`) cannot be used with GMF, and `max_connections` limits the total number of connections a core accepts over its lifetime.

## Caveats

- **Loopback, not a network card.** There are no interrupts, no NIC queues and no RSS, which is where thread-per-core designs usually pay off most (one NIC queue per core).
- **2 server cores.** Cross-core costs grow with core count and across NUMA nodes, so the gap may be larger on bigger machines. That is a prediction, not a measurement.
- **A trivial handler.** A handler that calls a database or another service spends most of its time there, and the transport's CPU per request matters less.
- **Shared cloud VMs.** Absolute numbers vary between runs and runner types: the same run on an Azure runner measured roughly half the AWS numbers with ghz. Compare ratios and shapes, not absolute requests/s.
- **Transport vs transport.** tonic's server does more per request than GMF's (see "Less machinery per request" above), so the 2.4× is not all due to scheduling.

## Reproducing

On GitHub:

```bash
gh workflow run compare.yml -f connections=1,2,4,16,64 -f duration=8 -f reps=3
gh run watch
gh run download --name comparison-results --dir ./results
cat results/report.md
```

The run's Markdown report is also posted to the workflow's step summary.

Locally, on Linux with `ghz`, `h2load`, `strace` and Go installed. Don't use Docker: its default seccomp profile blocks io_uring.

```bash
cargo build --release -p examples --bin helloworld-gmf-server
cargo build --release -p examples --no-default-features --features gmf-tokio \
  --bin helloworld-gmf-tokio-server --bin helloworld-gmf-tower-server \
  --bin helloworld-tonic-server --bin helloworld-tonic-tower-server
# grpc-go baseline: see the "Build grpc-go server" step in compare.yml

python3 bench/compare/compare.py probes
python3 bench/compare/compare.py sweep --reps 3 --duration-s 8
python3 bench/compare/compare.py syscalls
python3 bench/compare/report.py bench-results
```

`compare.py` takes `--server-cpus` and `--client-cpus` for machines with more than 4 CPUs.
