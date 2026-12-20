use std::cell::Cell;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;

use monoio::net::{TcpListener as MonoioTcpListener, TcpStream as MonoioTcpStream};

use crate::server::catch_panic::{self, CatchUnwind};
use crate::server::error::GmfError;
use crate::server::runtime::{
    Runtime, RuntimeExecutor, RuntimeSemaphore, RuntimeTcpListener, RuntimeTcpStream,
};

/// Thread-per-core runtime using monoio (io_uring on Linux, kqueue on macOS).
pub struct MonoioRuntime;

impl Runtime for MonoioRuntime {
    type TcpListener = MonoioListener;
    type Executor = MonoioExec;
    type Semaphore = MonoioSemaphore;

    fn run_multi_core<F, Fut>(cores: usize, f: F) -> Result<(), GmfError>
    where
        F: Fn(usize) -> Fut + Send + Clone + 'static,
        Fut: Future<Output = Result<(), GmfError>> + 'static,
    {
        let mut handles = Vec::with_capacity(cores);

        for cpu in 0..cores {
            let f = f.clone();
            let handle = std::thread::Builder::new()
                .name(format!("gmf_core_{cpu}"))
                .spawn(move || -> Result<(), GmfError> {
                    // Pin to CPU core on Linux for optimal thread-per-core performance.
                    #[cfg(target_os = "linux")]
                    {
                        unsafe {
                            let mut cpuset: libc::cpu_set_t = std::mem::zeroed();
                            libc::CPU_SET(cpu, &mut cpuset);
                            libc::sched_setaffinity(
                                0,
                                std::mem::size_of::<libc::cpu_set_t>(),
                                &cpuset,
                            );
                        }
                    }

                    let mut rt = monoio::RuntimeBuilder::<monoio::FusionDriver>::new()
                        .enable_timer()
                        .build()
                        .map_err(|e| GmfError::SpawnExecutor { cpu, source: e })?;

                    rt.block_on(f(cpu))
                })
                .map_err(|e| GmfError::SpawnExecutor { cpu, source: e })?;

            handles.push(handle);
        }

        for handle in handles {
            handle
                .join()
                .map_err(|_| GmfError::Io(io::Error::other("thread panicked")))??;
        }

        Ok(())
    }
}

// -- TCP Listener --

pub struct MonoioListener(MonoioTcpListener);

impl RuntimeTcpListener for MonoioListener {
    type Stream = MonoioStream;

    async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = MonoioTcpListener::bind(addr)?;
        Ok(MonoioListener(listener))
    }

    async fn accept(&self) -> io::Result<(Self::Stream, SocketAddr)> {
        let (stream, addr) = self.0.accept().await?;
        Ok((MonoioStream(stream), addr))
    }
}

// -- TCP Stream --

pub struct MonoioStream(MonoioTcpStream);

impl RuntimeTcpStream for MonoioStream {
    // monoio TcpStream is completion-based; wrap with StreamWrapper for poll-based compat,
    // then MonoioIo for hyper::rt::{Read, Write}.
    type HyperIo = monoio_compat::hyper::MonoioIo<monoio_compat::StreamWrapper<MonoioTcpStream>>;

    fn into_hyper_io(self) -> Self::HyperIo {
        let compat = monoio_compat::StreamWrapper::new(self.0);
        monoio_compat::hyper::MonoioIo::new(compat)
    }

    fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.0.set_nodelay(nodelay)
    }
}

// -- Executor --

#[derive(Clone, Default)]
pub struct MonoioExec;

impl RuntimeExecutor for MonoioExec {
    fn spawn<F: Future<Output = ()> + 'static>(&self, fut: F) {
        spawn_panic_safe(fut);
    }
}

impl<F> hyper::rt::Executor<F> for MonoioExec
where
    F: Future + 'static,
    F::Output: 'static,
{
    fn execute(&self, fut: F) {
        // hyper spawns each in-flight request's handler through this executor, so a
        // panicking handler surfaces here. Catching at the spawn point keeps the
        // panic from unwinding the core thread.
        spawn_panic_safe(async move {
            fut.await;
        });
    }
}

/// Spawn a task that contains its panic instead of unwinding the core thread.
fn spawn_panic_safe<F: Future + 'static>(fut: F) {
    monoio::spawn(async move {
        if let Err(payload) = CatchUnwind::new(fut).await {
            tracing::error!(
                panic = catch_panic::panic_message(payload.as_ref()),
                "task panicked, core continues"
            );
        }
    });
}

// -- Semaphore --

pub struct MonoioSemaphore {
    permits: Rc<Cell<usize>>,
}

impl RuntimeSemaphore for MonoioSemaphore {
    fn new(permits: usize) -> Self {
        MonoioSemaphore {
            permits: Rc::new(Cell::new(permits)),
        }
    }

    fn try_acquire(&self) -> bool {
        let current = self.permits.get();
        if current > 0 {
            self.permits.set(current - 1);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, RawFd};

    use super::*;

    /// Reads `TCP_NODELAY` from the kernel, not from any cached value in monoio.
    fn kernel_nodelay(fd: RawFd) -> bool {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` is an open TCP socket owned by the caller for the duration of
        // the call, and `value`/`len` point to correctly sized, writable storage.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                (&mut value as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert_eq!(
            rc,
            0,
            "getsockopt(TCP_NODELAY): {}",
            io::Error::last_os_error()
        );
        value != 0
    }

    #[test]
    fn set_nodelay_reaches_the_accepted_socket() {
        let mut rt = monoio::RuntimeBuilder::<monoio::FusionDriver>::new()
            .build()
            .expect("build monoio runtime");
        rt.block_on(async {
            let listener = MonoioListener::bind("127.0.0.1:0".parse().expect("valid address"))
                .await
                .expect("bind");
            let addr = listener.0.local_addr().expect("local address");
            let _client = MonoioTcpStream::connect(addr).await.expect("connect");
            let (stream, _) = listener.accept().await.expect("accept");
            let fd = stream.0.as_raw_fd();

            stream.set_nodelay(true).expect("enable TCP_NODELAY");
            assert!(kernel_nodelay(fd));

            stream.set_nodelay(false).expect("disable TCP_NODELAY");
            assert!(!kernel_nodelay(fd));
        });
    }

    #[test]
    fn panicking_handler_does_not_kill_the_core() {
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;

        let mut rt = monoio::RuntimeBuilder::<monoio::FusionDriver>::new()
            .enable_timer()
            .build()
            .expect("build monoio runtime");

        rt.block_on(async {
            let executed = Rc::new(Cell::new(false));
            let exec = MonoioExec;

            // hyper spawns every in-flight request's handler through the executor
            // passed to `serve_connection`; drive that exact path with a handler
            // that panics.
            hyper::rt::Executor::execute(&exec, async { panic!("handler panic") });

            // A task spawned after the panic must still run, which proves the core
            // thread survived instead of being unwound by the panic.
            let executed_by_task = executed.clone();
            RuntimeExecutor::spawn(&exec, async move {
                executed_by_task.set(true);
            });

            for _ in 0..100 {
                if executed.get() {
                    break;
                }
                monoio::time::sleep(Duration::from_millis(1)).await;
            }

            assert!(
                executed.get(),
                "core thread stopped after a handler panicked"
            );
        });
    }
}
