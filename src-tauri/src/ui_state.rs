//! Window and session state restored on the next launch (ADR 0062), as
//! JSON in the app's local data directory, written atomically whenever it
//! changes, by a thread of its own: saving syncs the file to the disk, which
//! a build keeping the disk busy can make take a while, and commands that
//! change the state run on the main thread.
//!
//! - **Global** (`state.json`): what's open (a folder or a workspace, ADR
//!   0063), what was opened recently, files' folded regions, the frontend's
//!   window-wide settings (zoom, minimap), and update bookkeeping.
//! - **Per folder or workspace** (`sessions/<key>.json`;
//!   `sessions/no-folder.json` for nothing open): the frontend's layout
//!   (tabs, terminals, layout tabs, windows), the open files, and the active
//!   one. Opening another switches to its session (`workspace::switch`), and
//!   each switch starts a new generation: saves from the workbench of an
//!   earlier one, which would write one folder's layout into another's, are
//!   dropped.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};

use crate::editor::EditorState;
use crate::editor::fold_memory::FileFolds;
use crate::error::CommandError;
use crate::workspace_file::WorkspaceId;

const FILE_NAME: &str = "state.json";
const SESSIONS_DIR: &str = "sessions";
const NO_FOLDER: &str = "no-folder";
/// Largest layout object accepted from the frontend, in bytes of JSON.
pub const MAX_LAYOUT_BYTES: usize = 64 * 1024;
/// Largest window-wide settings object accepted from the frontend.
const MAX_SHARED_BYTES: usize = 4 * 1024;
/// Most folders and workspaces remembered as opened recently.
const MAX_RECENT: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiState {
  pub workspace: Option<WorkspaceId>,
  /// Folders and workspaces opened, most recently first.
  pub recent: Vec<WorkspaceId>,
  /// Files' folded regions, most recently recorded first.
  pub folds: Vec<FileFolds>,
  /// Owned by the frontend: what applies whichever folder is open (zoom,
  /// minimap).
  pub shared: serde_json::Value,
  /// When Flareite last looked for an update of itself at startup, in
  /// seconds since 1970.
  pub last_update_check: Option<u64>,
  /// Why the update installed as Flareite last exited failed, to tell the
  /// user once.
  pub failed_update: Option<String>,
}

/// What's kept for one folder or workspace (or for nothing open).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
  /// What it's for; `None` for nothing open.
  pub workspace: Option<WorkspaceId>,
  pub open_files: Vec<PathBuf>,
  pub active_file: Option<PathBuf>,
  /// Owned by the frontend (where everything is docked, expanded folders,
  /// ...). An empty object for the default layout.
  pub layout: serde_json::Value,
}

/// What `state.json` held before sessions (ADR 0062), to move into the
/// open folder's session.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Legacy {
  open_files: Vec<PathBuf>,
  active_file: Option<PathBuf>,
  layout: serde_json::Value,
}

struct Current {
  session: Session,
  /// Changes with every switch of session.
  generation: u64,
}

pub struct UiStateStore {
  dir: Option<PathBuf>,
  state: Mutex<UiState>,
  current: Mutex<Current>,
  /// When set (benchmark runs), changes are kept in memory only.
  ephemeral: AtomicBool,
  writer: Arc<Writer>,
}

/// Writes files on a thread of its own, the latest contents of each, so
/// changing the state never waits for the disk.
#[derive(Default)]
struct Writer {
  state: Mutex<WriterState>,
  changed: Condvar,
}

#[derive(Default)]
struct WriterState {
  /// The contents to write, by file; `None` removes the file.
  pending: HashMap<PathBuf, Option<Vec<u8>>>,
  /// Writing what it took.
  busy: bool,
  closed: bool,
}

impl Writer {
  fn lock(&self) -> MutexGuard<'_, WriterState> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Starts its thread; without one, writes are made as they're asked.
  fn start() -> Arc<Self> {
    let writer = Arc::new(Self::default());
    let running = writer.clone();
    let started = std::thread::Builder::new()
      .name("ui-state-writer".into())
      .spawn(move || running.run());
    if let Err(error) = started {
      tracing::warn!(%error, "could not start the window state's writer");
      writer.lock().closed = true;
    }
    writer
  }

