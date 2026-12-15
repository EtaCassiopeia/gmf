//! Run tonic's own server once per core.
//!
//! Each core is an OS thread pinned to one CPU, running a current-thread tokio
//! runtime with its own `SO_REUSEPORT` listener. Every connection and every
//! request task stays on the core that accepted the connection, so cores never
//! wake each other. Because each core runs an unmodified
//! [`tonic::transport::Server`], everything tonic offers works unchanged: tower
//! layers (including those that rely on `poll_ready`), interceptors, TLS,
//! keepalive, `max_connection_age`, and graceful shutdown with GOAWAY.
//!
//! ```no_run
//! # use gmf::per_core::{Cores, PerCoreServer};
//! # fn router(_: gmf::per_core::CoreId) -> tonic::transport::server::Router { unimplemented!() }
//! # fn main() -> Result<(), gmf::server::error::GmfError> {
//! let server = PerCoreServer::builder()
//!     .cores(Cores::Allowed)
//!     .max_connections_per_core(10_000)
//!     .bind("0.0.0.0:50051".parse().expect("valid address"))?;
//!
//! // `router` builds a tonic `Router` (Server::builder().add_service(..)) on each core.
//! server.serve_with_shutdown(router, async {
//!     let _ = tokio::signal::ctrl_c().await;
//! })?;
//! # Ok(())
//! # }
//! ```
//!
//! A core runs its handlers too, so handlers must not block, and network
//! clients should be created per core in the router factory. One HTTP/2
//! connection is always served by one core, and gRPC clients usually multiplex
//! over few connections. See `docs/real-service.md` in the repository for when
//! this topology pays off and how to structure a service around it.

mod cores;
mod incoming;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{watch, Semaphore};
use tonic::service::Routes;
use tonic::transport::server::Router;
use tower::Layer;
use tower_service::Service;

pub use cores::{CoreId, Cores};

use crate::server::error::GmfError;
use incoming::ConnOptions;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Entry point: `PerCoreServer::builder()`.
#[derive(Debug)]
pub struct PerCoreServer;

impl PerCoreServer {
    /// Start configuring a server.
    #[must_use]
    pub fn builder() -> Builder {
        Builder::default()
    }
}

/// Configuration for a per-core server. Finish with [`Builder::bind`].
#[derive(Debug, Clone)]
pub struct Builder {
    cores: Cores,
    pin: bool,
    max_connections_per_core: Option<usize>,
    tcp_nodelay: bool,
    tcp_keepalive: Option<Duration>,
    backlog: u32,
    drain_timeout: Option<Duration>,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            cores: Cores::Allowed,
            pin: true,
            max_connections_per_core: None,
            tcp_nodelay: true,
            tcp_keepalive: None,
            backlog: 1024,
            drain_timeout: Some(Duration::from_secs(30)),
        }
    }
}

impl Builder {
    /// Which CPUs to serve on (default: every CPU in the affinity mask).
    #[must_use]
    pub fn cores(mut self, cores: Cores) -> Self {
        self.cores = cores;
        self
    }

    /// Pin each core's thread to its CPU (default `true`). Pinning failure is an
    /// error. Pinning is only available on Linux; elsewhere this has no effect.
    #[must_use]
    pub fn pin(mut self, pin: bool) -> Self {
        self.pin = pin;
        self
    }

    /// Most connections a core serves at once (default: unlimited). At the
    /// limit the core stops accepting; new connections wait in that core's
    /// listen backlog until one of its connections closes.
    #[must_use]
    pub fn max_connections_per_core(mut self, n: usize) -> Self {
        self.max_connections_per_core = Some(n);
        self
    }

    /// Set `TCP_NODELAY` on accepted connections (default `true`).
    ///
    /// tonic's own `Server::tcp_nodelay` does not apply here, because GMF
    /// accepts the connections.
    #[must_use]
    pub fn tcp_nodelay(mut self, enabled: bool) -> Self {
        self.tcp_nodelay = enabled;
        self
    }

    /// Enable TCP keepalive with this idle time on accepted connections
    /// (default: off). tonic's `Server::tcp_keepalive` does not apply here.
    #[must_use]
    pub fn tcp_keepalive(mut self, idle: Option<Duration>) -> Self {
        self.tcp_keepalive = idle;
        self
    }

    /// Listen backlog of each core's socket (default 1024).
    #[must_use]
    pub fn backlog(mut self, backlog: u32) -> Self {
        self.backlog = backlog;
        self
    }

