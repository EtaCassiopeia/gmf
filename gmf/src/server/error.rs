use std::io;
use std::net::SocketAddr;

#[derive(Debug, thiserror::Error)]
pub enum GmfError {
    #[error("bind failed on {addr}")]
    Bind { addr: SocketAddr, source: io::Error },

    #[error("executor spawn failed on CPU {cpu}")]
    SpawnExecutor { cpu: usize, source: io::Error },

    #[error("connection error")]
    Connection(#[source] io::Error),

    #[error("hyper error")]
    Hyper(#[from] hyper::Error),

    #[error("IO error")]
    Io(#[from] io::Error),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("pinning to CPU {cpu} failed")]
    Pin { cpu: usize, source: io::Error },

    #[cfg(feature = "per-core")]
    #[error("core {core} stopped serving")]
    Serve {
        core: usize,
        source: tonic::transport::Error,
    },

    #[error("core {core} panicked")]
    CorePanicked { core: usize },

    #[error("not supported on this platform: {0}")]
    Unsupported(&'static str),
}
