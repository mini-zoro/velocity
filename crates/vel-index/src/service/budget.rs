use std::sync::{Condvar, Mutex};

pub(super) const IN_FLIGHT_BYTES: u64 = 16 * 1024 * 1024;

/// Limits source bytes across all workers and all roots. FIFO admission lets
/// a large file drain the budget instead of starving behind new small files.
pub(super) struct Budget {
    limit: u64,
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    bytes: u64,
    next: u64,
    serving: u64,
    #[cfg(test)]
    peak: u64,
}

pub(super) struct Permit<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Budget {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            state: Mutex::default(),
            ready: Condvar::new(),
        }
    }

    pub(super) fn acquire(&self, bytes: u64, cancelled: impl Fn() -> bool) -> Option<Permit<'_>> {
        let bytes = bytes.max(1);
        let mut state = self.state.lock().unwrap();
        let ticket = state.next;
        state.next += 1;
        loop {
            if state.serving == ticket {
                let stopped = cancelled();
                if stopped || state.bytes == 0 || bytes <= self.limit.saturating_sub(state.bytes) {
                    state.serving += 1;
                    if state.serving != state.next {
                        self.ready.notify_all();
                    }
                    if stopped {
                        return None;
                    }
                    state.bytes += bytes;
                    #[cfg(test)]
                    {
                        assert!(state.bytes <= self.limit || state.bytes == bytes);
                        state.peak = state.peak.max(state.bytes);
                    }
                    return Some(Permit {
                        budget: self,
                        bytes,
                    });
                }
            }
            state = self.ready.wait(state).unwrap();
        }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock().unwrap();
        state.bytes -= self.bytes;
        if state.serving != state.next {
            self.budget.ready.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    #[test]
    fn workers_respect_the_byte_cap_and_a_larger_file_runs_alone() {
        let budget = Budget::new(16);
        let a = budget.acquire(10, || false).unwrap();
        let b = budget.acquire(6, || false).unwrap();
        assert_eq!(budget.state.lock().unwrap().peak, 16);
        thread::scope(|scope| {
            let (admitted, large) = mpsc::channel();
            let (finish, done) = mpsc::channel();
            let budget = &budget;
            scope.spawn(move || {
                let _permit = budget.acquire(20, || false).unwrap();
                admitted.send(budget.state.lock().unwrap().bytes).unwrap();
                done.recv().unwrap();
            });
            while budget.state.lock().unwrap().next != 3 {
                thread::yield_now();
            }
            assert!(large.try_recv().is_err());
            drop(a);
            drop(b);
            assert_eq!(large.recv().unwrap(), 20);
            let (admitted, small) = mpsc::channel();
            scope.spawn(move || {
                let _permit = budget.acquire(1, || false).unwrap();
                admitted.send(budget.state.lock().unwrap().bytes).unwrap();
            });
            while budget.state.lock().unwrap().next != 4 {
                thread::yield_now();
            }
            assert!(small.try_recv().is_err());
            finish.send(()).unwrap();
            assert_eq!(small.recv().unwrap(), 1);
        });
        assert_eq!(budget.state.lock().unwrap().peak, 20);
    }
}
