//! Lazy, bounded multi-pattern candidate machines. Onig remains the exact oracle.
use crate::{Match, MatcherBackend, OnigSet, PatternMatcher, PatternSet, PatternSpec, SearchCache};
use regex_automata::{
    Input, MatchError, MatchKind,
    hybrid::{
        dfa::DFA,
        regex::{Cache, Regex as DfaRegex},
    },
    nfa::thompson::{NFA, WhichCaptures},
};
use regex_syntax::hir::{Class, Hir, HirKind};
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex, OnceLock, TryLockError, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::Thread,
    time::{Duration, Instant},
};
static NEXT_SET: AtomicUsize = AtomicUsize::new(1);

/// Keep unusually expensive NFAs warm longer than the common small ones.
const EVICT_STATES: usize = 8192;
/// At the app's five-second cadence, 12 full idle periods is one minute.
const LARGE_IDLE_PERIODS: u8 = 12;
/// Every live backend, so one pass can trim them all.
static BACKENDS: LazyLock<Mutex<Vec<Weak<Shared>>>> = LazyLock::new(Mutex::default);
/// The background trimmer, when the process enabled one.
static TRIMMER: OnceLock<Thread> = OnceLock::new();
/// Optional expedited deadline for non-aging extra cache trims (e.g. end of an index batch).
static EXPEDITE_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);

/// Limits shared by all contexts in one backend (normally one syntax set).
#[derive(Debug, Clone)]
pub struct MultiDfaConfig {
    /// Compare initial warm queries and retain Onig for contexts without a clear gain.
    pub adaptive: bool,
    /// Assert full match/capture equality against a fresh Onig query (diagnostic mode).
    pub verify_matches: bool,
    /// Hard bound on resident candidate machines, including their search caches.
    pub memory_limit: usize,
    /// Maximum lazy transition cache per context. Oversized contexts use Onig.
    pub context_cache_limit: usize,
    /// Contexts below this rule count use Onig directly.
    pub minimum_patterns: usize,
}
impl Default for MultiDfaConfig {
    fn default() -> Self {
        Self {
            adaptive: false,
            verify_matches: false,
            memory_limit: 32 * 1024 * 1024,
            // Larger combined rule sets otherwise exhaust the NFA/transition
            // allowance and fall back to one native search per pattern. The
            // shared 32 MiB resident budget still bounds all contexts together.
            context_cache_limit: 1024 * 1024,
            minimum_patterns: 4,
        }
    }
}
/// Diagnostics for lazy compilation and the actual resident machine/cache budget.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MultiDfaStats {
    /// Number of distinct pattern lists registered, including contexts using Onig.
    pub pattern_sets: usize,
    /// Number of first-use/recompilation attempts.
    pub compilations: usize,
    /// Actual resident machine and cache bytes (excluding Onig and source HIR).
    pub resident_bytes: usize,
    /// Largest observed resident byte count after budget enforcement.
    pub peak_bytes: usize,
    /// Compiled machines removed in LRU order.
    pub evictions: usize,
    /// Search caches handed back by idle trims (the machine stays compiled).
    pub idle_cache_releases: usize,
    /// Machines removed by idle trims; they compile again on their next use.
    pub idle_evictions: usize,
    /// ASCII line/context classifications performed.
    pub classifications: u64,
    /// Contexts where compilation or a DFA resource limit selected Onig.
    pub fallbacks: usize,
    /// Contexts selected for Onig after comparing 64 warm queries.
    pub adaptive_onig_sets: usize,
    /// First-use compile durations in milliseconds; at most 8192 observations.
    pub compile_ms: Vec<f64>,
}
/// Multi-pattern DFA backend with shared ordered sets and a global LRU budget.
///
/// A machine nominates all possible rules once per context/line. Only nominated
/// rules and unsupported patterns run in Oniguruma, in original priority order.
/// Unicode haystacks use Onig, preserving its exact word class and full folding.
/// No automaton/cache is held by parser checkpoints or per-line workspaces.
#[derive(Debug, Clone)]
pub struct MultiDfa(Arc<Shared>);
#[derive(Debug)]
struct Shared {
    config: MultiDfaConfig,
    index_only: bool,
    pool: Mutex<Pool>,
}
impl Shared {
    fn trim_idle(&self) -> IdleTrim {
        match self.pool.try_lock() {
            Ok(mut pool) => pool.trim_idle(),
            Err(TryLockError::Poisoned(error)) => error.into_inner().trim_idle(),
            Err(TryLockError::WouldBlock) => IdleTrim {
                pending: true,
                freed_bytes: 0,
            },
        }
    }

    fn reap_dropped(&self) -> IdleTrim {
        match self.pool.try_lock() {
            Ok(mut pool) => pool.reap_dropped(),
            Err(TryLockError::Poisoned(error)) => error.into_inner().reap_dropped(),
            Err(TryLockError::WouldBlock) => IdleTrim {
                pending: true,
                freed_bytes: 0,
            },
        }
    }

