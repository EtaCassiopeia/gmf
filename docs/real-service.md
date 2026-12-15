# Using per-core serving in a real service

`gmf::per_core` makes the transport cheaper: accepting, HTTP/2, gRPC framing
and the hand-off to your handler. It does not make your handler faster. This
page covers when that trade is worth it and how the rest of a service (database
clients, CPU-heavy work, background components) fits around it.

## What a core does

A core does not just accept connections. It runs everything for the
connections it accepted: decoding, your handler, encoding the response. The
cores share nothing, so one core never wakes another, and that is where the
saving comes from. The price is that **work on a core can only run on that
core**. Under multi-threaded tokio, an idle worker steals queued work from a busy
one; here a busy core stays busy.

```mermaid
flowchart LR
    subgraph core0["core 0 (CPU 0)"]
        L0["listener"] --> C0["connections"] --> H0["handlers"]
    end
    subgraph core1["core 1 (CPU 1)"]
        L1["listener"] --> C1["connections"] --> H1["handlers"]
    end
    K["kernel: SO_REUSEPORT spreads new connections"] --> L0
    K --> L1
```

## When it pays off

The [performance report](performance.md) measured a hello-world handler, which
costs almost nothing, so the transport was nearly all of the CPU. Per-core
serving cut CPU per request by about 40% there. With real work in the handler,
the saving is that same transport cost against a larger total:

| Handler | Share of CPU in transport | Expected gain |
|---|---|---|
| Trivial (lookups, validation, routing, fan-out) | most | large (1.5–1.7× in the report) |
| Some work (≈ 50 µs CPU) | about half | moderate |
| A database call or ≈ 1 ms of CPU | a few percent | a few percent: not worth the constraints below |

It suits gateways, API front doors, auth and routing tiers, and streaming or
market-data fan-out: many connections, small requests, little work per request.
The same design is used by servers in that class (nginx, Envoy, actix-web). For
a typical backend that spends its time in a database, stay with
`tonic::transport::Server`.

**Measure before adopting.** Profile your service under load and see how much
CPU goes to `hyper`, `h2`, `tonic` and `tokio` compared with your own code. If
the transport is below roughly 20%, the gain will be small.

## Rules for handlers on a core

### 1. Do not block the core

A core is a single thread. Anything that runs without reaching an `.await`
holds up every other request on that core. Under work-stealing tokio, other
workers would pick up the queue; here nobody does.

- Blocking calls (synchronous file I/O, a synchronous client library, `std::sync`
  locks held for a long time) go to `tokio::task::spawn_blocking`.
- CPU-heavy work (signing, pricing, compression, large serialisation) goes to
  `spawn_blocking` or a dedicated pool such as rayon, with the result returned
  over a oneshot channel. The hand-off costs a few microseconds, which is noise
  next to milliseconds of work, and it only happens for the heavy requests.
- As a rule of thumb, keep a handler's time between `.await` points well under
  100 µs. tokio's task poll-time metrics show where that does not hold.

```rust
async fn sign(&self, req: Request<SignRequest>) -> Result<Response<SignReply>, Status> {
    let payload = req.into_inner().payload;
    let key = Arc::clone(&self.key);
    let signature = tokio::task::spawn_blocking(move || key.sign(&payload))
        .await
        .map_err(|_| Status::internal("signing task failed"))?;
    Ok(Response::new(SignReply { signature }))
}
```

### 2. Create network clients per core

In tokio, a socket belongs to the runtime it was created on. A database pool or
gRPC channel created once and shared by every core is driven by one core's
runtime, so each call from another core crosses cores again (the cost this
design removes), and those connections break when that runtime stops.

Create clients inside the router factory, which runs once on each core's
thread:

```rust
server.serve_with_shutdown(
    move |core| {
        // Runs on this core's thread and runtime.
        let db = PgPoolOptions::new()
            .max_connections(per_core_pool_size)
            .connect_lazy(&database_url)
            .expect("valid database URL");
        let quotes = QuoteClient::new(Channel::from_shared(quotes_url.clone())
            .expect("valid URL")
            .connect_lazy());
        Server::builder().add_service(OrderServer::new(Orders { core, db, quotes }))
    },
    shutdown_signal(),
)?;
```

Use lazy constructors (`connect_lazy`): the factory is not async, and lazy
clients connect on first use, on the core's runtime.

This multiplies connections by the number of cores: 16 cores with 10
connections each is 160 database connections. Size the per-core pool down
accordingly, and put a pooler such as PgBouncer in front of databases with tight
connection limits.

### 3. Keep shared state cheap or sharded

Every core is a separate thread, so anything shared needs `Arc` and
synchronisation, and a hot `Mutex` brings the cross-core contention back.

- Read-mostly data (configuration, reference data): `Arc` plus a swap-on-update
  pointer such as `arc-swap`.
- Counters and metrics: per-core values, summed when read.
- Caches: one per core (some duplication, no contention), or a concurrent map.
- Data with one owner (an order book, a session): shard it so each key is owned
  by one thread, and send requests for that key to the owner over a channel.
  That is one explicit hop per request, instead of contention on every access.

## Placing the rest of the service

Background components (Kafka consumers, schedulers, persistence, metrics
export) should not run on the serving cores, or they compete with requests.
Give serving a subset of CPUs with `Cores::List` and run the rest on a normal
multi-threaded tokio runtime restricted to the other CPUs:

```mermaid
flowchart LR
    Clients --> G["Serving: CPUs 0-3<br/>gmf::per_core"]
    G -- "channels" --> W["Engine or shard owners: CPUs 4-5"]
    B["Background: CPUs 6-7<br/>multi-threaded tokio"]
```

```rust
let server = PerCoreServer::builder()
    .cores(Cores::List(vec![0, 1, 2, 3]))
    .bind(addr)?;
```

Containers: run with a CPU set (Kubernetes static CPU manager with integer CPU
requests, or `--cpuset-cpus`), not just a CPU quota. `Cores::Allowed` follows the
cpuset; a quota alone does not limit how many CPUs the process sees (see
[#16](https://github.com/EtaCassiopeia/gmf/issues/16)).

## Connections decide the balance

One HTTP/2 connection is always served by one core, and gRPC clients send every
call over one connection by default. So:

- A few clients sending most of the traffic load a few cores. Have those
  clients open several connections, or put a load balancer in front that does.
- Set tonic's `max_connection_age` in the router so clients reconnect from time
  to time and spread over cores again:
  `Server::builder().max_connection_age(Duration::from_secs(300))`.
- Behind an L4 load balancer, its connections are what get spread. Make sure it
  keeps enough of them open.

## Shutdown

`serve_with_shutdown` stops accepting on every core, sends GOAWAY and waits for
in-flight requests. Connections whose clients do not finish are closed after
`drain_timeout` (default 30 s). Keep it below your orchestrator's grace period
(Kubernetes: `terminationGracePeriodSeconds`, 30 s by default).

## Checklist

- [ ] Transport is a large share of CPU in a profile under load.
- [ ] Handlers do not block; heavy CPU work goes to `spawn_blocking` or a pool.
- [ ] Network clients are created in the router factory, with lazy connect and
      per-core pool sizes.
- [ ] Shared state is read-mostly, per-core, or sharded.
- [ ] Background work runs on CPUs outside the serving set.
- [ ] Clients or the load balancer keep several connections; `max_connection_age` is set.
- [ ] `drain_timeout` is below the orchestrator's grace period.
