//! What's open in the workbench: a folder, or a workspace of folders (ADR
//! 0063), with explorer listings, creating files and folders (the
//! explorer's other changes are in `entries`), the Go to File index, find in
//! files, and reacting to changes on disk. Each folder (a "root") has an
//! index and a watcher of its own.
//!
//! Indexing and searching run on background threads and can be cancelled;
//! the editor stays responsive while they run. File-change notifications
//! update the index incrementally, refresh the explorer, and reload open
//! documents that have no unsaved changes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use flareite_tasks::{Priority, TaskHandle};
use flareite_text::{SearchQuery, TextSnapshot};
use flareite_workspace::{
  DecodeOptions, DirEntry, EntryKind, ExcludeFilter, FileIndex, FileMatches, FileStamp,
  IgnoreCheck, SearchLimits, SearchScope, SearchSummary, WorkspaceWatcher, create_entry,
  list_directory, load_text_file_with, scan_files, search_workspace, split_patterns,
};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State, Window};

use crate::editor::EditorState;
use crate::editor::protocol::{DocumentSummary, SearchQueryDto};
use crate::entries::entry_error;
use crate::error::CommandError;
use crate::events::{self, AppEvent, FolderInfo, WorkspaceInfo};
use crate::extensions::ExtensionsState;
use crate::lsp::LspState;
use crate::perf::Perf;
use crate::settings::SettingsState;
use crate::trust::Trust;
use crate::ui_state::UiStateStore;
use crate::workspace_file::{self as file, WorkspaceFolder, WorkspaceId};
use crate::{dialogs, paths, trust};

/// Most Go to File results returned.
const MAX_FILE_RESULTS: usize = 100;
/// What an untitled workspace is called.
const UNTITLED: &str = "Untitled (Workspace)";

/// One folder of what's open.
struct Root {
  path: PathBuf,
  name: String,
  index: Arc<RwLock<FileIndex>>,
  indexing: Arc<AtomicBool>,
  /// Set to stop its background work when it goes.
  cancel: Arc<AtomicBool>,
  _watcher: Option<WorkspaceWatcher>,
}

impl Root {
  fn stop(&self) {
    self.cancel.store(true, Ordering::Relaxed);
  }
}

struct Active {
  id: WorkspaceId,
  name: String,
  /// A workspace's file (where an untitled one is kept, too).
  file: Option<PathBuf>,
  /// Never empty.
  roots: Vec<Root>,
}

impl Active {
  fn info(&self, app: &AppHandle) -> WorkspaceInfo {
    let folders: Vec<FolderInfo> = self
      .roots
      .iter()
      .map(|root| FolderInfo {
        root: root.path.display().to_string(),
        name: root.name.clone(),
        trust: trust::trust_of(app, &root.path),
      })
      .collect();
    let trust = combined_trust(folders.iter().map(|folder| folder.trust));
    WorkspaceInfo {
      root: folders
        .first()
        .map(|folder| folder.root.clone())
        .unwrap_or_default(),
      name: self.name.clone(),
      trust,
      file: match &self.id {
        WorkspaceId::File { path } => Some(path.display().to_string()),
        _ => None,
      },
      untitled: matches!(self.id, WorkspaceId::Untitled { .. }),
      workspace: !matches!(self.id, WorkspaceId::Folder { .. }),
      folders,
    }
  }

  /// The innermost root holding `path`.
  fn root_of(&self, path: &Path) -> Option<&Root> {
    self
      .roots
      .iter()
      .filter(|root| path.starts_with(&root.path))
      .max_by_key(|root| root.path.as_os_str().len())
  }
}

/// Every folder trusted is trusted; any undecided is undecided; else not.
fn combined_trust(trusts: impl Iterator<Item = Trust>) -> Trust {
  trusts.fold(Trust::Trusted, |all, one| match (all, one) {
    (Trust::Unknown, _) | (_, Trust::Unknown) => Trust::Unknown,
    (Trust::Untrusted, _) | (_, Trust::Untrusted) => Trust::Untrusted,
    _ => Trust::Trusted,
  })
}