    fn trim_pressure(&self) {
        // A search owns the pool lock for its whole query. Move the table out
        // under that lock and free it outside the lock so new queries can run.
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let machines = std::mem::take(&mut pool.machines);
        pool.stats.resident_bytes = 0;
        pool.prune_sets();
        drop(pool);
        drop(machines);
    }
}
type Key = Vec<(String, bool, usize)>;
#[derive(Debug, Default)]
struct Pool {
    sets: HashMap<Key, Weak<MultiSet>>,
    machines: HashMap<usize, Resident>,
    clock: u64,
    stats: MultiDfaStats,
    /// `clock` at the last idle trim: a machine whose `last_used` is not later sat
    /// unused for a whole trim period.
    trimmed_at: u64,
    /// Some machine may still give memory back; the trimmer keeps running.
    armed: bool,
}
impl Pool {
    /// One idle pass. A machine unused for one trim period hands back its search
    /// cache; a small one unused for two is evicted, a large one after twelve.
    fn trim_idle(&mut self) -> IdleTrim {
        let since = self.trimmed_at;
        self.trimmed_at = self.clock;
        let mut pending = false;
        let mut freed = 0;
        self.machines.retain(|_, resident| {
            let Some(machine) = &mut resident.machine else {
                return false;
            };
            // If the last context matcher disappeared during another search,
            // MultiSet::drop could not take the lock. No caller can use this
            // machine again: reclaim it now, regardless of its size or age.
            if resident.owner.strong_count() == 0 {
                freed += machine.bytes();
                self.stats.idle_evictions += 1;
                return false;
            }
            if resident.last_used > since {
                resident.idle_periods = 0;
                pending = true;
                return true;
            }
            resident.idle_periods = resident.idle_periods.saturating_add(1);
            let periods = if machine.nfa_states() <= EVICT_STATES {
                2
            } else {
                LARGE_IDLE_PERIODS
            };
            if resident.idle_periods == 1 {
                let before = machine.bytes();
                machine.cache = None;
                freed += before.saturating_sub(machine.bytes());
                self.stats.idle_cache_releases += 1;
            }
            if resident.idle_periods >= periods {
                freed += machine.bytes();
                self.stats.idle_evictions += 1;
                false
            } else {
                pending = true;
                true
            }
        });
        // Residents are stored inline (2.4 KiB each), so the table of a pool that
        // once held a few hundred machines stays at 0.6 MiB after they all leave.
        if self.machines.capacity() > 4 * self.machines.len().max(16) {
            self.machines.shrink_to_fit();
        }
        self.prune_sets();
        self.stats.resident_bytes = self.stats.resident_bytes.saturating_sub(freed);
        self.armed = pending;
        IdleTrim {
            pending,
            freed_bytes: freed,
        }
    }

    /// Reclaims machines whose owning context matcher was dropped while the pool
    /// lock was contended, without advancing `idle_periods` on live machines.
    fn reap_dropped(&mut self) -> IdleTrim {
        let mut freed = 0;
        self.machines.retain(|_, resident| {
            let Some(machine) = &resident.machine else {
                return false;
            };
            if resident.owner.strong_count() == 0 {
                freed += machine.bytes();
                self.stats.idle_evictions += 1;
                return false;
            }
            true
        });
        if self.machines.capacity() > 4 * self.machines.len().max(16) {
            self.machines.shrink_to_fit();
        }
        self.prune_sets();
        self.stats.resident_bytes = self.stats.resident_bytes.saturating_sub(freed);
        if self.machines.is_empty() {
            self.armed = false;
        }
        IdleTrim {
            pending: self.armed,
            freed_bytes: freed,
        }
    }
    fn prune_sets(&mut self) {
        self.sets.retain(|_, set| set.strong_count() != 0);
        if self.sets.capacity() > 4 * self.sets.len().max(16) {
            self.sets.shrink_to_fit();
        }
    }
    fn evict_to(&mut self, target: usize) {
        while self.stats.resident_bytes > target {
            let Some((&victim, _)) = self
                .machines
                .iter()
                .filter(|(_, r)| r.machine.is_some())
                .min_by_key(|(_, r)| r.last_used)
            else {
                break;
            };
            if let Some(resident) = self.machines.remove(&victim) {
                self.stats.resident_bytes -= resident.machine.as_ref().map_or(0, Machine::bytes);
                self.stats.evictions += 1;
            }
        }
    }
}
#[derive(Debug)]
struct Resident {
    machine: Option<Machine>,
    owner: Weak<MultiSet>,
    /// Consecutive idle trims that found this machine unused.
    idle_periods: u8,
    last_used: u64,
    tuning: Tuning,
}
#[derive(Debug, Default)]
struct Tuning {
    queries: usize,
    multi_ns: u128,
    onig_ns: u128,
    line: Option<(usize, u64)>,
    cache: SearchCache,
}
#[derive(Debug)]
struct Machine {
    dfa: Option<DfaRegex>,
    /// Created on first use; an idle trim drops it (its sparse sets alone are sized
    /// by the NFA).
    cache: Option<Cache>,

    // DFA-local pattern IDs map back to the original context order.
    map: Vec<usize>,
    exact: Vec<bool>,
    literals: Option<(aho_corasick::AhoCorasick, Vec<usize>)>,
    fallback: Vec<usize>,
    first_bytes: Vec<u128>,
}
type Nominee = (usize, usize, usize);
type Verified<'a> = (
    usize,
    usize,
    usize,
    usize,
    Option<&'a crate::frontend::Candidate>,
);

