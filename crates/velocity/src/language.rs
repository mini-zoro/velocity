//! Versioned language services. Parsing and document analysis stay on workers.
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use vel_buffer::{ChangeId, ChangeSet};
use vel_color_scheme::{ColorScheme, Highlighter};
use vel_highlight::{
    DocumentHighlighter, HighlightBatch, HighlightService, ScopeProvider, ScopeSnapshot,
    StyledLine, SymbolList,
};
use vel_scope::{Scope, ScopeStack};
use vel_syntax::{MetadataSet, SyntaxSet};
use vel_text::Text;

#[derive(Debug)]
enum HighlightCommand {
    Edit(Text, ChangeId, ChangeSet, usize),
    Scheme(Arc<ColorScheme>, usize, u64),
    Request(ChangeId, Vec<Range<usize>>),
    Measure(mpsc::Sender<Option<vel_highlight::HighlightMemory>>),
    /// Releases the memoized line transitions of a document that is not on
    /// screen. Displayed spans stay valid; only the next re-parse is slower.
    Trim,
}
type HighlightEdit = (Text, ChangeId, Option<ChangeSet>, usize);
#[derive(Debug, Default)]
struct HighlightCommands {
    edit: Option<HighlightEdit>,
    scheme: Option<(Arc<ColorScheme>, usize, u64)>,
    request: Option<(ChangeId, Vec<Range<usize>>)>,
    measure: Option<mpsc::Sender<Option<vel_highlight::HighlightMemory>>>,
    trim: bool,
}
#[derive(Debug, Default)]
struct HighlightResults {
    batches: BTreeMap<(usize, usize), HighlightPublication>,
    error: Option<String>,
}
#[derive(Debug)]
struct HighlightPublication {
    batch: HighlightBatch,
    /// An inexact row whose capped prefix the worker is about to repair.
    repairing: Option<usize>,
}
fn publish_batch(
    results: &vel_mailbox::Sender<HighlightResults>,
    batch: Result<HighlightBatch, String>,
) -> bool {
    publish_highlight(
        results,
        batch.map(|batch| HighlightPublication {
            batch,
            repairing: None,
        }),
    )
}
fn publish_highlight(
    results: &vel_mailbox::Sender<HighlightResults>,
    publication: Result<HighlightPublication, String>,
) -> bool {
    match publication {
        Ok(publication) => results
            .update(|pending| {
                let batch = &publication.batch;
                let key = (batch.lines.start, batch.lines.end);
                if pending
                    .batches
                    .get(&key)
                    .is_some_and(|old| old.batch.complete && !batch.complete)
                {
                    return Some(publication);
                }
                pending.batches.insert(key, publication)
            })
            .is_ok(),
        Err(error) => results
            .update(|pending| pending.error = Some(error))
            .is_ok(),
    }
}
/// The service's cooperative 2ms request can include an indivisible regex call.
/// A dispatcher keeps that call, as well as all parsing, off the UI thread.
#[derive(Debug)]
struct HighlightFrontend {
    tx: vel_mailbox::Sender<HighlightCommands>,
    rx: vel_mailbox::Receiver<HighlightResults>,
    scopes: vel_mailbox::Receiver<Arc<ScopeSnapshot>>,
    complete: Arc<std::sync::atomic::AtomicBool>,
    latest: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

#[cfg(test)]
pub(crate) struct RepairPause {
    pub entered: mpsc::Sender<()>,
    pub resume: mpsc::Receiver<()>,
    pub exited: mpsc::Sender<bool>,
}
#[cfg(test)]
thread_local! {
    pub(crate) static PAUSE_NEXT_REPAIR: RefCell<Option<RepairPause>> = const { RefCell::new(None) };
}

const LARGE_TRANSIENT_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn viewport_options(
    settings: &vel_config::settings::Settings,
) -> vel_highlight::ViewportOptions {
    vel_highlight::ViewportOptions {
        max_line_bytes: settings.usize("large_file.max_line_bytes", 16 * 1024),
        max_highlight_line_bytes: crate::large::rules(settings).max_highlight_line_bytes as usize,
        max_viewport_lines: settings.usize("large_file.max_viewport_lines", 512),
        max_lookback_lines: settings.usize("large_file.max_lookback_lines", 256),
        checkpoint_interval: settings.usize("large_file.checkpoint_interval", 1024),
        max_checkpoints: settings.usize("large_file.max_checkpoints", 128),
    }
}

impl HighlightFrontend {
    fn idle(version: ChangeId) -> Self {
        let (tx, _) = vel_mailbox::channel();
        let (_, rx) = vel_mailbox::channel();
        let (_, scopes) = vel_mailbox::channel();
        Self {
            tx,
            rx,
            scopes,
            complete: Arc::new(AtomicBool::new(true)),
            latest: Arc::new(AtomicU64::new(version.0)),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
    fn viewport(
        text: Text,
        version: ChangeId,
        assets: Arc<Assets>,
        syntax: String,
        scheme: Arc<ColorScheme>,
        settings: &vel_config::settings::Settings,
    ) -> Result<Self, String> {
        let (tx, commands) = vel_mailbox::channel::<HighlightCommands>();
        let (results, rx) = vel_mailbox::channel();
        let (_scope_tx, scopes) = vel_mailbox::channel();
        let complete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = complete.clone();
        let latest = Arc::new(AtomicU64::new(version.0));
        let current = latest.clone();
        let options = viewport_options(settings);
        let cap = options.max_highlight_line_bytes;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        #[cfg(test)]
        let pause = PAUSE_NEXT_REPAIR.with(|slot| slot.borrow_mut().take());
        std::thread::Builder::new()
            .name("velocity-viewport-highlight".into())
            .spawn(move || {
                let Some(reference) =
                    vel_highlight::detect_syntax(&assets.syntaxes, "", "", Some(&syntax))
                else {
                    return;
                };
                let mut engine = vel_highlight::ViewportHighlighter::new(
                    text,
                    version,
                    assets.syntaxes.clone(),
                    reference,
                    scheme,
                    options,
                )
                .with_cancellation(stopping.clone());
                let mut watched: Vec<Range<usize>> = Vec::new();
                let mut refresh = true;
                let mut large_work = false;
                #[cfg(test)]
                let mut cancelled_repair = false;
                'worker: while !stopping.load(Ordering::Acquire) {
                    match commands.recv_timeout(std::time::Duration::from_millis(16)) {
                        Ok(commands) => {
                            if let Some((text, version, changes, _)) = commands.edit {
                                let result = match changes {
                                    Some(changes) => engine.apply_change(text, version, &changes),
                                    None => engine.apply_snapshot(text, version),
                                };
                                if let Err(e) = result {
                                    publish_batch(&results, Err(e.to_string()));
                                }
                                watched.clear();
                                refresh = true;
                            }
                            if let Some((scheme, _, revision)) = commands.scheme {
                                engine.set_scheme_revision(scheme, revision);
                                refresh = true;
                            }
                            if let Some((version, lines)) = commands.request
                                && version == engine.version()
                            {
                                watched = lines;
                                refresh = true;
                            }
                            if refresh {
                                let _ = results.update(|pending: &mut HighlightResults| {
                                    std::mem::take(&mut pending.batches)
                                });
                            }
                            if let Some(reply) = commands.measure {
                                let _ = reply.send(None);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    if engine.version().0 != current.load(Ordering::Acquire) {
                        continue;
                    }
                    let before = engine.progress();
                    if refresh {
                        let repairing = before.long_line.filter(|&row| {
                            engine.text().line_len_bytes(row)
                                + usize::from(row + 1 < before.total_lines)
                                > cap
                        });
                        for lines in &watched {
                            let batch = engine
                                .request_lines(
                                    engine.version(),
                                    lines.clone(),
                                    std::time::Duration::from_millis(2),
                                )
                                .map(|batch| HighlightPublication {
                                    repairing: repairing.filter(|&row| {
                                        batch.lines.contains(&row)
                                            && !batch.highlighted[row - batch.lines.start].exact
                                    }),
                                    batch,
                                })
                                .map_err(|e| e.to_string());
                            if !publish_highlight(&results, batch) {
                                break 'worker;
                            }
                        }
                    }
                    if !before.complete() {
                        if stopping.load(Ordering::Acquire) {
                            break;
                        }
                        let result = if before.long_line.is_some() {
                            #[cfg(test)]
                            if let Some(pause) = &pause {
                                let checks = std::cell::Cell::new(0);
                                let result = engine.repair_long_line_with_check(&|| {
                                    checks.set(checks.get() + 1);
                                    // Preflight, parser entry, token zero, then token 256.
                                    if checks.get() == 4 {
                                        let _ = pause.entered.send(());
                                        let _ = pause.resume.recv();
                                    }
                                    false
                                });
                                cancelled_repair =
                                    matches!(result, Err(vel_highlight::Error::Cancelled));
                                result
                            } else {
                                engine.repair_long_line()
                            }
                            #[cfg(not(test))]
                            engine.repair_long_line()
                        } else {
                            engine.advance(std::time::Duration::from_millis(2))
                        };
                        if engine.take_peak_work_bytes() >= LARGE_TRANSIENT_BYTES {
                            large_work = true;
                            vel_platform::memory_pressure::request();
                        }
                        if let Err(e) = result {
                            if matches!(e, vel_highlight::Error::Cancelled) {
                                break;
                            }
                            publish_batch(&results, Err(e.to_string()));
                        }
                    }
                    let after = engine.progress();
                    ready.store(after.complete(), Ordering::Release);
                    refresh = after.parsed_lines != before.parsed_lines;
                }
                drop(engine);
                if large_work {
                    vel_platform::memory_pressure::request();
                }
                #[cfg(test)]
                if let Some(pause) = pause {
                    let _ = pause.exited.send(cancelled_repair);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            rx,
            scopes,
            complete,
            latest,
            stop,
        })
    }
    fn new(
        engine: DocumentHighlighter,
        mut text: Text,
        mut scheme: Arc<ColorScheme>,
        mut tab: usize,
        analysis: vel_mailbox::Sender<Job>,
        indexing: bool,
        max_highlight_line_bytes: usize,
    ) -> Result<Self, String> {
        let version = engine.version().0;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let mut service =
            HighlightService::with_cancellation(engine, stop.clone()).map_err(|e| e.to_string())?;
        let (tx, commands) = vel_mailbox::channel::<HighlightCommands>();
        let (results, rx) = vel_mailbox::channel();
        let (scope_tx, scopes) = vel_mailbox::channel();
        let complete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = complete.clone();
        let latest = Arc::new(AtomicU64::new(version));
        let current = latest.clone();
        std::thread::Builder::new()
            .name("velocity-highlight-dispatch".into())
            .spawn(move || {
                let mut viewport: Option<(ChangeId, Vec<Range<usize>>)> = None;
                let mut pending = std::collections::VecDeque::new();
                let mut validated = false;
                let mut published = false;
                let mut refresh = std::time::Instant::now();
                while !stopping.load(Ordering::Acquire) {
                    let idle = validated && pending.is_empty();
                    match commands.recv_timeout(std::time::Duration::from_millis(if idle {
                        50
                    } else {
                        1
                    })) {
                        Ok(commands) => {
                            if commands.edit.is_some() || commands.scheme.is_some() {
                                published = false;
                                viewport = None;
                                pending.clear();
                                validated = false;
                            }
                            if commands.edit.is_some()
                                || commands.scheme.is_some()
                                || commands.request.is_some()
                            {
                                let _ = results.update(|pending: &mut HighlightResults| {
                                    std::mem::take(&mut pending.batches)
                                });
                            }
                            if let Some((after, version, changes, size)) = commands.edit {
                                text = after;
                                tab = size;
                                let result = match changes {
                                    Some(changes) => {
                                        service.apply_change(text.clone(), version, changes)
                                    }
                                    None => service.apply_snapshot(text.clone(), version),
                                };
                                if let Err(e) = result {
                                    publish_batch(&results, Err(e.to_string()));
                                }
                            }
                            if let Some((palette, size, revision)) = commands.scheme {
                                scheme = palette;
                                tab = size;
                                if let Err(e) =
                                    service.set_scheme_revision(scheme.clone(), revision)
                                {
                                    publish_batch(&results, Err(e.to_string()));
                                }
                            }
                            if let Some((version, lines)) = commands.request {
                                pending = lines.iter().cloned().collect();
                                viewport = Some((version, lines));
                                refresh = std::time::Instant::now();
                            }
                            if let Some(reply) = commands.measure {
                                let _ = reply.send(service.memory_usage());
                            }
                            if commands.trim {
                                // The worker applies this on its own thread; the
                                // dispatcher only forwards the coalesced flag.
                                service.request_trim();
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    while let Some(batch) = service.try_recv() {
                        if let Ok(batch) = &batch
                            && !viewport.as_ref().is_some_and(|(version, lines)| {
                                *version == batch.version && lines.contains(&batch.lines)
                            })
                        {
                            continue;
                        }
                        if let Ok(batch) = &batch
                            && batch.complete
                        {
                            pending.retain(|r| *r != batch.lines);
                        }
                        if !publish_batch(&results, batch.map_err(|e| e.to_string())) {
                            return;
                        }
                    }
                    if let Some(p) = service.progress() {
                        let full = p.version.0 == current.load(Ordering::Acquire)
                            && p.parsed_lines == p.total_lines;
                        ready.store(full, Ordering::Release);
                        if full
                            && !published
                            && let Some(scopes) = service.scope_snapshot_cancellable(
                                p.version,
                                0..text.len_lines(),
                                || current.load(Ordering::Acquire) != p.version.0,
                            )
                            && scopes.complete()
                            && let Some(symbols) = service.symbols(p.version)
                        {
                            match symbols {
                                Ok(symbols) if symbols.complete => {
                                    let scopes = Arc::new(scopes);
                                    let _ = scope_tx.send(scopes.clone());
                                    if indexing {
                                        let _ = analysis.send(Job {
                                            scopes,
                                            symbols: Arc::new(symbols),
                                            scheme: scheme.clone(),
                                            tab,
                                            max_highlight_line_bytes,
                                        });
                                    }
                                    published = true;
                                }
                                Err(e) => {
                                    publish_batch(&results, Err(e.to_string()));
                                    published = true;
                                }
                                _ => {}
                            }
                        }

                        // A service watches one interval. Refresh every visible folded interval
                        // after convergence, and during parsing to pick up branch corrections.
                        if let Some((_, ranges)) = &viewport
                            && ((full && !validated)
                                || (!full
                                    && ranges.len() > 1
                                    && pending.is_empty()
                                    && refresh.elapsed() >= std::time::Duration::from_millis(16)))
                        {
                            pending = ranges.iter().cloned().collect();
                            refresh = std::time::Instant::now();
                        }
                        if full {
                            validated = true;
                        }
                    }
                    if let Some((version, _)) = &viewport
                        && version.0 == current.load(Ordering::Acquire)
                    {
                        for _ in 0..4 {
                            let Some(lines) = pending.pop_front() else {
                                break;
                            };
                            let result = service.request_lines(*version, lines.clone());
                            if result.as_ref().is_ok_and(|b| !b.complete) {
                                pending.push_back(lines);
                            }
                            if !publish_batch(&results, result.map_err(|e| e.to_string())) {
                                return;
                            }
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            rx,
            complete,
            scopes,
            latest,
            stop,
        })
    }
    fn send(&self, command: HighlightCommand) {
        match &command {
            HighlightCommand::Edit(_, version, _, _) => {
                self.latest.store(version.0, Ordering::Release);
                self.complete.store(false, Ordering::Release);
            }
            HighlightCommand::Scheme(..) => {
                self.complete.store(false, Ordering::Release);
            }
            _ => {}
        }
        let _ = self.tx.update(|pending| match command {
            HighlightCommand::Edit(text, version, changes, tab) => {
                pending.request = None;
                let changes = pending.edit.is_none().then_some(changes);
                pending.edit.replace((text, version, changes, tab))
            }
            HighlightCommand::Scheme(scheme, tab, revision) => {
                pending.request = None;
                pending.scheme = Some((scheme, tab, revision));
                None
            }
            HighlightCommand::Request(version, lines) => {
                pending.request = Some((version, lines));
                None
            }
            HighlightCommand::Measure(reply) => {
                pending.measure = Some(reply);
                None
            }
            HighlightCommand::Trim => {
                pending.trim = true;
                None
            }
        });
    }
}
impl Drop for HighlightFrontend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx.cancel();
    }
}

static PACKED: OnceLock<Result<Arc<Assets>, String>> = OnceLock::new();
#[derive(Debug)]
pub struct Assets {
    pub syntaxes: Arc<SyntaxSet>,
    pub metadata: Arc<MetadataSet>,
    /// Corpus staging, index loading, cleanup dispatch and concurrent metadata setup, in ms.
    pub startup_ms: [f64; 4],
    fingerprint: OnceLock<[u8; 32]>,
}
use crate::bundled_syntax::INTERNAL_SYNTAXES;
impl Assets {
    /// Content-based digest of syntax definitions and metadata preferences.
    /// Cached per `Assets` instance; falls back to a unique nonce on unexpected errors.
    pub fn semantic_fingerprint(&self) -> [u8; 32] {
        *self.fingerprint.get_or_init(|| {
            struct HashWriter(blake3::Hasher);
            impl std::io::Write for HashWriter {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0.update(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let mut writer = HashWriter(blake3::Hasher::new());
            writer.0.update(&self.metadata.fingerprint());
            if bincode::serialize_into(&mut writer, &*self.syntaxes).is_ok() {
                *writer.0.finalize().as_bytes()
            } else {
                static FALLBACK: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                let mut hasher = blake3::Hasher::new();
                hasher.update(b"velocity-assets-fallback:");
                hasher.update(
                    &FALLBACK
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        .to_le_bytes(),
                );
                *hasher.finalize().as_bytes()
            }
        })
    }

    /// Whether this process already decoded the packed assets (the first interactive
    /// window does). Later windows then share them rather than load a second copy.
    pub(crate) fn packed_ready() -> bool {
        PACKED.get().is_some_and(Result::is_ok)
    }
    pub(crate) fn packed() -> Option<Result<Arc<Self>, String>> {
        const INDEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/startup-syntaxes.bin"));
        if INDEX.is_empty() {
            return None; // Source archive built without the syntax submodule.
        }
        Some(
            PACKED
                .get_or_init(|| {
                    let phase = std::time::Instant::now();
                    let mut syntaxes =
                        SyntaxSet::deserialize_embedded(INDEX).map_err(|e| e.to_string())?;
                    let roots = packages_roots();
                    let aliases: Vec<_> = crate::shipped::grammars()
                        .filter_map(|path| {
                            let relative = &path["Packages/".len()..];
                            roots
                                .iter()
                                .map(|root| root.join(relative))
                                .find(|file| file.is_file())
                                .map(|file| (path, file))
                        })
                        .collect();
                    syntaxes.bind_resource_paths(
                        aliases
                            .iter()
                            .filter_map(|(p, file)| Some((*p, file.to_str()?))),
                    );
                    let syntax_ms = phase.elapsed().as_secs_f64() * 1000.;
                    let phase = std::time::Instant::now();
                    let mut metadata = MetadataSet::new();
                    for (path, bytes) in crate::shipped::grammar_metadata() {
                        metadata
                            .add_plist(bytes)
                            .map_err(|e| format!("{path}: {e}"))?;
                    }
                    Ok(Arc::new(Self {
                        syntaxes: Arc::new(syntaxes),
                        metadata: Arc::new(metadata),
                        startup_ms: [0., syntax_ms, 0., phase.elapsed().as_secs_f64() * 1000.],
                        fingerprint: OnceLock::new(),
                    }))
                })
                .clone(),
        )
    }

    pub fn bundled() -> Result<Arc<Self>, String> {
        static ASSETS: OnceLock<Result<Arc<Assets>, String>> = OnceLock::new();
        ASSETS
            .get_or_init(|| {
                let roots = packages_roots();
                let metadata_roots = roots.clone();
                let metadata = std::thread::Builder::new()
                    .name("velocity-metadata".into())
                    .spawn(move || {
                        let phase = std::time::Instant::now();
                        let result = MetadataSet::load_directories(&metadata_roots)
                            .map_err(|e| e.to_string());
                        (result, phase.elapsed().as_secs_f64() * 1000.)
                    })
                    .map_err(|e| e.to_string())?;
                let cache = std::env::temp_dir().join("velocity-syntax-cache");
                // Internal definitions are virtual, so no staging file or cleanup is needed.
                let phase = std::time::Instant::now();
                let root_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
                let syntaxes = SyntaxSet::load_cached_roots(&root_refs, &INTERNAL_SYNTAXES, &cache)
                    .map_err(|e| e.to_string());
                let load_ms = phase.elapsed().as_secs_f64() * 1000.;
                let (metadata, metadata_ms) =
                    metadata.join().map_err(|_| "metadata loader panicked")?;
                Ok(Arc::new(Self {
                    syntaxes: Arc::new(syntaxes?.0),
                    metadata: Arc::new(metadata?),
                    startup_ms: [0., load_ms, 0., metadata_ms],
                    fingerprint: OnceLock::new(),
                }))
            })
            .clone()
    }
    /// Loads user YAML/TextMate definitions after the shipped root. Effective archive/loose
    /// resources are virtual extras, retaining resource precedence without extracting archives.
    pub fn with_package_overlay(
        base: &Arc<Self>,
        data: Option<&Path>,
        resources: &vel_config::resources::Resources,
        packed: bool,
    ) -> Result<Arc<Self>, String> {
        let roots = packages_roots();
        // Our own internal grammars (Plain Text, Find Results) are already in every base set.
        // The packaged app also ships Find Results as a resource file; an identical copy must
        // not count as a package override, or every launch rebuilds all grammars (~1.5 s).
        let internal_copy = |r: &&vel_config::resources::Resource| {
            INTERNAL_SYNTAXES
                .iter()
                .any(|(path, text)| r.path == *path && r.bytes.as_ref() == text.as_bytes())
        };
        let effective = [".sublime-syntax", ".tmLanguage", ".tmLanguage.json"]
            .into_iter()
            .flat_map(|suffix| resources.matching(suffix))
            .filter(|r| !internal_copy(r))
            .collect::<Vec<_>>();
        let preferences = resources.matching(".tmPreferences");
        if effective.is_empty()
            && preferences.is_empty()
            && resources
                .get("Packages/Default/Preferences.sublime-settings")
                .is_none()
        {
            return Ok(base.clone());
        }
        let unchanged = if packed {
            effective.len() == crate::shipped::grammars().count()
                && preferences.len() == crate::shipped::grammar_metadata().count()
                && effective.iter().chain(&preferences).all(|r| r.shipped())
        } else {
            effective.len() + INTERNAL_SYNTAXES.len() == base.syntaxes.syntaxes().len()
                && effective
                    .iter()
                    .all(|r| roots.iter().any(|root| r.origin.starts_with(root)))
                && preferences
                    .iter()
                    .all(|r| roots.iter().any(|root| r.origin.starts_with(root)))
        };
        if unchanged {
            return Ok(base.clone());
        }
        let mut warnings = Vec::new();
        let mut grammar = INTERNAL_SYNTAXES.to_vec();
        for resource in effective {
            match resource.text() {
                Ok(text) => grammar.push((resource.path.as_str(), text)),
                Err(warning) => warnings.push(warning),
            }
        }
        // All effective grammars are virtual extras. Physical roots would bypass
        // ignored_packages and reintroduce disabled loose/bundled grammars.
        let load = || SyntaxSet::load_roots(&[], &grammar);
        let mut syntaxes = if let Some(data) = data {
            SyntaxSet::load_cached_roots(&[], &grammar, &data.join("Cache/Syntaxes"))
                .map(|(set, _)| set)
                .or_else(|_| load())
        } else {
            load()
        }
        .map_err(|e| e.to_string())?;
        let mut metadata = MetadataSet::new();
        for resource in preferences {
            // add_plist commits only after validating the entire file, and supports binary plists.
            if let Err(error) = metadata.add_plist(&resource.bytes) {
                warnings.push(format!("{}: {error}", resource.path));
            }
        }
        syntaxes.extend_resource_warnings(warnings);
        Ok(Arc::new(Self {
            syntaxes: Arc::new(syntaxes),
            metadata: Arc::new(metadata),
            startup_ms: base.startup_ms,
            fingerprint: OnceLock::new(),
        }))
    }
}
/// Every root that ships grammars. The packaged app merges both trees into
/// `Resources/Syntaxes`; a source checkout keeps them apart so the upstream
/// corpus can be re-synced without deleting Velocity's own packages.
pub(crate) fn packages_roots() -> Vec<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
    {
        if let Some(contents) = bin_dir.parent() {
            let resources = contents.join("Resources/Syntaxes");
            if contents.file_name() == Some(std::ffi::OsStr::new("Contents")) && resources.is_dir()
            {
                return vec![resources];
            }
        }
        let portable = bin_dir.join("Resources/Syntaxes");
        if bin_dir.join("Resources/build-info.json").is_file() && portable.is_dir() {
            return vec![portable];
        }
    }
    vec![
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/sublime-packages"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/velocity-packages"),
    ]
}

#[derive(Clone, Debug)]
pub struct Pair {
    pub open: Range<usize>,
    pub close: Range<usize>,
    pub kind: char,
}
mod pair_index;
use pair_index::PairIndex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fold {
    pub range: Range<usize>,
    pub level: usize,
    pub attributes: bool,
}
#[derive(Clone, Copy, Debug)]
pub struct MiniToken {
    column: u32,
    width: u32,
    color: [u8; 4],
}
impl MiniToken {
    pub(crate) fn new(column: usize, width: usize, color: [u8; 4]) -> Self {
        // Only the syntax prefix contributes tokens, and the minimap clips their widths.
        Self {
            column: u32::try_from(column).unwrap_or(u32::MAX),
            width: u32::try_from(width).unwrap_or(u32::MAX),
            color,
        }
    }
    pub fn column(self) -> usize {
        self.column as usize
    }
    pub fn width(self) -> usize {
        self.width as usize
    }
    pub fn color(self) -> vel_render::scene::Color {
        self.color.map(|c| f32::from(c) / 255.)
    }
}
#[derive(Clone, Debug)]
enum MiniTokens {
    Range(Range<usize>),
    Provisional(MiniToken),
}
#[derive(Clone, Debug)]
pub struct MiniLine {
    row: usize,
    tokens: MiniTokens,
    pub non_ascii: bool,
}
#[derive(Clone, Debug, Default)]
pub struct MiniMap {
    lines: Vec<MiniLine>,
    // Row coordinates and provisional edits are COW without copying the token payload.
    tokens: Arc<Vec<MiniToken>>,
}
impl MiniMap {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
    pub fn line(&self, row: usize) -> Option<(&MiniLine, &[MiniToken])> {
        let line = self
            .lines
            .get(self.lines.partition_point(|l| l.row < row))?;
        (line.row == row).then(|| {
            let tokens = match &line.tokens {
                MiniTokens::Range(range) => &self.tokens[range.clone()],
                MiniTokens::Provisional(token) => std::slice::from_ref(token),
            };
            (line, tokens)
        })
    }
    #[cfg(test)]
    pub(crate) fn rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().map(|line| line.row)
    }
    #[cfg(test)]
    pub(crate) fn single_for_test(token: MiniToken) -> Self {
        Self {
            lines: vec![MiniLine {
                row: 0,
                tokens: MiniTokens::Provisional(token),
                non_ascii: true,
            }],
            tokens: Arc::default(),
        }
    }
}
#[derive(Debug)]
pub struct Analysis {
    pub scheme: Arc<ColorScheme>,
    pub version: ChangeId,
    pub symbols: Vec<(String, usize)>,
    pub pairs: PairIndex,
    pub folds: Vec<Fold>,
    pub minimap: Arc<MiniMap>,
    pub index_symbols: Arc<SymbolList>,
    pub words: Arc<vel_complete::BufferWords>,
    pub guides: Arc<vel_render::guides::GuideIndex>,
}
impl Analysis {
    pub(crate) fn memory_usage(&self) -> [usize; 4] {
        let symbols = self.symbols.capacity() * size_of::<(String, usize)>()
            + self
                .symbols
                .iter()
                .map(|(name, _)| name.capacity())
                .sum::<usize>()
            + self.index_symbols.symbols.capacity() * size_of::<vel_syntax::Symbol>()
            + self
                .index_symbols
                .symbols
                .iter()
                .map(|s| s.name.capacity() + s.index_name.capacity())
                .sum::<usize>();
        let geometry = self.pairs.storage_bytes()
            + self.folds.capacity() * size_of::<Fold>()
            + self.guides.storage_bytes();
        let minimap = self.minimap.lines.capacity() * size_of::<MiniLine>()
            + self.minimap.tokens.capacity() * size_of::<MiniToken>();
        [
            symbols,
            geometry,
            minimap,
            self.words.estimated_storage_bytes(),
        ]
    }
    /// Finds the innermost enabled pair in logarithmic time plus active nesting depth.
    pub fn pair_at(
        &self,
        byte: usize,
        content: bool,
        enabled: impl Fn(char) -> bool,
    ) -> Option<Pair> {
        if self.pairs.leaf_count() == 0 {
            return None;
        }
        let limit = self.pairs.starts_at_or_before(byte);
        fn visit(
            pairs: &PairIndex,
            node: usize,
            range: Range<usize>,
            limit: usize,
            byte: usize,
            content: bool,
            enabled: &impl Fn(char) -> bool,
        ) -> Option<Pair> {
            if range.start >= limit || pairs.max_end(node) < byte {
                return None;
            }
            if range.len() == 1 {
                let pair = pairs.get(range.start)?;
                return (enabled(pair.kind)
                    && (pair.open.contains(&byte)
                        || pair.close.contains(&byte)
                        || pair.open.end == byte
                        || pair.close.end == byte
                        || (content && pair.open.end <= byte && byte <= pair.close.start)))
                    .then_some(pair);
            }
            let middle = (range.start + range.end) / 2;
            visit(
                pairs,
                node * 2 + 1,
                middle..range.end,
                limit,
                byte,
                content,
                enabled,
            )
            .or_else(|| {
                visit(
                    pairs,
                    node * 2,
                    range.start..middle,
                    limit,
                    byte,
                    content,
                    enabled,
                )
            })
        }
        visit(
            &self.pairs,
            1,
            0..self.pairs.leaf_count(),
            limit,
            byte,
            content,
            &enabled,
        )
    }
}
#[derive(Debug)]
struct AnalysisTask {
    tx: vel_mailbox::Sender<Job>,
    rx: vel_mailbox::Receiver<Result<Arc<Analysis>, String>>,
    latest: Arc<AtomicU64>,
    caret: Arc<std::sync::atomic::AtomicUsize>,
    /// Test probe: the version of the last job the worker finished with, whether it
    /// published an analysis or dropped the job as stale.
    #[cfg(test)]
    handled: Arc<AtomicU64>,
}
#[cfg(test)]
thread_local! {
    /// Simulates a UI thread that is descheduled right after an edit reaches the
    /// highlighter: `Language::change` returns only after the analysis worker has
    /// finished with that version's job.
    pub(crate) static ANALYSIS_RUNS_AHEAD: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Parks the next word build after it has consumed its first rope chunk.
    pub(crate) static PAUSE_NEXT_WORD_INDEX: RefCell<Option<mpsc::Sender<()>>> =
        const { RefCell::new(None) };
}
#[derive(Debug)]
struct Job {
    scopes: Arc<ScopeSnapshot>,
    symbols: Arc<SymbolList>,
    scheme: Arc<ColorScheme>,
    tab: usize,
    max_highlight_line_bytes: usize,
}
impl Drop for AnalysisTask {
    fn drop(&mut self) {
        self.latest.store(u64::MAX, Ordering::Release);
        self.tx.cancel();
        while let Ok(Ok(old)) = self.rx.try_recv() {
            retire(old);
        }
    }
}
impl AnalysisTask {
    fn new(
        version: ChangeId,
        words: Arc<vel_complete::BufferWords>,
        caret: usize,
        enabled: bool,
    ) -> Result<Self, String> {
        let (tx, jobs) = vel_mailbox::channel::<Job>();
        let (results, rx) = vel_mailbox::channel();
        let latest = Arc::new(AtomicU64::new(version.0));
        let current = latest.clone();
        let caret = Arc::new(std::sync::atomic::AtomicUsize::new(caret));
        let word_center = caret.clone();
        #[cfg(test)]
        let handled = Arc::new(AtomicU64::new(u64::MAX));
        #[cfg(test)]
        let finished = handled.clone();
        if enabled {
            #[cfg(test)]
            let mut pause_words = PAUSE_NEXT_WORD_INDEX.with(|slot| slot.borrow_mut().take());
            std::thread::Builder::new()
                .name("velocity-language".into())
                .spawn(move || {
                    while let Ok(job) = jobs.recv() {
                        if current.load(Ordering::Acquire) != job.scopes.version.0 {
                            #[cfg(test)]
                            finished.store(job.scopes.version.0, Ordering::Release);
                            continue;
                        }
                        #[cfg(test)]
                        let version = job.scopes.version;
                        let large_work = job.scopes.text.len_bytes() >= LARGE_TRANSIENT_BYTES;
                        let result = analyze(
                            &job,
                            &current,
                            &words,
                            &word_center,
                            #[cfg(test)]
                            pause_words.take(),
                        );
                        drop(job);
                        if large_work {
                            vel_platform::memory_pressure::request();
                        }
                        match result {
                            Ok(Some(value)) => {
                                if results.send(Ok(Arc::new(value))).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                let _ = results.send(Err(error));
                            }
                        }
                        #[cfg(test)]
                        finished.store(version.0, Ordering::Release);
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            tx,
            rx,
            latest,
            caret,
            #[cfg(test)]
            handled,
        })
    }
}

#[path = "guide_state.rs"]
mod guide_state;
#[derive(Debug)]
struct ViewportScopes {
    snapshot: Arc<ScopeSnapshot>,
    bytes: Range<usize>,
}
/// One instance per Buffer; split views borrow its results through RefCell.
#[derive(Debug)]
pub struct Language {
    pub viewport_settings: u64,
    pub policy: vel_largefile::FeaturePolicy,
    pub assets: Arc<Assets>,
    pub syntax: String,
    pub name: String,
    pub root: Scope,
    pub closes_tags: bool,
    pub scheme: Arc<ColorScheme>,
    pub version: ChangeId,
    service: HighlightFrontend,
    task: AnalysisTask,
    pub analysis: Option<Arc<Analysis>>,
    pub words: Arc<vel_complete::BufferWords>,
    pub guides: guide_state::Guides,
    pub styled: BTreeMap<usize, StyledLine>,
    pub errors: Vec<String>,
    pub minimap: Arc<MiniMap>,
    pub scopes: Option<Arc<ScopeSnapshot>>,
    pub(crate) dormant: bool,
    viewport_scopes: BTreeMap<usize, ViewportScopes>,
    repairing: Option<usize>,
    relief_pending: bool,
    text: Text,
    scheme_revision: u64,
    requested: Option<(ChangeId, u64, Vec<Range<usize>>)>,
    visible_views: BTreeMap<vel_buffer::ViewId, Vec<Range<usize>>>,
}
pub type LanguageCell = std::rc::Rc<RefCell<Option<Language>>>;
impl Language {
    pub(crate) fn measure_highlighter(
        &self,
        timeout: std::time::Duration,
    ) -> Option<vel_highlight::HighlightMemory> {
        let (reply, answer) = mpsc::channel();
        self.service.send(HighlightCommand::Measure(reply));
        answer.recv_timeout(timeout).ok().flatten()
    }
    /// Releases the memoized line transitions behind the painted spans.
    ///
    /// Nothing visible changes: the stored highlights, scopes and checkpoints
    /// stay, and only a later re-parse of those lines is slower. Call it for a
    /// document that is off screen.
    pub(crate) fn release_line_caches(&mut self) {
        self.service.send(HighlightCommand::Trim);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn with_policy(
        assets: Arc<Assets>,
        syntax: &str,
        text: Text,
        version: ChangeId,
        scheme: Arc<ColorScheme>,
        tab: usize,
        policy: vel_largefile::FeaturePolicy,
        settings: &vel_config::settings::Settings,
        previous_words: Option<Arc<vel_complete::BufferWords>>,
        caret: usize,
    ) -> Result<Self, String> {
        let reference = vel_highlight::detect_syntax(&assets.syntaxes, "", "", Some(syntax))
            .ok_or_else(|| format!("unknown syntax {syntax}"))?;
        let path = reference.path.clone();
        let name = reference.name.clone();
        let root = reference.scope;
        let closes_tags = reference.embeds_markup;
        let words =
            previous_words.unwrap_or_else(|| Arc::new(vel_complete::BufferWords::for_document()));
        let dormant = text.is_empty();
        let task = AnalysisTask::new(version, words.clone(), caret, policy.indexing && !dormant)?;
        let service = if dormant {
            HighlightFrontend::idle(version)
        } else if policy.highlighting == vel_largefile::HighlightMode::Viewport {
            HighlightFrontend::viewport(
                text.clone(),
                version,
                assets.clone(),
                path.clone(),
                scheme.clone(),
                settings,
            )?
        } else {
            HighlightFrontend::new(
                DocumentHighlighter::new(
                    text.clone(),
                    version,
                    assets.syntaxes.clone(),
                    reference,
                    scheme.clone(),
                )
                .with_max_highlight_line_bytes(policy.max_highlight_line_bytes as usize)
                .with_metadata(assets.metadata.clone()),
                text.clone(),
                scheme.clone(),
                tab,
                task.tx.clone(),
                policy.indexing,
                policy.max_highlight_line_bytes as usize,
            )?
        };
        Ok(Self {
            viewport_settings: settings.cache_identity(),
            policy,
            assets,
            syntax: path,
            name,
            root,
            closes_tags,
            scheme,
            version,
            service,
            task,
            analysis: None,
            words,
            guides: Default::default(),
            styled: BTreeMap::new(),
            errors: Vec::new(),
            minimap: Arc::default(),
            scopes: dormant
                .then(|| Arc::new(ScopeSnapshot::empty_document(text.clone(), version, root))),
            dormant,
            viewport_scopes: BTreeMap::new(),
            repairing: None,
            relief_pending: text.len_bytes() >= vel_platform::memory_pressure::LARGE_WORK_BYTES,
            text,
            scheme_revision: 0,
            requested: None,
            visible_views: BTreeMap::new(),
        })
    }
    pub(crate) fn inherit_guides(
        &mut self,
        previous: &mut Self,
        changes: Option<&[(ChangeId, ChangeSet)]>,
    ) {
        self.guides = std::mem::take(&mut previous.guides);
        if previous.version != self.version
            && let Some(changes) = changes
        {
            self.guides.rebase(&previous.text, &self.text, changes);
        }
    }
    pub fn change(
        &mut self,
        text: Text,
        version: ChangeId,
        changes: ChangeSet,
        tab: usize,
        caret: usize,
    ) {
        if self.dormant {
            // Editor::sync attaches the workers to the first nonempty snapshot.
            return;
        }
        if !self.relief_pending && vel_platform::memory_pressure::enabled() {
            let mut bytes = 0usize;
            self.relief_pending = changes.changes().iter().any(|change| {
                bytes = bytes.saturating_add(change.old_range.len().max(change.new_len));
                bytes >= vel_platform::memory_pressure::LARGE_WORK_BYTES
            });
        }
        self.guides.change(&self.text, &text, &changes);
        let viewport = self.requested.as_ref().map(|(_, _, r)| r.clone());
        if !self.minimap.is_empty() {
            let changed_rows: Vec<_> = changes
                .changes()
                .iter()
                .map(|c| {
                    self.text.byte_to_line(c.old_range.start)
                        ..=self.text.byte_to_line(c.old_range.end)
                })
                .collect();
            let same_lines = self.text.len_lines() == text.len_lines()
                && changes.changes().iter().all(|c| {
                    let at = changes.transform_point(c.old_range.start, vel_buffer::Bias::Left);
                    self.text.byte_to_line(c.old_range.start)
                        == self.text.byte_to_line(c.old_range.end)
                        && text.byte_to_line(at) == text.byte_to_line(at + c.new_len)
                });
            let samples = &mut Arc::make_mut(&mut self.minimap).lines;
            // Samples and old row ranges are both ordered. Visit each changed
            // range at most once instead of scanning all edits for each sample.
            let mut pending = changed_rows.as_slice();
            for sample in samples {
                while let Some(rows) = pending.first()
                    && *rows.end() < sample.row
                {
                    pending = &pending[1..];
                }
                let touched = pending
                    .first()
                    .is_some_and(|rows| rows.contains(&sample.row));
                if !same_lines {
                    let start = self
                        .text
                        .line_to_byte(sample.row.min(self.text.len_lines() - 1));
                    sample.row = text.byte_to_line(
                        changes
                            .transform_point(start, vel_buffer::Bias::Left)
                            .min(text.len_bytes()),
                    );
                }
                if touched {
                    let line = text.line(sample.row).to_string();
                    sample.non_ascii = !line.is_ascii();
                    sample.tokens = MiniTokens::Provisional(MiniToken::new(
                        0,
                        crate::editor::cells_with_tab(line.trim_end_matches('\n'), tab),
                        self.scheme.default_style().foreground.rgba8(),
                    ));
                }
            }
        }
        // Publish the version to the analysis worker before the highlighter can parse
        // it. The highlighter hands each version's job to the worker exactly once; a job
        // that arrived before this store was dropped as stale and analysis never came.
        self.task.caret.store(caret, Ordering::Relaxed);
        self.task.latest.store(version.0, Ordering::Release);
        self.service.send(HighlightCommand::Edit(
            text.clone(),
            version,
            changes.clone(),
            tab,
        ));
        #[cfg(test)]
        if ANALYSIS_RUNS_AHEAD.get() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while self.task.handled.load(Ordering::Acquire) != version.0
                && std::time::Instant::now() < deadline
            {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
        }
        self.version = version;
        self.text = text.clone();
        if let Some(analysis) = self.analysis.take() {
            retire(analysis);
        }
        self.styled.clear();
        self.repairing = None;
        self.requested = None;
        self.viewport_scopes.clear();
        if let Some(viewport) = viewport {
            self.request_visible(viewport);
        }
    }
    pub fn recolor(&mut self, scheme: Arc<ColorScheme>, _text: Text, tab: usize) {
        if Arc::ptr_eq(&scheme, &self.scheme) {
            return;
        }
        if self.dormant {
            self.scheme = scheme;
            return;
        }
        let viewport = self.requested.as_ref().map(|(_, _, r)| r.clone());
        self.service.send(HighlightCommand::Scheme(
            scheme.clone(),
            tab,
            self.scheme_revision + 1,
        ));
        self.scheme = scheme.clone();
        self.scheme_revision += 1;
        self.styled.clear();
        self.repairing = None;
        self.requested = None;
        self.minimap = Arc::default();
        if let Some(analysis) = self.analysis.take() {
            retire(analysis);
        }
        self.viewport_scopes.clear();
        if let Some(viewport) = viewport {
            self.request_visible(viewport);
        }
    }
    fn accept(&mut self, HighlightPublication { batch, repairing }: HighlightPublication) -> bool {
        if batch.version != self.version || batch.scheme_revision != self.scheme_revision {
            return false;
        }
        if repairing.is_some() || self.repairing.is_some_and(|row| batch.lines.contains(&row)) {
            self.repairing = repairing;
        }
        let changed = batch.highlighted.iter().any(|line| {
            !self
                .styled
                .get(&line.line)
                .is_some_and(|old| old.spans == line.spans && old.exact == line.exact)
        });
        if batch
            .scopes
            .lines
            .iter()
            .any(vel_highlight::ScopedLine::exact)
        {
            let text = &batch.scopes.text;
            let start = text.line_to_byte(batch.scopes.range.start);
            let end = if batch.scopes.range.end == text.len_lines() {
                text.len_bytes() + 1 // Include the final line's EOF point.
            } else {
                text.line_to_byte(batch.scopes.range.end)
            };
            self.viewport_scopes.insert(
                batch.lines.start,
                ViewportScopes {
                    snapshot: Arc::new(batch.scopes),
                    bytes: start..end,
                },
            );
            if self.viewport_scopes.len() > 32 {
                self.viewport_scopes.retain(|_, s| {
                    s.snapshot.range.start < batch.lines.end
                        && s.snapshot.range.end > batch.lines.start
                });
            }
        }
        for mut line in batch.highlighted {
            let body = self.text.line(line.line).len_bytes();
            if line.spans.iter().any(|s| s.range.end > body) {
                line.spans = line
                    .spans
                    .iter()
                    .filter_map(|s| {
                        let mut s = s.clone();
                        s.range.end = s.range.end.min(body);
                        (s.range.start < s.range.end).then_some(s)
                    })
                    .collect();
            }
            if !line.exact && self.styled.get(&line.line).is_some_and(|l| l.exact) {
                continue;
            }
            self.styled.insert(line.line, line);
        }
        // Bounded viewport cache. Analysis owns the small whole-document overview.
        if self.styled.len() > 4096 {
            self.styled.retain(|row, _| batch.lines.contains(row));
        }
        changed
    }
    pub fn retain_visible_views(&mut self, views: &BTreeSet<vel_buffer::ViewId>) {
        let before = self.visible_views.len();
        self.visible_views.retain(|id, _| views.contains(id));
        if self.visible_views.len() != before {
            self.requested = None;
        }
    }
    pub fn request_view(&mut self, id: vel_buffer::ViewId, lines: Vec<Range<usize>>) {
        if self.visible_views.get(&id) == Some(&lines)
            && self.requested.as_ref().is_some_and(|(version, scheme, _)| {
                *version == self.version && *scheme == self.scheme_revision
            })
        {
            return;
        }
        self.visible_views.insert(id, lines);
        let mut ranges: Vec<_> = self.visible_views.values().flatten().cloned().collect();
        ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for range in ranges {
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        self.request_visible(merged);
    }
    pub fn request_visible(&mut self, lines: Vec<Range<usize>>) {
        let identity = (self.version, self.scheme_revision, lines.clone());
        if self.requested.as_ref() == Some(&identity) {
            return;
        }
        self.requested = Some(identity);
        if !self.dormant {
            self.service
                .send(HighlightCommand::Request(self.version, lines));
        }
    }
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(scopes) = self.service.scopes.try_recv() {
            if scopes.version == self.version {
                if let Some(old) = self.scopes.replace(scopes) {
                    retire(old);
                }
                changed = true;
            } else {
                retire(scopes);
            }
        }
        if let Ok(result) = self.service.rx.try_recv() {
            for batch in result.batches.into_values() {
                changed |= self.accept(batch);
            }
            if let Some(e) = result.error {
                self.errors.push(e);
            }
        }
        while let Ok(result) = self.task.rx.try_recv() {
            match result {
                Ok(a) if a.version == self.version && Arc::ptr_eq(&a.scheme, &self.scheme) => {
                    self.minimap = a.minimap.clone();
                    self.guides.publish(Arc::clone(&a.guides));
                    if let Some(old) = self.analysis.replace(a) {
                        retire(old);
                    }
                    changed = true;
                }
                Ok(old) => retire(old),
                Err(e) => self.errors.push(e),
            }
        }
        if self.relief_pending && vel_platform::memory_pressure::enabled() && !self.busy() {
            self.relief_pending = false;
            vel_platform::memory_pressure::request();
        }
        changed
    }
    pub fn ready(&self) -> bool {
        if self.dormant {
            return true;
        }
        if self.policy.highlighting == vel_largefile::HighlightMode::Viewport {
            return !self.busy();
        }
        self.scopes_ready()
            && (!self.policy.indexing
                || self
                    .analysis
                    .as_ref()
                    .is_some_and(|a| a.version == self.version))
    }
    /// Test timeout diagnostics: which publication `ready` is still waiting for, and
    /// whether the highlight dispatcher and the analysis worker are still running
    /// (each holds a clone of its version counter until its thread exits).
    #[cfg(test)]
    pub(crate) fn readiness(&self) -> String {
        format!(
            "version={:?} policy={:?} scopes={:?} lines={} analysis={:?} \
             highlight_complete={} analysis_handled={} dispatcher_alive={} \
             analysis_alive={} errors={:?}",
            self.version,
            self.policy,
            self.scopes
                .as_ref()
                .map(|s| (s.version, s.range.clone(), s.complete())),
            self.text.len_lines(),
            self.analysis.as_ref().map(|a| a.version),
            self.highlight_complete(),
            self.task.handled.load(Ordering::Acquire),
            Arc::strong_count(&self.service.latest) > 1,
            Arc::strong_count(&self.task.latest) > 1,
            self.errors,
        )
    }
    pub fn scopes_ready(&self) -> bool {
        self.scopes.as_ref().is_some_and(|s| {
            s.version == self.version && s.range == (0..self.text.len_lines()) && s.complete()
        })
    }
    pub fn scopes_ready_at(&self, _text: &Text, byte: usize) -> bool {
        self.scoped_point(byte).is_some()
    }
    pub fn scope_snapshot_at(&self, byte: usize) -> Option<Arc<ScopeSnapshot>> {
        self.scoped_point(byte)
            .map(|(snapshot, _)| snapshot.clone())
    }
    pub(crate) fn scoped_point(&self, byte: usize) -> Option<(&Arc<ScopeSnapshot>, &[Scope])> {
        if let Some(snapshot) = self.scopes.as_ref().filter(|s| s.version == self.version)
            && let Some(scopes) = snapshot.scopes_at(byte)
        {
            return Some((snapshot, scopes));
        }
        self.viewport_scopes
            .values()
            .rev()
            .filter(|s| s.snapshot.version == self.version && s.bytes.contains(&byte))
            .find_map(|s| {
                s.snapshot
                    .scopes_at(byte)
                    .map(|scopes| (&s.snapshot, scopes))
            })
    }
    pub fn busy(&self) -> bool {
        if self.dormant {
            return false;
        }
        if self.policy.highlighting == vel_largefile::HighlightMode::Viewport {
            return self.requested.as_ref().is_some_and(|(_, _, ranges)| {
                ranges.iter().any(|r| {
                    self.repairing.is_some_and(|row| r.contains(&row))
                        || r.clone().any(|row| !self.styled.contains_key(&row))
                })
            });
        }
        !self.ready()
            || !self.highlight_complete()
            || self.requested.as_ref().is_some_and(|(_, _, ranges)| {
                ranges.iter().any(|r| {
                    r.clone()
                        .any(|row| !self.styled.get(&row).is_some_and(|line| line.exact))
                })
            })
    }
    pub fn highlight_complete(&self) -> bool {
        self.service.complete.load(Ordering::Acquire)
    }
    /// Whether every row of the current view request is styled as a scene would
    /// draw it once highlighting settles (exact, or present for viewport highlighting).
    pub(crate) fn requested_rows_styled(&self) -> bool {
        if self.dormant {
            return true;
        }
        let viewport = self.policy.highlighting == vel_largefile::HighlightMode::Viewport;
        self.requested
            .as_ref()
            .is_some_and(|(version, scheme, ranges)| {
                *version == self.version
                    && *scheme == self.scheme_revision
                    && ranges.iter().all(|r| {
                        r.clone().all(|row| {
                            self.styled
                                .get(&row)
                                .is_some_and(|line| viewport || line.exact)
                        })
                    })
            })
    }
    /// Blocks for at most `timeout` until the highlighter publishes results, then
    /// applies them. Only a starting window waits, for its first frame.
    pub(crate) fn wait_highlight(&mut self, timeout: Duration) -> bool {
        let Ok(result) = self.service.rx.recv_timeout(timeout) else {
            return false;
        };
        let mut changed = false;
        for batch in result.batches.into_values() {
            changed |= self.accept(batch);
        }
        if let Some(e) = result.error {
            self.errors.push(e);
        }
        changed
    }
    pub fn scopes(&self, _text: &Text, byte: usize) -> ScopeStack {
        ScopeStack::from_vec(
            self.scoped_point(byte)
                .map_or_else(|| vec![self.root], |(_, scopes)| scopes.to_vec()),
        )
    }
    /// Scope-selector match at a byte. Production keymap contexts use the batched
    /// projection in `editing.rs`; tests keep this direct form.
    #[cfg(test)]
    pub fn selector(&self, text: &Text, selector: &str, byte: usize) -> bool {
        selector
            .parse::<vel_scope::Selector>()
            .ok()
            .and_then(|s| s.does_match(self.scopes(text, byte).as_slice()))
            .is_some()
    }
}
impl Drop for Language {
    fn drop(&mut self) {
        if let Some(old) = self.scopes.take() {
            retire(old);
        }
        if let Some(old) = self.analysis.take() {
            retire(old);
        }
    }
}
/// Releases analysis allocations away from native event and frame callbacks.
pub(crate) fn retire<T: Send + 'static>(value: T) {
    static RETIRE: OnceLock<mpsc::SyncSender<Box<dyn Send>>> = OnceLock::new();
    let tx = RETIRE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Box<dyn Send>>(8);
        std::thread::Builder::new()
            .name("velocity-analysis-retire".into())
            .spawn(move || {
                for old in rx {
                    drop(old);
                }
            })
            .expect("analysis retirement worker");
        tx
    });
    // When the worker cannot keep up, the producer pays for destruction. A
    // backlog of superseded structures must not become another snapshot cache.
    let _ = tx.try_send(Box::new(value));
}

pub fn rgba(color: vel_color_scheme::Color) -> vel_render::scene::Color {
    color.rgba8().map(|c| f32::from(c) / 255.)
}
#[derive(Debug)]
struct ScopeFacts {
    excluded: bool,
    comment: bool,
    tag: bool,
    blocks: BTreeSet<Scope>,
    style: vel_color_scheme::Style,
}
impl ScopeFacts {
    fn new(scopes: &[Scope], resolver: &mut Highlighter) -> Self {
        let mut stack = ScopeStack::new();
        let mut excluded = false;
        let mut comment = false;
        let mut tag = false;
        let mut blocks = BTreeSet::new();
        for scope in scopes {
            stack.push(*scope);
            let name = scope.build_string();
            comment |= name.starts_with("comment");
            excluded |= name.starts_with("comment") || name.starts_with("string");
            tag |= name.starts_with("meta.tag") || name.starts_with("punctuation.definition.tag");
            if name.starts_with("meta.block") || name.starts_with("meta.function.body") {
                blocks.insert(*scope);
            }
        }
        Self {
            excluded,
            comment,
            tag,
            blocks,
            style: resolver.style_for(&stack),
        }
    }
}

fn add_indent_fold(
    text: &Text,
    header: usize,
    last: usize,
    syntax_headers: &[usize],
    folds: &mut Vec<Fold>,
) {
    if last > header {
        let start = text.line_to_byte(header + 1).saturating_sub(1);
        // Syntax and indentation formerly produced identical ranges here. Trimming
        // only the indentation endpoint must not create a synthetic nested level.
        if syntax_headers.binary_search(&start).is_ok() {
            return;
        }
        let end = text.line_to_byte(last) + text.line_len_bytes(last);
        if start < end {
            folds.push(Fold {
                range: start..end,
                level: 1,
                attributes: false,
            });
        }
    }
}

fn analyze(
    job: &Job,
    latest: &AtomicU64,
    words: &Arc<vel_complete::BufferWords>,
    caret: &std::sync::atomic::AtomicUsize,
    #[cfg(test)] pause_words: Option<mpsc::Sender<()>>,
) -> Result<Option<Analysis>, String> {
    let text = &job.scopes.text;
    let mut blocks: BTreeMap<Scope, Range<usize>> = BTreeMap::new();
    let mut block_folds = Vec::new();
    let mut previous_stack = None;
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut pairs = PairIndex::new(text.len_bytes());
    let mut angles = Vec::new();
    let mut minimap = Vec::new();
    let mut tokens = Vec::new();
    let mut resolver = Highlighter::new(job.scheme.clone());
    // Interned IDs replace per-token scope-name conversion, selector resolution and
    // temporary ScopeStacks. Facts are local to this immutable snapshot and palette.
    let mut facts: Vec<Option<ScopeFacts>> = Vec::new();
    let step = text.len_lines().div_ceil(1024).max(1);
    for (row, record) in job.scopes.range.clone().zip(&job.scopes.lines) {
        if row % 32 == 0 && latest.load(Ordering::Acquire) != job.scopes.version.0 {
            return Ok(None);
        }
        let start = text.line_to_byte(row);
        let line = text.line(row);
        let line = if line.len_bytes() > job.max_highlight_line_bytes {
            // Scopes and syntax-driven analysis stop at the same prefix.
            let end = record.runs().next_back().map_or(0, |run| run.end as usize);
            line.slice(0..end.min(line.len_bytes()))
        } else {
            line
        }
        .to_string();
        let first_token = tokens.len();
        let mut col = 0;
        for run in record.runs() {
            let range = run.start as usize..(run.end as usize).min(line.len());
            if range.is_empty() {
                continue;
            }
            let part = &line[range.clone()];
            let id = run.stack.0 as usize;
            if facts.len() <= id {
                facts.resize_with(id + 1, || None);
            }
            let fact = facts[id].get_or_insert_with(|| {
                ScopeFacts::new(
                    job.scopes.stacks.get(run.stack).unwrap_or(&[]),
                    &mut resolver,
                )
            });
            if row % step == 0 {
                let style = fact.style;
                let width =
                    crate::editor::cells_with_tab_at(part.trim_end_matches('\n'), job.tab, col);
                if !part.trim().is_empty() {
                    tokens.push(MiniToken::new(
                        col,
                        width,
                        job.scheme.style_for_token(style, part).foreground.rgba8(),
                    ));
                }
                col += width;
            }
            if !fact.excluded {
                for (at, c) in part.char_indices() {
                    let byte = start + range.start + at;
                    match c {
                        '<' => angles.push(byte),
                        '>' => {
                            if let Some(at) = angles.pop() {
                                pairs.push(Pair {
                                    open: at..at + 1,
                                    close: byte..byte + 1,
                                    kind: '<',
                                });
                            }
                        }
                        '(' | '[' | '{' => stack.push((c, byte)),
                        ')' | ']' | '}' => {
                            let open = match c {
                                ')' => '(',
                                ']' => '[',
                                _ => '{',
                            };
                            if let Some((_, at)) = stack.pop_if(|s| s.0 == open) {
                                pairs.push(Pair {
                                    open: at..at + 1,
                                    close: byte..byte + 1,
                                    kind: open,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Track only open blocks, in the same scope order as the old
            // second pass. Append this group after syntax and indentation folds.
            if previous_stack != Some(run.stack) {
                previous_stack = Some(run.stack);
                blocks.retain(|scope, region| {
                    if fact.blocks.contains(scope) {
                        true
                    } else {
                        add_block_fold(text, region.clone(), &mut block_folds);
                        false
                    }
                });
            }
            let absolute = start + range.start..start + range.end;
            for &scope in &fact.blocks {
                blocks
                    .entry(scope)
                    .and_modify(|r| r.end = absolute.end)
                    .or_insert_with(|| absolute.clone());
            }
        }
        if row % step == 0 {
            minimap.push(MiniLine {
                row,
                tokens: MiniTokens::Range(first_token..tokens.len()),
                non_ascii: !line.is_ascii(),
            });
        }
    }
    let source = if facts.iter().flatten().any(|f| f.tag && !f.comment) {
        text.to_string()
    } else {
        String::new()
    };
    let symbols = job
        .symbols
        .symbols
        .iter()
        .filter(|s| s.local && !s.name.trim().is_empty())
        .map(|s| (s.name.clone(), s.range.start))
        .collect();
    let mut folds = Vec::new();
    // Tags use scope-selected markup, with quote-aware scanning of attributes.
    let mut tags: Vec<(String, Range<usize>)> = Vec::new();
    let mut at = 0;
    while let Some(relative) = source[at..].find('<') {
        let begin = at + relative;
        at = begin + 1;
        let row = text.byte_to_line(begin);
        let fact = job
            .scopes
            .scope_at(row, begin - text.line_to_byte(row))
            .and_then(|id| facts.get(id.0 as usize))
            .and_then(Option::as_ref);
        if !fact.is_some_and(|fact| !fact.comment && fact.tag) {
            continue;
        }
        let closing = source.as_bytes().get(at) == Some(&b'/');
        if closing {
            at += 1;
        }
        let name_start = at;
        while source
            .as_bytes()
            .get(at)
            .is_some_and(|c| c.is_ascii_alphanumeric() || b"-_:".contains(c))
        {
            at += 1;
        }
        if at == name_start {
            continue;
        }
        let name = source[name_start..at].to_ascii_lowercase();
        let name_end = at;
        let mut quote = None;
        for (offset, c) in source[at..].char_indices() {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else if c == '\'' || c == '"' {
                quote = Some(c);
            } else if c == '>' {
                at += offset + 1;
                break;
            }
        }
        if !source[..at].ends_with('>') {
            break;
        }
        let range = begin..at;
        if closing {
            if tags.last().is_some_and(|(n, _)| *n == name) {
                let (_, open) = tags.pop().expect("tag");
                pairs.push(Pair {
                    open,
                    close: range,
                    kind: 't',
                });
            }
        } else if !source[..at].ends_with("/>")
            && ![
                "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
                "param", "source", "track", "wbr",
            ]
            .contains(&name.as_str())
        {
            tags.push((name, range));
        }
        if !closing && !source[name_end..at - 1].trim().is_empty() {
            folds.push(Fold {
                range: name_end..at - 1,
                level: 1,
                attributes: true,
            });
        }
    }
    for pair in pairs.iter() {
        if pair.kind == '<' {
            continue;
        }
        let first = text.byte_to_line(pair.open.start);
        let last = text.byte_to_line(pair.close.start);
        if last > first + 1 {
            folds.push(Fold {
                range: text.line_to_byte(first + 1).saturating_sub(1)..text.line_to_byte(last),
                level: 1,
                attributes: false,
            });
        }
    }
    // Indentation regions supplement brace/tag languages (notably Python).
    // Build 4143: https://www.sublimetext.com/download — exclude the final
    // newline and trailing blank lines from the collapsed block.
    let mut syntax_headers: Vec<_> = folds
        .iter()
        .filter(|f| !f.attributes)
        .map(|f| f.range.start)
        .collect();
    syntax_headers.sort_unstable();
    syntax_headers.dedup();
    let mut indents: Vec<(usize, usize)> = Vec::new();
    let mut previous = None;
    // Most minified/unindented files never need guide storage. Delay allocation
    // until the first indented row; only the preceding blank run can inherit it.
    let mut guide_rows = Vec::new();
    let mut leading_blanks = 0;
    for row in 0..text.len_lines() {
        let line = text.line(row).to_string();
        if line.trim().is_empty() {
            if guide_rows.is_empty() {
                leading_blanks += 1;
            } else {
                guide_rows.push(None);
            }
            continue;
        }
        let indent = vel_syntax::indent::indentation(&line, job.tab);
        if !guide_rows.is_empty() {
            guide_rows.push(Some(indent));
        } else if indent > 0 {
            guide_rows.reserve_exact(text.len_lines());
            guide_rows.resize(row, Some(0));
            for blank in &mut guide_rows[row - leading_blanks..] {
                *blank = None;
            }
            guide_rows.push(Some(indent));
        } else {
            leading_blanks = 0;
        }
        while indents.last().is_some_and(|(level, _)| *level >= indent) {
            let (_, header) = indents.pop().expect("indent");
            if let Some((_, last)) = previous {
                add_indent_fold(text, header, last, &syntax_headers, &mut folds);
            }
        }
        if let Some((old_indent, header)) = previous
            && indent > old_indent
        {
            indents.push((old_indent, header));
        }
        previous = Some((indent, row));
    }
    if let Some((_, last)) = previous {
        for (_, header) in indents {
            add_indent_fold(text, header, last, &syntax_headers, &mut folds);
        }
    }
    for (_, range) in blocks {
        add_block_fold(text, range, &mut block_folds);
    }
    folds.append(&mut block_folds);
    folds.sort_by_key(|f| (f.range.start, std::cmp::Reverse(f.range.end), f.attributes));
    folds.dedup_by(|a, b| a.range == b.range);
    let mut ends = Vec::new();
    for fold in &mut folds {
        while ends.last().is_some_and(|end| *end <= fold.range.start) {
            ends.pop();
        }
        fold.level = ends.len() + 1;
        ends.push(fold.range.end);
    }
    pairs.finish();
    #[cfg(test)]
    let checks = std::cell::Cell::new(0);
    let cancelled = || {
        #[cfg(test)]
        if let Some(entered) = &pause_words {
            checks.set(checks.get() + 1);
            if checks.get() == 4 && entered.send(()).is_ok() {
                let deadline = std::time::Instant::now() + crate::test_timing::HANG_GUARD;
                while latest.load(Ordering::Acquire) == job.scopes.version.0
                    && std::time::Instant::now() < deadline
                {
                    std::thread::park_timeout(Duration::from_millis(1));
                }
            }
        }
        latest.load(Ordering::Acquire) != job.scopes.version.0
    };
    if !words.refresh(
        text,
        job.scopes.version,
        caret.load(Ordering::Relaxed),
        cancelled,
    ) {
        return Ok(None);
    }
    Ok(Some(Analysis {
        scheme: job.scheme.clone(),
        version: job.scopes.version,
        symbols,
        pairs,
        folds,
        guides: Arc::new(vel_render::guides::GuideIndex::new(guide_rows)),
        minimap: Arc::new(MiniMap {
            lines: minimap,
            tokens: Arc::new(tokens),
        }),
        index_symbols: job.symbols.clone(),
        words: words.clone(),
    }))
}
fn add_block_fold(text: &Text, range: Range<usize>, folds: &mut Vec<Fold>) {
    let first = text.byte_to_line(range.start);
    let last = text.byte_to_line(range.end);
    if last > first + 1 {
        folds.push(Fold {
            range: text.line_to_byte(first + 1) - 1..text.line_to_byte(last),
            level: 1,
            attributes: false,
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Indentation {
    Tabs,
    Spaces(usize),
}

#[derive(Debug)]
pub(crate) struct DetectedTabSize {
    width: usize,
    previous: Option<serde_json::Value>,
}

impl Indentation {
    pub fn apply(self, editor: &mut crate::editor::Editor) {
        use vel_config::settings::Layer;
        let settings = &mut editor.settings;
        let width = settings.layer(Layer::View).get("tab_size");
        let inferred = editor
            .detected_tab_size
            .take()
            .filter(|guess| width.and_then(serde_json::Value::as_u64) == Some(guess.width as u64));
        // https://www.sublimetext.com/docs/indentation.html#indentation-detection
        // Tabs reveal the indentation style, not the display width.
        let spaces = match self {
            Self::Tabs => {
                if let Some(guess) = inferred {
                    if let Some(previous) = guess.previous {
                        settings.set(Layer::View, "tab_size", previous);
                    } else {
                        let mut view = settings.layer(Layer::View).clone();
                        view.remove("tab_size");
                        settings
                            .replace(Layer::View, serde_json::Value::Object(view))
                            .expect("view settings");
                    }
                }
                false
            }
            Self::Spaces(size) => {
                let previous = inferred.map_or_else(|| width.cloned(), |guess| guess.previous);
                settings.set(Layer::View, "tab_size", serde_json::json!(size));
                editor.detected_tab_size = Some(DetectedTabSize {
                    width: size,
                    previous,
                });
                true
            }
        };
        settings.set(
            Layer::View,
            "translate_tabs_to_spaces",
            serde_json::json!(spaces),
        );
    }
}

pub fn detect_indentation(text: &Text) -> Option<Indentation> {
    let mut tabs = 0usize;
    let mut deltas = BTreeMap::<usize, usize>::new();
    let mut previous = 0;
    for line in text.lines().take(1000) {
        let end = line.floor_char_boundary(line.len_bytes().min(8192));
        let line = line.slice(0..end).to_string();
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('\t') {
            tabs += 1;
        }
        let n = line.bytes().take_while(|b| *b == b' ').count();
        let delta = n.abs_diff(previous);
        if (1..=8).contains(&delta) {
            *deltas.entry(delta).or_default() += 1;
        }
        previous = n;
    }
    if tabs > deltas.values().sum::<usize>() {
        Some(Indentation::Tabs)
    } else {
        deltas
            .into_iter()
            .max_by_key(|(n, count)| (*count, std::cmp::Reverse(*n)))
            .map(|(n, _)| Indentation::Spaces(n))
    }
}

pub fn syntax_path(path: Option<&Path>) -> String {
    path.unwrap_or(Path::new("untitled"))
        .to_string_lossy()
        .into_owned()
}

/// Contiguous occurrences of the caret's active scopes, from inner to outer. Uses only
/// published exact runs; never reparses a document on the input thread.
pub fn command_scope_regions(language: &Language, byte: usize, prefix: &str) -> Vec<Range<usize>> {
    let Some(snapshot) = language.scope_snapshot_at(byte) else {
        return vec![];
    };
    let Some(scopes) = snapshot.scopes_at(byte) else {
        return vec![];
    };
    let row = snapshot.text.byte_to_line(byte);
    let line_index = row - snapshot.range.start;
    let mut result = Vec::new();
    for scope in scopes
        .iter()
        .rev()
        .filter(|s| s.build_string().starts_with(prefix))
    {
        if *scope == language.root {
            result.push(0..snapshot.text.len_bytes());
            continue;
        }
        let contains = |stack| {
            snapshot
                .stacks
                .get(stack)
                .is_some_and(|active| active.contains(scope))
        };
        let mut range = byte..byte;
        // Start at the caret's run and stop at the first different scope in each
        // direction. Unrelated runs before/after this occurrence are never visited.
        'left: for (row, line) in (snapshot.range.start..row + 1)
            .zip(&snapshot.lines[..=line_index])
            .rev()
        {
            if !line.exact() {
                break;
            }
            let start = snapshot.text.line_to_byte(row);
            let local = range.start - start;
            for run in line.runs_before(local).rev() {
                if start + (run.end as usize) < range.start || !contains(run.stack) {
                    break 'left;
                }
                range.start = start + run.start as usize;
            }
        }
        'right: for (row, line) in (row..).zip(&snapshot.lines[line_index..]) {
            if !line.exact() {
                break;
            }
            let start = snapshot.text.line_to_byte(row);
            let local = range.end.saturating_sub(start);
            for run in line.runs_after(local) {
                if start + (run.start as usize) > range.end || !contains(run.stack) {
                    break 'right;
                }
                range.end = start + run.end as usize;
            }
        }
        result.push(range);
    }
    result.sort_by_key(|r| r.len());
    result.dedup();
    result
}

/// Collects only pairs touching/enclosing a point using the existing interval tree.
/// A many-caret command must not clone every unrelated pair once per caret.
fn command_enclosing_pairs(analysis: &Analysis, byte: usize) -> Vec<Pair> {
    fn visit(
        analysis: &Analysis,
        node: usize,
        range: Range<usize>,
        limit: usize,
        byte: usize,
        pairs: &mut Vec<Pair>,
    ) {
        if range.start >= limit || analysis.pairs.max_end(node) < byte {
            return;
        }
        if range.len() == 1 {
            if let Some(pair) = analysis.pairs.get(range.start) {
                pairs.push(pair);
            }
            return;
        }
        let middle = (range.start + range.end) / 2;
        visit(analysis, node * 2, range.start..middle, limit, byte, pairs);
        visit(
            analysis,
            node * 2 + 1,
            middle..range.end,
            limit,
            byte,
            pairs,
        );
    }
    let mut pairs = Vec::new();
    if analysis.pairs.leaf_count() != 0 {
        visit(
            analysis,
            1,
            0..analysis.pairs.leaf_count(),
            analysis.pairs.starts_at_or_before(byte),
            byte,
            &mut pairs,
        );
    }
    pairs
}

/// Reuses analyzed code/tag pairs. Within strings/comments it matches only inside that
/// contiguous scope, so punctuation cannot pair with a delimiter in surrounding code.
pub fn command_pairs(language: Option<&Language>, text: &Text, byte: usize) -> Vec<Pair> {
    let excluded = language.and_then(|l| {
        ["string", "comment"]
            .into_iter()
            .find_map(|prefix| command_scope_regions(l, byte, prefix).into_iter().last())
    });
    if excluded.is_none()
        && let Some(language) = language
    {
        return language
            .analysis
            .as_ref()
            .filter(|a| a.version == language.version)
            .map_or_else(Vec::new, |analysis| command_enclosing_pairs(analysis, byte));
    }
    let range = excluded.unwrap_or(0..text.len_bytes());
    let source = text.slice(range.clone()).to_string();
    let mut stack = Vec::new();
    let mut pairs = Vec::new();
    for (offset, c) in source.char_indices() {
        let at = range.start + offset;
        if matches!(c, '(' | '[' | '{') {
            stack.push((c, at));
        } else if let Some(open) = match c {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            _ => None,
        } && let Some((_, start)) = stack.pop_if(|(c, _)| *c == open)
        {
            pairs.push(Pair {
                open: start..start + 1,
                close: at..at + 1,
                kind: open,
            });
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sol_files_resolve_to_the_shipped_solidity_grammar() {
        let assets = Assets::bundled().unwrap();
        let syntax = assets
            .syntaxes
            .find_syntax_by_extension("sol")
            .expect(".sol must map to Solidity");
        assert_eq!(syntax.name, "Solidity");
        assert_eq!(
            syntax.scope,
            vel_syntax::Scope::new("source.solidity").unwrap()
        );
    }

    #[test]
    fn capped_highlight_repaints_cached_wrap_on_model_poll() {
        use crate::{editor::Editor, view::View};
        use vel_config::{json, settings::Layer};

        let mut editor = Editor::new(Text::from(format!("[{}0]", "12,".repeat(32_768))));
        editor.settings.set(Layer::View, "word_wrap", json!(true));
        editor.settings.set(
            Layer::View,
            "large_file.max_highlight_line_bytes",
            json!(32_768),
        );
        editor.sync();
        let assets = Assets::bundled().unwrap();
        let scheme = Arc::new(ColorScheme::velocity_dark());
        editor
            .attach_language(assets.clone(), "JSON", scheme.clone())
            .unwrap();
        editor.set_caret(0, false);
        editor.run("insert", &json!({"characters": "7"})).unwrap();

        // Deliver actual parser batches on a controlled mailbox. The scene must
        // not see a different publication just because rebuilding geometry took longer.
        let (tx, rx) = vel_mailbox::channel();
        editor.language.borrow_mut().as_mut().unwrap().service.rx = rx;
        let version = editor.buffer.change_id();
        let syntax = assets.syntaxes.find_syntax_by_name("JSON").unwrap();
        let mut highlighter = vel_highlight::ViewportHighlighter::new(
            editor.text.clone(),
            version,
            assets.syntaxes.clone(),
            syntax,
            scheme,
            viewport_options(&editor.settings),
        );
        let mut view = View::new(
            vel_platform::Size {
                width: 480.,
                height: 240.,
            },
            8.,
            12.,
        );
        let paint = |view: &mut View| {
            view.scene(&editor)
                .layers
                .into_iter()
                .flat_map(|layer| layer.text)
                .map(|run| (run.text, run.color))
                .collect::<Vec<_>>()
        };
        let plain = paint(&mut view);
        assert!(editor.layout.borrow().long_wrapped(0));

        let batch = highlighter
            .request_lines(version, 0..1, Duration::from_secs(1))
            .unwrap();
        assert!(!batch.complete);
        assert!(publish_highlight(
            &tx,
            Ok(HighlightPublication {
                batch,
                repairing: Some(0)
            })
        ));
        let poll = || editor.language.borrow_mut().as_mut().unwrap().poll();
        let busy = || editor.language.borrow().as_ref().unwrap().busy();
        assert!(poll());
        assert!(busy(), "plain placeholder must not make this repair idle");

        highlighter.repair_long_line().unwrap();
        let batch = highlighter
            .request_lines(version, 0..1, Duration::ZERO)
            .unwrap();
        assert!(batch.complete);
        assert!(publish_batch(&tx, Ok(batch)));
        assert_eq!(paint(&mut view), plain);
        view.clear_wrapped_rows();
        editor.layout.borrow_mut().invalidate();
        assert_eq!(
            paint(&mut view),
            plain,
            "rebuilding geometry must not drain the worker"
        );
        let revision = editor.layout.borrow().geometry_revision;
        let measured = view.wrapped_row_bytes;

        assert!(poll(), "a highlight publication must request a repaint");
        assert!(!busy());
        assert_ne!(
            paint(&mut view),
            plain,
            "the repaired prefix must paint without a reflow"
        );
        assert_eq!(editor.layout.borrow().geometry_revision, revision);
        assert_eq!(view.wrapped_row_bytes, measured);
    }

    #[test]
    fn plain_text_is_virtual_source_is_untouched_and_cache_observes_source_changes() {
        // No staging tree: the corpus is loaded in place, our Plain Text definition is an
        // in-memory virtual resource, and the public source files are never written.
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let fixture = source.path().join("Fixture.sublime-syntax");
        std::fs::write(
            &fixture,
            "name: Before\nscope: source.fixture\ncontexts: { main: [] }\n",
        )
        .unwrap();
        let load = || {
            SyntaxSet::load_cached_roots(&[source.path()], &INTERNAL_SYNTAXES[..1], cache.path())
                .unwrap()
        };
        let (loaded, _) = load();
        assert!(loaded.find_syntax_by_name("Before").is_some());
        assert!(loaded.find_syntax_by_name("Plain Text").is_some());
        assert!(
            !source.path().join("Default").exists(),
            "source tree was written to"
        );
        std::fs::write(
            &fixture,
            "name: After\nscope: source.fixture\ncontexts: { main: [] }\n",
        )
        .unwrap();
        let (loaded, status) = load();
        assert_eq!(status, vel_syntax::CacheStatus::Yaml);
        assert!(loaded.find_syntax_by_name("After").is_some());
        assert_eq!(
            std::fs::read_dir(source.path()).unwrap().count(),
            1,
            "only the fixture may exist in the source root"
        );
    }
    #[test]
    fn indentation_detection_ignores_blank_lines_and_observes_tab_stops() {
        assert_eq!(
            detect_indentation(&Text::from("a\n  b\n    c\n\n  d")),
            Some(Indentation::Spaces(2))
        );
        assert_eq!(
            detect_indentation(&Text::from("a\n\tb\n\t\tc")),
            Some(Indentation::Tabs)
        );
        assert_eq!(detect_indentation(&Text::new()), None);
    }
    #[test]
    fn shared_scopes_include_lf_without_slicing_past_body_and_drop_stale_versions() {
        let mut editor = crate::editor::Editor::new(Text::from("// 你好\nfn f() {}\n"));
        editor
            .attach_language(
                Assets::bundled().unwrap(),
                "Rust",
                Arc::new(ColorScheme::velocity_dark()),
            )
            .unwrap();
        editor
            .language
            .borrow_mut()
            .as_mut()
            .unwrap()
            .request_visible(std::iter::once(0..3).collect());
        let deadline = std::time::Instant::now() + crate::test_timing::HANG_GUARD;
        while !editor.language.borrow().as_ref().unwrap().ready() {
            editor.poll_language();
            assert!(std::time::Instant::now() < deadline);
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        {
            let language = editor.language.borrow();
            let language = language.as_ref().unwrap();
            assert!(language.selector(&editor.text, "comment", 3));
            for line in language.styled.values() {
                assert!(
                    line.spans
                        .iter()
                        .all(|s| s.range.end <= editor.text.line(line.line).len_bytes())
                );
            }
        }
        editor
            .run("insert", &vel_config::json!({"characters":"x"}))
            .unwrap();
        assert!(
            !editor
                .language
                .borrow()
                .as_ref()
                .unwrap()
                .scopes_ready_at(&editor.text, 0)
        );
    }

    #[test]
    fn analysis_survives_workers_that_finish_an_edit_before_it_returns() {
        // A UI thread descheduled right after sending an edit to the highlighter (common
        // on loaded Windows runners) let the highlighter parse it and hand the analysis
        // worker its job before `change` published the version to that worker. The
        // worker dropped the job as stale, the highlighter publishes each version once,
        // and the language never became ready (no folds, pairs, guides or words).
        let mut editor = crate::editor::Editor::new(Text::from("fn f() {}\n"));
        editor
            .attach_language(
                Assets::bundled().unwrap(),
                "Rust",
                Arc::new(ColorScheme::velocity_dark()),
            )
            .unwrap();
        let wait_ready = |editor: &mut crate::editor::Editor| {
            let deadline = std::time::Instant::now() + crate::test_timing::HANG_GUARD;
            loop {
                editor.poll_language();
                if let Some(language) = editor.language.borrow().as_ref() {
                    if language.ready() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "language never ready: {}",
                        language.readiness()
                    );
                }
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
        };
        wait_ready(&mut editor);
        ANALYSIS_RUNS_AHEAD.set(true);
        editor
            .run("insert", &vel_config::json!({"characters":"x"}))
            .unwrap();
        ANALYSIS_RUNS_AHEAD.set(false);
        let version = editor.language.borrow().as_ref().unwrap().version;
        assert_eq!(
            editor
                .language
                .borrow()
                .as_ref()
                .unwrap()
                .task
                .handled
                .load(Ordering::Acquire),
            version.0,
            "the analysis worker finished with the edit's job before `change` returned"
        );
        wait_ready(&mut editor);
        let language = editor.language.borrow();
        let analysis = language.as_ref().unwrap().analysis.as_ref().unwrap();
        assert_eq!(analysis.version, version);
    }

    #[test]
    fn folded_viewports_request_visible_lines_instead_of_the_hidden_document() {
        let source = format!("fn f() {{\n{}}}\n", "    work();\n".repeat(5000));
        let mut editor = crate::editor::Editor::new(Text::from(source.as_str()));
        editor
            .attach_language(
                Assets::bundled().unwrap(),
                "Rust",
                Arc::new(ColorScheme::velocity_dark()),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + crate::test_timing::HANG_GUARD;
        while !editor.language.borrow().as_ref().unwrap().ready() {
            editor.poll_language();
            assert!(std::time::Instant::now() < deadline);
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        editor
            .run("fold_by_level", &vel_config::json!({"level":1}))
            .unwrap();
        let mut view = crate::view::View::new(
            vel_platform::Size {
                width: 800.,
                height: 600.,
            },
            8.,
            12.,
        );
        view.scene(&editor);
        let styled_deadline = std::time::Instant::now() + crate::test_timing::HANG_GUARD;
        while !view.exact(&editor) {
            view.scene(&editor);
            assert!(std::time::Instant::now() < styled_deadline);
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        let language = editor.language.borrow();
        let ranges = &language.as_ref().unwrap().requested.as_ref().unwrap().2;
        assert_eq!(ranges.iter().map(|r| r.len()).sum::<usize>(), 3);
        assert!(ranges.iter().all(|r| r.len() <= 2));
    }
}
