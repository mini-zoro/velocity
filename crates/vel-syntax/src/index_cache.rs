//! The editor and index share decoded grammars, but index-only contexts and
//! matchers are pinned only by an active index runtime.

use crate::SyntaxSet;
use std::{
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};

static CACHES: LazyLock<Mutex<Vec<Weak<IndexCache>>>> = LazyLock::new(Mutex::default);
/// Short settle window after the last active index batch finishes before shared
/// dynamic regex caches and allocator relief run, avoiding thrash across rapid batches.
const INDEX_BATCH_SETTLE: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
pub(crate) struct IndexCache(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    runtime: Option<Arc<SyntaxSet>>,
    batches: usize,
    retired: bool,
}

/// Keeps the index cache warm across queued tasks, without creating a runtime.
#[derive(Debug)]
#[must_use]
pub struct IndexActivity {
    cache: Arc<IndexCache>,
}

impl Drop for IndexActivity {
    fn drop(&mut self) {
        let mut state = self.cache.0.lock().unwrap();
        state.batches -= 1;
        let last_batch = state.batches == 0;
        if last_batch {
            if state
                .runtime
                .as_ref()
                .is_some_and(|r| Arc::strong_count(r) == 1)
            {
                let retired = state.runtime.take();
                state.retired = true;
                drop(state);
                drop(retired);
                // Settle briefly before pruning shared dynamic regexes and
                // requesting allocator relief. Do not touch those caches on the
                // index writer.
                vel_regex::wake_idle_trim_soon(INDEX_BATCH_SETTLE);
            } else if state.runtime.is_some() || state.retired {
                drop(state);
                vel_regex::wake_idle_trim_soon(INDEX_BATCH_SETTLE);
            }
        }
    }
}

impl SyntaxSet {
    fn index_cache(&self) -> &Arc<IndexCache> {
        self.index_cache.get_or_init(|| {
            let cache = Arc::new(IndexCache::default());
            CACHES.lock().unwrap().push(Arc::downgrade(&cache));
            cache
        })
    }

    /// Marks a batch active until its queued and running tasks finish. Pressure
    /// may still retire the runtime if there is no parser lease.
    pub fn index_activity(&self) -> IndexActivity {
        let cache = self.index_cache().clone();
        cache.0.lock().unwrap().batches += 1;
        IndexActivity { cache }
    }

    /// Pins grammar data and matchers for one index parse. It shares context IDs
    /// and decoded grammars with the editor, but does not extend the lifetime of
    /// index-only data beyond the end of the batch or the next idle pass.
    /// Hold it only while parsing.
    pub fn index_runtime(&self) -> Arc<Self> {
        let mut state = self.index_cache().0.lock().unwrap();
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
        if !pressure && state.batches != 0 {
            let pending = state.runtime.is_some() || state.retired;
            return (pending, false);
        }
        let retired = std::mem::take(&mut state.retired);
        let Some(leased) = state.runtime.as_ref().map(|r| Arc::strong_count(r) > 1) else {
            return (false, retired);
        };
        if leased {
            if retired {
                state.retired = true;
            }
            let retry_soon = !pressure && state.batches == 0;
            drop(state);
            if retry_soon {
                vel_regex::wake_idle_trim_soon(INDEX_BATCH_SETTLE);
            }
            return (true, false);
        }
        let old = state.runtime.take();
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

    fn fixture() -> SyntaxSet {
        let mut builder = SyntaxSetBuilder::new();
        builder.add(
            SyntaxDefinition::load_from_str(
                "name: Fixture\nscope: source.fixture\ncontexts: {main: [{match: 'a', scope: variable.fixture}]}",
                true,
                None,
            )
            .unwrap(),
        );
        builder.build()
    }

    #[test]
    fn index_contexts_retire_at_batch_end_and_never_evict_a_lease() {
        let set = fixture();
        let activity = set.index_activity();
        let second_batch = set.index_activity();
        let cache = set.index_cache();
        assert_eq!(cache.trim(false), (false, false));
        let lease = set.index_runtime();
        let syntax = &lease.syntaxes()[0];
        InterpreterState::new(syntax)
            .parse_line("fixture\n", &lease)
            .unwrap();
        assert!(syntax.contexts_are_loaded());
        assert!(!set.syntaxes()[0].contexts_are_loaded());
        let weak = Arc::downgrade(&lease);
        assert_eq!(cache.trim(false), (true, false));
        assert_eq!(cache.trim(true), (true, false));
        drop(lease);
        assert_eq!(cache.trim(false), (true, false));
        drop(activity);
        assert!(weak.upgrade().is_some());
        assert_eq!(cache.trim(false), (true, false));
        drop(second_batch);
        assert!(weak.upgrade().is_none());
        assert_eq!(cache.trim(false), (false, true));
        assert_eq!(cache.trim(false), (false, false));

        let _activity = set.index_activity();
        let lease = set.index_runtime();
        assert!(!lease.syntaxes()[0].contexts_are_loaded());
        let weak = Arc::downgrade(&lease);
        drop(lease);
        assert_eq!(cache.trim(true), (false, true));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn index_reuses_editor_contexts_and_warm_matchers() {
        let set = fixture();
        let syntax = &set.syntaxes()[0];
        let main = syntax.context_ids()["main"];
        let editor_patterns = set.context_patterns(main, None, main).unwrap();
        let index = set.index_runtime();
        let index_patterns = index.context_patterns(main, None, main).unwrap();
        assert!(std::ptr::eq(
            set.get_context(&main).unwrap(),
            index.get_context(&main).unwrap()
        ));
        assert!(Arc::ptr_eq(&editor_patterns, &index_patterns));
    }

    #[test]
    fn index_reuses_warm_matchers_for_the_same_base_context() {
        let mut builder = SyntaxSetBuilder::new();
        for source in [
            r#"{"name":"Host","scopeName":"source.host","patterns":[{"match":"a"}]}"#,
            r#"{"name":"Guest","scopeName":"source.guest","patterns":[{"include":"$base"}]}"#,
        ] {
            builder.add(SyntaxDefinition::load_tm_language(source).unwrap());
        }
        let set = builder.build();
        let host = set.find_syntax_by_name("Host").unwrap().context_ids()["main"];
        let guest = set.find_syntax_by_name("Guest").unwrap().context_ids()["main"];
        assert!(set.get_context(&guest).unwrap().uses_base);
        let editor_patterns = set.context_patterns(guest, None, host).unwrap();
        let index = set.index_runtime();
        assert!(Arc::ptr_eq(
            &editor_patterns,
            &index.context_patterns(guest, None, host).unwrap()
        ));
    }

    #[test]
    fn editor_can_adopt_index_contexts_without_pinning_private_matchers() {
        let set = fixture();
        let index = set.index_runtime();
        let main = index.syntaxes()[0].context_ids()["main"];
        let index_patterns = index.context_patterns(main, None, main).unwrap();
        let private = Arc::downgrade(&index_patterns);
        drop(index_patterns);
        assert!(!set.syntaxes()[0].contexts_are_loaded());

        let context = set.get_context(&main).unwrap();
        assert!(std::ptr::eq(context, index.get_context(&main).unwrap()));
        assert!(context.compiled.0.get().is_none());
        let editor_patterns = set.context_patterns(main, None, main).unwrap();
        assert!(Arc::ptr_eq(
            &editor_patterns,
            &index.context_patterns(main, None, main).unwrap()
        ));

        drop(index);
        assert_eq!(set.index_cache().trim(false), (false, true));
        assert!(private.upgrade().is_none());
        assert!(std::ptr::eq(context, set.get_context(&main).unwrap()));
    }
}