  fn queue(&self, path: PathBuf, contents: Option<Vec<u8>>) {
    let mut state = self.lock();
    if state.closed {
      drop(state);
      write_now(&path, contents.as_deref());
      return;
    }
    state.pending.insert(path, contents);
    self.changed.notify_all();
  }

  fn run(&self) {
    loop {
      let taken = {
        let mut state = self.lock();
        while state.pending.is_empty() && !state.closed {
          state = self
            .changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
        }
        if state.pending.is_empty() {
          return;
        }
        state.busy = true;
        std::mem::take(&mut state.pending)
      };
      for (path, contents) in taken {
        write_now(&path, contents.as_deref());
      }
      self.lock().busy = false;
      self.changed.notify_all();
    }
  }

  /// Waits for everything queued to be written.
  fn flush(&self) {
    let mut state = self.lock();
    while (state.busy || !state.pending.is_empty()) && !state.closed {
      state = self
        .changed
        .wait(state)
        .unwrap_or_else(PoisonError::into_inner);
    }
  }

  /// Writes what's queued, and the rest as it's asked.
  fn close(&self) {
    self.flush();
    self.lock().closed = true;
    self.changed.notify_all();
  }
}

fn write_now(path: &Path, contents: Option<&[u8]>) {
  let written = match contents {
    Some(bytes) => path
      .parent()
      .map_or(Ok(()), std::fs::create_dir_all)
      .and_then(|()| flareite_workspace::write_file_atomically(path, bytes)),
    None => match std::fs::remove_file(path) {
      Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
      _ => Ok(()),
    },
  };
  if let Err(error) = written {
    tracing::warn!(%error, file = %path.display(), "could not save window state");
  }
}

impl Drop for UiStateStore {
  fn drop(&mut self) {
    self.writer.close();
  }
}

impl UiStateStore {
  pub fn load(data_dir: Option<PathBuf>) -> Self {
    let saved: Option<serde_json::Value> = data_dir
      .as_deref()
      .and_then(|dir| std::fs::read_to_string(dir.join(FILE_NAME)).ok())
      .and_then(|text| {
        serde_json::from_str(&text)
          .inspect_err(|error| tracing::warn!(%error, "ignoring invalid saved state"))
          .ok()
      });
    let parse = |value: &serde_json::Value| -> Option<UiState> {
      serde_json::from_value(value.clone())
        .inspect_err(|error| tracing::warn!(%error, "ignoring invalid saved state"))
        .ok()
    };
    let mut state = saved.as_ref().and_then(parse).unwrap_or_default();
    let legacy: Legacy = saved
      .and_then(|value| serde_json::from_value(value).ok())
      .unwrap_or_default();

    let store = Self {
      dir: data_dir,
      state: Mutex::new(UiState::default()),
      current: Mutex::new(Current {
        session: Session::default(),
        generation: 1,
      }),
      ephemeral: AtomicBool::new(false),
      writer: Writer::start(),
    };
    let workspace = state.workspace.clone();
    let session = match store.read_session(workspace.as_ref()) {
      Some(session) => session,
      // From before sessions: what was saved becomes the folder's.
      None if !legacy.layout.is_null() || !legacy.open_files.is_empty() => {
        if state.shared.is_null() {
          state.shared = legacy.layout.clone();
        }
        let session = Session {
          workspace: workspace.clone(),
          open_files: legacy.open_files,
          active_file: legacy.active_file,
          layout: legacy.layout,
        };
        store.write_session(&session);
        store.write_state(&state);
        session
      }
      None => Session {
        workspace,
        ..Session::default()
      },
    };
    *store.lock_state() = state;
    store.lock_current().session = session;
    store
  }

