//! The open workspace folder: explorer listings, creating files and folders
//! (the explorer's other changes are in `entries`), the Go to File index,
//! find in files, and reacting to changes on disk.
//!
//! Indexing and searching run on background threads and can be cancelled;
//! the editor stays responsive while they run. File-change notifications
//! update the index incrementally, refresh the explorer, and reload open
//! documents that have no unsaved changes.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use flareite_tasks::{Priority, TaskHandle};
use flareite_text::{SearchQuery, TextSnapshot};
use flareite_workspace::{
  DecodeOptions, DirEntry, EntryKind, ExcludeFilter, FileIndex, FileMatches, FileStamp,
  SearchLimits, SearchScope, SearchSummary, WorkspaceWatcher, create_entry, list_directory,
  load_text_file_with, scan_files, search_workspace, split_patterns,
};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State, Window};

use crate::editor::EditorState;
use crate::editor::protocol::{DocumentSummary, SearchQueryDto};
use crate::entries::entry_error;
use crate::error::CommandError;
use crate::events::{self, AppEvent, WorkspaceInfo};
use crate::extensions::ExtensionsState;
use crate::lsp::LspState;
use crate::perf::Perf;
use crate::settings::SettingsState;
use crate::ui_state::UiStateStore;
use crate::{dialogs, paths, trust};

/// Most Go to File results returned.
const MAX_FILE_RESULTS: usize = 100;

struct Active {
  root: PathBuf,
  name: String,
  index: Arc<RwLock<FileIndex>>,
  indexing: Arc<AtomicBool>,
  /// Set to stop this workspace's background work when it is replaced.
  cancel: Arc<AtomicBool>,
  _watcher: Option<WorkspaceWatcher>,
}

impl Active {
  fn info(&self, app: &AppHandle) -> WorkspaceInfo {
    WorkspaceInfo {
      root: self.root.display().to_string(),
      name: self.name.clone(),
      trust: trust::trust_of(app, &self.root),
    }
  }
}

/// The open folder, and whether the user trusts it.
pub fn info(app: &AppHandle) -> Option<WorkspaceInfo> {
  app
    .state::<WorkspaceState>()
    .lock()
    .as_ref()
    .map(|active| active.info(app))
}

#[derive(Default)]
pub struct WorkspaceState {
  active: Mutex<Option<Active>>,
  /// The running find-in-files search, for cancellation.
  search: Mutex<Option<TaskHandle>>,
}

impl WorkspaceState {
  fn lock(&self) -> MutexGuard<'_, Option<Active>> {
    self.active.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub(crate) fn root(&self) -> Option<PathBuf> {
    self.lock().as_ref().map(|active| active.root.clone())
  }
}

/// Opens `path` as the workspace, replacing any previous one.
pub fn open(app: &AppHandle, path: &Path) -> Result<WorkspaceInfo, CommandError> {
  let root = paths::normalize(path);
  if !root.is_dir() {
    return Err(CommandError::new(
      "notADirectory",
      format!("{} is not a folder.", root.display()),
    ));
  }
  let name = root
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_else(|| root.display().to_string());

  let cancel = Arc::new(AtomicBool::new(false));
  let watcher = {
    let app = app.clone();
    let cancel = cancel.clone();
    WorkspaceWatcher::new(&root, move |changed| {
      if !cancel.load(Ordering::Relaxed) {
        on_files_changed(&app, changed);
      }
    })
    .inspect_err(|error| tracing::warn!(%error, "file watching unavailable"))
    .ok()
  };
  let active = Active {
    index: Arc::new(RwLock::new(FileIndex::default())),
    indexing: Arc::new(AtomicBool::new(true)),
    cancel,
    _watcher: watcher,
    root: root.clone(),
    name,
  };
  let info = active.info(app);
  start_indexing(app, &active);
  let previous = app.state::<WorkspaceState>().lock().replace(active);
  if let Some(previous) = &previous {
    previous.cancel.store(true, Ordering::Relaxed);
  }
  if previous.is_some_and(|previous| previous.root != root) {
    // Language servers are per workspace root.
    app.state::<LspState>().restart_all(app);
  }

  let store = app.state::<UiStateStore>();
  store.update(|state| state.workspace = Some(root.clone()));
  store.note_recent(&root);
  tracing::info!(root = %root.display(), trust = ?info.trust, "opened workspace");
  events::emit(
    app,
    AppEvent::WorkspaceChanged {
      workspace: Some(info.clone()),
    },
  );
  if let Some(host) = app.state::<ExtensionsState>().host() {
    host.folder_changed();
  }
  if let Err(error) = crate::settings::folder_changed(app, false) {
    tracing::warn!(message = %error.message, "the folder's settings don't apply");
  }
  Ok(info)
}

