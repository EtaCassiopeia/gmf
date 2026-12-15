use std::net::SocketAddr;

use tonic::{Request, Response, Status};

use gmf::server::MonoioServer;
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

    let mut builder = MonoioServer::builder()
        .addr(addr)
        .max_connections(env_usize("GMF_MAX_CONN").unwrap_or(10240));
    if let Some(cores) = env_usize("GMF_CORES") {
        builder = builder.num_cores(cores);
    }
    // GMF_NODELAY=0 turns Nagle's algorithm back on, for before/after comparisons.
    if std::env::var("GMF_NODELAY").as_deref() == Ok("0") {
        builder = builder.tcp_nodelay(false);
    }

    builder
        .build()
        .serve(GreeterServer::new(MyGreeter))
        .expect("server failed");
}

/// Reads an optional numeric setting; a value that does not parse is a startup error.
fn env_usize(key: &str) -> Option<usize> {
    std::env::var(key).ok().map(|v| {
        v.parse()
            .unwrap_or_else(|_| panic!("{key} must be a number, got {v:?}"))
    })
}