// Look assertions only restrict starts. Nullable expressions must be considered
// at every byte, including end-of-line; their masks are filled at construction.
fn first_ascii_bytes(hir: &Hir) -> u128 {
    match hir.kind() {
        HirKind::Literal(lit) => lit
            .0
            .first()
            .filter(|byte| byte.is_ascii())
            .map_or(0, |byte| 1 << byte),
        HirKind::Class(Class::Bytes(bytes)) => bytes
            .iter()
            .filter(|range| range.start().is_ascii())
            .fold(0, |mask, range| {
                let start = range.start();
                let end = range.end().min(127);
                mask | ((u128::MAX >> (127 - (end - start))) << start)
            }),
        HirKind::Class(Class::Unicode(_)) => u128::MAX,
        HirKind::Capture(capture) => first_ascii_bytes(&capture.sub),
        HirKind::Repetition(repeat) => first_ascii_bytes(&repeat.sub),
        HirKind::Alternation(parts) => parts.iter().fold(0, |a, p| a | first_ascii_bytes(p)),
        HirKind::Concat(parts) => {
            let mut bytes = 0;
            for part in parts {
                bytes |= first_ascii_bytes(part);
                if part.properties().minimum_len().is_some_and(|len| len != 0) {
                    break;
                }
            }
            bytes
        }
        HirKind::Look(_) | HirKind::Empty => 0,
    }
}
impl Machine {
    fn nfa_states(&self) -> usize {
        self.dfa.as_ref().map_or(0, |dfa| {
            dfa.forward().get_nfa().states().len() + dfa.reverse().get_nfa().states().len()
        })
    }
    fn bytes(&self) -> usize {
        self.dfa.as_ref().map_or(0, |dfa| {
            dfa.forward().memory_usage() + dfa.reverse().memory_usage()
        }) + self.cache.as_ref().map_or(0, Cache::memory_usage)
            + (self.map.capacity() + self.fallback.capacity()) * size_of::<usize>()
            + self.exact.capacity()
            + self.first_bytes.capacity() * size_of::<u128>()
            + self.literals.as_ref().map_or(0, |(ac, map)| {
                ac.memory_usage() + map.capacity() * size_of::<usize>()
            })
    }
    fn compile(
        patterns: &[PatternSpec],
        config: &MultiDfaConfig,
        index_only: bool,
    ) -> Option<Self> {
        if patterns.len() < config.minimum_patterns || config.memory_limit == 0 {
            return None;
        }
        let mut hirs = Vec::new();
        let mut map = Vec::new();
        let mut fallback = Vec::new();
        let mut exact = Vec::new();
        for (i, pattern) in patterns.iter().enumerate() {
            if !pattern.regex.0.onig_semantics || pattern.regex.position_dependent() {
                fallback.push(i);
                continue;
            }
            match pattern
                .regex
                .0
                .candidate
                .get_or_init(|| crate::frontend::candidate(pattern.regex.regex_str()))
            {
                Some(candidate) => {
                    if !candidate.exact && candidate.hir.properties().maximum_len() == Some(0) {
                        fallback.push(i);
                        continue;
                    }
                    hirs.push(&candidate.hir);
                    map.push(i);
                    exact.push(candidate.exact);
                }
                None => fallback.push(i),
            }
        }
        if hirs.len() < config.minimum_patterns {
            return None;
        }
        let literals = hirs
            .iter()
            .enumerate()
            .map(|(i, hir)| crate::frontend::literals(hir).map(|ls| (i, ls)))
            .collect::<Option<Vec<_>>>()
            .and_then(|sets| {
                let mut map = Vec::new();
                let mut needles = Vec::new();
                for (i, literals) in sets {
                    for literal in literals {
                        needles.push(literal);
                        map.push(i);
                    }
                }
                aho_corasick::AhoCorasick::builder()
                    .match_kind(aho_corasick::MatchKind::LeftmostFirst)
                    .build(&needles)
                    .ok()
                    .map(|ac| (ac, map))
            });
        // Literal-only index contexts always nominate through Aho-Corasick.
        // They do not need either direction of the lazy DFA or its scratch.
        let dfa = if index_only && literals.is_some() {
            None
        } else {
            let nfa = NFA::config()
                .which_captures(WhichCaptures::None)
                .utf8(false)
                .shrink(index_only)
                .nfa_size_limit(Some(config.context_cache_limit));
            let dfa = DFA::config()
                .cache_capacity(config.context_cache_limit)
                .minimum_cache_clear_count(Some(1))
                .minimum_bytes_per_state(Some(10));
            let build = |reverse, kind| {
                let nfa = NFA::compiler()
                    .configure(nfa.clone().reverse(reverse))
                    .build_many_from_hir(&hirs)
                    .ok()?;
                DFA::builder()
                    .configure(dfa.clone().match_kind(kind))
                    .build_from_nfa(nfa)
                    .ok()
            };
            let forward = build(false, MatchKind::LeftmostFirst)?;
            let reverse = build(true, MatchKind::All)?;
            Some(DfaRegex::builder().build_from_dfas(forward, reverse))
        };
        let cache = dfa.as_ref().map(DfaRegex::create_cache);
        Some(Self {
            dfa,
            cache,
            map,
            exact,
            literals,
            fallback,
            first_bytes: Vec::new(),
        })
    }
    fn nominate(&mut self, line: &str, start: usize) -> Result<Option<Nominee>, MatchError> {
        #[cfg(feature = "profile")]
        crate::profile::count("candidate_scan");
        if let Some((ac, map)) = &self.literals {
            Ok(ac
                .find(aho_corasick::Input::new(line).span(start..line.len()))
                .map(|hit| (map[hit.pattern().as_usize()], hit.start(), hit.end())))
        } else {
            let dfa = self.dfa.as_ref().expect("nonliteral candidate machine");
            let cache = self.cache.get_or_insert_with(|| dfa.create_cache());
            dfa.try_search(cache, &Input::new(line).span(start..line.len()))
                .map(|hit| hit.map(|hit| (hit.pattern().as_usize(), hit.start(), hit.end())))
        }
    }
}
impl Default for MultiDfa {
    fn default() -> Self {
        Self::new(MultiDfaConfig::default())
    }
}

