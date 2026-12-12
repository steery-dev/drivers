//! What a driver keeps from one line of a run (`turn/read`'s `turn`) to the next: one `T` a
//! run, for the newest [`RUNS`] runs only, as a run's lines arrive one at a time.

use std::collections::{HashMap, VecDeque};

/// How many runs' state is kept: one per run the runtime reads, the newest.
pub const RUNS: usize = 64;

/// One `T` for each of the newest [`RUNS`] runs.
pub struct Runs<T> {
    by: HashMap<String, T>,
    order: VecDeque<String>,
}

impl<T> Default for Runs<T> {
    fn default() -> Self {
        Self {
            by: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<T: Default> Runs<T> {
    /// The state of the run `turn`, new where none is kept; the oldest run's goes for it.
    pub fn of(&mut self, turn: &str) -> &mut T {
        if !self.by.contains_key(turn) {
            if self.order.len() >= RUNS
                && let Some(oldest) = self.order.pop_front()
            {
                self.by.remove(&oldest);
            }
            self.order.push_back(turn.to_owned());
        }
        self.by.entry(turn.to_owned()).or_default()
    }
}
