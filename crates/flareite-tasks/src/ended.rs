//! Knowing that a task went without finishing its work.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether a task has gone. A task's closure owns the [`EndGuard`], which
/// sets it when dropped: after the task ran, or without running, when it
/// was cancelled or dropped from a full queue. State that remembers a task
/// is queued checks it, so a task that never ran is started again rather
/// than waited for forever.
#[derive(Debug, Clone)]
pub struct Ended(Arc<AtomicBool>);

/// Sets its [`Ended`] when dropped. It takes no lock, so it's safe to drop
/// anywhere, such as in the scheduler while it makes room in the queue.
#[derive(Debug)]
pub struct EndGuard(Arc<AtomicBool>);

impl Ended {
  /// A flag, and the guard to move into the task.
  pub fn new() -> (Self, EndGuard) {
    let flag = Arc::new(AtomicBool::new(false));
    (Self(flag.clone()), EndGuard(flag))
  }

  pub fn is_ended(&self) -> bool {
    self.0.load(Ordering::Acquire)
  }
}

impl Drop for EndGuard {
  fn drop(&mut self) {
    self.0.store(true, Ordering::Release);
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;
  use crate::{Priority, Scheduler, SchedulerConfig};

  #[test]
  fn tasks_dropped_from_a_full_queue_end() {
    let scheduler = Scheduler::new(SchedulerConfig {
      workers: 1,
      max_queued: 1,
    });
    let (release, wait) = std::sync::mpsc::channel::<()>();
    scheduler.spawn("busy", Priority::Low, None, move |_| {
      let _ = wait.recv_timeout(Duration::from_secs(5));
    });
    // Wait for the worker to take it, leaving the queue empty.
    while scheduler.queued() > 0 {
      std::thread::yield_now();
    }
    let (first, guard) = Ended::new();
    scheduler.spawn("first", Priority::Low, None, move |_| drop(guard));
    assert!(!first.is_ended());
    let (second, guard) = Ended::new();
    scheduler.spawn("second", Priority::High, None, move |_| drop(guard));
    assert!(first.is_ended(), "dropped to make room");
    let _ = release.send(());
    while !second.is_ended() {
      std::thread::yield_now();
    }
  }
}