/// Rebuilds the index and refreshes the explorer after `files.exclude`
/// changed.
pub fn exclusions_changed(app: &AppHandle) {
  let root = app.state::<WorkspaceState>().root();
  if let Some(root) = root
    && let Err(error) = open(app, &root)
  {
    tracing::warn!(message = %error.message, "could not reopen workspace");
  }
}

/// Builds the Go to File index on the worker pool. Reopening a workspace
/// replaces (cancels) a still-running build.
fn start_indexing(app: &AppHandle, active: &Active) {
  let exclude = app.state::<SettingsState>().get().exclude_filter();
  let (root, index, indexing, cancel, task_app) = (
    active.root.clone(),
    active.index.clone(),
    active.indexing.clone(),
    active.cancel.clone(),
    app.clone(),
  );
  app.state::<Perf>().scheduler.spawn(
    "workspace-index",
    Priority::Normal,
    Some("workspace-index".into()),
    move |token| {
      let started = std::time::Instant::now();
      let built = scan_files(&root, &exclude, token.as_atomic());
      if token.is_cancelled() || cancel.load(Ordering::Relaxed) {
        return;
      }
      let (files, truncated) = (built.len(), built.is_truncated());
      *index.write().unwrap_or_else(PoisonError::into_inner) = built;
      indexing.store(false, Ordering::Relaxed);
      task_app
        .state::<Perf>()
        .record("workspace.index", started.elapsed());
      tracing::info!(
        files,
        truncated,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "indexed workspace"
      );
      events::emit(
        &task_app,
        AppEvent::IndexStatus {
          indexing: false,
          files,
          truncated,
        },
      );
    },
  );
}

/// Handles a batch of file-change notifications (on the watcher's thread).
fn on_files_changed(app: &AppHandle, changed: Vec<PathBuf>) {
  let exclude = app.state::<SettingsState>().get().exclude_filter();
  let (root, index) = {
    let workspace = app.state::<WorkspaceState>();
    let guard = workspace.lock();
    let Some(active) = guard.as_ref() else {
      return;
    };
    (active.root.clone(), active.index.clone())
  };

  index
    .write()
    .unwrap_or_else(PoisonError::into_inner)
    .update(&changed, &exclude);
  if let Some(host) = app.state::<ExtensionsState>().host() {
    host.files_changed(&changed);
  }
  // The folder's settings, changed by another program (or saved here,
  // which applied them already).
  if changed
    .iter()
    .any(|path| crate::settings::is_folder_settings_file(app, path))
  {
    let _ = crate::settings::folder_changed(app, false);
  }
  crate::schemas::files_changed(app, &changed);
  app.state::<crate::lsp::LspState>().files_changed(&changed);

  let directories: BTreeSet<String> = changed
    .iter()
    .flat_map(|path| [Some(path.as_path()), path.parent()])
    .flatten()
    .filter(|path| path.starts_with(&root))
    .map(|path| path.display().to_string())
    .collect();
  events::emit(
    app,
    AppEvent::FilesChanged {
      directories: directories.into_iter().collect(),
    },
  );

  // Reloading reads files, so it runs on the worker pool rather than the
  // watcher's thread. A newer change to the same file replaces a queued reload.
  for path in changed {
    let task_app = app.clone();
    app.state::<Perf>().scheduler.spawn(
      "reload-changed-file",
      Priority::High,
      Some(format!("reload:{}", path.display())),
      move |_| reload_if_open(&task_app, &path),
    );
  }
}

