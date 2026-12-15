//! Stock `tonic::transport::Server`, one copy per core.
//!
//! Each core gets its own OS thread, pinned to one CPU, running a current-thread
//! tokio runtime with its own `SO_REUSEPORT` listener. `tokio::spawn` on a
//! current-thread runtime keeps every connection and stream task on that thread,
//! so this has GMF's thread-per-core topology while keeping all of tonic's
//! transport (and therefore every tower layer) unchanged.
//!
//! Comparing it with `tonic` and with GMF separates the effect of the topology
//! from the effect of GMF's own, thinner transport.

use std::error::Error;
use std::net::SocketAddr;

use tonic::transport::server::TcpIncoming;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

use hello_world::greeter_server::{Greeter, GreeterServer};
use hello_world::{HelloReply, HelloRequest};

pub mod hello_world {
    tonic::include_proto!("helloworld");
}

type BoxError = Box<dyn Error + Send + Sync>;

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

fn main() -> Result<(), BoxError> {
    let port = std::env::var("GRPC_PORT").unwrap_or_else(|_| "50051".to_string());
    let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;

    // Pin to the CPUs this process may use (e.g. a cgroup cpuset), not to 0..n.
    let cpus = allowed_cpus();
    let cores = match std::env::var("GMF_CORES") {
        Ok(v) => v.parse()?,
        Err(_) => cpus.len(),
    };

    let handles = cpus
        .into_iter()
        .take(cores)
        .map(|cpu| {
            std::thread::Builder::new()
                .name(format!("tonic_core_{cpu}"))
                .spawn(move || serve_on_core(cpu, addr))
        })
        .collect::<Result<Vec<_>, _>>()?;

    for handle in handles {
        handle.join().map_err(|_| "core thread panicked")??;
    }
    Ok(())
}

fn serve_on_core(cpu: usize, addr: SocketAddr) -> Result<(), BoxError> {
    pin_to(cpu);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let listener = reuse_port_listener(addr)?;
        // serve_with_incoming does not apply Server::tcp_nodelay; set it here.
        let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
        Server::builder()
            .add_service(GreeterServer::new(MyGreeter))
            .serve_with_incoming(incoming)
            .await?;
        Ok(())
    })
}

fn reuse_port_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    tokio::net::TcpListener::from_std(socket.into())
}

#[cfg(target_os = "linux")]
fn allowed_cpus() -> Vec<usize> {
    // SAFETY: cpu_set_t is plain old data, so all-zero is a valid empty set, and
    // sched_getaffinity writes at most size_of::<cpu_set_t>() bytes into it.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let rc =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
    if rc != 0 {
        return fallback_cpus();
    }
    (0..libc::CPU_SETSIZE as usize)
        // SAFETY: `cpu` is below CPU_SETSIZE, the capacity of `set`.
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn allowed_cpus() -> Vec<usize> {
    fallback_cpus()
}

fn fallback_cpus() -> Vec<usize> {
    (0..std::thread::available_parallelism().map_or(1, |n| n.get())).collect()
}

#[cfg(target_os = "linux")]
fn pin_to(cpu: usize) {
    // SAFETY: as above; CPU_SET only writes inside `set`, and sched_setaffinity
    // reads exactly size_of::<cpu_set_t>() bytes from it.
    let rc = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if rc != 0 {
        eprintln!(
            "tonic_core_{cpu}: pinning failed, running unpinned: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_to(_cpu: usize) {}
