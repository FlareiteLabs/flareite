//! Gathering output into fewer, larger messages.
//!
//! A build prints in many small writes (a progress bar redrawn, a line at a
//! time), each its own read of the pseudoterminal. Every message costs the
//! frontend a turn of its event loop, so output read within [`WINDOW`] of
//! the last message goes in the next one, as VS Code's terminals do. Output
//! after a quiet spell, such as a typed key's echo, goes at once.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Least time between messages while output keeps coming.
pub const WINDOW: Duration = Duration::from_millis(5);
/// A message this large (in bytes) goes without waiting for the window, and
/// the reader waits while one is waiting.
pub const MAX_BATCH: usize = 64 * 1024;

#[derive(Default)]
struct State {
  text: String,
  closed: bool,
}

/// Output between the reader and the thread that sends it.
#[derive(Default)]
pub struct Batch {
  state: Mutex<State>,
  changed: Condvar,
}

impl Batch {
  fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Adds output, waiting while a full message is waiting to be taken.
  /// Returns false once closed.
  pub fn push(&self, text: &str) -> bool {
    let mut state = self.lock();
    while state.text.len() >= MAX_BATCH && !state.closed {
      state = self
        .changed
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
    if state.closed {
      return false;
    }
    state.text.push_str(text);
    self.changed.notify_all();
    true
  }

  /// No more output comes. What's waiting is still taken.
  pub fn close(&self) {
    self.lock().closed = true;
    self.changed.notify_all();
  }

  /// Waits for output, then until `not_before` for more (unless a full
  /// message gathers first, or it's closed), and takes all of it. `None`
  /// once closed with nothing left.
  pub fn take(&self, not_before: Instant) -> Option<String> {
    let mut state = self.lock();
    while state.text.is_empty() && !state.closed {
      state = self
        .changed
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
    loop {
      let now = Instant::now();
      if state.closed || state.text.len() >= MAX_BATCH || now >= not_before {
        break;
      }
      state = self
        .changed
        .wait_timeout(state, not_before - now)
        .unwrap_or_else(PoisonError::into_inner)
        .0;
    }
    if state.text.is_empty() {
      return None;
    }
    let text = std::mem::take(&mut state.text);
    self.changed.notify_all();
    Some(text)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::thread;

  use super::*;

  #[test]
  fn output_after_a_quiet_spell_goes_at_once() {
    let batch = Batch::default();
    assert!(batch.push("a"));
    let started = Instant::now();
    assert_eq!(batch.take(Instant::now()).as_deref(), Some("a"));
    assert!(started.elapsed() < Duration::from_secs(1));
  }

  #[test]
  fn output_within_the_window_goes_together() {
    let batch = Arc::new(Batch::default());
    assert!(batch.push("a"));
    let pusher = {
      let batch = batch.clone();
      thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        batch.push("b")
      })
    };
    let taken = batch.take(Instant::now() + Duration::from_millis(500));
    assert!(pusher.join().expect("pusher"));
    assert_eq!(taken.as_deref(), Some("ab"));
  }

  #[test]
  fn a_full_message_goes_without_waiting() {
    let batch = Batch::default();
    assert!(batch.push(&"x".repeat(MAX_BATCH)));
    let started = Instant::now();
    let taken = batch.take(Instant::now() + Duration::from_secs(30));
    assert_eq!(taken.map(|text| text.len()), Some(MAX_BATCH));
    assert!(started.elapsed() < Duration::from_secs(10));
  }

  #[test]
  fn closing_leaves_what_waits_to_be_taken() {
    let batch = Batch::default();
    assert!(batch.push("last"));
    batch.close();
    assert!(!batch.push("more"));
    let far = Instant::now() + Duration::from_secs(30);
    assert_eq!(batch.take(far).as_deref(), Some("last"));
    assert_eq!(batch.take(far), None);
  }
}