/// What's open, and whether the user trusts its folders.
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

  /// The first folder, if anything is open.
  pub(crate) fn root(&self) -> Option<PathBuf> {
    self
      .lock()
      .as_ref()
      .and_then(|active| active.roots.first().map(|root| root.path.clone()))
  }

  /// Every folder, in order.
  pub(crate) fn roots(&self) -> Vec<PathBuf> {
    self.lock().as_ref().map_or_else(Vec::new, |active| {
      active.roots.iter().map(|root| root.path.clone()).collect()
    })
  }

  /// The innermost folder holding `path`, if one does.
  pub(crate) fn root_of(&self, path: &Path) -> Option<PathBuf> {
    self
      .lock()
      .as_ref()
      .and_then(|active| active.root_of(path).map(|root| root.path.clone()))
  }

  /// What's open.
  pub(crate) fn id(&self) -> Option<WorkspaceId> {
    self.lock().as_ref().map(|active| active.id.clone())
  }

  /// The open workspace's file (an untitled one's too).
  pub(crate) fn file(&self) -> Option<PathBuf> {
    self.lock().as_ref().and_then(|active| active.file.clone())
  }
}

/// A workspace, read: its folders that exist, and what to call it.
struct Resolved {
  name: String,
  file: Option<PathBuf>,
  folders: Vec<WorkspaceFolder>,
}

fn resolve(app: &AppHandle, id: &WorkspaceId) -> Result<Resolved, CommandError> {
  if let WorkspaceId::Folder { path } = id {
    if !path.is_dir() {
      return Err(CommandError::new(
        "notADirectory",
        format!("{} is not a folder.", path.display()),
      ));
    }
    return Ok(Resolved {
      name: file::folder_name(path),
      file: None,
      folders: vec![WorkspaceFolder::new(path.clone())],
    });
  }
  let store = app.state::<UiStateStore>();
  let path = id
    .file(store.data_dir())
    .ok_or_else(|| CommandError::new("noWorkspace", "The workspace isn't kept anywhere."))?;
  let read = file::read(&path, paths::normalize)
    .map_err(|message| CommandError::new("invalidWorkspace", message))?;
  let (folders, missing): (Vec<_>, Vec<_>) = read
    .folders
    .into_iter()
    .partition(|folder| folder.path.is_dir());
  for folder in &missing {
    tracing::warn!(path = %folder.path.display(), "a workspace folder is missing");
  }
  if folders.is_empty() {
    return Err(CommandError::new(
      "noFolders",
      format!("None of the folders of {} exist.", path.display()),
    ));
  }
  let name = match id {
    WorkspaceId::File { path } => path.file_stem().map_or_else(
      || UNTITLED.to_owned(),
      |stem| stem.to_string_lossy().into_owned(),
    ),
    _ => UNTITLED.to_owned(),
  };
  Ok(Resolved {
    name,
    file: Some(path),
    folders,
  })
}

/// Starts watching and indexing a folder.
fn new_root(app: &AppHandle, folder: &WorkspaceFolder) -> Root {
  let cancel = Arc::new(AtomicBool::new(false));
  let watcher = {
    let app = app.clone();
    let cancel = cancel.clone();
    let path = folder.path.clone();
    WorkspaceWatcher::new(&folder.path, move |changed| {
      if !cancel.load(Ordering::Relaxed) {
        on_files_changed(&app, &path, changed);
      }
    })
    .inspect_err(|error| tracing::warn!(%error, "file watching unavailable"))
    .ok()
  };
  let root = Root {
    path: folder.path.clone(),
    name: folder.display_name(),
    index: Arc::new(RwLock::new(FileIndex::default())),
    indexing: Arc::new(AtomicBool::new(true)),
    cancel,
    _watcher: watcher,
  };
  start_indexing(app, &root);
  root
}

