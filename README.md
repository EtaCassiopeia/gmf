# GMF - Thread-Per-Core Serving for tonic

![CI](https://github.com/EtaCassiopeia/gmf/actions/workflows/ci.yml/badge.svg)

Thread-per-core serving for tonic gRPC services: one pinned runtime and `SO_REUSEPORT` listener per core, with tonic and tower unchanged.

Each core is an OS thread pinned to one CPU, running a current-thread tokio runtime and its own listener. A connection and every request on it stay on the core that accepted it, so cores never wake each other. On the same 2 cores and with 4 or more client connections, this served 1.5–1.7× the requests of a stock multi-threaded `tonic::transport::Server` (see the [Performance Report](docs/performance.md)).

## Quick Start

```toml
[dependencies]
gmf = { version = "2", default-features = false, features = ["per-core"] }
```

```rust
use gmf::per_core::{Cores, PerCoreServer};
use tonic::transport::Server;

let server = PerCoreServer::builder()
    .cores(Cores::Allowed)              // every CPU this process may use
    .max_connections_per_core(10_000)
    .bind("0.0.0.0:50051".parse()?)?;   // binds one listener per core now

server.serve_with_shutdown(
    // Runs once on each core: any tonic Router, with any tower layers.
    |_core| {
        Server::builder()
            .layer(my_tower_layers())
            .add_service(GreeterServer::new(MyGreeter::default()))
    },
    async { let _ = tokio::signal::ctrl_c().await; },
)?;
```

Because each core runs tonic's own server, everything tonic supports keeps working: tower layers (including `ConcurrencyLimit` and other layers that rely on `poll_ready`), interceptors, multiple services, TLS, keepalive, `max_connection_age`, and graceful shutdown with GOAWAY.

| Builder option | Default | |
|---|---|---|
| `cores` | `Cores::Allowed` | `Allowed`, `Count(n)` (first `n` allowed CPUs) or `List(cpus)`; always within the process affinity mask |
| `pin` | `true` | pin each core's thread to its CPU (Linux); failure is an error |
| `max_connections_per_core` | unlimited | at the limit the core stops accepting; new connections wait in its backlog |
| `tcp_nodelay` | `true` | tonic's own `tcp_*` settings do not apply, because GMF accepts the connections |
| `tcp_keepalive` | off | |
| `backlog` | 1024 | per core |
| `drain_timeout` | 30 s | after shutdown starts, close connections that have not finished |

**One connection is served by one core.** gRPC clients usually send all calls over a few long-lived connections, so give clients several connections, or set tonic's `max_connection_age` so clients reconnect and spread over cores.

On platforms without load-balancing `SO_REUSEPORT` (macOS, Windows), see [#23](https://github.com/EtaCassiopeia/gmf/issues/23).

**Is it right for your service?** The gain is the transport's share of CPU, so it is large for gateways and fan-out with light handlers and small for services that spend their time in a database. Handlers must not block a core, and network clients should be created per core. See [Using per-core serving in a real service](docs/real-service.md).

## GMF's own transport

GMF 2.x also has its own HTTP/2 transport with a choice of runtime. It served 8–23% more requests than the per-core tonic server on a hello-world service, but it does not call `poll_ready` (so tower layers that depend on it panic) and lacks tonic's TLS, keepalive and drain support. See the [3.0 plan](https://github.com/EtaCassiopeia/gmf/issues/26) for its future.

| Runtime | Feature | Platforms | Backend |
|---------|---------|-----------|---------|
| **monoio** (default) | `monoio-runtime` | Linux, macOS | io_uring / kqueue |
| **glommio** | `glommio-runtime` | Linux only | io_uring |
| **tokio** | `tokio-runtime` | All | epoll / kqueue |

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

### Graceful Shutdown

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
