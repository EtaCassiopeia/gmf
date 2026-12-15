//! GMF (tokio runtime) serving a service wrapped in tower's `ConcurrencyLimit`.
//!
//! `ConcurrencyLimit::call` requires a permit that only `poll_ready` acquires.
//! GMF's adapter calls `call` without `poll_ready`, so this binary is a probe:
//! it shows whether a readiness-dependent tower layer works under GMF.

use std::net::SocketAddr;

use tonic::{Request, Response, Status};
use tower::ServiceBuilder;

use gmf::server::TokioServer;
use hello_world::greeter_server::{Greeter, GreeterServer};
use hello_world::{HelloReply, HelloRequest};

pub mod hello_world {
    tonic::include_proto!("helloworld");
}

#[derive(Default)]
pub struct MyGreeter;

#[tonic::async_trait]
impl Greeter for MyGreeter {
    async fn say_hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloReply>, Status> {
        let reply = HelloReply {
            message: format!("Hello {}!", request.into_inner().name),
        };
        Ok(Response::new(reply))
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let port = std::env::var("GRPC_PORT").unwrap_or_else(|_| "50051".to_string());
    let addr: SocketAddr = format!("0.0.0.0:{port}").parse().expect("valid address");

    let service = ServiceBuilder::new()
        .concurrency_limit(4096)
        .service(GreeterServer::new(MyGreeter));

    let mut builder = TokioServer::builder().addr(addr);
    if let Ok(cores) = std::env::var("GMF_CORES") {
        builder = builder.num_cores(cores.parse().expect("GMF_CORES must be a number"));
    }

    builder.build().serve(service).expect("server failed");
}
