//! Keeps a key that is held down, or was typed early, from answering a question that
//! nobody has read.

use std::time::{Duration, Instant};

/// How long a question must have been on the screen before an answer counts.
pub const TIME_TO_READ: Duration = Duration::from_millis(500);
/// And how long there must have been no other such key. More than keyboards wait before
/// a key that is held down repeats, which is often more than half a second.
pub const HELD: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Reading {
    /// Since when the question can be read; `None` if it cannot.
    readable: Option<Instant>,
    /// The last press of a key that can be an answer, whatever it was for.
    pressed: Option<Instant>,
}

impl Reading {
    /// To be told after every frame whether the question is on the screen with all that
    /// matters.
    pub fn drawn(&mut self, whole: bool) {
        self.readable = match whole {
            true => self.readable.or_else(|| Some(Instant::now())),
            false => None,
        };
    }

    /// There is another question now, or none.
    pub fn start_over(&mut self) {
        self.readable = None;
    }

    pub fn pressed(&mut self) {
        self.pressed = Some(Instant::now());
    }

    /// Whether the user has had the time to read the question, and is not just holding
    /// a key down.
    pub fn done(&self) -> bool {
        self.readable.is_some_and(|t| t.elapsed() >= TIME_TO_READ)
            && self.pressed.is_none_or(|t| t.elapsed() >= HELD)
    }

    /// For tests: as if this long had passed since everything so far.
    #[cfg(test)]
    pub fn pass_time(&mut self, time: Duration) {
        for t in [&mut self.readable, &mut self.pressed] {
            *t = t.and_then(|t| t.checked_sub(time));
        }
    }
}
