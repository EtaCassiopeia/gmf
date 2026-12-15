# GMF - Thread-Per-Core gRPC Server Framework

![CI](https://github.com/EtaCassiopeia/gmf/actions/workflows/ci.yml/badge.svg)

A high-performance, runtime-agnostic gRPC server framework for Rust using thread-per-core architecture.

GMF pins one event loop per physical CPU core with no work-stealing, no shared task queues, and no lock contention on the request path.

## Runtimes

| Runtime | Feature | Platforms | Backend |
|---------|---------|-----------|---------|
| **monoio** (default) | `monoio-runtime` | Linux, macOS | io_uring / kqueue |
| **glommio** | `glommio-runtime` | Linux only | io_uring |
| **tokio** | `tokio-runtime` | All | epoll / kqueue |

## Quick Start

```toml
[dependencies]
gmf = "2.0.0"
```

```rust
use gmf::server::MonoioServer;

MonoioServer::builder()
    .addr("0.0.0.0:50051".parse()?)
    .max_connections(10240)
    .num_cores(4)
    .build()
    .serve(GreeterServer::new(MyGreeter))?;
```

To use a different runtime:

```toml
[dependencies]
gmf = { version = "2.0.0", default-features = false, features = ["tokio-runtime"] }
```

## Graceful Shutdown

```rust
MonoioServer::builder()
    .addr(addr)
    .build()
    .serve_with_shutdown(service, signal)?;
```

Where `signal` is any `Future<Output = ()> + Send + 'static` (e.g. a ctrl-c handler).

## How It Works

![Thread-Per-Core Architecture](docs/diagrams/thread-per-core.svg)

Each core runs an independent event loop with its own TCP listener and connection limiter. On Linux, the kernel distributes connections across cores via `SO_REUSEPORT` and each core gets its own io_uring instance (monoio/glommio) or epoll fd (tokio). No userspace load balancing, no shared task queues.

## Documentation

| Document | Description |
|----------|-------------|
| [Architecture](docs/architecture.md) | Thread-per-core design, io_uring, CPU pinning, request lifecycle |
| [Performance Report](docs/performance.md) | GMF vs tonic, tonic + tower and grpc-go: results and why |
| [Benchmarking](docs/benchmarking.md) | How to benchmark with `ghz` and criterion |
| [Development](docs/development.md) | Building, testing, Docker setup |
| [Platform Notes](docs/platforms.md) | Linux vs macOS differences, Docker IPv6 |

## Performance

On a 2-core Linux budget with a unary hello-world handler, and with enough client connections
to spread over the cores, GMF serves about **2.1× the requests of `tonic::transport::Server` at
2.4× less CPU per request**:

| 4 client connections | GMF (tokio) | GMF (monoio) | tonic | grpc-go |
|---|---|---|---|---|
| Requests/s | 338,436 | 327,136 | 158,668 | 160,342 |
| CPU per request | 5.7 µs | 5.4 µs | 13.9 µs | 13.7 µs |

Most of the gain comes from never moving work between cores, not from io_uring: stock tonic
run as one pinned current-thread runtime per core closes 73–94% of the CPU-per-request gap. A single HTTP/2
connection is served by a single core, which matters because gRPC clients usually multiplex
over few connections. The [Performance Report](docs/performance.md) has the method, the full
results, the reasons, and the cases where GMF is not faster.

See [Benchmarking](docs/benchmarking.md) for how to run your own benchmarks and
[Architecture](docs/architecture.md) for a deep dive into why thread-per-core scales better.

## License

Apache-2.0
