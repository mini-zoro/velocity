//! Per-window project services. All cache I/O, publication and queries run off the UI thread.
pub(crate) use crate::editor::navigation::Jump;
use crate::workspace::Workspace;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use vel_buffer::{BufferId, ChangeId};
use vel_complete::CompletionEngine;
use vel_index::{IndexOptions, ProjectIndex, SymbolLocation};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FolderKey {
    path: PathBuf,
    rules: vel_search::project::Rules,
    follow_links: bool,
    assets_fingerprint: [u8; 32],
    index_workers: usize,
    index_exclude_patterns: Vec<String>,
    index_include_patterns: Vec<String>,
    index_exclude_gitignore: bool,
    index_skip_unknown_extensions: bool,
    max_file_size: u64,
    long_line_bytes: u64,
    max_highlight_line_bytes: u64,
    debounce: Duration,
    cache_dir: Option<PathBuf>,
    watch: bool,
}

#[derive(Clone, Debug)]
struct DesiredFolder {
    key: FolderKey,
    folder: vel_search::project::Folder,
    options: IndexOptions,
}

#[derive(Debug)]
struct StartJob {
    items: Vec<(u64, DesiredFolder)>,
    assets: Arc<crate::language::Assets>,
    catalog: Arc<crate::completion::Catalog>,
    catalog_ptr: usize,
}

#[derive(Debug)]
struct StartedProject {
    request_id: u64,
    project: Option<Project>,
    catalog_ptr: usize,
    messages: Vec<String>,
}

type LocalPatternsMap = HashMap<PathBuf, (Vec<String>, Vec<String>)>;
type LocalPatternsCache = (
    Option<PathBuf>,
    Vec<(PathBuf, Vec<String>, Vec<String>)>,
    LocalPatternsMap,
);