/// What one idle pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleTrim {
    /// A later pass may still free something (a machine was in use, or is idle but
    /// not yet evicted, or its backend was busy).
    pub pending: bool,
    /// Resident machine bytes given back, as the machines account for them.
    pub freed_bytes: usize,
}

/// Runs one idle pass over every live backend (see [`enable_idle_trim`]). A backend
/// busy searching is skipped and counts as pending.
pub fn trim_idle_machines() -> IdleTrim {
    let mut total = IdleTrim::default();
    for backend in live_backends() {
        let pass = backend.trim_idle();
        total.pending |= pass.pending;
        total.freed_bytes += pass.freed_bytes;
    }
    total
}

fn reap_dropped_machines() -> IdleTrim {
    let mut total = IdleTrim::default();
    for backend in live_backends() {
        let pass = backend.reap_dropped();
        total.pending |= pass.pending;
        total.freed_bytes += pass.freed_bytes;
    }
    total
}

/// Evicts compiled candidate machines regardless of size or last use. Takes
/// each pool's lock so an in-progress query finishes before its machine leaves.
pub fn trim_pressure_machines() {
    for backend in live_backends() {
        backend.trim_pressure();
    }
}

fn live_backends() -> Vec<Arc<Shared>> {
    BACKENDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(Weak::upgrade)
        .collect()
}

/// Starts a background thread that trims idle machines every `period` while any
/// machine is in use, and calls `after` when a pass freed memory (for example to
/// return free pages to the system). It sleeps without waking once everything idle is
/// trimmed, until a search runs again. Machines in use stay warm. A machine unused for
/// a whole period gives back its search cache, which refills as it searches again; one
/// unused for two periods (twelve if its NFAs exceed 8,192 states) is evicted and
/// compiles again on its next use.
pub fn enable_idle_trim(period: Duration, after: fn()) {
    enable_idle_trim_with(period, after, || (false, false));
}

/// Uses the same parked trimmer for an owner's additional idle caches. Its pass
/// returns `(pending, freed)`: whether to run again and whether it released memory.
pub fn enable_idle_trim_with(period: Duration, after: fn(), extra: fn() -> (bool, bool)) {
    TRIMMER.get_or_init(|| {
        std::thread::Builder::new()
            .name("regex-idle-trim".into())
            .spawn(move || {
                loop {
                    if EXPEDITE_DEADLINE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_none()
                    {
                        std::thread::park();
                    }
                    let mut next_period = Instant::now() + period;
                    loop {
                        let now = Instant::now();
                        let expedite = *EXPEDITE_DEADLINE.lock().unwrap_or_else(|e| e.into_inner());
                        let target = match expedite {
                            Some(due) if due < next_period => due,
                            _ => next_period,
                        };
                        if target > now {
                            std::thread::park_timeout(target - now);
                            continue;
                        }
                        let now = Instant::now();
                        let full_period_due = now >= next_period;
                        let expedited_due = {
                            let mut slot =
                                EXPEDITE_DEADLINE.lock().unwrap_or_else(|e| e.into_inner());
                            if slot.is_some_and(|due| now >= due) {
                                *slot = None;
                                true
                            } else {
                                false
                            }
                        };
                        if !full_period_due && !expedited_due {
                            continue;
                        }
                        let (pending, freed) = extra();
                        let pass = if full_period_due {
                            next_period = Instant::now() + period;
                            trim_idle_machines()
                        } else {
                            reap_dropped_machines()
                        };
                        if freed || pass.freed_bytes != 0 {
                            after();
                        }
                        let more_expedited = EXPEDITE_DEADLINE
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_some();
                        if !pending && !pass.pending && !more_expedited {
                            break;
                        }
                    }
                }
            })
            .expect("spawn the regex idle trimmer")
            .thread()
            .clone()
    });
    // Include any caches populated before the app enabled the trimmer.
    wake_idle_trim();
}

/// Wakes the existing trimmer after an additional cache becomes resident.
pub fn wake_idle_trim() {
    if let Some(trimmer) = TRIMMER.get() {
        trimmer.unpark();
    }
}

/// Schedules an expedited `extra` + orphaned-machine trim pass after `settle`,
/// coalescing overlapping completions without advancing live machine idle ages.
pub fn wake_idle_trim_soon(settle: Duration) {
    let due = Instant::now() + settle;
    let mut deadline = EXPEDITE_DEADLINE.lock().unwrap_or_else(|e| e.into_inner());
    *deadline = Some(deadline.map_or(due, |prev| prev.max(due)));
    drop(deadline);
    wake_idle_trim();
}
impl MultiDfa {
    /// Creates an independent bounded pool; clones share its machines and limits.
    pub fn new(config: MultiDfaConfig) -> Self {
        Self::make(config, false)
    }

