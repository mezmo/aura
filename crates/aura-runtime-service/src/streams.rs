//! What the streaming calls share: the heartbeat and the shutdown that ends
//! them.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior};

use crate::ServiceState;

/// How often a stream sends a heartbeat.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// The heartbeat that follows the one a stream sends when it opens: its
/// first tick comes one period from now. A tick missed while the stream
/// was sending is skipped, not sent late.
pub(crate) fn heartbeat_after_the_first() -> Interval {
    let mut heartbeat =
        tokio::time::interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    heartbeat
}

/// Resolves once the server has begun shutting down and the runtime has no
/// run going. A stream ends when this resolves.
pub(crate) fn shutdown_with_no_run_going(
    state: &ServiceState,
) -> impl Future<Output = ()> + Send + 'static {
    let shutting_down = state.shutting_down.clone();
    let runtime = Arc::clone(&state.runtime);
    async move {
        shutting_down.cancelled().await;
        runtime.idle().await;
    }
}