#[derive(Clone, Debug)]
pub struct Project {
    pub root: PathBuf,
    pub index: Arc<ProjectIndex>,
    pub engine: Arc<CompletionEngine>,
    key: FolderKey,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Symbols(String),
    Definition(String),
    Reference(String),
    Hover(String),
}
#[derive(Debug)]
pub struct ResultSet {
    pub query: Query,
    pub source: (u64, BufferId, ChangeId, usize),
    pub locations: Vec<SymbolLocation>,
    pub references: Vec<SymbolLocation>,
}
#[derive(Debug)]
enum Work {
    Query(
        u64,
        Query,
        (u64, BufferId, ChangeId, usize),
        Vec<Arc<ProjectIndex>>,
        Vec<OpenSymbols>,
    ),
}
#[derive(Debug)]
struct OpenSymbols {
    path: PathBuf,
    scopes: Arc<vel_highlight::ScopeSnapshot>,
    symbols: Arc<vel_highlight::SymbolList>,
}
impl OpenSymbols {
    fn lookup(&self, name: &str, reference: bool) -> impl Iterator<Item = SymbolLocation> {
        use vel_highlight::ScopeProvider;
        self.symbols
            .symbols
            .iter()
            .filter(move |symbol| {
                symbol.index_name == name
                    && if reference {
                        symbol.reference
                    } else {
                        symbol.indexed
                    }
            })
            .map(|symbol| {
                let point = self.scopes.text.byte_to_point(symbol.range.start);
                SymbolLocation {
                    file: self.path.clone(),
                    name: symbol.index_name.clone(),
                    row: point.row,
                    column: point.column,
                    range: symbol.range.clone(),
                    kind: vel_index::SymbolKind::from_scopes(
                        self.scopes
                            .scopes_at(symbol.range.start)
                            .unwrap_or_default(),
                    ),
                }
            })
    }
}
#[derive(Debug)]
enum Publication {
    Publish(
        Vec<Arc<ProjectIndex>>,
        PathBuf,
        u64,
        Arc<vel_highlight::ScopeSnapshot>,
        Arc<vel_highlight::SymbolList>,
    ),
    Words(
        Vec<Arc<CompletionEngine>>,
        u64,
        Option<Arc<vel_complete::BufferWords>>,
    ),
    Close(Vec<Arc<ProjectIndex>>, PathBuf),
    Flush(Vec<Arc<ProjectIndex>>, mpsc::Sender<Result<(), String>>),
}
#[derive(Debug, Default)]
pub struct StatusSource {
    pub indices: Vec<Arc<ProjectIndex>>,
    pub loading: bool,
    pub enabled: bool,
    pub(crate) labels: crate::ui_text::IndexLabels,
}
impl StatusSource {
    fn text(&self) -> String {
        if self.loading && self.indices.is_empty() {
            return format!("{}\n\n{}\n", self.labels.heading, self.labels.preparing);
        }
        let mut text = status_text_localized(&self.indices, &self.labels);
        if self.loading {
            text.push('\n');
            text.push_str(&self.labels.preparing);
            text.push('\n');
        }
        text
    }
}
#[derive(Debug)]
pub struct Intelligence {
    pub projects: Vec<Project>,
    pub status_source: Arc<Mutex<StatusSource>>,
    initialized: bool,
    desired_keys: Vec<FolderKey>,
    pending_loads: Vec<(u64, FolderKey)>,
    active_requests: Arc<Mutex<HashSet<u64>>>,
    next_request_id: u64,
    starter: Option<mpsc::Sender<StartJob>>,
    opened_tx: mpsc::Sender<StartedProject>,
    opened_rx: mpsc::Receiver<StartedProject>,
    catalog_ptr: Option<usize>,
    local_cache: Option<LocalPatternsCache>,
    tx: vel_mailbox::Sender<Work>,
    publisher: mpsc::SyncSender<Publication>,
    publication_errors: vel_mailbox::Receiver<String>,
    publication_stopped: Arc<AtomicBool>,
    publication_pending: bool,
    rx: vel_mailbox::Receiver<(u64, ResultSet)>,
    generation: Arc<AtomicU64>,
    published: BTreeMap<PathBuf, (BufferId, ChangeId)>,
    words: BTreeMap<u64, ChangeId>,
    revision: u64,
    pub pending: bool,
    last_status: Instant,
    pub percentage: Option<u32>,
}
impl Default for Intelligence {
    fn default() -> Self {
        let (tx, jobs) = vel_mailbox::channel();
        let (results, rx) = vel_mailbox::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let latest = generation.clone();
        std::thread::Builder::new()
            .name("velocity-project-navigation".into())
            .spawn(move || {
                while let Ok(Work::Query(id, query, source, projects, open)) = jobs.recv() {
                    if latest.load(Ordering::Acquire) != id {
                        continue;
                    }
                    let mut locations = Vec::new();
                    let mut references = Vec::new();
                    // SymbolSource.ANY, plus the current-file priority restored in build 4186:
                    // https://www.sublimetext.com/docs/api_reference.html
                    // https://www.sublimetext.com/download
                    for tab in &open {
                        if latest.load(Ordering::Relaxed) != id {
                            break;
                        }
                        match &query {
                            Query::Definition(name) => locations.extend(tab.lookup(name, false)),
                            Query::Reference(name) => locations.extend(tab.lookup(name, true)),
                            Query::Hover(name) => {
                                locations.extend(tab.lookup(name, false));
                                references.extend(tab.lookup(name, true));
                            }
                            Query::Symbols(_) => {}
                        }
                    }
                    let open_paths: BTreeSet<_> = open.iter().map(|tab| &tab.path).collect();
                    for index in projects {
                        if latest.load(Ordering::Acquire) != id {
                            break;
                        }
                        match &query {
                            Query::Symbols(term) => locations.extend(
                                index
                                    .shared_index()
                                    .read()
                                    .unwrap()
                                    .fuzzy_symbols_cancel(term, 100, || {
                                        latest.load(Ordering::Relaxed) != id
                                    })
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|m| m.location),
                            ),
                            Query::Reference(name) => locations.extend(
                                index
                                    .lookup_references(name)
                                    .into_iter()
                                    .filter(|l| !open_paths.contains(&l.file)),
                            ),
                            Query::Definition(name) => locations.extend(
                                index
                                    .lookup_definition(name)
                                    .into_iter()
                                    .filter(|l| !open_paths.contains(&l.file)),
                            ),
                            Query::Hover(name) => {
                                locations.extend(
                                    index
                                        .lookup_definition(name)
                                        .into_iter()
                                        .filter(|l| !open_paths.contains(&l.file)),
                                );
                                references.extend(
                                    index
                                        .lookup_references(name)
                                        .into_iter()
                                        .filter(|l| !open_paths.contains(&l.file)),
                                );
                            }
                        }
                    }
                    if let Query::Symbols(term) = &query {
                        let mut scorer = vel_search::fuzzy::LabelMatcher::new(term);
                        locations.sort_by_cached_key(|l| {
                            std::cmp::Reverse(scorer.score(&l.name, None).unwrap_or(i64::MIN))
                        });
                        locations.truncate(100);
                    }
                    let mut seen = BTreeSet::new();
                    locations.retain(|l| seen.insert((l.file.clone(), l.range.start, l.range.end)));
                    seen.clear();
                    references
                        .retain(|l| seen.insert((l.file.clone(), l.range.start, l.range.end)));
                    if latest.load(Ordering::Acquire) == id {
                        let _ = results.send((
                            id,
                            ResultSet {
                                query,
                                source,
                                locations,
                                references,
                            },
                        ));
                    }
                }
            })
            .expect("project navigation worker");
        let (publisher, publications) = mpsc::sync_channel(PUBLICATION_LIMIT);
        let (errors, publication_errors) = vel_mailbox::channel();
        let publication_stopped = Arc::new(AtomicBool::new(false));
        let stopped = publication_stopped.clone();
        std::thread::Builder::new()
            .name("velocity-project-publish".into())
            .spawn(move || {
                while let Ok(work) = publications.recv() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    match work {
                        Publication::Publish(indices, path, version, scopes, symbols) => {
                            for index in indices {
                                if stopped.load(Ordering::Acquire) || index.status().cancelled {
                                    continue;
                                }
                                match vel_index::analyze_scopes(&scopes, &symbols) {
                                    Ok(analysis) => index.update_buffer_analysis(
                                        &path,
                                        version,
                                        scopes.text.clone(),
                                        analysis,
                                    ),
                                    Err(error) => {
                                        let _ = errors.send(format!("index overlay: {error}"));
                                    }
                                }
                            }
                        }
                        Publication::Words(engines, id, words) => {
                            for engine in engines {
                                if let Some(words) = &words {
                                    engine.set_open_buffer(id, words.clone());
                                } else {
                                    engine.remove_open_buffer(id);
                                }
                            }
                        }
                        Publication::Close(indices, path) => {
                            for index in indices {
                                index.close_buffer(&path);
                            }
                        }
                        Publication::Flush(indices, done) => {
                            let result = indices
                                .iter()
                                .try_for_each(|index| index.flush().map_err(|e| e.to_string()));
                            let _ = done.send(result);
                        }
                    }
                }
            })
            .expect("project publication worker");
        let (opened_tx, opened_rx) = mpsc::channel();
        Self {
            projects: Vec::new(),
            status_source: Default::default(),
            initialized: false,
            desired_keys: Vec::new(),
            pending_loads: Vec::new(),
            active_requests: Arc::new(Mutex::new(HashSet::new())),
            next_request_id: 1,
            starter: None,
            opened_tx,
            opened_rx,
            catalog_ptr: None,
            local_cache: None,
            tx,
            publisher,
            publication_errors,
            publication_stopped,
            publication_pending: false,
            rx,
            generation,
            published: BTreeMap::new(),
            words: BTreeMap::new(),
            revision: 0,
            pending: false,
            last_status: Instant::now(),
            percentage: None,
        }
    }
}
const PUBLICATION_LIMIT: usize = 8;

impl Drop for Intelligence {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.tx.cancel();
        self.publication_stopped.store(true, Ordering::Release);
        self.active_requests.lock().unwrap().clear();
        self.starter.take();
        for project in &self.projects {
            project.index.cancel();
        }
        while let Ok(started) = self.opened_rx.try_recv() {
            if let Some(project) = started.project {
                project.index.cancel();
            }
        }
    }
}

impl Intelligence {
    /// On saturation, leave the old publication identity unchanged. The next
    /// poll offers the live snapshot again rather than replaying obsolete edits.
    fn offer(&mut self, publication: Publication) -> bool {
        match self.publisher.try_send(publication) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                self.publication_pending = true;
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }
    pub(crate) fn rescan(&self) {
        for project in &self.projects {
            project.index.rescan();
        }
    }

