//! The stream of accepted connections a core hands to tonic.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::Stream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::transport::server::{Connected, TcpConnectInfo};

use super::cores::CoreId;

/// Socket options applied to every accepted connection.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnOptions {
    pub(crate) nodelay: bool,
    pub(crate) keepalive: Option<Duration>,
}

impl ConnOptions {
    /// A failure only affects latency or dead-peer detection, so the connection
    /// is still served and the failure is logged.
    fn apply(self, stream: &TcpStream, peer: SocketAddr, core: CoreId) {
        if let Err(e) = stream.set_nodelay(self.nodelay) {
            tracing::warn!(core = core.index(), %peer, error = %e, "failed to set TCP_NODELAY");
        }
        if let Some(time) = self.keepalive {
            let keepalive = socket2::TcpKeepalive::new().with_time(time);
            if let Err(e) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
                tracing::warn!(core = core.index(), %peer, error = %e, "failed to set TCP keepalive");
            }
        }
    }
}

/// An accepted connection, holding its core's connection permit (if a limit is
/// set) for as long as tonic keeps the connection. The permit is released when
/// tonic drops the connection, so it cannot be forgotten.
#[derive(Debug)]
pub(crate) struct Permitted {
    stream: TcpStream,
    _permit: Option<OwnedSemaphorePermit>,
}

impl AsyncRead for Permitted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Permitted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Connected for Permitted {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.connect_info()
    }
}

const BACKOFF_MIN: Duration = Duration::from_millis(10);
const BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Delay between retries after accept errors that persist, such as running out
/// of file descriptors: 10 ms, doubling up to 1 s, reset by a successful accept.
#[derive(Debug)]
pub(crate) struct Backoff {
    next: Duration,
}

impl Backoff {
    pub(crate) fn new() -> Self {
        Self { next: BACKOFF_MIN }
    }

    pub(crate) fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(BACKOFF_MAX);
        delay
    }

    pub(crate) fn reset(&mut self) {
        self.next = BACKOFF_MIN;
    }
}

/// Errors caused by one client (it went away during the handshake). Retrying at
/// once is right; anything else is treated as a resource problem and backed off.
fn is_per_connection(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    )
}

struct State {
    listener: TcpListener,
    limit: Option<Arc<Semaphore>>,
    backoff: Backoff,
}

/// Accepted connections for one core.
///
/// With a limit, a permit is taken *before* accepting: at the limit the core
/// stops accepting and new connections wait in the listener's backlog instead of
/// being accepted and reset. The stream never yields an error, because tonic
/// retries errors from the incoming stream immediately, which would spin.
pub(crate) fn incoming(
    listener: TcpListener,
    limit: Option<Arc<Semaphore>>,
    options: ConnOptions,
    core: CoreId,
) -> impl Stream<Item = Result<Permitted, Infallible>> {
    let state = State {
        listener,
        limit,
        backoff: Backoff::new(),
    };
    futures_util::stream::unfold(state, move |mut state| async move {
        let permit = match &state.limit {
            Some(semaphore) => Some(
                Arc::clone(semaphore)
                    .acquire_owned()
                    .await
                    .expect("the semaphore is owned by this stream and never closed"),
            ),
            None => None,
        };
        loop {
            match state.listener.accept().await {
                Ok((stream, peer)) => {
                    state.backoff.reset();
                    options.apply(&stream, peer, core);
                    tracing::debug!(core = core.index(), %peer, "accepted connection");
                    let conn = Permitted {
                        stream,
                        _permit: permit,
                    };
                    return Some((Ok(conn), state));
                }
                Err(e) if is_per_connection(&e) => {
                    tracing::debug!(core = core.index(), error = %e, "client left during accept");
                }
                Err(e) => {
                    let delay = state.backoff.next_delay();
                    tracing::warn!(
                        core = core.index(),
                        error = %e,
                        retry_in_ms = delay.as_millis() as u64,
                        "accept failed"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_one_second_and_resets() {
        let mut b = Backoff::new();
        let delays: Vec<u64> = (0..9).map(|_| b.next_delay().as_millis() as u64).collect();
        assert_eq!(delays, [10, 20, 40, 80, 160, 320, 640, 1000, 1000]);
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_millis(10));
    }

    #[test]
    fn only_client_side_failures_are_retried_immediately() {
        assert!(is_per_connection(&io::Error::from(
            io::ErrorKind::ConnectionAborted
        )));
        assert!(is_per_connection(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        // EMFILE: too many open files.
        assert!(!is_per_connection(&io::Error::from_raw_os_error(24)));
    }
}