/// Reloads an open document whose file changed on disk, unless the change
/// is Flareite's own save. Documents with unsaved changes are left alone and
/// the user is told.
fn reload_if_open(app: &AppHandle, path: &Path) {
  let editor_state = app.state::<EditorState>();
  let (id, dirty, stamp, encoding) = {
    let editor = editor_state.lock();
    let Some(id) = editor.find_by_path(path) else {
      return;
    };
    let Ok(document) = editor.document(id) else {
      return;
    };
    (
      id,
      document.is_dirty(),
      document.disk_stamp().cloned(),
      document.encoding(),
    )
  };
  let current = match FileStamp::read(path) {
    Ok(Some(current)) => current,
    // Deleted or unreadable: keep the document as it is.
    _ => return,
  };
  if stamp.as_ref() == Some(&current) {
    return;
  }
  if dirty {
    let editor = editor_state.lock();
    if let Ok(document) = editor.document(id) {
      tracing::info!(document = %id, "open document with unsaved changes changed on disk");
      events::emit(
        app,
        AppEvent::DocumentChangedOnDisk {
          document: DocumentSummary::of(document),
        },
      );
    }
    return;
  }
  // In the encoding it has (which the user may have chosen), else whatever
  // the new contents are in. It's open already, so binary or not.
  let read = |encoding| {
    load_text_file_with(
      path,
      DecodeOptions {
        encoding,
        binary: true,
      },
    )
  };
  let loaded = match read(Some(encoding)).or_else(|_| read(None)) {
    Ok(loaded) => loaded,
    Err(error) => {
      tracing::warn!(%error, "could not reload changed file");
      return;
    }
  };
  let mut editor = editor_state.lock();
  let Ok(document) = editor.document_mut(id) else {
    return;
  };
  // Edited while the file was being read: leave it for the user.
  if document.is_dirty() {
    return;
  }
  match document.reload(&loaded.text, loaded.encoding, loaded.stamp) {
    Ok(_) => {
      tracing::info!(document = %id, "reloaded document changed on disk");
      events::emit(
        app,
        AppEvent::DocumentReloaded {
          document: DocumentSummary::of(document),
        },
      );
    }
    Err(error) => tracing::error!(%error, "reload failed"),
  }
}

/// Reopens the workspace saved from the previous session, if it still
/// exists. If it doesn't, no folder's session is used instead.
pub fn restore(app: &AppHandle) {
  let store = app.state::<UiStateStore>();
  let Some(root) = store.get().workspace else {
    return;
  };
  let opened = root.is_dir()
    && open(app, &root)
      .inspect_err(|error| tracing::warn!(message = %error.message, "could not restore workspace"))
      .is_ok();
  if !opened {
    store.update(|state| state.workspace = None);
    store.switch_session(None, serde_json::Value::Object(serde_json::Map::new()));
  }
}

/// Closes the open folder, if one is.
fn close(app: &AppHandle) {
  let previous = app.state::<WorkspaceState>().lock().take();
  if let Some(previous) = previous {
    previous.cancel.store(true, Ordering::Relaxed);
    tracing::info!(root = %previous.root.display(), "closed workspace");
    app.state::<LspState>().restart_all(app);
    if let Some(host) = app.state::<ExtensionsState>().host() {
      host.folder_changed();
    }
    let _ = crate::settings::folder_changed(app, false);
  }
  app.state::<UiStateStore>().update(|ui| ui.workspace = None);
  events::emit(app, AppEvent::WorkspaceChanged { workspace: None });
}

/// Switches the workbench to another folder, or to none (ADR 0062): the
/// open folder's tabs are put away (documents closed, terminals ended,
/// layout tabs, previews, viewers, web pages, and windows put away), the
/// other folder opens, its session's files open, and the workbench then
/// loads again with that session's layout. `layout` starts the session of a
/// folder opened for the first time; `files` open in it too, the last one
/// active. Unsaved changes must have been dealt with.
pub fn switch(
  app: &AppHandle,
  folder: Option<PathBuf>,
  layout: serde_json::Value,
  files: Vec<PathBuf>,
) -> Result<(), CommandError> {
  if let Some(folder) = &folder
    && !folder.is_dir()
  {
    return Err(CommandError::new(
      "notADirectory",
      format!("{} is not a folder.", folder.display()),
    ));
  }
  let store = app.state::<UiStateStore>();
  // First, so nothing put away is recorded in the session left.
  store.switch_session(folder.as_deref(), layout);
  put_away(app);
  match &folder {
    Some(folder) => {
      if let Err(error) = open(app, folder) {
        // Gone since it was looked at: no folder, then.
        tracing::warn!(message = %error.message, "could not open the folder switched to");
        store.switch_session(None, serde_json::Value::Object(serde_json::Map::new()));
        close(app);
      }
    }
    None => close(app),
  }
  if let Some(last) = files.last() {
    let active = last.clone();
    store.update_session(None, |session| session.active_file = Some(active));
  }
  let session = store.session();
  crate::editor::open_startup_files(
    app,
    session.open_files.into_iter().chain(files).collect(),
    None,
  );
  Ok(())
}

