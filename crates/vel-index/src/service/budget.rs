use crate::FileAnalysis;
use std::sync::{Arc, Condvar, Mutex};

/// Global budget across active syntax/word analyses, queued completion payloads,
/// and journal serialization buffers.
pub(super) const IN_FLIGHT_BYTES: u64 = 24 * 1024 * 1024;
/// Source files at or above this size are scheduled through the large-file concurrency cap
/// so they never run across all shared workers simultaneously.
pub(super) const LARGE_FILE_BYTES: u64 = 256 * 1024;

pub(super) const fn max_large_concurrency(workers: usize) -> usize {
    if workers >= 4 { 2 } else { 1 }
}

/// Estimates peak worker heap bytes for reading, parsing and building `FileAnalysis`.
pub(super) const fn estimate_parse_bytes(source_bytes: u64, prepared: bool) -> u64 {
    let bytes = if prepared {
        (8 * 1024_u64).saturating_add(source_bytes.saturating_mul(4))
    } else {
        (64 * 1024_u64).saturating_add(source_bytes.saturating_mul(8))
    };
    if bytes == 0 { 1 } else { bytes }
}

/// Estimates heap bytes retained once parsing finishes and only `FileAnalysis`
/// plus the bounded journal buffer remain in flight until the coordinator applies it.
pub(super) fn estimate_retained_bytes(analysis: &FileAnalysis) -> u64 {
    analysis.estimated_bytes().saturating_add(64 * 1024).max(1)
}

/// Limits estimated parse/analysis/serialization memory and large-file concurrency
/// across all shared workers and all roots.
///
/// Two-gate admission prevents both OOM spikes and head-of-line blocking:
/// 1. Large files wait on a bounded large-file slot (`max_large < workers`), so excess
///    large files do not block small files from using remaining byte budget.
/// 2. Eligible tasks acquire byte budget in FIFO order so a large file that holds a
///    large-file slot drains the byte budget instead of starving behind small files.
#[derive(Debug)]
pub(super) struct Budget {
    limit: u64,
    max_large: usize,
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct State {
    bytes: u64,
    large: usize,
    next_large: u64,
    serving_large: u64,
    next_bytes: u64,
    serving_bytes: u64,
    #[cfg(test)]
    peak_bytes: u64,
    #[cfg(test)]
    peak_large: usize,
}

#[derive(Debug)]
pub(super) struct Permit {
    budget: Arc<Budget>,
    bytes: u64,
    large: bool,
}

impl Budget {
    pub(super) fn new(limit: u64, max_large: usize) -> Self {
        Self {
            limit: limit.max(1),
            max_large: max_large.max(1),
            state: Mutex::default(),
            ready: Condvar::new(),
        }
    }

