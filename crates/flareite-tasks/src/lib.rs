//! Background work for Flareite.
//!
//! - [`Scheduler`]: a fixed pool of worker threads with priorities,
//!   cooperative cancellation, keyed replacement (a new task with the same
//!   key cancels the old one), and a bounded queue.
//! - [`Metrics`]: named timing histograms for instrumentation.
//! - [`Ended`]: whether a task went, run or not, for state that waits on it.
//!
//! Nothing here depends on the editor; tasks are plain closures.

mod ended;
mod metrics;
mod scheduler;

pub use ended::{EndGuard, Ended};
pub use metrics::{Histogram, Metrics, Summary, Timer};
pub use scheduler::{CancelToken, Priority, Scheduler, SchedulerConfig, TaskHandle, TaskStats};