/// Puts away what the workbench shows for the folder being left.
fn put_away(app: &AppHandle) {
  app.state::<crate::terminal::TerminalState>().shutdown();
  crate::windows::close_all(app);
  if let Some(host) = app.state::<ExtensionsState>().host() {
    host.put_away();
  }
  crate::web_pages::close_all(app);
  crate::editor::close_all(app);
}

/// Where `workspace_switch` goes.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SwitchTarget {
  /// A folder, by path.
  Folder { path: String },
  /// A folder the user picks.
  Pick,
  /// No folder.
  None,
}

/// Switches to another folder (or none), first asking about unsaved
/// changes. Returns whether it switched: not if the user cancelled, or the
/// folder is the open one. The workbench then loads again.
#[tauri::command]
pub async fn workspace_switch(
  app: AppHandle,
  window: Window,
  target: SwitchTarget,
  layout: serde_json::Value,
  files: Option<Vec<String>>,
) -> Result<bool, CommandError> {
  if !crate::ui_state::is_small_object(&layout, crate::ui_state::MAX_LAYOUT_BYTES) {
    return Err(CommandError::new(
      "invalidLayout",
      "Layout must be a JSON object of at most 64 KiB.",
    ));
  }
  let folder = match target {
    SwitchTarget::Folder { path } => Some(paths::normalize(Path::new(&path))),
    SwitchTarget::Pick => match dialogs::pick_folder(&window).await {
      Some(path) => Some(paths::normalize(&path)),
      None => return Ok(false),
    },
    SwitchTarget::None => None,
  };
  if let Some(folder) = &folder
    && !folder.is_dir()
  {
    return Err(CommandError::new(
      "notADirectory",
      format!("{} is not a folder.", folder.display()),
    ));
  }
  if app.state::<WorkspaceState>().root() == folder {
    return Ok(false);
  }
  if !crate::editor::confirm_close_with_unsaved(&window).await {
    return Ok(false);
  }
  let files = files
    .unwrap_or_default()
    .iter()
    .map(|file| paths::normalize(Path::new(file)))
    .collect();
  switch(&app, folder, layout, files)?;
  Ok(true)
}

/// A folder opened recently.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentFolder {
  pub path: String,
  pub name: String,
}

/// Folders opened recently, most recently first, except the open one and
/// those that are gone.
#[tauri::command]
pub fn workspace_recent(app: AppHandle) -> Vec<RecentFolder> {
  let open = app.state::<WorkspaceState>().root();
  app
    .state::<UiStateStore>()
    .get()
    .recent
    .into_iter()
    .filter(|folder| Some(folder) != open.as_ref() && folder.is_dir())
    .map(|folder| RecentFolder {
      name: folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.display().to_string()),
      path: folder.display().to_string(),
    })
    .collect()
}