    pub(super) fn acquire(
        self: &Arc<Self>,
        bytes: u64,
        large: bool,
        cancelled: impl Fn() -> bool,
    ) -> Option<Permit> {
        let bytes = bytes.max(1);
        let mut state = self.state.lock().unwrap();
        if large {
            let large_ticket = state.next_large;
            state.next_large += 1;
            loop {
                if state.serving_large == large_ticket {
                    let stopped = cancelled();
                    if stopped || state.large < self.max_large {
                        state.serving_large += 1;
                        if stopped {
                            self.ready.notify_all();
                            return None;
                        }
                        state.large += 1;
                        #[cfg(test)]
                        {
                            assert!(state.large <= self.max_large);
                            state.peak_large = state.peak_large.max(state.large);
                        }
                        if state.serving_large != state.next_large && state.large < self.max_large {
                            self.ready.notify_all();
                        }
                        break;
                    }
                }
                state = self.ready.wait(state).unwrap();
            }
        }
        let ticket = state.next_bytes;
        state.next_bytes += 1;
        loop {
            if state.serving_bytes == ticket {
                let stopped = cancelled();
                if stopped || state.bytes == 0 || bytes <= self.limit.saturating_sub(state.bytes) {
                    state.serving_bytes += 1;
                    if stopped {
                        if large {
                            state.large -= 1;
                        }
                        self.ready.notify_all();
                        return None;
                    }
                    state.bytes += bytes;
                    #[cfg(test)]
                    {
                        assert!(state.bytes <= self.limit || state.bytes == bytes);
                        state.peak_bytes = state.peak_bytes.max(state.bytes);
                    }
                    if state.serving_bytes != state.next_bytes
                        || (state.serving_large != state.next_large && state.large < self.max_large)
                    {
                        self.ready.notify_all();
                    }
                    return Some(Permit {
                        budget: Arc::clone(self),
                        bytes,
                        large,
                    });
                }
            }
            state = self.ready.wait(state).unwrap();
        }
    }
}

impl Permit {
    /// Updates the permit after temporary parse buffers drop, waking queued tasks if smaller.
    pub(super) fn retain(&mut self, bytes: u64) {
        let bytes = bytes.max(1);
        let mut state = self.budget.state.lock().unwrap();
        let previous = self.bytes;
        self.bytes = bytes;
        if bytes >= previous {
            state.bytes += bytes - previous;
            #[cfg(test)]
            {
                state.peak_bytes = state.peak_bytes.max(state.bytes);
            }
        } else {
            state.bytes -= previous - bytes;
            if state.serving_bytes != state.next_bytes {
                self.budget.ready.notify_all();
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock().unwrap();
        state.bytes -= self.bytes;
        if self.large {
            state.large -= 1;
        }
        if state.serving_bytes != state.next_bytes || state.serving_large != state.next_large {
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
        let budget = Arc::new(Budget::new(16, 2));
        let a = budget.acquire(10, false, || false).unwrap();
        let b = budget.acquire(6, false, || false).unwrap();
        assert_eq!(budget.state.lock().unwrap().peak_bytes, 16);
        thread::scope(|scope| {
            let (admitted, large) = mpsc::channel();
            let (finish, done) = mpsc::channel();
            let budget = &budget;
            scope.spawn(move || {
                let _permit = budget.acquire(20, true, || false).unwrap();
                admitted.send(budget.state.lock().unwrap().bytes).unwrap();
                done.recv().unwrap();
            });
            while budget.state.lock().unwrap().next_bytes != 3 {
                thread::yield_now();
            }
            assert!(large.try_recv().is_err());
            drop(a);
            drop(b);
            assert_eq!(large.recv().unwrap(), 20);
            let (admitted, small) = mpsc::channel();
            scope.spawn(move || {
                let _permit = budget.acquire(1, false, || false).unwrap();
                admitted.send(budget.state.lock().unwrap().bytes).unwrap();
            });
            while budget.state.lock().unwrap().next_bytes != 4 {
                thread::yield_now();
            }
            assert!(small.try_recv().is_err());
            finish.send(()).unwrap();
            assert_eq!(small.recv().unwrap(), 1);
        });
        assert_eq!(budget.state.lock().unwrap().peak_bytes, 20);
        assert_eq!(budget.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn large_files_respect_concurrency_cap_without_blocking_small_files_and_downgrade_wakes_waiters()
     {
        let budget = Arc::new(Budget::new(100, 2));
        let mut l1 = budget.acquire(30, true, || false).unwrap();
        let l2 = budget.acquire(30, true, || false).unwrap();
        thread::scope(|scope| {
            let (l3_tx, l3_rx) = mpsc::channel();
            let (l3_release, l3_done) = mpsc::channel();
            let budget_ref = &budget;
            scope.spawn(move || {
                let _permit = budget_ref.acquire(30, true, || false).unwrap();
                l3_tx.send(()).unwrap();
                l3_done.recv().unwrap();
            });
            while budget.state.lock().unwrap().next_large != 3 {
                thread::yield_now();
            }
            // Third large file waits on the large-file cap even though 40 bytes remain.
            assert!(l3_rx.try_recv().is_err());
            // Small files can still use the remaining byte budget concurrently!
            let s1 = budget.acquire(25, false, || false).unwrap();
            assert_eq!(budget.state.lock().unwrap().bytes, 85);

            // A small file exceeding remaining byte budget waits until `retain` downgrades l1.
            let (s2_tx, s2_rx) = mpsc::channel();
            scope.spawn(move || {
                let _permit = budget_ref.acquire(25, false, || false).unwrap();
                s2_tx.send(()).unwrap();
            });
            while budget.state.lock().unwrap().next_bytes != 4 {
                thread::yield_now();
            }
            assert!(s2_rx.try_recv().is_err());
            l1.retain(5);
            s2_rx.recv().unwrap();

            drop(s1);
            drop(l1);
            // Releasing one large slot admits l3.
            l3_rx.recv().unwrap();
            assert_eq!(budget.state.lock().unwrap().peak_large, 2);
            l3_release.send(()).unwrap();
            drop(l2);
        });
        let final_state = budget.state.lock().unwrap();
        assert_eq!(final_state.bytes, 0);
        assert_eq!(final_state.large, 0);
    }
}