    fn is_loading(&self) -> bool {
        !self.pending_loads.is_empty()
    }

    fn ensure_starter(&mut self) -> &mpsc::Sender<StartJob> {
        self.starter.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<StartJob>();
            let active = self.active_requests.clone();
            let opened = self.opened_tx.clone();
            std::thread::Builder::new()
                .name("velocity-project-start".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        for (request_id, item) in job.items {
                            if !active.lock().unwrap().contains(&request_id) {
                                let _ = opened.send(StartedProject {
                                    request_id,
                                    project: None,
                                    catalog_ptr: job.catalog_ptr,
                                    messages: Vec::new(),
                                });
                                continue;
                            }
                            let mut messages = Vec::new();
                            let root = item.folder.path.clone();
                            let project = match open_index(
                                item.folder,
                                &job.assets,
                                item.options,
                                &mut messages,
                            ) {
                                Ok(index) => {
                                    if !active.lock().unwrap().contains(&request_id) {
                                        index.cancel();
                                        let _ = opened.send(StartedProject {
                                            request_id,
                                            project: None,
                                            catalog_ptr: job.catalog_ptr,
                                            messages: Vec::new(),
                                        });
                                        continue;
                                    }
                                    let index = Arc::new(index);
                                    let engine = job
                                        .catalog
                                        .engine_for(Some(index.shared_index()), &mut messages);
                                    Some(Project {
                                        root,
                                        index,
                                        engine,
                                        key: item.key,
                                    })
                                }
                                Err(error) => {
                                    messages.push(error);
                                    None
                                }
                            };
                            let _ = opened.send(StartedProject {
                                request_id,
                                project,
                                catalog_ptr: job.catalog_ptr,
                                messages,
                            });
                        }
                    }
                })
                .expect("project starter worker");
            tx
        })
    }

    fn resolve_local_patterns(&mut self, workspace: &Workspace) -> &LocalPatternsMap {
        let project_base = workspace
            .project_path()
            .and_then(Path::parent)
            .map(Path::to_owned);
        let raw: Vec<_> = workspace
            .project_model
            .folders
            .iter()
            .filter_map(|folder| {
                let includes = value_patterns(folder.extra.get("index_include_patterns"));
                let excludes = value_patterns(folder.extra.get("index_exclude_patterns"));
                if includes.is_empty() && excludes.is_empty() {
                    return None;
                }
                let path = project_base
                    .as_ref()
                    .map_or_else(|| folder.path.clone(), |base| base.join(&folder.path));
                Some((path, includes, excludes))
            })
            .collect();
        let needs_rebuild = self
            .local_cache
            .as_ref()
            .is_none_or(|(cached_base, cached_raw, _)| {
                *cached_base != project_base || *cached_raw != raw
            });
        if needs_rebuild {
            let mut resolved = HashMap::new();
            for (path, includes, excludes) in &raw {
                if let Ok(abs) = crate::workspace::absolute_folder(path) {
                    resolved.insert(abs, (includes.clone(), excludes.clone()));
                }
                if let Ok(canon) = path.canonicalize() {
                    resolved.insert(canon, (includes.clone(), excludes.clone()));
                }
            }
            self.local_cache = Some((project_base, raw, resolved));
        }
        &self.local_cache.as_ref().unwrap().2
    }

    fn desired_folders(&mut self, workspace: &Workspace) -> Vec<DesiredFolder> {
        let settings = &workspace.settings;
        if !settings.bool("index_files", true) || workspace.folders.is_empty() {
            return Vec::new();
        }
        let assets_fingerprint = workspace.assets.semantic_fingerprint();
        let base_options = IndexOptions {
            cache_dir: if cfg!(test) {
                workspace.data_path().map(|p| p.join("Cache/Index"))
            } else {
                std::env::var_os("VELOCITY_CACHE_DIR").map(PathBuf::from)
            },
            ..index_options(settings)
        };
        let local = self.resolve_local_patterns(workspace);
        let mut seen = Vec::<FolderKey>::new();
        let mut desired = Vec::with_capacity(workspace.folders.len());
        for folder in &workspace.folders {
            let mut options = base_options.clone();
            // https://www.sublimetext.com/docs/projects.html#folders-key
            // Per-folder index arrays extend, not replace, global arrays.
            if let Some((includes, excludes)) = local.get(&folder.path) {
                options
                    .index_include_patterns
                    .extend(includes.iter().cloned());
                options
                    .index_exclude_patterns
                    .extend(excludes.iter().cloned());
            }
            let key = FolderKey {
                path: folder.path.clone(),
                rules: folder.rules.clone(),
                follow_links: folder.follow_links,
                assets_fingerprint,
                index_workers: options.index_workers,
                index_exclude_patterns: options.index_exclude_patterns.clone(),
                index_include_patterns: options.index_include_patterns.clone(),
                index_exclude_gitignore: options.index_exclude_gitignore,
                index_skip_unknown_extensions: options.index_skip_unknown_extensions,
                max_file_size: options.max_file_size,
                long_line_bytes: options.long_line_bytes,
                max_highlight_line_bytes: options.max_highlight_line_bytes,
                debounce: options.debounce,
                cache_dir: options.cache_dir.clone(),
                watch: options.watch,
            };
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            desired.push(DesiredFolder {
                key,
                folder: folder.clone(),
                options,
            });
        }
        desired
    }

    pub fn poll(&mut self, workspace: &mut Workspace) -> bool {
        let mut changed = !std::mem::replace(&mut self.initialized, true);
        if let Ok(error) = self.publication_errors.try_recv() {
            workspace.messages.push(error);
            changed = true;
        }
        self.publication_pending = false;

        let catalog_ptr = Arc::as_ptr(&workspace.catalog) as usize;
        let mut attached_any = false;
        while let Ok(started) = self.opened_rx.try_recv() {
            let still_active = self
                .active_requests
                .lock()
                .unwrap()
                .remove(&started.request_id);
            self.pending_loads
                .retain(|(id, _)| *id != started.request_id);
            if !still_active {
                if let Some(project) = started.project {
                    project.index.cancel();
                }
                continue;
            }
            workspace.messages.extend(started.messages);
            changed = true;
            if let Some(mut project) = started.project {
                if !self.desired_keys.contains(&project.key)
                    || self
                        .projects
                        .iter()
                        .any(|existing| existing.key == project.key)
                {
                    project.index.cancel();
                    continue;
                }
                if started.catalog_ptr != catalog_ptr {
                    project.engine = workspace
                        .catalog
                        .engine_for(Some(project.index.shared_index()), &mut workspace.messages);
                }
                // Ready analysis can arrive before the new service attaches. Republish
                // open buffers under this folder without disturbing unrelated folders.
                self.published
                    .retain(|path, _| !path.starts_with(&project.root));
                self.words.clear();
                self.projects.push(project);
                attached_any = true;
            }
        }

        // View-local changes, resource_revision bumps and identical Arc replacements do
        // not restart indexing. Only semantic folder, grammar/metadata and index-option
        // changes affect the corresponding folder's ProjectIndex.
        let desired = self.desired_folders(workspace);
        let desired_keys: Vec<_> = desired.iter().map(|d| d.key.clone()).collect();
        let keys_changed = self.desired_keys != desired_keys;
        let mut reset_tab_engines = false;

        if keys_changed {
            if !self.desired_keys.is_empty() && self.pending {
                self.generation.fetch_add(1, Ordering::AcqRel);
                self.pending = false;
            }
            self.desired_keys = desired_keys;
            changed = true;
        }

        let mut removed_any = false;
        self.projects.retain(|project| {
            let keep = self.desired_keys.contains(&project.key);
            if !keep {
                project.index.cancel();
                removed_any = true;
            }
            keep
        });
        if removed_any {
            reset_tab_engines = true;
            changed = true;
            self.published.retain(|path, _| {
                self.projects
                    .iter()
                    .any(|project| path.starts_with(&project.root))
            });
            if self.projects.is_empty() {
                self.words.clear();
            }
        }

        {
            let mut active = self.active_requests.lock().unwrap();
            self.pending_loads.retain(|(id, key)| {
                let keep = self.desired_keys.contains(key);
                if !keep {
                    active.remove(id);
                    changed = true;
                }
                keep
            });
        }

        if self.catalog_ptr != Some(catalog_ptr) {
            self.catalog_ptr = Some(catalog_ptr);
            if !self.projects.is_empty() {
                for project in &mut self.projects {
                    project.engine = workspace
                        .catalog
                        .engine_for(Some(project.index.shared_index()), &mut workspace.messages);
                }
                changed = true;
            }
            self.words.clear();
            reset_tab_engines = true;
        }

        if attached_any || keys_changed {
            let order_before: Vec<_> = self.projects.iter().map(|p| p.root.clone()).collect();
            self.projects.sort_by_key(|project| {
                self.desired_keys
                    .iter()
                    .position(|key| *key == project.key)
                    .unwrap_or(usize::MAX)
            });
            if self
                .projects
                .iter()
                .map(|p| &p.root)
                .ne(order_before.iter())
            {
                reset_tab_engines = true;
                changed = true;
            }
        }

        let mut to_start = Vec::new();
        for item in desired {
            let already_have = self.projects.iter().any(|p| p.key == item.key)
                || self.pending_loads.iter().any(|(_, key)| *key == item.key);
            if !already_have {
                let id = self.next_request_id;
                self.next_request_id += 1;
                self.active_requests.lock().unwrap().insert(id);
                self.pending_loads.push((id, item.key.clone()));
                to_start.push((id, item));
            }
        }
        if !to_start.is_empty() {
            let job = StartJob {
                items: to_start,
                assets: workspace.assets.clone(),
                catalog: workspace.catalog.clone(),
                catalog_ptr,
            };
            let _ = self.ensure_starter().send(job);
            changed = true;
        }

        if reset_tab_engines {
            // Release stale engine references on lazy/binary/non-indexed tabs as well,
            // so a removed folder's shared index can be freed immediately.
            for tab in &mut workspace.tabs {
                tab.editor
                    .completion
                    .set_engine(workspace.catalog.engine.clone());
            }
        }

        let mut live = BTreeSet::new();
        let engines: Vec<_> = std::iter::once(workspace.catalog.engine.clone())
            .chain(self.projects.iter().map(|p| p.engine.clone()))
            .collect();
        for tab in &mut workspace.tabs {
            if tab.goto_preview
                || tab.lazy.is_some()
                || !tab.editor.features.indexing
                || tab.editor.binary.is_some()
                || tab.loading.is_some()
            {
                continue;
            }
            let engine = self
                .projects
                .iter()
                .find(|p| tab.path.as_ref().is_some_and(|f| f.starts_with(&p.root)))
                .or_else(|| self.projects.first())
                .map_or(&workspace.catalog.engine, |p| &p.engine)
                .clone();
            tab.editor.completion.set_engine(engine);
            let language = tab.editor.language.borrow();
            let Some(language) = language.as_ref() else {
                continue;
            };
            let Some(analysis) = language
                .analysis
                .as_ref()
                .filter(|a| a.version == language.version)
            else {
                continue;
            };
            let Some(scopes) = language
                .scopes
                .as_ref()
                .filter(|s| s.version == analysis.version)
            else {
                continue;
            };
            if !tab.editor.shared_shadow && analysis.version != tab.editor.buffer.change_id() {
                continue;
            }
            // IME previews and clone placeholders are view data. Publish the exact committed
            // rope that produced these scopes, symbols and words.
            let snapshot = scopes.clone();
            let id = tab.shared_view.0;
            if self.words.get(&id) != Some(&analysis.version)
                && self.offer(Publication::Words(
                    engines.clone(),
                    id,
                    Some(analysis.words.clone()),
                ))
            {
                self.words.insert(id, analysis.version);
            }
            if let Some(path) = &tab.path {
                live.insert(path.clone());
                let identity = (tab.document, analysis.version);
                if self.published.get(path) != Some(&identity) {
                    let indices: Vec<_> = self
                        .projects
                        .iter()
                        .filter(|project| path.starts_with(&project.root))
                        .map(|project| project.index.clone())
                        .collect();
                    let revision = self.revision + 1;
                    if indices.is_empty()
                        || self.offer(Publication::Publish(
                            indices,
                            path.clone(),
                            revision,
                            snapshot,
                            analysis.index_symbols.clone(),
                        ))
                    {
                        self.published.insert(path.clone(), identity);
                        self.revision = revision;
                    }
                }
            }
        }
        // A pending edit retains its overlay until replacement analysis is available.
        live.extend(
            workspace
                .tabs
                .iter()
                .filter(|t| !t.goto_preview)
                .filter_map(|t| t.path.clone()),
        );
        for path in self
            .published
            .keys()
            .filter(|p| !live.contains(*p))
            .cloned()
            .collect::<Vec<_>>()
        {
            let indices = self
                .projects
                .iter()
                .map(|project| project.index.clone())
                .collect();
            if self.offer(Publication::Close(indices, path.clone())) {
                self.published.remove(&path);
            }
        }
        for id in self
            .words
            .keys()
            .filter(|id| !workspace.tabs.iter().any(|t| t.shared_view.0 == **id))
            .copied()
            .collect::<Vec<_>>()
        {
            if self.offer(Publication::Words(engines.clone(), id, None)) {
                self.words.remove(&id);
            }
        }
        if self.last_status.elapsed() >= Duration::from_millis(100) || changed {
            let before = self.percentage;
            let pending_count = self.pending_loads.len();
            self.percentage = if pending_count > 0 && self.projects.is_empty() {
                Some(0)
            } else {
                let states: Vec<_> = self.projects.iter().map(|p| p.index.status()).collect();
                (pending_count > 0 || states.iter().any(|s| s.active)).then(|| {
                    let denom = (states.len() + pending_count).max(1) as f32;
                    (states.iter().map(|s| s.fraction()).sum::<f32>() / denom * 100.) as u32
                })
            };
            changed |= before != self.percentage;
            self.last_status = Instant::now();
        }
        if changed {
            let mut status = self.status_source.lock().unwrap();
            status.indices = self.projects.iter().map(|p| p.index.clone()).collect();
            status.loading = self.is_loading();
            status.enabled = workspace.settings.bool("index_files", true);
        }
        changed
    }
    /// Benchmark/setup barrier; never called by an interactive event handler.
    pub fn flush_publications(&self) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.publisher
            .send(Publication::Flush(
                self.projects.iter().map(|p| p.index.clone()).collect(),
                tx,
            ))
            .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(60))
            .map_err(|e| e.to_string())?
    }
    #[cfg(test)]
    pub(crate) fn defer_project_attachment(&mut self) -> impl FnOnce() + use<> {
        let projects = std::mem::take(&mut self.projects);
        let catalog_ptr = self.catalog_ptr.unwrap_or_default();
        let mut deferred = Vec::with_capacity(projects.len());
        {
            let mut active = self.active_requests.lock().unwrap();
            for project in projects {
                let id = self.next_request_id;
                self.next_request_id += 1;
                active.insert(id);
                self.pending_loads.push((id, project.key.clone()));
                deferred.push((id, project));
            }
        }
        let tx = self.opened_tx.clone();
        move || {
            for (request_id, project) in deferred {
                tx.send(StartedProject {
                    request_id,
                    project: Some(project),
                    catalog_ptr,
                    messages: Vec::new(),
                })
                .unwrap();
            }
        }
    }
    pub fn busy(&self) -> bool {
        self.is_loading() || self.pending || self.publication_pending || self.percentage.is_some()
    }
    pub fn symbol_source(&self) -> Vec<(PathBuf, usize, usize, usize)> {
        self.projects
            .iter()
            .map(|project| {
                let status = project.index.status();
                (
                    project.root.clone(),
                    status.indexed_files,
                    status.skipped_files,
                    status.cached_files,
                )
            })
            .collect()
    }
    pub fn query(&mut self, query: Query, workspace: &Workspace) {
        self.query_at(query, workspace, workspace.editor().caret);
    }
    pub fn cancel_query(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pending = false;
    }
    pub fn query_at(&mut self, query: Query, workspace: &Workspace, point: usize) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let e = workspace.editor();
        let open = if matches!(query, Query::Symbols(_)) {
            Vec::new()
        } else {
            let tabs = &workspace.tabs;
            std::iter::once(&tabs[workspace.active])
                .chain(
                    tabs.iter()
                        .enumerate()
                        .filter(|(index, _)| *index != workspace.active)
                        .map(|(_, tab)| tab),
                )
                .filter_map(|tab| {
                    if tab.editor.shared_shadow {
                        return None;
                    }
                    let lang = tab.editor.language.borrow();
                    let language = lang.as_ref()?;
                    let version = tab.editor.buffer.change_id();
                    let analysis = language
                        .analysis
                        .as_ref()
                        .filter(|analysis| analysis.version == version)?;
                    let scopes = language
                        .scopes
                        .as_ref()
                        .filter(|scopes| scopes.version == version)?;
                    let symbols = &analysis.index_symbols;
                    // A partial analysis must not suppress a valid on-disk result.
                    if !symbols.complete {
                        return None;
                    }
                    Some(OpenSymbols {
                        path: tab
                            .path
                            .clone()
                            .unwrap_or_else(|| PathBuf::from(format!("untitled:{}", tab.sheet))),
                        scopes: scopes.clone(),
                        symbols: symbols.clone(),
                    })
                })
                .collect()
        };
        let _ = self.tx.send(Work::Query(
            generation,
            query,
            (
                workspace.tabs[workspace.active].sheet,
                e.buffer.id(),
                e.buffer.change_id(),
                point,
            ),
            self.projects.iter().map(|p| p.index.clone()).collect(),
            open,
        ));
        self.pending = true;
    }
    pub fn result(&mut self) -> Option<ResultSet> {
        let result = self
            .rx
            .try_recv()
            .ok()
            .filter(|(id, _)| *id == self.generation.load(Ordering::Acquire))
            .map(|(_, r)| r);
        if result.is_some() {
            self.pending = false;
        }
        result
    }
}
pub(crate) fn index_options(settings: &vel_config::settings::Settings) -> IndexOptions {
    let large = crate::large::rules(settings);
    IndexOptions {
        index_workers: settings.usize("index_workers", 0),
        index_exclude_patterns: value_patterns(settings.get("index_exclude_patterns")),
        index_include_patterns: value_patterns(settings.get("index_include_patterns")),
        index_exclude_gitignore: settings.bool("index_exclude_gitignore", true),
        index_skip_unknown_extensions: settings.bool("index_skip_unknown_extensions", true),
        max_file_size: settings.usize("index_max_file_size", 2 * 1024 * 1024) as u64,
        long_line_bytes: large.long_line_bytes,
        max_highlight_line_bytes: large.max_highlight_line_bytes,
        ..IndexOptions::default()
    }
}