    /// How long a core waits, after shutdown starts, for its connections to
    /// finish (default 30 s). When it runs out, the remaining connections are
    /// closed and the core stops. `None` waits as long as clients keep them open.
    ///
    /// A connection only closes once the client acknowledges the GOAWAY, so a
    /// stuck or slow client would otherwise hold shutdown open indefinitely.
    #[must_use]
    pub fn drain_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Choose the CPUs and bind one `SO_REUSEPORT` listener per core.
    ///
    /// Everything that can fail before serving fails here: an invalid core
    /// selection, a limit of zero, or an address that cannot be bound. With
    /// port `0` the first listener picks a port and the others bind to it.
    pub fn bind(self, addr: SocketAddr) -> Result<BoundServer, GmfError> {
        if let Some(n) = self.max_connections_per_core {
            if n == 0 || n > Semaphore::MAX_PERMITS {
                return Err(GmfError::InvalidConfig(format!(
                    "max_connections_per_core must be between 1 and {}, got {n}",
                    Semaphore::MAX_PERMITS
                )));
            }
        }
        let cpus = cores::select(&self.cores, &cores::allowed_cpus()?)?;
        if cfg!(not(unix)) && cpus.len() > 1 {
            return Err(GmfError::Unsupported(
                "serving on more than one core needs SO_REUSEPORT, which this platform lacks",
            ));
        }

        let mut local_addr = addr;
        let mut listeners = Vec::with_capacity(cpus.len());
        for _ in &cpus {
            let listener =
                bind_listener(local_addr, self.backlog).map_err(|source| GmfError::Bind {
                    addr: local_addr,
                    source,
                })?;
            if listeners.is_empty() {
                local_addr = listener.local_addr()?;
            }
            listeners.push(listener);
        }

        let cores = cpus
            .into_iter()
            .enumerate()
            .map(|(index, cpu)| CoreId::new(index, cpu))
            .collect();
        tracing::info!(addr = %local_addr, ?cores, "bound per-core listeners");
        Ok(BoundServer {
            local_addr,
            cores,
            listeners,
            config: self,
        })
    }
}

fn bind_listener(addr: SocketAddr, backlog: u32) -> io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(unix)]
    {
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(i32::try_from(backlog).unwrap_or(i32::MAX))?;
    Ok(socket.into())
}

/// A server whose listeners are bound and accepting into their backlogs.
/// Call [`serve`](Self::serve) or [`serve_with_shutdown`](Self::serve_with_shutdown).
#[derive(Debug)]
pub struct BoundServer {
    local_addr: SocketAddr,
    cores: Vec<CoreId>,
    listeners: Vec<std::net::TcpListener>,
    config: Builder,
}

impl BoundServer {
    /// The address every core listens on (with the real port if `0` was given).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The cores that will serve, in order.
    #[must_use]
    pub fn cores(&self) -> &[CoreId] {
        &self.cores
    }

    /// Serve until a core fails. See [`serve_with_shutdown`](Self::serve_with_shutdown).
    pub fn serve<F, L, ResBody>(self, router: F) -> Result<(), GmfError>
    where
        F: Fn(CoreId) -> Router<L> + Send + Sync + 'static,
        L: Layer<Routes>,
        L::Service: Service<http::Request<tonic::body::Body>, Response = http::Response<ResBody>>
            + Clone
            + Send
            + 'static,
        <L::Service as Service<http::Request<tonic::body::Body>>>::Future: Send,
        <L::Service as Service<http::Request<tonic::body::Body>>>::Error: Into<BoxError> + Send,
        ResBody: http_body::Body<Data = Bytes> + Send + 'static,
        ResBody::Error: Into<BoxError>,
    {
        self.serve_with_shutdown(router, std::future::pending())
    }