/// Forgets a folder opened recently.
#[tauri::command]
pub fn workspace_forget_recent(app: AppHandle, path: String) {
  app.state::<UiStateStore>().forget_recent(Path::new(&path));
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDto {
  pub name: String,
  pub path: String,
  pub directory: bool,
  pub ignored: bool,
}

impl From<DirEntry> for EntryDto {
  fn from(entry: DirEntry) -> Self {
    Self {
      name: entry.name,
      path: entry.path.display().to_string(),
      directory: entry.kind == EntryKind::Directory,
      ignored: entry.ignored,
    }
  }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedDto {
  pub path: String,
  /// Folders whose listings gained an entry, outermost first.
  pub directories: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileResult {
  pub path: String,
  pub relative: String,
  pub indices: Vec<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FindFilesResult {
  pub files: Vec<FileResult>,
  pub indexing: bool,
  pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchDto {
  pub line: usize,
  pub start_column: usize,
  pub end_column: usize,
  pub preview: String,
  pub preview_start: usize,
  pub preview_end: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(
  tag = "type",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum SearchEvent {
  File {
    path: String,
    relative: String,
    matches: Vec<MatchDto>,
  },
  Done {
    files_searched: usize,
    files_with_matches: usize,
    matches: usize,
    truncated: bool,
    cancelled: bool,
  },
}

impl From<FileMatches> for SearchEvent {
  fn from(file: FileMatches) -> Self {
    Self::File {
      path: file.path.display().to_string(),
      relative: file.relative,
      matches: file
        .matches
        .into_iter()
        .map(|found| MatchDto {
          line: found.line,
          start_column: found.start_column,
          end_column: found.end_column,
          preview: found.preview,
          preview_start: found.preview_start,
          preview_end: found.preview_end,
        })
        .collect(),
    }
  }
}

impl From<SearchSummary> for SearchEvent {
  fn from(summary: SearchSummary) -> Self {
    Self::Done {
      files_searched: summary.files_searched,
      files_with_matches: summary.files_with_matches,
      matches: summary.matches,
      truncated: summary.truncated,
      cancelled: summary.cancelled,
    }
  }
}

#[tauri::command]
pub fn workspace_get(app: AppHandle) -> Option<WorkspaceInfo> {
  info(&app)
}

/// Lists a directory inside the workspace for the explorer.
#[tauri::command]
pub async fn workspace_list_dir(
  app: AppHandle,
  path: String,
) -> Result<Vec<EntryDto>, CommandError> {
  let root = app
    .state::<WorkspaceState>()
    .root()
    .ok_or_else(|| CommandError::new("noWorkspace", "No folder is open."))?;
  let dir = PathBuf::from(path);
  if !dir.starts_with(&root) {
    return Err(CommandError::new(
      "outsideWorkspace",
      "Only folders inside the workspace can be listed.",
    ));
  }
  let exclude = app.state::<SettingsState>().get().exclude_filter();
  let entries = tauri::async_runtime::spawn_blocking(move || list_directory(&root, &dir, &exclude))
    .await
    .map_err(CommandError::internal)??;
  Ok(entries.into_iter().map(EntryDto::from).collect())
}

/// Creates an empty file or a folder called `name` (which may include
/// subfolders) in `parent`, a folder inside the workspace.
#[tauri::command]
pub async fn workspace_create(
  app: AppHandle,
  parent: String,
  name: String,
  directory: bool,
) -> Result<CreatedDto, CommandError> {
  let root = app
    .state::<WorkspaceState>()
    .root()
    .ok_or_else(|| CommandError::new("noWorkspace", "No folder is open."))?;
  let parent = PathBuf::from(parent);
  if !parent.starts_with(&root) {
    return Err(CommandError::new(
      "outsideWorkspace",
      "Files can only be created inside the workspace.",
    ));
  }
  let kind = if directory {
    EntryKind::Directory
  } else {
    EntryKind::File
  };
  let created = tauri::async_runtime::spawn_blocking(move || create_entry(&parent, &name, kind))
    .await
    .map_err(CommandError::internal)?
    .map_err(entry_error)?;
  tracing::info!(path = %created.path.display(), directory, "created from the explorer");
  Ok(CreatedDto {
    path: created.path.display().to_string(),
    directories: created
      .directories
      .iter()
      .map(|dir| dir.display().to_string())
      .collect(),
  })
}

/// Fuzzy-matches workspace files by path for Go to File.
#[tauri::command]
pub async fn workspace_find_files(
  app: AppHandle,
  query: String,
) -> Result<FindFilesResult, CommandError> {
  let Some((root, index, indexing)) = app.state::<WorkspaceState>().lock().as_ref().map(|active| {
    (
      active.root.clone(),
      active.index.clone(),
      active.indexing.load(Ordering::Relaxed),
    )
  }) else {
    return Ok(FindFilesResult {
      files: Vec::new(),
      indexing: false,
      truncated: false,
    });
  };
  tauri::async_runtime::spawn_blocking(move || {
    let index = index.read().unwrap_or_else(PoisonError::into_inner);
    let files = index
      .query(&query, MAX_FILE_RESULTS)
      .into_iter()
      .map(|found| FileResult {
        path: root.join(&found.relative).display().to_string(),
        relative: found.relative,
        indices: found.indices,
      })
      .collect();
    FindFilesResult {
      files,
      indexing,
      truncated: index.is_truncated(),
    }
  })
  .await
  .map_err(CommandError::internal)
}

/// Which files a search takes, as typed in the search panel (ADR 0053):
/// comma-separated patterns, and whether `files.exclude` and `.gitignore`
/// files apply.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchScopeDto {
  pub include: String,
  pub exclude: String,
  pub use_ignore_files: bool,
}

impl Default for SearchScopeDto {
  fn default() -> Self {
    Self {
      include: String::new(),
      exclude: String::new(),
      use_ignore_files: true,
    }
  }
}

impl SearchScopeDto {
  /// The scope, with `ignored` (`files.exclude`) if it applies. A pattern
  /// that doesn't parse fails as an invalid search does.
  fn scope(&self, ignored: ExcludeFilter) -> Result<SearchScope, CommandError> {
    let filter = |text: &str, which: &str| {
      ExcludeFilter::new(&split_patterns(text))
        .map_err(|error| CommandError::new("invalidSearch", format!("Files to {which}: {error}")))
    };
    let include = filter(&self.include, "include")?;
    Ok(SearchScope {
      ignored: self.use_ignore_files.then_some(ignored),
      include: (!include.is_empty()).then_some(include),
      exclude: filter(&self.exclude, "exclude")?,
    })
  }
}

/// Searches workspace files, streaming results file by file through
/// `channel` and finishing with a `done` event. Starting a search cancels
/// the previous one. `scope` narrows which files (all but the ignored ones
/// if absent).
#[tauri::command]
pub fn workspace_search(
  app: AppHandle,
  query: SearchQueryDto,
  scope: Option<SearchScopeDto>,
  channel: Channel<SearchEvent>,
) -> Result<(), CommandError> {
  let searcher = SearchQuery::from(query)
    .compile()
    .map_err(|error| CommandError::new("invalidSearch", error.to_string()))?;
  let state = app.state::<WorkspaceState>();
  let root = state
    .root()
    .ok_or_else(|| CommandError::new("noWorkspace", "No folder is open."))?;
  let settings = app.state::<SettingsState>().get();
  let scope = scope.unwrap_or_default().scope(settings.exclude_filter())?;
  let limits = SearchLimits {
    max_file_bytes: settings.search.max_file_bytes,
    ..SearchLimits::default()
  };
  let open: HashMap<PathBuf, TextSnapshot> = app
    .state::<EditorState>()
    .lock()
    .documents()
    .filter_map(|document| Some((document.path()?.to_path_buf(), document.buffer().snapshot())))
    .collect();

  // Runs on the worker pool; a new search replaces (cancels) the previous one.
  let task_app = app.clone();
  let handle = app.state::<Perf>().scheduler.spawn(
    "workspace-search",
    Priority::High,
    Some("workspace-search".into()),
    move |token| {
      let started = std::time::Instant::now();
      let summary = search_workspace(
        &root,
        &scope,
        &searcher,
        &open,
        limits,
        token.as_atomic(),
        |file| {
          if channel.send(SearchEvent::from(file)).is_err() {
            token.cancel();
          }
        },
      );
      task_app
        .state::<Perf>()
        .record("workspace.search", started.elapsed());
      tracing::debug!(
        matches = summary.matches,
        files = summary.files_searched,
        cancelled = summary.cancelled,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "workspace search finished"
      );
      let _ = channel.send(SearchEvent::from(summary));
    },
  );
  *state.search.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
  Ok(())
}

#[tauri::command]
pub fn workspace_search_cancel(state: State<'_, WorkspaceState>) {
  if let Some(search) = state
    .search
    .lock()
    .unwrap_or_else(PoisonError::into_inner)
    .take()
  {
    search.cancel();
  }
}