/// Opens `id`, replacing what's open. Folders open already keep their
/// index and watcher, unless `rebuild`.
pub fn open(
  app: &AppHandle,
  id: &WorkspaceId,
  rebuild: bool,
) -> Result<WorkspaceInfo, CommandError> {
  let resolved = resolve(app, id)?;
  let state = app.state::<WorkspaceState>();
  let (info, roots_changed) = {
    let mut guard = state.lock();
    let mut previous = guard.take().map(|active| active.roots).unwrap_or_default();
    let before: Vec<PathBuf> = previous.iter().map(|root| root.path.clone()).collect();
    let roots: Vec<Root> = resolved
      .folders
      .iter()
      .map(
        |folder| match previous.iter().position(|root| root.path == folder.path) {
          Some(index) if !rebuild => {
            let mut root = previous.remove(index);
            root.name = folder.display_name();
            root
          }
          _ => new_root(app, folder),
        },
      )
      .collect();
    for gone in &previous {
      gone.stop();
    }
    let after: Vec<PathBuf> = roots.iter().map(|root| root.path.clone()).collect();
    let active = Active {
      id: id.clone(),
      name: resolved.name,
      file: resolved.file,
      roots,
    };
    let info = active.info(app);
    *guard = Some(active);
    (info, before != after)
  };
  if roots_changed {
    // Language servers are per folder.
    app.state::<LspState>().restart_all(app);
  }

  let store = app.state::<UiStateStore>();
  store.update(|state| state.workspace = Some(id.clone()));
  store.note_recent(id);
  tracing::info!(workspace = ?id, folders = info.folders.len(), trust = ?info.trust, "opened workspace");
  changed(app, &info);
  Ok(info)
}

/// Tells the workbench, extensions, and settings that what's open changed.
fn changed(app: &AppHandle, info: &WorkspaceInfo) {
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
}

/// Rebuilds the indexes and refreshes the explorer after `files.exclude`
/// changed.
pub fn exclusions_changed(app: &AppHandle) {
  let id = app.state::<WorkspaceState>().id();
  if let Some(id) = id
    && let Err(error) = open(app, &id, true)
  {
    tracing::warn!(message = %error.message, "could not reopen workspace");
  }
}

/// The open workspace's file changed (saved here, or by another program):
/// its folders open or close as it now says. Its settings are the settings'
/// business.
pub fn file_changed(app: &AppHandle, path: &Path) {
  let state = app.state::<WorkspaceState>();
  if state.file().as_deref() != Some(path) {
    return;
  }
  let Some(id) = state.id() else {
    return;
  };
  if let Err(error) = open(app, &id, false) {
    tracing::warn!(message = %error.message, "the workspace file no longer opens");
    events::emit(
      app,
      AppEvent::Notice {
        level: events::NoticeLevel::Warning,
        message: error.message,
      },
    );
  }
}

/// Builds a folder's Go to File index on the worker pool.
fn start_indexing(app: &AppHandle, root: &Root) {
  let exclude = app.state::<SettingsState>().get().exclude_filter();
  let (path, index, indexing, cancel, task_app) = (
    root.path.clone(),
    root.index.clone(),
    root.indexing.clone(),
    root.cancel.clone(),
    app.clone(),
  );
  app.state::<Perf>().scheduler.spawn(
    "workspace-index",
    Priority::Normal,
    Some(format!("workspace-index:{}", path.display())),
    move |token| {
      let started = std::time::Instant::now();
      let built = scan_files(&path, &exclude, token.as_atomic());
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
        root = %path.display(),
        files,
        truncated,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "indexed workspace folder"
      );
      // What the status bar shows is every folder's.
      let (indexing, files, truncated) = task_app.state::<WorkspaceState>().lock().as_ref().map_or(
        (false, files, truncated),
        |active| {
          active
            .roots
            .iter()
            .fold((false, 0, false), |(busy, count, cut), root| {
              let index = root.index.read().unwrap_or_else(PoisonError::into_inner);
              (
                busy || root.indexing.load(Ordering::Relaxed),
                count + index.len(),
                cut || index.is_truncated(),
              )
            })
        },
      );
      events::emit(
        &task_app,
        AppEvent::IndexStatus {
          indexing,
          files,
          truncated,
        },
      );
    },
  );
}