    fn make(config: MultiDfaConfig, index_only: bool) -> Self {
        let shared = Arc::new(Shared {
            config,
            index_only,
            pool: Mutex::new(Pool::default()),
        });
        let mut backends = BACKENDS.lock().unwrap_or_else(|e| e.into_inner());
        backends.retain(|backend| backend.strong_count() > 0);
        backends.push(Arc::downgrade(&shared));
        Self(shared)
    }
    /// One idle pass over this backend alone; see [`trim_idle_machines`].
    pub fn trim_idle(&self) -> IdleTrim {
        self.0.trim_idle()
    }
    /// Evicts this backend's machines immediately after any current search finishes.
    pub fn trim_pressure(&self) {
        self.0.trim_pressure();
    }
    /// Returns a consistent snapshot of compilation and resident-memory counters.
    pub fn stats(&self) -> MultiDfaStats {
        let pool = self.0.pool.lock().unwrap_or_else(|e| e.into_inner());
        let mut stats = pool.stats.clone();
        stats.pattern_sets = pool.sets.len();
        stats
    }
}
impl MatcherBackend for MultiDfa {
    fn stats(&self) -> Option<MultiDfaStats> {
        Some(MultiDfa::stats(self))
    }
    fn for_index(&self) -> Option<Arc<dyn MatcherBackend>> {
        let mut config = self.0.config.clone();
        config.memory_limit = config.memory_limit.min(24 * 1024 * 1024);
        config.context_cache_limit = config.context_cache_limit.min(512 * 1024);
        Some(Arc::new(Self::make(config, true)))
    }
    fn build(&self, patterns: Vec<PatternSpec>) -> PatternSet {
        if patterns.len() < self.0.config.minimum_patterns {
            return PatternSet::from_specs(patterns);
        }
        let key: Key = patterns
            .iter()
            .map(|p| {
                (
                    p.regex.regex_str().to_owned(),
                    p.allow_empty,
                    if p.regex.0.onig_semantics {
                        0
                    } else {
                        Arc::as_ptr(&p.regex.0) as usize
                    },
                )
            })
            .collect();
        let mut pool = match self.0.pool.try_lock() {
            Ok(pool) => pool,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                // Context registration must not wait behind another document's search.
                return PatternSet::with_matcher(MultiSet::new(patterns, &self.0));
            }
        };
        if let Some(set) = pool.sets.get(&key).and_then(Weak::upgrade) {
            return PatternSet::with_matcher(set);
        }
        if pool.sets.len() >= 8192 {
            pool.sets.retain(|_, set| set.strong_count() > 0);
        }
        let set = MultiSet::new(patterns, &self.0);
        pool.sets.insert(key, Arc::downgrade(&set));
        PatternSet::with_matcher(set)
    }
}
#[derive(Debug)]
struct MultiSet {
    id: usize,
    patterns: OnigSet,
    shared: Arc<Shared>,
    owner: Weak<Self>,
    disabled: AtomicBool,
}
#[derive(Default)]
struct Candidate {
    generation: u64,
    from: usize,
    hit: Option<Nominee>,
}
type LineCandidates = HashMap<usize, Candidate, fnv::FnvBuildHasher>;
impl MultiSet {
    fn new(patterns: Vec<PatternSpec>, shared: &Arc<Shared>) -> Arc<Self> {
        Arc::new_cyclic(|owner| Self {
            id: NEXT_SET.fetch_add(1, Ordering::Relaxed),
            patterns: OnigSet(patterns),
            shared: shared.clone(),
            owner: owner.clone(),
            disabled: AtomicBool::new(false),
        })
    }

