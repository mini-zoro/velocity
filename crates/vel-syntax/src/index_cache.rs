//! The editor can borrow grammar contexts directly for the life of its linked set.
//! Index tasks instead lease a separate reloadable runtime, so a dormant index
//! cannot pin eagerly decoded contexts in a set shared by open views.

use crate::SyntaxSet;
use std::{
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};

// Share the regex trimmer's cadence. Keep the index warm for a minute between
// batches, but release everything decoded for it when the last task is idle.
const IDLE_PERIODS: u8 = 12;
static CACHES: LazyLock<Mutex<Vec<Weak<IndexCache>>>> = LazyLock::new(Mutex::default);

#[derive(Debug, Default)]
pub(crate) struct IndexCache(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    runtime: Option<Arc<SyntaxSet>>,
    idle_passes: u8,
    retire: bool,
}

impl SyntaxSet {
    /// Pins the index's decoded grammar and matchers for one running parse. Only
    /// hold the returned set while parsing, not for the life of a project.
    /// It shares context IDs with the source set.
    pub fn index_runtime(&self) -> Arc<Self> {
        let cache = self.index_cache.get_or_init(|| {
            let cache = Arc::new(IndexCache::default());
            CACHES.lock().unwrap().push(Arc::downgrade(&cache));
            cache
        });
        let mut state = cache.0.lock().unwrap();
        state.idle_passes = 0;
        state
            .runtime
            .get_or_insert_with(|| {
                let runtime = Arc::new(self.cold_index_runtime());
                vel_regex::wake_idle_trim();
                runtime
            })
            .clone()
    }
}

impl IndexCache {
    fn trim(&self, pressure: bool) -> (bool, bool) {
        let mut state = self.0.lock().unwrap();
        let Some(leased) = state.runtime.as_ref().map(|r| Arc::strong_count(r) > 1) else {
            return (false, false);
        };
        state.retire |= pressure;
        if leased {
            state.idle_passes = 0;
            return (true, false);
        }
        // The first pass observes the transition to idle. The next twelve are
        // full periods, not a partial one in which the last task may have run.
        state.idle_passes += 1;
        if !state.retire && state.idle_passes <= IDLE_PERIODS {
            return (true, false);
        }
        let old = std::mem::take(&mut *state);
        drop(state);
        drop(old);
        (false, true)
    }
}

fn trim(pressure: bool) -> (bool, bool) {
    let mut caches = CACHES.lock().unwrap();
    let live: Vec<_> = caches.iter().filter_map(Weak::upgrade).collect();
    caches.retain(|cache| cache.strong_count() > 0);
    drop(caches);
    let mut total = (false, false);
    for cache in live {
        let (pending, freed) = cache.trim(pressure);
        total.0 |= pending;
        total.1 |= freed;
    }
    total
}

/// Uses the existing parked regex trimmer to retire all idle syntax caches.
pub fn enable_syntax_idle_trim(period: Duration, after: fn()) {
    vel_regex::enable_idle_trim_with(period, after, || {
        let pass = trim(false);
        if pass.1 {
            vel_regex::trim_runtime_caches();
        }
        pass
    });
}

/// Evicts candidate machines, unused decoded index grammars and dynamic regexes.
pub fn trim_syntax_pressure() {
    trim(true);
    vel_regex::trim_pressure_machines();
    vel_regex::trim_runtime_caches();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SyntaxDefinition, SyntaxSetBuilder, parser::InterpreterState};

    #[test]
    fn index_contexts_reload_and_never_evict_a_leased_runtime() {
        let mut builder = SyntaxSetBuilder::new();
        builder.add(
            SyntaxDefinition::load_from_str(
                "name: Fixture\nscope: source.fixture\ncontexts: {main: []}",
                true,
                None,
            )
            .unwrap(),
        );
        let set = builder.build();
        let lease = set.index_runtime();
        let syntax = &lease.syntaxes()[0];
        InterpreterState::new(syntax)
            .parse_line("fixture\n", &lease)
            .unwrap();
        assert!(syntax.contexts_are_loaded());
        assert!(!set.syntaxes()[0].contexts_are_loaded());
        let weak = Arc::downgrade(&lease);
        let cache = set.index_cache.get().unwrap();
        assert_eq!(cache.trim(true), (true, false));
        drop(lease);
        assert_eq!(cache.trim(false), (false, true));
        assert!(weak.upgrade().is_none());

        let lease = set.index_runtime();
        assert!(!lease.syntaxes()[0].contexts_are_loaded());
        let weak = Arc::downgrade(&lease);
        drop(lease);
        for _ in 0..IDLE_PERIODS {
            assert_eq!(cache.trim(false), (true, false));
        }
        assert_eq!(cache.trim(false), (false, true));
        assert!(weak.upgrade().is_none());
    }
}
