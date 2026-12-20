//! Contain a panic inside one future instead of unwinding the thread polling it.

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::{Context, Poll};

use pin_project::pin_project;

/// A future wrapper that turns a panic raised while polling the inner future
/// into an `Err` carrying the panic payload.
///
/// monoio spawns tasks without a panic boundary, so a panicking handler would
/// otherwise unwind the whole core thread and drop every connection it owns.
#[pin_project]
pub struct CatchUnwind<F> {
    #[pin]
    future: F,
}

impl<F: Future> CatchUnwind<F> {
    pub fn new(future: F) -> Self {
        Self { future }
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match std::panic::catch_unwind(AssertUnwindSafe(|| this.future.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// Best-effort readable form of a panic payload for logging.
pub fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "non-string panic payload"
    }
}

#[cfg(test)]
mod tests {
    use crate::server::gmf_server::block_on_simple;

    use super::*;

    #[test]
    fn panic_is_turned_into_err() {
        let result = block_on_simple(CatchUnwind::new(async { panic!("handler panic") }));
        let payload = result.expect_err("panic should be caught");
        assert_eq!(panic_message(payload.as_ref()), "handler panic");
    }

    #[test]
    fn output_is_forwarded_when_there_is_no_panic() {
        let result = block_on_simple(CatchUnwind::new(async { 7_u32 }));
        assert_eq!(result.expect("no panic"), 7);
    }
}