    fn resume_candidates(
        &self,
        machine: &mut Machine,
        line: &str,
        cache: &mut SearchCache,
        mut nominee: Nominee,
    ) -> Result<Option<Verified<'_>>, ()> {
        if machine.first_bytes.is_empty() {
            machine.first_bytes = machine
                .map
                .iter()
                .map(|&index| {
                    let hir = &self.patterns.0[index]
                        .regex
                        .0
                        .candidate
                        .get()
                        .and_then(Option::as_ref)
                        .expect("compiled candidate")
                        .hir;
                    if hir.properties().minimum_len() == Some(0) {
                        u128::MAX
                    } else {
                        first_ascii_bytes(hir)
                    }
                })
                .collect();
        }
        for _ in 0..3 {
            let (local, at, _) = nominee;
            let byte = line.as_bytes().get(at).map(|&b| 1u128 << b);
            // No earlier projected rule nominated this start. The rejected
            // rule itself might backtrack to a different end, and a later
            // rule can still win here, so probe both in original order.
            let peers = machine.map[local..]
                .iter()
                .zip(&machine.first_bytes[local..])
                .filter(|&(_, mask)| byte.map_or(*mask == u128::MAX, |bit| mask & bit != 0))
                .map(|(&index, _)| index);
            if let Some((index, (begin, end))) =
                self.patterns
                    .find_candidate_spans(line, at, cache, &[], peers, true)
            {
                return Ok(Some((index, begin, end, at, None)));
            }
            if at == line.len() {
                return Ok(None);
            }
            let Some(next) = machine.nominate(line, at + 1).map_err(|_| ())? else {
                return Ok(None);
            };
            nominee = next;
        }
        // Bound the extra anchored probes on difficult lines.
        Err(())
    }

    fn query(&self, line: &str, start: usize, cache: &mut SearchCache) -> Option<Match> {
        let id = self.id;
        let mut pool = match self.shared.pool.try_lock() {
            Ok(pool) => pool,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return self.patterns.find_earliest(line, start, cache, &[]);
            }
        };
        pool.clock += 1;
        let clock = pool.clock;
        if !pool.armed {
            pool.armed = true;
            if let Some(trimmer) = TRIMMER.get() {
                trimmer.unpark();
            }
        }
        if !pool.machines.contains_key(&id) {
            let start = Instant::now();
            let limit = self.shared.config.memory_limit;
            let machine = Machine::compile(
                &self.patterns.0,
                &self.shared.config,
                self.shared.index_only,
            )
            .filter(|machine| machine.bytes() <= limit);
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            pool.stats.compilations += 1;
            if pool.stats.compile_ms.len() < 8192 {
                pool.stats.compile_ms.push(elapsed);
            }
            if machine.is_none() {
                pool.stats.fallbacks += 1;
                self.disabled.store(true, Ordering::Relaxed);
            }
            if let Some(machine) = &machine {
                // A temporary build is bounded per context. Charge its actual resident
                // bytes at admission; a failed or small build must not evict hot machines.
                let bytes = machine.bytes();
                pool.evict_to(limit - bytes);
                pool.stats.resident_bytes += bytes;
            }
            pool.machines.insert(
                id,
                Resident {
                    machine,
                    owner: self.owner.clone(),
                    idle_periods: 0,
                    last_used: clock,
                    tuning: Tuning::default(),
                },
            );
        }
        let resident = pool.machines.get_mut(&id).expect("inserted resident");
        resident.last_used = clock;
        let tuning = self.shared.config.adaptive
            && resident.machine.is_some()
            && resident.tuning.queries < 68;
        let measured = tuning.then(Instant::now);
        let before = resident.machine.as_ref().map_or(0, Machine::bytes);
        let result = if let Some(machine) = &mut resident.machine {
            let generation = cache.generation;
            let candidates = cache.backend_state(LineCandidates::default);
            if candidates.len() >= 4096 && !candidates.contains_key(&id) {
                candidates.clear();
            }
            let candidate = candidates.entry(id).or_default();
            let hit = if candidate.generation == generation
                && start >= candidate.from
                && candidate.hit.is_none_or(|(_, at, _)| at >= start)
            {
                #[cfg(feature = "profile")]
                crate::profile::count("candidate_cache_hit");
                Ok(candidate.hit)
            } else {
                machine.nominate(line, start)
            };
            match hit {
                Ok(hit) => {
                    candidate.generation = generation;
                    candidate.from = start;
                    candidate.hit = hit;
                    let fast = hit.and_then(|(local, at, end)| {
                        let index = machine.map[local];
                        let candidate = self.patterns.0[index]
                            .regex
                            .0
                            .candidate
                            .get()
                            .and_then(Option::as_ref)
                            .expect("compiled candidate");
                        if machine.exact[local]
                            && (self.patterns.0[index].allow_empty
                                || (!candidate.zero_width && at != end))
                            && !(at == line.len() && line.ends_with('\n'))
                            && !(candidate.start_lf && end == line.len() && line.ends_with('\n'))
                        {
                            (self.patterns.0[index]
                                .regex
                                .compiled(self.patterns.0[index].allow_empty)
                                .is_ok()
                                && candidate.guards_match(line, at, end))
                            .then_some((
                                index,
                                at,
                                if candidate.zero_width { at } else { end },
                                at,
                                candidate.captures.as_ref().map(|_| candidate),
                            ))
                        } else {
                            self.patterns
                                .find_candidate_spans(
                                    line,
                                    at,
                                    cache,
                                    &[],
                                    std::iter::once(index),
                                    true,
                                )
                                .map(|(index, (begin, end))| (index, begin, end, at, None))
                        }
                    });
                    let fast = match hit {
                        Some(hit) if fast.is_none() => {
                            #[cfg(feature = "profile")]
                            crate::profile::count("candidate_rejected");
                            self.resume_candidates(machine, line, cache, hit)
                        }
                        _ => Ok(fast),
                    };
                    if let Ok(fast) = fast {
                        #[cfg(feature = "profile")]
                        if !machine.fallback.is_empty() {
                            crate::profile::count("hybrid_fallback_queries");
                        }
                        let fallback = self
                            .patterns
                            .find_candidate_spans(
                                line,
                                start,
                                cache,
                                &[],
                                machine.fallback.iter().copied().take_while(|index| {
                                    fast.as_ref()
                                        .is_none_or(|hit| hit.1 != start || *index < hit.0)
                                }),
                                fast.as_ref().is_some_and(|hit| hit.1 == start),
                            )
                            .map(|(index, (begin, end))| (index, begin, end, start, None));
                        let winner = match (fast, fallback) {
                            (Some(a), Some(b)) => {
                                Some(if (a.1, a.0) <= (b.1, b.0) { a } else { b })
                            }
                            (a, b) => a.or(b),
                        };
                        winner.and_then(|(index, begin, end, from, layout)| {
                            if let Some(candidate) = layout {
                                let mut spans = smallvec::smallvec![Some((begin, end))];
                                for &(group, first, last) in
                                    candidate.captures.as_ref().expect("checked layout")
                                {
                                    spans.resize(spans.len().max(group as usize + 1), None);
                                    spans[group as usize] =
                                        Some((first.resolve(begin, end), last.resolve(begin, end)));
                                }
                                let slots = self.patterns.0[index]
                                    .regex
                                    .compiled(self.patterns.0[index].allow_empty)
                                    .as_ref()
                                    .ok()?
                                    .capture_slots()?;
                                // HIR may erase dead captures such as (a){0}. Native
                                // group metadata preserves their unmatched slots.
                                spans.resize(slots, None);
                                Some(Match {
                                    pattern: index,
                                    start: begin,
                                    end,
                                    captures: crate::Region { spans },
                                })
                            } else {
                                self.patterns.capture_match(line, from, index, (begin, end))
                            }
                        })
                    } else {
                        self.patterns.find_earliest(line, start, cache, &[])
                    }
                }
                Err(_) => self.patterns.find_earliest(line, start, cache, &[]),
            }
        } else {
            self.patterns.find_earliest(line, start, cache, &[])
        };
        let after = resident.machine.as_ref().map_or(0, Machine::bytes);
        let mut selected_onig = false;
        if let Some(measured) = measured {
            let elapsed = measured.elapsed().as_nanos();
            let line_key = (cache as *const SearchCache as usize, cache.generation);
            if resident.tuning.line != Some(line_key) {
                resident.tuning.cache.reset_line();
                resident.tuning.line = Some(line_key);
            }
            let start_reference = Instant::now();
            std::hint::black_box(self.patterns.find_earliest(
                line,
                start,
                &mut resident.tuning.cache,
                &[],
            ));
            let reference_ns = start_reference.elapsed().as_nanos();
            if resident.tuning.queries >= 4 {
                resident.tuning.multi_ns += elapsed;
                resident.tuning.onig_ns += reference_ns;
            }
            resident.tuning.queries += 1;
            if resident.tuning.queries == 68
                && resident.tuning.multi_ns * 115 >= resident.tuning.onig_ns * 100
            {
                self.disabled.store(true, Ordering::Relaxed);
                selected_onig = true;
            }
        }
        if selected_onig {
            pool.stats.adaptive_onig_sets += 1;
        }
        pool.stats.classifications += 1;
        let mut bytes = pool.stats.resident_bytes - before + after;
        while bytes > self.shared.config.memory_limit {
            let Some((&victim, _)) = pool
                .machines
                .iter()
                .filter(|(_, r)| r.machine.is_some())
                .min_by_key(|(_, r)| r.last_used)
            else {
                break;
            };
            if let Some(resident) = pool.machines.remove(&victim) {
                bytes -= resident.machine.as_ref().map_or(0, Machine::bytes);
                pool.stats.evictions += 1;
            }
        }
        pool.stats.resident_bytes = bytes;
        pool.stats.peak_bytes = pool.stats.peak_bytes.max(bytes);
        result
    }
}
impl Drop for MultiSet {
    fn drop(&mut self) {
        let mut pool = match self.shared.pool.try_lock() {
            Ok(pool) => pool,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            // The next idle pass reclaims it, without blocking another search.
            Err(TryLockError::WouldBlock) => return,
        };
        let resident = pool.machines.remove(&self.id);
        pool.stats.resident_bytes -= resident
            .as_ref()
            .and_then(|resident| resident.machine.as_ref())
            .map_or(0, Machine::bytes);
        drop(pool);
        drop(resident);
    }
}