  fn lock_state(&self) -> MutexGuard<'_, UiState> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn lock_current(&self) -> MutexGuard<'_, Current> {
    self.current.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Stops writing to disk, so a benchmark run leaves the saved session alone.
  pub fn make_ephemeral(&self) {
    self.ephemeral.store(true, Ordering::Relaxed);
  }

  fn writes(&self) -> Option<&Path> {
    self
      .dir
      .as_deref()
      .filter(|_| !self.ephemeral.load(Ordering::Relaxed))
  }

  pub fn get(&self) -> UiState {
    self.lock_state().clone()
  }

  /// Changes the state and writes it to disk if it changed.
  pub fn update(&self, change: impl FnOnce(&mut UiState)) {
    let mut state = self.lock_state();
    let before = state.clone();
    change(&mut state);
    if *state != before {
      self.write_state(&state);
    }
  }

  fn write_state(&self, state: &UiState) {
    if let Some(dir) = self.writes() {
      self.write(dir.join(FILE_NAME), state);
    }
  }

  /// Queues `value` to be written to `file`.
  fn write(&self, file: PathBuf, value: &impl Serialize) {
    match serde_json::to_vec_pretty(value) {
      Ok(bytes) => self.writer.queue(file, Some(bytes)),
      Err(error) => tracing::warn!(%error, "could not save window state"),
    }
  }

  /// Waits for the changes made so far to be on disk, before the app
  /// exits.
  pub fn flush(&self) {
    self.writer.flush();
  }

  /// The local data directory, if there is one.
  pub fn data_dir(&self) -> Option<&Path> {
    self.dir.as_deref()
  }

  /// Puts `workspace` first among those opened recently.
  pub fn note_recent(&self, workspace: &WorkspaceId) {
    self.update(|state| {
      state.recent.retain(|recent| recent != workspace);
      state.recent.insert(0, workspace.clone());
      state.recent.truncate(MAX_RECENT);
    });
  }

  /// Forgets something opened recently.
  pub fn forget_recent(&self, workspace: &WorkspaceId) {
    self.update(|state| state.recent.retain(|recent| recent != workspace));
  }

  /// The open folder's session.
  pub fn session(&self) -> Session {
    self.lock_current().session.clone()
  }

  /// The session's generation, which changes with every switch.
  #[cfg(test)]
  fn generation(&self) -> u64 {
    self.lock_current().generation
  }

  /// Changes the open folder's session and writes it to disk if it changed.
  /// With `generation`, only if the session is still that one; returns
  /// whether it was.
  pub fn update_session(&self, generation: Option<u64>, change: impl FnOnce(&mut Session)) -> bool {
    let mut current = self.lock_current();
    if generation.is_some_and(|generation| generation != current.generation) {
      return false;
    }
    let before = current.session.clone();
    change(&mut current.session);
    if current.session != before {
      self.write_session(&current.session);
    }
    true
  }

  /// Switches to `workspace`'s session (`None`: nothing open's), as saved,
  /// or a new one with `layout` if none is.
  pub fn switch_session(&self, workspace: Option<&WorkspaceId>, layout: serde_json::Value) {
    let session = self.read_session(workspace).unwrap_or_else(|| Session {
      workspace: workspace.cloned(),
      layout,
      ..Session::default()
    });
    let mut current = self.lock_current();
    current.session = session;
    current.generation += 1;
    tracing::info!(workspace = ?workspace, generation = current.generation, "switched session");
  }

  /// Keeps the open session as `workspace`'s: a folder became a workspace,
  /// or a workspace was saved to a file. The old one's file is removed.
  /// The generation stays, since the workbench shows the same session.
  pub fn move_session(&self, workspace: &WorkspaceId) {
    let mut current = self.lock_current();
    let previous = current.session.workspace.replace(workspace.clone());
    self.write_session(&current.session);
    if let (Some(dir), Some(previous)) = (self.writes(), previous)
      && previous != *workspace
    {
      self
        .writer
        .queue(Self::session_file(dir, Some(&previous)), None);
    }
  }

  fn session_file(dir: &Path, workspace: Option<&WorkspaceId>) -> PathBuf {
    let name = workspace.map_or_else(|| NO_FOLDER.to_owned(), WorkspaceId::key);
    dir.join(SESSIONS_DIR).join(format!("{name}.json"))
  }

  /// `workspace`'s session as saved; `None` if there is none (or it's
  /// unreadable, or another's whose name hashes the same).
  fn read_session(&self, workspace: Option<&WorkspaceId>) -> Option<Session> {
    let file = Self::session_file(self.dir.as_deref()?, workspace);
    // As last saved, not as before a write still queued.
    self.writer.flush();
    let text = std::fs::read_to_string(&file).ok()?;
    let session: Session = serde_json::from_str(&text)
      .inspect_err(
        |error| tracing::warn!(%error, file = %file.display(), "ignoring invalid saved session"),
      )
      .ok()?;
    (session.workspace.as_ref() == workspace).then_some(session)
  }

  fn write_session(&self, session: &Session) {
    let Some(dir) = self.writes() else {
      return;
    };
    self.write(Self::session_file(dir, session.workspace.as_ref()), session);
  }
}

/// Records which files are open, after documents are opened, closed, or saved
/// to a new path.
pub fn record_open_files(app: &AppHandle) {
  let state = app.state::<EditorState>();
  let files: Vec<PathBuf> = state
    .lock()
    .documents()
    .filter(|document| !state.is_hidden(document.id()))
    .filter_map(|document| document.path().map(PathBuf::from))
    .collect();
  app
    .state::<UiStateStore>()
    .update_session(None, |session| session.open_files = files);
}

/// Whether `value` is a JSON object of at most `max` bytes.
pub fn is_small_object(value: &serde_json::Value, max: usize) -> bool {
  value.is_object() && value.to_string().len() <= max
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedUi {
  /// The open folder's layout.
  pub layout: serde_json::Value,
  /// What applies whichever folder is open.
  pub shared: serde_json::Value,
  pub active_file: Option<String>,
  /// To send back with each save.
  pub generation: u64,
}

#[tauri::command]
pub fn ui_state_get(store: State<'_, UiStateStore>) -> SavedUi {
  // Nothing saved yet (or something unusable): an empty object.
  let object = |value: serde_json::Value| {
    if value.is_object() {
      value
    } else {
      serde_json::Value::Object(serde_json::Map::new())
    }
  };
  let (session, generation) = {
    let current = store.lock_current();
    (current.session.clone(), current.generation)
  };
  SavedUi {
    layout: object(session.layout),
    shared: object(store.get().shared),
    active_file: session.active_file.map(|path| path.display().to_string()),
    generation,
  }
}

/// Saves the layout, unless the folder changed since the workbench loaded
/// it (`generation`).
#[tauri::command]
pub fn ui_state_save(
  store: State<'_, UiStateStore>,
  layout: serde_json::Value,
  shared: serde_json::Value,
  active_file: Option<String>,
  generation: u64,
) -> Result<(), CommandError> {
  if !is_small_object(&layout, MAX_LAYOUT_BYTES) || !is_small_object(&shared, MAX_SHARED_BYTES) {
    return Err(CommandError::new(
      "invalidLayout",
      "Layout must be a JSON object of at most 64 KiB.",
    ));
  }
  let saved = store.update_session(Some(generation), |session| {
    session.layout = layout;
    session.active_file = active_file.map(PathBuf::from);
  });
  if saved {
    store.update(|state| state.shared = shared);
  } else {
    tracing::debug!(generation, "dropped a layout saved for another folder");
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn folder(path: &str) -> WorkspaceId {
    WorkspaceId::Folder {
      path: PathBuf::from(path),
    }
  }

  #[test]
  fn state_round_trips_through_disk() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    assert_eq!(store.get(), UiState::default());
    store.update(|state| {
      state.workspace = Some(folder("/projects/demo"));
      state.shared = serde_json::json!({ "zoom": 1.5 });
    });
    store.switch_session(Some(&folder("/projects/demo")), serde_json::json!({}));
    store.update_session(None, |session| {
      session.layout = serde_json::json!({ "expanded": ["/projects/demo/src"] });
      session.open_files = vec![PathBuf::from("/projects/demo/a.rs")];
    });
    store.flush();
    let reloaded = UiStateStore::load(Some(dir.path().to_path_buf()));
    assert_eq!(reloaded.get(), store.get());
    assert_eq!(reloaded.session(), store.session());
  }

  #[test]
  fn invalid_state_files_are_ignored() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join(FILE_NAME), "{ not json").expect("write");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    assert_eq!(store.get(), UiState::default());
    assert_eq!(store.session(), Session::default());
  }

