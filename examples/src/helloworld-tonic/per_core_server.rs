//! Stock `tonic::transport::Server`, one copy per core, through `gmf::per_core`.
//!
//! Every core is a pinned thread with a current-thread tokio runtime and its own
//! `SO_REUSEPORT` listener. The `Router` below is ordinary tonic: add tower
//! layers, interceptors or more services exactly as with `Server::serve`.

use std::net::SocketAddr;

use gmf::per_core::{Cores, PerCoreServer};
use tonic::transport::Server;
use tonic::{Request, Response, Status};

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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let port = std::env::var("GRPC_PORT").unwrap_or_else(|_| "50051".to_string());
    let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;

    let mut builder = PerCoreServer::builder();
    if let Ok(n) = std::env::var("GMF_CORES") {
        builder = builder.cores(Cores::Count(n.parse()?));
    }
    let server = builder.bind(addr)?;

    server.serve_with_shutdown(
        |_core| Server::builder().add_service(GreeterServer::new(MyGreeter)),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )?;
    Ok(())
}