impl PatternMatcher for MultiSet {
    fn find_earliest(
        &self,
        line: &str,
        start: usize,
        cache: &mut SearchCache,
        excluded: &[usize],
    ) -> Option<Match> {
        if start > line.len() || !line.is_char_boundary(start) {
            return None;
        }
        cache.bind(line);
        if self.disabled.load(Ordering::Relaxed) || !cache.ascii || !excluded.is_empty() {
            #[cfg(feature = "profile")]
            crate::profile::count("native_only_queries");
            return self.patterns.find_earliest(line, start, cache, excluded);
        }
        #[cfg(feature = "profile")]
        crate::profile::count("candidate_queries");
        let result = self.query(line, start, cache);
        if self.shared.config.verify_matches {
            let expected =
                self.patterns
                    .find_earliest(line, start, &mut SearchCache::default(), excluded);
            assert_eq!(
                result, expected,
                "candidate mismatch at {start} in {line:?}; patterns {:?}",
                self.patterns
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphaned_machine_is_evicted_on_first_idle_pass_even_when_large() {
        let backend = MultiDfa::new(MultiDfaConfig {
            minimum_patterns: 1,
            context_cache_limit: 4 * 1024 * 1024,
            ..MultiDfaConfig::default()
        });
        let set = backend.build(vec![PatternSpec {
            regex: crate::Regex::new("a[bc]{5000}z".into()),
            allow_empty: false,
        }]);
        let line = format!("a{}z", "b".repeat(5000));
        assert!(
            set.find_earliest(&line, 0, &mut SearchCache::default())
                .is_some()
        );
        let pool = backend.0.pool.lock().unwrap();
        let machine = pool
            .machines
            .values()
            .next()
            .unwrap()
            .machine
            .as_ref()
            .unwrap();
        assert!(machine.nfa_states() > EVICT_STATES);
        // Simulate a search in another context holding this pool lock.
        drop(set);
        assert!(pool.stats.resident_bytes > 0);
        drop(pool);
        let pass = backend.trim_idle();
        assert!(!pass.pending);
        assert!(pass.freed_bytes > 0);
        assert_eq!(backend.stats().resident_bytes, 0);
    }

    #[test]
    fn large_machines_expire_after_twelve_idle_periods_and_at_once_on_pressure() {
        let backend = MultiDfa::new(MultiDfaConfig {
            minimum_patterns: 1,
            context_cache_limit: 4 * 1024 * 1024,
            ..MultiDfaConfig::default()
        });
        let set = backend.build(vec![PatternSpec {
            regex: crate::Regex::new("a[bc]{5000}z".into()),
            allow_empty: false,
        }]);
        let line = format!("a{}z", "b".repeat(5000));
        let run = || set.find_earliest(&line, 0, &mut SearchCache::default());
        let expected = run().unwrap();
        {
            let pool = backend.0.pool.lock().unwrap();
            let machine = pool
                .machines
                .values()
                .next()
                .unwrap()
                .machine
                .as_ref()
                .unwrap();
            assert!(machine.nfa_states() > EVICT_STATES);
        }
        assert!(backend.trim_idle().pending); // Used since the last pass.
        for i in 1..LARGE_IDLE_PERIODS {
            assert!(backend.trim_idle().pending, "pass {i}");
            assert!(backend.stats().resident_bytes > 0);
        }
        assert!(!backend.trim_idle().pending);
        assert_eq!(backend.stats().resident_bytes, 0);
        assert_eq!(backend.stats().idle_evictions, 1);

        assert_eq!(run().unwrap(), expected);
        backend.trim_pressure();
        assert_eq!(backend.stats().resident_bytes, 0);
        assert_eq!(run().unwrap(), expected);
        assert_eq!(backend.stats().compilations, 3);
    }

    #[test]
    fn anchored_candidates_preserve_priority_and_exclusions() {
        let backend = MultiDfa::new(MultiDfaConfig {
            verify_matches: true,
            ..MultiDfaConfig::default()
        });
        let sources = [
            format!(r"(?=(?:ab|\\u[0-9a-f]{{4}}|{}):)", "abcdefgh".repeat(40)),
            "(ab)".into(),
            ":".into(),
            "!".into(),
        ];
        let set = backend.build(
            sources
                .map(|re| PatternSpec {
                    regex: crate::Regex::new(re),
                    allow_empty: true,
                })
                .into(),
        );
        let line = "0  ab:";
        let mut cache = SearchCache::default();
        let saved = set.find_earliest(line, 0, &mut cache).unwrap();
        assert_eq!((saved.pattern, saved.start, saved.end), (0, 3, 3));
        assert_eq!(set.find_earliest(line, 2, &mut cache), Some(saved.clone()));
        let alternate = set
            .find_earliest_excluding(line, 2, &mut cache, &[0])
            .unwrap();
        assert_eq!(alternate.pattern, 1);
        assert_eq!(alternate.captures.pos(1), Some((3, 5)));
        assert_eq!(set.find_earliest(line, 2, &mut cache), Some(saved));
        assert_eq!(set.find_earliest(line, 5, &mut cache).unwrap().pattern, 2);
    }
    #[test]
    fn rejected_nominee_preserves_backtracking_same_start_priority_and_later_captures() {
        let backend = MultiDfa::new(MultiDfaConfig {
            verify_matches: true,
            ..MultiDfaConfig::default()
        });
        let build = |sources: &[&str]| {
            backend.build(
                sources
                    .iter()
                    .map(|&source| PatternSpec {
                        regex: crate::Regex::new(source.into()),
                        allow_empty: true,
                    })
                    .collect(),
            )
        };
        let set = build(&[r"(a+)(?!b)", r"(a)(b)?", "m", "n"]);
        let hit = set
            .find_earliest("aab", 0, &mut SearchCache::default())
            .unwrap();
        assert_eq!((hit.pattern, hit.start, hit.end), (0, 0, 1));
        assert_eq!(hit.captures.pos(1), Some((0, 1)));

        let set = build(&[r"(?<=x)(a)(z)?", r"(a)(b)?", "m", "n"]);
        let hit = set
            .find_earliest("ab xaz", 0, &mut SearchCache::default())
            .unwrap();
        assert_eq!((hit.pattern, hit.start, hit.end), (1, 0, 2));
        assert_eq!(hit.captures.pos(2), Some((1, 2)));

        let set = build(&[r"(?<=x)(a)(z)?", "m", "n", "q"]);
        let hit = set
            .find_earliest("ab xaz", 0, &mut SearchCache::default())
            .unwrap();
        assert_eq!((hit.pattern, hit.start, hit.end), (0, 4, 6));
        assert_eq!(hit.captures.pos(2), Some((5, 6)));
    }
    #[test]
    fn small_machines_do_not_evict_each_other_on_admission() {
        let backend = MultiDfa::new(MultiDfaConfig {
            memory_limit: 128 * 1024,
            context_cache_limit: 64 * 1024,
            ..MultiDfaConfig::default()
        });
        let make_set = |stem: &str| {
            backend.build(
                (0..4)
                    .map(|i| PatternSpec {
                        regex: crate::Regex::new(format!("{stem}{i}[0-9]+")),
                        allow_empty: false,
                    })
                    .collect(),
            )
        };
        let a = make_set("foo");
        let b = make_set("bar");
        for (matcher, text) in [(&a, "foo2123"), (&b, "bar2123"), (&a, "foo2123")] {
            let hit = matcher
                .find_earliest(text, 0, &mut SearchCache::default())
                .expect("fixture matches");
            assert_eq!((hit.pattern, hit.start, hit.end), (2, 0, 7));
        }
        let stats = backend.stats();
        assert_eq!(stats.fallbacks, 0);
        assert_eq!(stats.compilations, 2, "an admitted context was recompiled");
        assert_eq!(stats.evictions, 0);
        assert!(stats.peak_bytes <= 128 * 1024);
    }

    #[test]
    fn contention_falls_back_without_waiting_for_another_document() {
        let backend = MultiDfa::new(MultiDfaConfig {
            minimum_patterns: 1,
            ..MultiDfaConfig::default()
        });
        let patterns = || {
            vec![PatternSpec {
                regex: crate::Regex::new("abc|def".into()),
                allow_empty: false,
            }]
        };
        let existing = backend.build(patterns());
        let lock = backend.0.pool.lock().unwrap();
        let other = backend.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let registered = other.build(patterns());
            let mut cache = SearchCache::default();
            sender
                .send((
                    existing.find_earliest("abc", 0, &mut cache),
                    registered.find_earliest("def", 0, &mut cache),
                ))
                .unwrap();
        });
        // A search that waits for the pool would never answer while the lock is held, so
        // the bound only has to outlast a busy machine scheduling the searching thread.
        let result = receiver.recv_timeout(std::time::Duration::from_secs(120));
        drop(lock);
        thread.join().unwrap();
        let (existing, registered) =
            result.expect("context registration/search waited for the busy pool");
        assert!(existing.is_some() && registered.is_some());
    }
}