/// Handles a batch of file-change notifications in folder `root` (on the
/// watcher's thread).
fn on_files_changed(app: &AppHandle, root: &Path, changed: Vec<PathBuf>) {
  let exclude = app.state::<SettingsState>().get().exclude_filter();
  let index = {
    let workspace = app.state::<WorkspaceState>();
    let guard = workspace.lock();
    let Some(found) = guard
      .as_ref()
      .and_then(|active| active.roots.iter().find(|known| known.path == root))
    else {
      return;
    };
    found.index.clone()
  };

  // A build writes thousands of files in one batch, nearly all in an
  // ignored folder: each check lists a folder once for the whole batch.
  {
    let mut check = IgnoreCheck::new(root, Some(&exclude));
    index
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .update_with(&changed, &exclude, &mut check);
  }
  if let Some(host) = app.state::<ExtensionsState>().host() {
    let mut check = IgnoreCheck::new(root, None);
    let ignored: BTreeSet<PathBuf> = changed
      .iter()
      .filter_map(|path| check.left_out_at(path))
      .collect();
    host.files_changed(&changed, &ignored.into_iter().collect::<Vec<_>>());
  }
  // A folder's settings, changed by another program (or saved here, which
  // applied them already).
  let settings_files = crate::settings::folder_settings_files(app);
  if changed.iter().any(|path| settings_files.contains(path)) {
    let _ = crate::settings::folder_changed(app, false);
  }
  if let Some(workspace_file) = app.state::<WorkspaceState>().file()
    && changed.contains(&workspace_file)
  {
    file_changed(app, &workspace_file);
    let _ = crate::settings::folder_changed(app, false);
  }
  crate::schemas::files_changed(app, &changed);
  app.state::<crate::lsp::LspState>().files_changed(&changed);

  let directories: BTreeSet<String> = changed
    .iter()
    .flat_map(|path| [Some(path.as_path()), path.parent()])
    .flatten()
    .filter(|path| path.starts_with(root))
    .map(|path| path.display().to_string())
    .collect();
  events::emit(
    app,
    AppEvent::FilesChanged {
      directories: directories.into_iter().collect(),
    },
  );

  // Reloading reads files, so it runs on the worker pool rather than the
  // watcher's thread, for open files only: a build changes thousands of
  // others. A newer change to the same file replaces a queued reload.
  let open: HashSet<PathBuf> = app
    .state::<EditorState>()
    .lock()
    .documents()
    .filter_map(|document| document.path().map(Path::to_path_buf))
    .collect();
  for path in changed.into_iter().filter(|path| open.contains(path)) {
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

/// Reopens what was open in the previous session, if it still can be. If it
/// can't, nothing open's session is used instead.
pub fn restore(app: &AppHandle) {
  let store = app.state::<UiStateStore>();
  let Some(id) = store.get().workspace else {
    return;
  };
  if let Err(error) = open(app, &id, false) {
    tracing::warn!(message = %error.message, "could not restore workspace");
    store.update(|state| state.workspace = None);
    store.switch_session(None, serde_json::Value::Object(serde_json::Map::new()));
  }
}

/// Closes what's open, if anything is.
fn close(app: &AppHandle) {
  let previous = app.state::<WorkspaceState>().lock().take();
  if let Some(previous) = previous {
    for root in &previous.roots {
      root.stop();
    }
    tracing::info!(workspace = ?previous.id, "closed workspace");
    app.state::<LspState>().restart_all(app);
    if let Some(host) = app.state::<ExtensionsState>().host() {
      host.folder_changed();
    }
    let _ = crate::settings::folder_changed(app, false);
  }
  app.state::<UiStateStore>().update(|ui| ui.workspace = None);
  events::emit(app, AppEvent::WorkspaceChanged { workspace: None });
}

/// Switches the workbench to another folder or workspace, or to nothing
/// (ADR 0062): what's open has its tabs put away (documents closed,
/// terminals ended, layout tabs, previews, viewers, web pages, and windows
/// put away), the other opens, its session's files open, and the workbench
/// then loads again with that session's layout. `layout` starts the session
/// of one opened for the first time; `files` open in it too, the last one
/// active. Unsaved changes must have been dealt with.
pub fn switch(
  app: &AppHandle,
  target: Option<WorkspaceId>,
  layout: serde_json::Value,
  files: Vec<PathBuf>,
) -> Result<(), CommandError> {
  if let Some(target) = &target {
    resolve(app, target)?;
  }
  let store = app.state::<UiStateStore>();
  // First, so nothing put away is recorded in the session left.
  store.switch_session(target.as_ref(), layout);
  put_away(app);
  match &target {
    Some(target) => {
      if let Err(error) = open(app, target, false) {
        // Gone since it was looked at: nothing, then.
        tracing::warn!(message = %error.message, "could not open the workspace switched to");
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

/// Puts away what the workbench shows for what's being left.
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
#[serde(
  tag = "kind",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum SwitchTarget {
  /// A folder, or a workspace file, by path.
  Path { path: String },
  /// One opened before (Open Recent).
  Workspace { workspace: WorkspaceId },
  /// A folder the user picks.
  Pick,
  /// A workspace file the user picks.
  PickWorkspace,
  /// Nothing.
  None,
}

/// What's at `path`: a workspace file, or a folder.
fn id_of_path(path: &Path) -> WorkspaceId {
  let path = paths::normalize(path);
  if path.is_file() && file::is_workspace_file(&path) {
    WorkspaceId::File { path }
  } else {
    WorkspaceId::Folder { path }
  }
}

/// Switches to another folder or workspace (or nothing), first asking about
/// unsaved changes. Returns whether it switched: not if the user cancelled,
/// or it's what's open. The workbench then loads again.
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
  let target = match target {
    SwitchTarget::Path { path } => Some(id_of_path(Path::new(&path))),
    SwitchTarget::Workspace { workspace } => Some(workspace),
    SwitchTarget::Pick => match dialogs::pick_folder(&window).await {
      Some(path) => Some(WorkspaceId::Folder {
        path: paths::normalize(&path),
      }),
      None => return Ok(false),
    },
    SwitchTarget::PickWorkspace => match dialogs::pick_workspace_file(&window).await {
      Some(path) => Some(WorkspaceId::File {
        path: paths::normalize(&path),
      }),
      None => return Ok(false),
    },
    SwitchTarget::None => None,
  };
  if let Some(target) = &target {
    resolve(&app, target)?;
  }
  if app.state::<WorkspaceState>().id() == target {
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
  switch(&app, target, layout, files)?;
  Ok(true)
}

/// Changes the open workspace's folders to `folders`, in place: a folder
/// open on its own becomes an untitled workspace (keeping its session), and
/// a workspace's file is rewritten. Tabs stay open.
fn set_folders(
  app: &AppHandle,
  folders: Vec<WorkspaceFolder>,
) -> Result<WorkspaceInfo, CommandError> {
  let state = app.state::<WorkspaceState>();
  let id = state
    .id()
    .ok_or_else(|| CommandError::new("noWorkspace", "No folder is open."))?;
  if folders.is_empty() {
    return Err(CommandError::new(
      "noFolders",
      "A workspace needs a folder. Close it instead.",
    ));
  }
  if folders.len() > file::MAX_FOLDERS {
    return Err(CommandError::new(
      "tooManyFolders",
      format!("A workspace has at most {} folders.", file::MAX_FOLDERS),
    ));
  }
  let store = app.state::<UiStateStore>();
  let id = match id {
    WorkspaceId::Folder { .. } => {
      let untitled = WorkspaceId::new_untitled();
      let path = untitled
        .file(store.data_dir())
        .ok_or_else(|| CommandError::new("noWorkspace", "Workspaces can't be kept."))?;
      file::write(&path, &folders, &toml::Table::new(), file::Paths::Absolute)
        .map_err(|message| CommandError::new("workspace", message))?;
      store.move_session(&untitled);
      untitled
    }
    id => {
      let path = state
        .file()
        .ok_or_else(|| CommandError::new("noWorkspace", "The workspace has no file."))?;
      let paths = if matches!(id, WorkspaceId::Untitled { .. }) {
        file::Paths::Absolute
      } else {
        file::Paths::Relative
      };
      file::set_folders(&path, &folders, paths)
        .map_err(|message| CommandError::new("workspace", message))?;
      id
    }
  };
  open(app, &id, false)
}

/// The open workspace's folders as its file names them (missing ones
/// included), or the open folder.
fn current_folders(app: &AppHandle) -> Result<Vec<WorkspaceFolder>, CommandError> {
  let state = app.state::<WorkspaceState>();
  match state.file() {
    Some(path) => file::read(&path, paths::normalize)
      .map(|read| read.folders)
      .map_err(|message| CommandError::new("invalidWorkspace", message)),
    None => Ok(
      state
        .roots()
        .into_iter()
        .map(WorkspaceFolder::new)
        .collect(),
    ),
  }
}

/// Adds folders to what's open (`paths`, or folders the user picks),
/// making a folder open on its own a workspace. Nothing open: the first
/// opens instead, through a switch (the workbench reloads). Returns the
/// workspace, or `None` if the user cancelled.
#[tauri::command]
pub async fn workspace_add_folders(
  app: AppHandle,
  window: Window,
  paths: Option<Vec<String>>,
) -> Result<Option<WorkspaceInfo>, CommandError> {
  let picked: Vec<PathBuf> = match paths {
    Some(paths) => paths
      .iter()
      .map(|path| paths::normalize(Path::new(path)))
      .collect(),
    None => dialogs::pick_folders(&window)
      .await
      .iter()
      .map(|path| paths::normalize(path))
      .collect(),
  };
  if picked.is_empty() {
    return Ok(None);
  }
  if let Some(path) = picked.iter().find(|path| !path.is_dir()) {
    return Err(CommandError::new(
      "notADirectory",
      format!("{} is not a folder.", path.display()),
    ));
  }
  let mut folders = current_folders(&app)?;
  for path in picked {
    if !folders.iter().any(|folder| folder.path == path) {
      folders.push(WorkspaceFolder::new(path));
    }
  }
  set_folders(&app, folders).map(Some)
}

/// Takes a folder out of the open workspace. Its documents stay open.
#[tauri::command]
pub fn workspace_remove_folder(
  app: AppHandle,
  path: String,
) -> Result<WorkspaceInfo, CommandError> {
  let path = paths::normalize(Path::new(&path));
  let mut folders = current_folders(&app)?;
  let before = folders.len();
  folders.retain(|folder| folder.path != path);
  if folders.len() == before {
    return Err(CommandError::new(
      "notInWorkspace",
      format!("{} isn't a folder of the workspace.", path.display()),
    ));
  }
  set_folders(&app, folders)
}

/// Saves the open workspace to a file the user picks: an untitled one
/// becomes that file (its session with it), a saved one is copied there
/// and the copy opens. Returns the workspace, or `None` if cancelled.
#[tauri::command]
pub async fn workspace_save_as(
  app: AppHandle,
  window: Window,
) -> Result<Option<WorkspaceInfo>, CommandError> {
  let state = app.state::<WorkspaceState>();
  let id = state
    .id()
    .ok_or_else(|| CommandError::new("noWorkspace", "No folder is open."))?;
  let (folders, settings) = match state.file() {
    Some(path) => {
      let read = file::read(&path, paths::normalize)
        .map_err(|message| CommandError::new("invalidWorkspace", message))?;
      (read.folders, read.settings)
    }
    None => (
      state
        .roots()
        .into_iter()
        .map(WorkspaceFolder::new)
        .collect(),
      toml::Table::new(),
    ),
  };
  let suggested = match &id {
    WorkspaceId::File { path } => path.clone(),
    _ => {
      let first = folders.first().map(|folder| folder.path.clone());
      let directory = first
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
      let name = first
        .as_deref()
        .map_or_else(|| "workspace".to_owned(), file::folder_name);
      directory.join(format!("{name}.{}", file::EXTENSION))
    }
  };
  let Some(target) = dialogs::pick_workspace_save_path(&window, &suggested).await else {
    return Ok(None);
  };
  let target = if file::is_workspace_file(&target) {
    target
  } else {
    let mut named = target.into_os_string();
    named.push(format!(".{}", file::EXTENSION));
    PathBuf::from(named)
  };
  file::write(&target, &folders, &settings, file::Paths::Relative)
    .map_err(|message| CommandError::new("workspace", message))?;
  let saved = WorkspaceId::File {
    path: paths::normalize(&target),
  };
  let store = app.state::<UiStateStore>();
  if let WorkspaceId::Untitled { .. } = &id {
    if let Some(kept) = id.file(store.data_dir()) {
      let _ = std::fs::remove_file(kept);
    }
    store.forget_recent(&id);
  }
  store.move_session(&saved);
  open(&app, &saved, false).map(Some)
}

/// Something opened recently.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentWorkspace {
  pub workspace: WorkspaceId,
  pub name: String,
  /// Where it is: the folder's path, or the workspace file's.
  pub detail: String,
}

/// What was opened recently, most recently first, except what's open and
/// what's gone.
#[tauri::command]
pub fn workspace_recent(app: AppHandle) -> Vec<RecentWorkspace> {
  let open = app.state::<WorkspaceState>().id();
  let store = app.state::<UiStateStore>();
  store
    .get()
    .recent
    .into_iter()
    .filter(|recent| Some(recent) != open.as_ref())
    .filter_map(|recent| {
      let (name, detail) = match &recent {
        WorkspaceId::Folder { path } if path.is_dir() => {
          (file::folder_name(path), path.display().to_string())
        }
        WorkspaceId::File { path } if path.is_file() => (
          path.file_stem().map_or_else(String::new, |stem| {
            format!("{} (Workspace)", stem.to_string_lossy())
          }),
          path.display().to_string(),
        ),
        WorkspaceId::Untitled { .. } => {
          let folders = file::read(&recent.file(store.data_dir())?, paths::normalize).ok()?;
          let names: Vec<String> = folders
            .folders
            .iter()
            .map(WorkspaceFolder::display_name)
            .collect();
          (UNTITLED.to_owned(), names.join(", "))
        }
        _ => return None,
      };
      Some(RecentWorkspace {
        workspace: recent,
        name,
        detail,
      })
    })
    .collect()
}

/// Forgets something opened recently.
#[tauri::command]
pub fn workspace_forget_recent(app: AppHandle, workspace: WorkspaceId) {
  app.state::<UiStateStore>().forget_recent(&workspace);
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

/// The folder holding `path`, or an error saying it's outside them all.
fn root_holding(app: &AppHandle, path: &Path, what: &str) -> Result<PathBuf, CommandError> {
  let state = app.state::<WorkspaceState>();
  if state.root().is_none() {
    return Err(CommandError::new("noWorkspace", "No folder is open."));
  }
  state
    .root_of(path)
    .ok_or_else(|| CommandError::new("outsideWorkspace", what.to_owned()))
}

/// Lists a directory inside one of the folders for the explorer.
#[tauri::command]
pub async fn workspace_list_dir(
  app: AppHandle,
  path: String,
) -> Result<Vec<EntryDto>, CommandError> {
  let dir = PathBuf::from(path);
  let root = root_holding(
    &app,
    &dir,
    "Only folders inside the workspace can be listed.",
  )?;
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
  let parent = PathBuf::from(parent);
  root_holding(
    &app,
    &parent,
    "Files can only be created inside the workspace.",
  )?;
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

/// How a path inside folder `name` is shown when several folders are open:
/// after the folder's name (`name/relative`).
fn qualified(name: &str, relative: &str, several: bool) -> String {
  if several {
    format!("{name}/{relative}")
  } else {
    relative.to_owned()
  }
}

/// Fuzzy-matches the folders' files by path for Go to File. With several
/// folders, paths are shown after their folder's name, and the best matches
/// of every folder come first.
#[tauri::command]
pub async fn workspace_find_files(
  app: AppHandle,
  query: String,
) -> Result<FindFilesResult, CommandError> {
  type Indexed = (PathBuf, String, Arc<RwLock<FileIndex>>, bool);
  let roots: Vec<Indexed> =
    app
      .state::<WorkspaceState>()
      .lock()
      .as_ref()
      .map_or_else(Vec::new, |active| {
        active
          .roots
          .iter()
          .map(|root| {
            (
              root.path.clone(),
              root.name.clone(),
              root.index.clone(),
              root.indexing.load(Ordering::Relaxed),
            )
          })
          .collect()
      });
  tauri::async_runtime::spawn_blocking(move || {
    let several = roots.len() > 1;
    let mut found: Vec<(u32, FileResult)> = Vec::new();
    let mut truncated = false;
    for (path, name, index, _) in &roots {
      let index = index.read().unwrap_or_else(PoisonError::into_inner);
      truncated |= index.is_truncated();
      // The folder's name goes before the path; the matched characters move with it.
      let shift = if several {
        u32::try_from(name.encode_utf16().count() + 1).unwrap_or(u32::MAX)
      } else {
        0
      };
      found.extend(
        index
          .query_scored(&query, MAX_FILE_RESULTS)
          .into_iter()
          .map(|(score, file)| {
            (
              score,
              FileResult {
                path: path.join(&file.relative).display().to_string(),
                relative: qualified(name, &file.relative, several),
                indices: file.indices.iter().map(|index| index + shift).collect(),
              },
            )
          }),
      );
    }
    // Stable: equal scores keep the folders' order.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.truncate(MAX_FILE_RESULTS);
    FindFilesResult {
      files: found.into_iter().map(|(_, file)| file).collect(),
      indexing: roots.iter().any(|(_, _, _, indexing)| *indexing),
      truncated,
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
  let roots: Vec<(PathBuf, String)> = state.lock().as_ref().map_or_else(Vec::new, |active| {
    active
      .roots
      .iter()
      .map(|root| (root.path.clone(), root.name.clone()))
      .collect()
  });
  if roots.is_empty() {
    return Err(CommandError::new("noWorkspace", "No folder is open."));
  }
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
      let several = roots.len() > 1;
      let mut summary = SearchSummary::default();
      // Folders are searched in turn; the match limit is for them all.
      for (root, name) in &roots {
        let limits = SearchLimits {
          max_matches: limits.max_matches.saturating_sub(summary.matches),
          ..limits
        };
        let one = search_workspace(
          root,
          &scope,
          &searcher,
          &open,
          limits,
          token.as_atomic(),
          |mut file| {
            file.relative = qualified(name, &file.relative, several);
            if channel.send(SearchEvent::from(file)).is_err() {
              token.cancel();
            }
          },
        );
        summary.files_searched += one.files_searched;
        summary.files_with_matches += one.files_with_matches;
        summary.matches += one.matches;
        summary.truncated |= one.truncated;
        summary.cancelled |= one.cancelled;
        if summary.truncated || summary.cancelled {
          break;
        }
      }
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