fn value_patterns(value: Option<&vel_config::Value>) -> Vec<String> {
    value
        .and_then(vel_config::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(vel_config::Value::as_str)
        .map(str::to_owned)
        .collect()
}
fn open_index(
    folder: vel_search::project::Folder,
    assets: &crate::language::Assets,
    options: IndexOptions,
    messages: &mut Vec<String>,
) -> Result<ProjectIndex, String> {
    if cfg!(test) && options.cache_dir.is_none() {
        return ProjectIndex::open_folder_temporary(
            folder,
            assets.syntaxes.clone(),
            assets.metadata.clone(),
            options,
        )
        .map_err(|e| e.to_string());
    }
    match ProjectIndex::open_folder(
        folder.clone(),
        assets.syntaxes.clone(),
        assets.metadata.clone(),
        options.clone(),
    ) {
        Ok(index) => Ok(index),
        Err(error) => {
            messages.push(format!(
                "Index cache unavailable ({error}); using temporary cache"
            ));
            ProjectIndex::open_folder_temporary(
                folder,
                assets.syntaxes.clone(),
                assets.metadata.clone(),
                options,
            )
            .map_err(|e| e.to_string())
        }
    }
}
pub fn word(editor: &crate::editor::Editor, point: usize) -> String {
    let text = &editor.text;
    let point = text.floor_char_boundary(point.min(text.len_bytes()));
    let row = text.byte_to_line(point);
    if text.line_len_bytes(row) > 8192 {
        return String::new();
    }
    let start = text.line_to_byte(row);
    let line = text.line(row).to_string();
    let col = point - start;
    let begin = line[..col]
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
        .map_or(0, |(at, c)| at + c.len_utf8());
    let end = line[col..]
        .char_indices()
        .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
        .map_or(line.len(), |(at, _)| col + at);
    line[begin..end].into()
}
pub fn capture(workspace: &Workspace) -> Jump {
    let t = &workspace.tabs[workspace.active];
    Jump {
        sheet: t.sheet,
        buffer: t.editor.buffer.id(),
        version: t.editor.buffer.change_id(),
        selection: t.editor.buffer.view(t.editor.id).sel().clone(),
        caret_count: t.editor.buffer.view(t.editor.id).sel().len(),
        scroll: t.scroll,
        path: t.path.clone().map(Arc::new),
        position: crate::editor::navigation::position(&t.editor.text, t.editor.caret),
    }
}
pub(crate) fn restore(workspace: &mut Workspace, jump: &Jump) -> bool {
    let index = workspace
        .tabs
        .iter()
        .position(|t| t.sheet == jump.sheet)
        .or_else(|| {
            jump.path.as_deref().and_then(|path| {
                workspace
                    .tabs
                    .iter()
                    .position(|t| t.path.as_ref() == Some(path))
            })
        });
    let index = if let Some(index) = index {
        index
    } else {
        let Some(path) = jump.path.as_deref() else {
            return false;
        };
        if !path.is_file() {
            workspace.jump_history.borrow_mut().notice =
                Some(format!("{} no longer exists", path.display()));
            return false;
        }
        if workspace
            .open(crate::cli::FileLocation {
                path: path.clone(),
                line: jump.position.row + 1,
                column: jump.position.column + 1,
            })
            .is_err()
        {
            return false;
        }
        workspace.active
    };
    if workspace.prepare_sheet(index).is_err() {
        return false;
    }
    if workspace.tabs[index].loading.is_some() {
        workspace.select(index);
        workspace.jump_history.borrow_mut().pending_restore = Some(workspace.tabs[index].sheet);
        return true;
    }
    let editor = &workspace.tabs[index].editor;
    let mut selection = if editor.buffer.id() == jump.buffer {
        if let Some(changes) = editor.buffer.retained_changes_since(jump.version) {
            let changes: Vec<_> = changes.collect();
            jump.selection.map(|mut region| {
                for (_, map) in &changes {
                    region = vel_buffer::Region::new(
                        map.transform_point(region.a, vel_buffer::Bias::Right),
                        map.transform_point(region.b, vel_buffer::Bias::Right),
                    );
                }
                region
            })
        } else {
            vel_buffer::Selection::from_regions([vel_buffer::Region::caret(
                crate::editor::navigation::position_byte(editor.buffer.text(), jump.position),
            )])
        }
    } else {
        // Closed/reloaded documents retain a path and a clipped line/column, never stale bytes.
        vel_buffer::Selection::from_regions([vel_buffer::Region::caret(
            crate::editor::navigation::position_byte(editor.buffer.text(), jump.position),
        )])
    };
    let text = editor.buffer.text();
    selection = selection.map(|r| {
        vel_buffer::Region::new(
            text.floor_char_boundary(r.a.min(text.len_bytes())),
            text.floor_char_boundary(r.b.min(text.len_bytes())),
        )
    });
    workspace.select(index);
    workspace.editor_mut().set_selection(selection);
    workspace.tabs[index].scroll = jump.scroll;
    true
}

fn jump(
    workspace: &mut Workspace,
    location: &SymbolLocation,
    preview_group: Option<usize>,
) -> Result<(), String> {
    if let Some(id) = location
        .file
        .to_str()
        .and_then(|p| p.strip_prefix("untitled:"))
        .and_then(|id| id.parse().ok())
    {
        let index = workspace
            .sheet_index(id)
            .ok_or("definition tab was closed")?;
        workspace.select(index);
        select_symbol(workspace, location);
        return Ok(());
    }
    let target = crate::cli::FileLocation {
        path: location.file.clone(),
        line: location.row + 1,
        column: 1,
    };
    if let Some(group) = preview_group {
        workspace.preview_goto(target, group)?;
    } else {
        workspace.open(target)?;
    }
    select_symbol(workspace, location);
    Ok(())
}
fn select_symbol(workspace: &mut Workspace, location: &SymbolLocation) {
    let text = &workspace.editor().text;
    let row = location.row.min(text.len_lines() - 1);
    let at = text.floor_char_boundary(
        text.line_to_byte(row) + location.column.min(text.line(row).len_bytes()),
    );
    workspace.editor_mut().set_caret(at, false);
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenOptions {
    pub side_by_side: bool,
    pub clear_to_right: bool,
    pub origin: u64,
    pub reference: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocationOpen {
    Jump,
    AcceptPreview,
    PreviewSplitReference,
}
pub(crate) fn preview_location(
    workspace: &mut Workspace,
    location: &SymbolLocation,
    group: usize,
    options: OpenOptions,
) -> Result<(), String> {
    // Goto Reference's explicit split mode can preview an already-open view
    // beside the source (including another view of the source document).
    if options.reference
        && options.side_by_side
        && location.file.is_absolute()
        && workspace.workbench.group_of(options.origin).is_some()
        && workspace
            .tabs
            .iter()
            .any(|tab| !tab.goto_preview && tab.path.as_ref() == Some(&location.file))
    {
        return open_location(
            workspace,
            location,
            options,
            LocationOpen::PreviewSplitReference,
        );
    }
    jump(workspace, location, Some(group))
}

pub(crate) fn accept_location_preview(
    workspace: &mut Workspace,
    location: &SymbolLocation,
    options: OpenOptions,
) -> Result<(), String> {
    workspace.commit_goto_preview();
    open_location(workspace, location, options, LocationOpen::AcceptPreview)
}

pub(crate) fn jump_with_options(
    workspace: &mut Workspace,
    location: &SymbolLocation,
    options: OpenOptions,
) -> Result<(), String> {
    open_location(workspace, location, options, LocationOpen::Jump)
}
fn open_location(
    workspace: &mut Workspace,
    location: &SymbolLocation,
    options: OpenOptions,
    mode: LocationOpen,
) -> Result<(), String> {
    let _history = crate::editor::navigation::Guard::suppress(&workspace.jump_history);
    let positioned = mode == LocationOpen::AcceptPreview;
    let reference_preview = mode == LocationOpen::PreviewSplitReference;
    let source = workspace.sheet_index(options.origin);
    let group = source.and_then(|i| workspace.workbench.group_of(workspace.tabs[i].sheet));
    let Some(group) = group.filter(|_| options.side_by_side && location.file.is_absolute()) else {
        return if positioned {
            Ok(())
        } else {
            jump(workspace, location, None)
        };
    };
    let source = source.expect("source group");
    let source_sheet = workspace.tabs[source].sheet;
    workspace.prepare_sheet(source)?;
    let source_tab = &workspace.tabs[source];
    let source_jump = Jump {
        sheet: source_sheet,
        buffer: source_tab.editor.buffer.id(),
        version: source_tab.editor.buffer.change_id(),
        selection: source_tab
            .editor
            .buffer
            .view(source_tab.editor.id)
            .sel()
            .clone(),
        caret_count: source_tab
            .editor
            .buffer
            .view(source_tab.editor.id)
            .sel()
            .len(),
        scroll: source_tab.scroll,
        path: source_tab.path.clone().map(Arc::new),
        position: crate::editor::navigation::position(
            &source_tab.editor.text,
            source_tab.editor.caret,
        ),
    };
    let previous_groups = workspace.workbench.groups.clone();
    let mut selected = workspace.workbench.groups[group].selected.clone();
    if options.clear_to_right {
        // CLEAR_TO_RIGHT unselects sheets after the source, not groups and not files:
        // https://www.sublimetext.com/docs/api_reference.html#sublime.OpenFlags.CLEAR_TO_RIGHT
        let sheets = &workspace.workbench.groups[group].sheets;
        let source_at = sheets
            .iter()
            .position(|&sheet| sheet == source_sheet)
            .unwrap_or(0);
        selected.retain(|sheet| sheets[..=source_at].contains(sheet));
    }
    selected.insert(source_sheet);
    if !reference_preview {
        workspace.make_permanent(source);
    }
    workspace.workbench.active = group;
    let existing = workspace.tabs.iter().position(|tab| {
        tab.sheet != source_sheet
            && tab.path.as_deref() == Some(location.file.as_path())
            && workspace.workbench.group_of(tab.sheet) == Some(group)
    });
    if let Some(index) = existing {
        // Use an existing view alongside the source, including a clone of it.
        if !positioned || workspace.active != index {
            workspace.select(index);
            select_symbol(workspace, location);
        }
        if !reference_preview {
            workspace.make_permanent(index);
        }
    } else if !positioned {
        jump(workspace, location, reference_preview.then_some(group))?;
    }
    let target = workspace.tabs[workspace.active].sheet;
    if target == source_sheet || workspace.workbench.group_of(target) != Some(group) {
        // Existing views elsewhere stay in their group. The existing clone primitive
        // shares the buffer without moving or replacing the user's original view.
        workspace.clone_file()?;
        if workspace.workbench.active != group {
            workspace.workbench.move_selected(group)?;
        }
        workspace.tabs[workspace.active].transient = reference_preview;
        let clone_sheet = workspace.tabs[workspace.active].sheet;
        if target == source_sheet {
            restore(workspace, &source_jump);
            if let Some(index) = workspace.sheet_index(clone_sheet) {
                workspace.select(index);
            }
        }
        for (i, previous) in previous_groups
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != group)
        {
            let current = &mut workspace.workbench.groups[i];
            current.selected.clone_from(&previous.selected);
            current.focused = previous.focused;
            current.anchor = previous.anchor;
        }
    }
    let target = workspace.tabs[workspace.active].sheet;
    let g = &mut workspace.workbench.groups[group];
    g.sheets.retain(|&sheet| sheet != target);
    let after = g
        .sheets
        .iter()
        .position(|&sheet| sheet == source_sheet)
        .map_or(g.sheets.len(), |i| i + 1);
    g.sheets.insert(after, target);
    g.selected = selected
        .into_iter()
        .filter(|s| g.sheets.contains(s))
        .collect();
    g.selected.insert(target);
    g.focused = Some(target);
    g.anchor = Some(target);
    workspace.workbench.active = group;
    workspace.observe_navigation();
    Ok(())
}
#[cfg(test)]
pub fn status_text(indices: &[Arc<ProjectIndex>]) -> String {
    status_text_localized(indices, &crate::ui_text::IndexLabels::default())
}

pub fn status_text_localized(
    indices: &[Arc<ProjectIndex>],
    labels: &crate::ui_text::IndexLabels,
) -> String {
    let mut output = format!("{}\n\n", labels.heading);
    if indices.is_empty() {
        output.push_str(&labels.inactive);
        output.push('\n');
    }
    for index in indices {
        let status = index.status();
        output.push_str(&vel_i18n::format_named(
            &labels.progress,
            &[
                ("percent", ((status.fraction() * 100.) as u32).to_string()),
                ("files", status.indexed_files.to_string()),
                ("cached", status.cached_files.to_string()),
                ("pending", status.pending_files.to_string()),
                ("skipped", status.skipped_files.to_string()),
            ],
        ));
        output.push('\n');
        if status.skipped_symbols_minified != 0 {
            output.push_str(&vel_i18n::format_named(
                &labels.minified,
                &[("files", status.skipped_symbols_minified.to_string())],
            ));
            output.push('\n');
        }
        for line in &status.logs {
            output.push_str(line);
            output.push('\n');
        }
    }
    output
}

#[cfg(any(target_os = "macos", windows, all(target_os = "linux", not(test))))]
#[derive(Debug)]
pub struct StatusWindow {
    source: Arc<Mutex<StatusSource>>,
    owner: vel_platform::WindowHandle,
    renderer: Option<vel_render::Renderer>,
    fonts: Option<vel_render::font::Fonts>,
    scroll: f64,
}
#[cfg(any(target_os = "macos", windows, all(target_os = "linux", not(test))))]
impl StatusWindow {
    pub fn new(source: Arc<Mutex<StatusSource>>, owner: vel_platform::WindowHandle) -> Self {
        Self {
            source,
            owner,
            renderer: None,
            fonts: None,
            scroll: 0.,
        }
    }
    fn toggle(&self, w: &vel_platform::WindowHandle) {
        self.owner.dispatch_named_command("toggle_indexing", "{}");
        w.request_frame();
    }
}
#[cfg(any(target_os = "macos", windows, all(target_os = "linux", not(test))))]
impl vel_platform::AppHandler for StatusWindow {
    fn on_start(&mut self, w: &vel_platform::WindowHandle) -> Result<(), String> {
        self.fonts = Some(vel_render::font::Fonts::load()?);
        let cache = std::env::temp_dir().join("velocity-index-status-renderer");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let renderer = vel_render::Renderer::new(w.clone(), false, &cache, |_| {})?;
        #[cfg(windows)]
        let renderer = {
            let hwnd = w.hwnd().ok_or("native HWND missing for index status")?;
            let size = w.content_size();
            let scale = w.scale_factor();
            // SAFETY: the handler and its renderer are dropped before this HWND.
            unsafe {
                vel_render::Renderer::from_hwnd(
                    hwnd.as_ptr(),
                    (size.width * scale).round() as u32,
                    (size.height * scale).round() as u32,
                    false,
                    &cache,
                    |_| {},
                    |_| Ok(()),
                )?
            }
        };
        self.renderer = Some(renderer);
        Ok(())
    }
    fn on_scroll(&mut self, w: &vel_platform::WindowHandle, event: vel_platform::ScrollEvent) {
        let lines = self.source.lock().unwrap().text().lines().count() as f64;
        let maximum = (lines - (w.content_size().height - 32.) / 20.).max(0.);
        self.scroll = (self.scroll - event.delta_y / 20.).clamp(0., maximum);
        w.request_frame();
    }
    fn on_key(&mut self, w: &vel_platform::WindowHandle, event: vel_platform::KeyEvent) -> bool {
        if event.state == vel_platform::KeyState::Down
            && event.characters == " "
            && !event.repeat
            && !event.modifiers.command()
            && !event.modifiers.option()
            && !event.modifiers.control()
        {
            self.toggle(w);
            return true;
        }
        false
    }
    fn on_mouse(&mut self, w: &vel_platform::WindowHandle, event: vel_platform::MouseEvent) {
        if event.kind == vel_platform::MouseKind::Down
            && event.button == 0
            && (8. ..32.).contains(&event.position.y)
            && (8. ..300.).contains(&event.position.x)
        {
            self.toggle(w);
        }
    }
    fn on_resize(&mut self, _: &vel_platform::WindowHandle, size: vel_platform::Size, scale: f64) {
        if let Some(renderer) = &mut self.renderer {
            renderer.resize((size.width * scale) as u32, (size.height * scale) as u32);
        }
    }
    fn on_frame(&mut self, ctx: &mut vel_platform::FrameContext<'_>) -> Result<(), String> {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(fonts) = &mut self.fonts {
            fonts.poll_fallbacks();
        }
        let size = ctx.window.content_size();
        let clip = vel_platform::Rect {
            x: 0.,
            y: 0.,
            width: size.width,
            height: size.height,
        };
        let mut layer = vel_render::scene::Layer::default();
        let (status_text, toggle) = {
            let source = self.source.lock().unwrap();
            ctx.window.set_title(&source.labels.title);
            let check = if source.enabled { "x" } else { " " };
            (source.text(), format!("[{check}] {}", source.labels.enable))
        };
        vel_ui::label(&mut layer, &toggle, 12., 24., clip, [0.85, 0.9, 0.96, 1.]);
        for (i, line) in status_text
            .lines()
            .skip(self.scroll.floor() as usize)
            .take(((size.height - 32.) / 20.) as usize)
            .enumerate()
        {
            vel_ui::label(
                &mut layer,
                line,
                12.,
                54. + i as f64 * 20.,
                clip,
                [0.85, 0.9, 0.96, 1.],
            );
        }
        let scene = vel_render::scene::Scene {
            background: [0.09, 0.12, 0.16, 1.],
            layers: vec![layer],
        };
        if ctx.reason == vel_platform::FrameReason::StartupPrepare {
            self.renderer
                .as_mut()
                .ok_or("status renderer")?
                .pre_render(
                    &scene,
                    self.fonts.as_mut().ok_or("status fonts")?,
                    ctx.window.scale_factor() as f32,
                )?;
            return Ok(());
        }
        if self
            .renderer
            .as_ref()
            .is_some_and(|r| r.has_prepared_frame())
        {
            self.renderer.as_mut().unwrap().present_prepared()?;
            self.renderer.as_mut().unwrap().release_prepared();
        }
        self.renderer.as_mut().ok_or("status renderer")?.render(
            &scene,
            self.fonts.as_mut().ok_or("status fonts")?,
            ctx.window.scale_factor() as f32,
            None,
        )?;
        ctx.window
            .request_frame_at(Instant::now() + Duration::from_millis(250));
        Ok(())
    }
}