  #[test]
  fn each_folder_and_workspace_keeps_its_own_session() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    let (one, two) = (folder("/projects/one"), folder("/projects/two"));
    let file = WorkspaceId::File {
      path: PathBuf::from("/projects/one"),
    };
    store.switch_session(Some(&one), serde_json::json!({}));
    store.update_session(None, |session| {
      session.open_files = vec![PathBuf::from("/projects/one/a.rs")];
    });
    // One without a session starts from the template.
    store.switch_session(Some(&two), serde_json::json!({ "dock": "template" }));
    assert_eq!(
      store.session().layout,
      serde_json::json!({ "dock": "template" })
    );
    assert!(store.session().open_files.is_empty());
    store.update_session(None, |session| {
      session.open_files = vec![PathBuf::from("/projects/two/b.rs")];
    });
    // A workspace file at a folder's path isn't that folder.
    store.switch_session(Some(&file), serde_json::json!({}));
    assert!(store.session().open_files.is_empty());
    store.switch_session(Some(&one), serde_json::json!({}));
    assert_eq!(
      store.session().open_files,
      vec![PathBuf::from("/projects/one/a.rs")]
    );
    store.switch_session(None, serde_json::json!({}));
    assert_eq!(store.session().workspace, None);
    store.switch_session(Some(&two), serde_json::json!({}));
    assert_eq!(
      store.session().open_files,
      vec![PathBuf::from("/projects/two/b.rs")]
    );
  }

  #[test]
  fn a_session_moves_when_its_folder_becomes_a_workspace() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    let one = folder("/projects/one");
    store.switch_session(Some(&one), serde_json::json!({}));
    store.update_session(None, |session| {
      session.layout = serde_json::json!({ "kept": true });
    });
    let untitled = WorkspaceId::Untitled { id: "u1".into() };
    store.move_session(&untitled);
    assert_eq!(store.session().workspace, Some(untitled.clone()));
    // The folder's own session went with it.
    store.switch_session(Some(&one), serde_json::json!({}));
    assert_eq!(store.session().layout, serde_json::json!({}));
    store.switch_session(Some(&untitled), serde_json::json!({}));
    assert_eq!(store.session().layout, serde_json::json!({ "kept": true }));
  }

  #[test]
  fn saves_for_an_earlier_session_are_dropped() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    let before = store.generation();
    store.switch_session(Some(&folder("/projects/one")), serde_json::json!({}));
    assert!(!store.update_session(Some(before), |session| {
      session.layout = serde_json::json!({ "stale": true });
    }));
    assert_eq!(store.session().layout, serde_json::json!({}));
    assert!(store.update_session(Some(store.generation()), |session| {
      session.layout = serde_json::json!({ "fresh": true });
    }));
    assert_eq!(store.session().layout, serde_json::json!({ "fresh": true }));
  }

  #[test]
  fn state_from_before_sessions_becomes_the_folders_session() {
    let dir = tempfile::tempdir().expect("temp dir");
    let legacy = serde_json::json!({
      "workspace": "/projects/demo",
      "openFiles": ["/projects/demo/a.rs"],
      "activeFile": "/projects/demo/a.rs",
      "layout": { "zoom": 1.25, "expanded": ["/projects/demo/src"] },
      "lastUpdateCheck": 7,
    });
    std::fs::write(dir.path().join(FILE_NAME), legacy.to_string()).expect("write");
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    let session = store.session();
    assert_eq!(session.workspace, Some(folder("/projects/demo")));
    assert_eq!(
      session.open_files,
      vec![PathBuf::from("/projects/demo/a.rs")]
    );
    assert_eq!(session.layout["expanded"][0], "/projects/demo/src");
    assert_eq!(store.get().shared["zoom"], 1.25);
    assert_eq!(store.get().last_update_check, Some(7));
    // Moved for good: loading again reads the session file.
    store.flush();
    let reloaded = UiStateStore::load(Some(dir.path().to_path_buf()));
    assert_eq!(reloaded.session(), session);
    let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).expect("read");
    assert!(!text.contains("openFiles"));
  }

  #[test]
  fn writes_are_on_disk_once_flushed_or_dropped() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join(FILE_NAME);
    let store = UiStateStore::load(Some(dir.path().to_path_buf()));
    for zoom in 1..=20 {
      store.update(|state| state.shared = serde_json::json!({ "zoom": zoom }));
    }
    store.flush();
    let text = std::fs::read_to_string(&file).expect("written");
    assert!(text.contains("20"), "the latest: {text}");
    store.update(|state| state.shared = serde_json::json!({ "zoom": 0.5 }));
    drop(store);
    let text = std::fs::read_to_string(&file).expect("written");
    assert!(
      text.contains("0.5"),
      "written before the store went: {text}"
    );
  }

  #[test]
  fn recent_folders_are_most_recent_first() {
    let store = UiStateStore::load(None);
    for name in ["/a", "/b", "/a"] {
      store.note_recent(&folder(name));
    }
    assert_eq!(store.get().recent, vec![folder("/a"), folder("/b")]);
    store.forget_recent(&folder("/a"));
    assert_eq!(store.get().recent, vec![folder("/b")]);
  }
}