    /// Serve until `signal` completes or a core fails, blocking the calling thread.
    ///
    /// `router` runs once on each core's thread and returns the tonic `Router`
    /// that core serves, for example
    /// `|core| Server::builder().layer(..).add_service(..)`.
    ///
    /// When `signal` completes, every core stops accepting, sends GOAWAY and
    /// waits for in-flight requests (up to [`Builder::drain_timeout`]), then
    /// this returns `Ok(())`. If a core
    /// fails (including a panic outside a request task), the other cores are
    /// shut down the same way and the first error is returned. `signal` runs on
    /// its own thread with a current-thread tokio runtime, so it may use tokio
    /// (for example `tokio::signal::ctrl_c`).
    pub fn serve_with_shutdown<F, L, ResBody, S>(self, router: F, signal: S) -> Result<(), GmfError>
    where
        F: Fn(CoreId) -> Router<L> + Send + Sync + 'static,
        L: Layer<Routes>,
        L::Service: Service<http::Request<tonic::body::Body>, Response = http::Response<ResBody>>
            + Clone
            + Send
            + 'static,
        <L::Service as Service<http::Request<tonic::body::Body>>>::Future: Send,
        <L::Service as Service<http::Request<tonic::body::Body>>>::Error: Into<BoxError> + Send,
        ResBody: http_body::Body<Data = Bytes> + Send + 'static,
        ResBody::Error: Into<BoxError>,
        S: Future<Output = ()> + Send + 'static,
    {
        let BoundServer {
            cores,
            listeners,
            config,
            ..
        } = self;
        let shutdown = Arc::new(watch::channel(false).0);

        // Built here so a failure is reported before any core starts.
        let signal_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let signal_thread = {
            let shutdown = Arc::clone(&shutdown);
            let mut stopped = shutdown.subscribe();
            std::thread::Builder::new()
                .name("gmf-signal".into())
                .spawn(move || {
                    signal_runtime.block_on(async move {
                        tokio::select! {
                            () = signal => {
                                tracing::info!("shutdown signal received");
                                shutdown.send_replace(true);
                            }
                            _ = stopped.wait_for(|stop| *stop) => {}
                        }
                    });
                })?
        };

        let router = Arc::new(router);
        let settings = CoreSettings {
            pin: config.pin,
            limit: config.max_connections_per_core,
            drain_timeout: config.drain_timeout,
            options: ConnOptions {
                nodelay: config.tcp_nodelay,
                keepalive: config.tcp_keepalive,
            },
        };
        let (done_tx, done_rx) = mpsc::channel::<(CoreId, Result<(), GmfError>)>();
        let mut threads = Vec::with_capacity(cores.len());
        let mut first_error = None;

        for (core, listener) in cores.into_iter().zip(listeners) {
            let router = Arc::clone(&router);
            let stop = shutdown.subscribe();
            let done = done_tx.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("gmf-core-{}", core.index()))
                .spawn(move || {
                    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        run_core(core, listener, settings, &*router, stop)
                    }))
                    .unwrap_or(Err(GmfError::CorePanicked { core: core.index() }));
                    // The receiver lives until every core has reported.
                    let _ = done.send((core, result));
                });
            match spawned {
                Ok(handle) => threads.push(handle),
                Err(source) => {
                    first_error = Some(GmfError::SpawnExecutor {
                        cpu: core.cpu(),
                        source,
                    });
                    shutdown.send_replace(true);
                    break;
                }
            }
        }
        drop(done_tx);

        for (core, result) in done_rx {
            match result {
                Ok(()) => tracing::info!(core = core.index(), "core stopped"),
                Err(e) => {
                    tracing::error!(core = core.index(), cpu = core.cpu(), error = %e, "core failed");
                    first_error.get_or_insert(e);
                    shutdown.send_replace(true);
                }
            }
        }

        shutdown.send_replace(true);
        for thread in threads {
            // Panics are caught inside the thread and reported above.
            let _ = thread.join();
        }
        let _ = signal_thread.join();
        first_error.map_or(Ok(()), Err)
    }
}

/// What every core needs from the builder.
#[derive(Debug, Clone, Copy)]
struct CoreSettings {
    pin: bool,
    limit: Option<usize>,
    drain_timeout: Option<Duration>,
    options: ConnOptions,
}

fn run_core<F, L, ResBody>(
    core: CoreId,
    listener: std::net::TcpListener,
    settings: CoreSettings,
    router: &F,
    stop: watch::Receiver<bool>,
) -> Result<(), GmfError>
where
    F: Fn(CoreId) -> Router<L>,
    L: Layer<Routes>,
    L::Service: Service<http::Request<tonic::body::Body>, Response = http::Response<ResBody>>
        + Clone
        + Send
        + 'static,
    <L::Service as Service<http::Request<tonic::body::Body>>>::Future: Send,
    <L::Service as Service<http::Request<tonic::body::Body>>>::Error: Into<BoxError> + Send,
    ResBody: http_body::Body<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<BoxError>,
{
    if settings.pin {
        cores::pin_current_thread(core.cpu()).map_err(|source| GmfError::Pin {
            cpu: core.cpu(),
            source,
        })?;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| GmfError::SpawnExecutor {
            cpu: core.cpu(),
            source,
        })?;

    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let limit = settings.limit.map(|n| Arc::new(Semaphore::new(n)));
        let incoming = incoming::incoming(listener, limit, settings.options, core);
        tracing::info!(core = core.index(), cpu = core.cpu(), "serving");
        let serve = router(core).serve_with_incoming_shutdown(incoming, stopped(stop.clone()));
        let Some(drain_timeout) = settings.drain_timeout else {
            return serve.await.map_err(|source| GmfError::Serve {
                core: core.index(),
                source,
            });
        };
        tokio::pin!(serve);
        tokio::select! {
            result = &mut serve => result.map_err(|source| GmfError::Serve {
                core: core.index(),
                source,
            }),
            () = async {
                stopped(stop).await;
                tokio::time::sleep(drain_timeout).await;
            } => {
                // Returning drops the runtime, which closes the remaining connections.
                tracing::warn!(
                    core = core.index(),
                    timeout_ms = u64::try_from(drain_timeout.as_millis()).unwrap_or(u64::MAX),
                    "drain timeout reached; closing remaining connections"
                );
                Ok(())
            }
        }
    })
}

/// Completes once shutdown starts.
async fn stopped(mut stop: watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stop.wait_for(|stop| *stop).await;
}
