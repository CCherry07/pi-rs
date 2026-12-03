//! Safe synchronous and asynchronous panic containment for plugin, tool, and command callbacks.

use std::any::Any;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::task::Poll;

use crate::{PluginError, PluginId};

pub(crate) fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Runs a synchronous callback inside `catch_unwind`, returning a formatted panic message on unwind.
#[doc(hidden)]
pub fn catch_sync_unwind<F, T>(callback: F) -> Result<T, String>
where
    F: FnOnce() -> T,
{
    catch_unwind(AssertUnwindSafe(callback)).map_err(panic_payload_message)
}

/// Constructs and polls a future inside `catch_unwind`, isolating panics in both setup and `poll`.
#[doc(hidden)]
pub async fn catch_async_unwind<F, Fut, T>(make_future: F) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let future = match catch_unwind(AssertUnwindSafe(make_future)) {
        Ok(future) => future,
        Err(payload) => return Err(panic_payload_message(payload)),
    };
    let mut future = pin!(future);
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(panic_payload_message(payload))),
        },
    )
    .await
}

pub(crate) fn hook_panic_error(
    plugin_id: PluginId,
    hook: &'static str,
    panic_message: String,
) -> PluginError {
    PluginError::Hook {
        plugin_id,
        hook,
        source_path: None,
        message: format!("plugin panicked: {panic_message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catches_synchronous_and_polled_panics() {
        let sync_err = catch_async_unwind(|| -> std::future::Ready<()> {
            panic!("boom before future");
        })
        .await
        .unwrap_err();
        assert_eq!(sync_err, "boom before future");

        let async_err = catch_async_unwind(|| async {
            tokio::task::yield_now().await;
            panic!("boom after yield: {}", 42);
        })
        .await
        .unwrap_err();
        assert_eq!(async_err, "boom after yield: 42");
    }
}
