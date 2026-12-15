//! End-to-end tests of `gmf::per_core` with a real gRPC service and client.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use gmf::per_core::{Builder, Cores, PerCoreServer};
use gmf::server::error::GmfError;
use tokio::sync::oneshot;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

use hello_world::greeter_client::GreeterClient;
use hello_world::greeter_server::{Greeter, GreeterServer};
use hello_world::{HelloReply, HelloRequest};

pub mod hello_world {
    tonic::include_proto!("helloworld");
}

/// Replies with the index of the core that served the request. A request named
/// "slow" takes 300 ms, to have a request in flight during shutdown.
struct CoreGreeter {
    core: usize,
}

#[tonic::async_trait]
impl Greeter for CoreGreeter {
    async fn say_hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloReply>, Status> {
        if request.get_ref().name == "slow" {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(Response::new(HelloReply {
            message: self.core.to_string(),
        }))
    }
}

struct Running {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<Result<(), GmfError>>>,
    factory_calls: Arc<Mutex<Vec<usize>>>,
}

impl Running {
    fn start(builder: Builder) -> Self {
        let server = builder
            .bind("127.0.0.1:0".parse().expect("valid address"))
            .expect("bind");
        let addr = server.local_addr();
        let (stop, stopped) = oneshot::channel::<()>();
        let factory_calls = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&factory_calls);
        let thread = std::thread::spawn(move || {
            server.serve_with_shutdown(
                move |core| {
                    calls.lock().expect("lock").push(core.index());
                    Server::builder()
                        .add_service(GreeterServer::new(CoreGreeter { core: core.index() }))
                },
                async {
                    let _ = stopped.await;
                },
            )
        });
        Self {
            addr,
            stop: Some(stop),
            thread: Some(thread),
            factory_calls,
        }
    }

    async fn client(&self) -> GreeterClient<tonic::transport::Channel> {
        GreeterClient::connect(format!("http://{}", self.addr))
            .await
            .expect("connect")
    }

    /// Signal shutdown and wait for `serve_with_shutdown` to return, without
    /// blocking this test's runtime: clients on it must keep running to
    /// acknowledge the server's GOAWAY.
    async fn stop(self) -> Result<(), GmfError> {
        tokio::task::spawn_blocking(move || self.stop_blocking())
            .await
            .expect("stop task")
    }

    /// Signal shutdown and block until `serve_with_shutdown` returns.
    fn stop_blocking(mut self) -> Result<(), GmfError> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.thread
            .take()
            .expect("running")
            .join()
            .expect("server thread did not panic")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn say(client: &mut GreeterClient<tonic::transport::Channel>, name: &str) -> String {
    client
        .say_hello(HelloRequest { name: name.into() })
        .await
        .expect("request")
        .into_inner()
        .message
}

fn two_cores_or_one() -> Cores {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    Cores::Count(cpus.min(2))
}

#[tokio::test]
async fn serves_requests_and_builds_one_router_per_core() {
    let cores = two_cores_or_one();
    let Cores::Count(n) = cores else {
        unreachable!()
    };
    let server = Running::start(PerCoreServer::builder().cores(cores));

    for _ in 0..8 {
        let mut client = server.client().await;
        let core: usize = say(&mut client, "world").await.parse().expect("core index");
        assert!(core < n);
    }

    let mut calls = server.factory_calls.lock().expect("lock").clone();
    calls.sort_unstable();
    assert_eq!(calls, (0..n).collect::<Vec<_>>());
    server.stop().await.expect("clean shutdown");
}

/// macOS accepts SO_REUSEPORT but does not spread connections, so only Linux
/// can show both cores serving.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn connections_are_spread_over_cores() {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    let server = Running::start(PerCoreServer::builder().cores(Cores::Count(2)));
    let mut seen = std::collections::BTreeSet::new();
    // 32 connections all hashing to one core: probability 2^-31.
    for _ in 0..32 {
        let mut client = server.client().await;
        seen.insert(say(&mut client, "world").await);
    }
    assert_eq!(seen.len(), 2, "cores that served: {seen:?}");
    server.stop().await.expect("clean shutdown");
}

#[test]
fn bind_fails_when_the_port_is_taken_by_another_socket() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = taken.local_addr().expect("addr");
    let result = PerCoreServer::builder().cores(Cores::Count(1)).bind(addr);
    assert!(
        matches!(result, Err(GmfError::Bind { .. })),
        "got {result:?}"
    );
}

#[test]
fn invalid_settings_fail_at_bind() {
    let addr: SocketAddr = "127.0.0.1:0".parse().expect("valid address");
    let zero_cores = PerCoreServer::builder().cores(Cores::Count(0)).bind(addr);
    assert!(matches!(zero_cores, Err(GmfError::InvalidConfig(_))));
    let zero_limit = PerCoreServer::builder()
        .max_connections_per_core(0)
        .bind(addr);
    assert!(matches!(zero_limit, Err(GmfError::InvalidConfig(_))));
}

#[tokio::test]
async fn in_flight_request_completes_during_shutdown() {
    let server = Running::start(PerCoreServer::builder().cores(Cores::Count(1)));
    let mut client = server.client().await;
    let slow = tokio::spawn(async move { say(&mut client, "slow").await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let addr = server.addr;
    let stopped = tokio::spawn(server.stop());
    assert_eq!(
        slow.await.expect("task"),
        "0",
        "in-flight request was cut off"
    );
    stopped.await.expect("task").expect("clean shutdown");

    // The listener is closed once the core stops.
    assert!(std::net::TcpStream::connect(addr).is_err());
}

#[tokio::test]
async fn sequential_connections_beyond_the_limit_all_succeed() {
    let server = Running::start(
        PerCoreServer::builder()
            .cores(Cores::Count(1))
            .max_connections_per_core(2),
    );
    for i in 0..10 {
        let mut client = server.client().await;
        let reply = tokio::time::timeout(Duration::from_secs(5), say(&mut client, "world")).await;
        assert!(reply.is_ok(), "connection {i} was not served");
    }
    server.stop().await.expect("clean shutdown");
}

#[tokio::test]
async fn at_the_limit_a_new_connection_waits_until_one_closes() {
    let server = Running::start(
        PerCoreServer::builder()
            .cores(Cores::Count(1))
            .max_connections_per_core(1),
    );
    let mut first = server.client().await;
    say(&mut first, "world").await;

    let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{}", server.addr))
        .expect("endpoint");
    let mut second = GreeterClient::new(endpoint.connect_lazy());
    let waiting = tokio::time::timeout(Duration::from_millis(500), say(&mut second, "world")).await;
    assert!(waiting.is_err(), "served beyond the connection limit");

    drop(first);
    let served = tokio::time::timeout(Duration::from_secs(5), say(&mut second, "world")).await;
    assert!(served.is_ok(), "not served after a connection closed");
    server.stop().await.expect("clean shutdown");
}

/// A client that never answers the GOAWAY (its runtime is blocked) must not
/// hold shutdown open past the drain timeout.
#[tokio::test]
async fn drain_timeout_closes_connections_a_client_keeps_open() {
    let server = Running::start(
        PerCoreServer::builder()
            .cores(Cores::Count(1))
            .drain_timeout(Some(Duration::from_millis(300))),
    );
    let mut client = server.client().await;
    say(&mut client, "world").await;

    // Blocks this runtime, so `client` cannot acknowledge the GOAWAY.
    let started = std::time::Instant::now();
    server.stop_blocking().expect("clean shutdown");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "shutdown took {:?}",
        started.elapsed()
    );
}
