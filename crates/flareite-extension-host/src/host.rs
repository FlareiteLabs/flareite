//! The extension host: discovery, lifecycle, permission decisions, document
//! notifications, extension diagnostics and decorations, and the content of
//! extension status bar items, views, and previews.
//!
//! Lock order: the editor lock (held by the embedder around `sync` and the
//! diagnostics queries, and taken by host functions through
//! [`Embedder::with_editor`]), then the host's state lock. Nothing waits on
//! an extension while holding either; notifications to the embedder are
//! sent after the state lock is released.

#[path = "layout_tabs.rs"]
mod layout_tabs;

pub use layout_tabs::LayoutView;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use flareite_core::{Document, DocumentId, LanguageChoice};
use flareite_text::{TextBuffer, TextSnapshot, Version, map_offset_through};

use crate::api::{self, document_info, to_position};
use crate::bindings::flareite::extension::events::{Event as WitEvent, SelectionChange};
use crate::bindings::flareite::extension::types::{
  ApiError, CommandContext, DocumentInfo, InvokedFrom, PreviewInstance, Range as WitRange,
  TextChange, ViewedFile, Webview as WitWebview, WebviewMessage,
};
use crate::bindings::flareite::extension::views::ExpandingItem;
use crate::bindings::flareite::extension::workspace::FileChanges;
use crate::config::{self, ConfigValue};
use crate::contributions::{LanguageContribution, LanguageServerContribution};
use crate::icons::IconTheme;
use crate::manifest::{self, MANIFEST_FILE, Manifest, WorkbenchEvent};
use crate::marks::{ExtensionMarks, FileMark};
use crate::permissions::{Decision, Decisions, Permission};
use crate::preview::{self, PreviewContent, PreviewInfo};
use crate::processes::ProcessTable;
use crate::prompts::{Prompt, PromptKind, PromptReply};
use crate::runtime::{MemoryPool, Runtime};
use crate::storage::{Scope, Storage};
use crate::usage::{ResourceUsage, Usage};
use crate::viewer_edits::{ByteBuffer, EditError, EditState, Stepped};
use crate::webview::{self, Resource, WebviewInfo, WebviewRecord, WebviewTheme};
use crate::worker::{
  self, Answer, Budgets, Event, Failure, MAX_PENDING_CHANGE_BYTES, MAX_PENDING_PATHS, Queue,
  Request, Setup, Worker,
};
use crate::{
  CommandInfo, ConfiguredSetting, Embedder, ExtensionAnnotation, ExtensionConfiguration,
  ExtensionDecoration, ExtensionDiagnostic, ExtensionLens, ExtensionState, ExtensionStatus,
  HostOptions, Notification, PermissionStatus, Severity, StatusContent, StatusItem, ViewContent,
};

/// Synced versions kept per document, to interpret diagnostics published
/// for slightly older text.
const SYNC_HISTORY: usize = 8;
/// Added to a command's deadlines when waiting for its result, to cover
/// compiling the extension and events queued before it.
const COMMAND_SAFETY_MARGIN: Duration = Duration::from_secs(120);
/// How long shutdown waits for extensions to deactivate.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(1500);
/// Most watches per extension.
pub const MAX_WATCHES: usize = 32;

/// A diagnostic as byte ranges in the text at its set's version.
#[derive(Debug, Clone)]
pub struct StoredDiagnostic {
  pub range: Range<usize>,
  pub severity: Severity,
  pub message: String,
  pub code: Option<String>,
}

struct DiagnosticSet {
  version: Version,
  items: Vec<StoredDiagnostic>,
}

impl DiagnosticSet {
  fn catch_up(&mut self, buffer: &TextBuffer) {
    if !catch_up(
      &mut self.version,
      self.items.iter_mut().map(|item| &mut item.range),
      buffer,
    ) {
      self.items.clear();
    }
  }
}

/// Ranges decorated with one decoration type.
struct DecorationSet {
  version: Version,
  ranges: Vec<Range<usize>>,
}

impl DecorationSet {
  fn catch_up(&mut self, buffer: &TextBuffer) {
    if !catch_up(&mut self.version, self.ranges.iter_mut(), buffer) {
      self.ranges.clear();
    }
  }
}

/// An extension's code lenses in a document.
struct LensSet {
  version: Version,
  /// Each lens's line start, as an empty range so it maps like others.
  anchors: Vec<Range<usize>>,
  lenses: Vec<StoredLens>,
}

/// An extension's line annotations in a document.
struct AnnotationSet {
  version: Version,
  anchors: Vec<Range<usize>>,
  annotations: Vec<(String, Option<String>)>,
}

impl AnnotationSet {
  fn catch_up(&mut self, buffer: &TextBuffer) {
    if !catch_up(&mut self.version, self.anchors.iter_mut(), buffer) {
      self.anchors.clear();
      self.annotations.clear();
    }
  }
}

pub struct StoredLens {
  pub title: String,
  pub tooltip: Option<String>,
  pub command: String,
  pub argument: Option<String>,
}

impl LensSet {
  fn catch_up(&mut self, buffer: &TextBuffer) {
    if !catch_up(&mut self.version, self.anchors.iter_mut(), buffer) {
      self.anchors.clear();
      self.lenses.clear();
    }
  }
}

/// Maps ranges stored at `version` through the edits since, and updates
/// `version`. Returns `false` if the edits are too old to map.
fn catch_up<'a>(
  version: &mut Version,
  ranges: impl Iterator<Item = &'a mut Range<usize>>,
  buffer: &TextBuffer,
) -> bool {
  if *version == buffer.version() {
    return true;
  }
  let mapped = match buffer.edits_since(*version) {
    Some(edits) => {
      for range in ranges {
        let start = map_offset_through(&edits, range.start, true);
        let end = map_offset_through(&edits, range.end, false).max(start);
        *range = start..end;
      }
      true
    }
    None => false,
  };
  *version = buffer.version();
  mapped
}

/// What the host knows about an open document.
struct DocumentRecord {
  info: DocumentInfo,
  /// The path and chosen language `info` was built for.
  path: Option<PathBuf>,
  choice: Option<LanguageChoice>,
  /// Recently synced texts, oldest first; the last is the current one.
  history: VecDeque<TextSnapshot>,
  /// Diagnostics by extension id.
  diagnostics: BTreeMap<String, DiagnosticSet>,
  /// Decorations by extension id and decoration type.
  decorations: BTreeMap<(String, String), DecorationSet>,
  /// Code lenses by extension id.
  lenses: BTreeMap<String, LensSet>,
  /// Line annotations by extension id.
  annotations: BTreeMap<String, AnnotationSet>,
}

impl DocumentRecord {
  fn synced(&self) -> Option<&TextSnapshot> {
    self.history.back()
  }
}

enum Run {
  /// Not running: waiting for an activation event (or a permission
  /// decision, or enabling).
  Idle,
  Running {
    worker: Worker,
    active: bool,
  },
  Failed(String),
}

struct Entry {
  manifest: Arc<Manifest>,
  development: bool,
  config: Arc<RwLock<BTreeMap<String, ConfigValue>>>,
  config_errors: Vec<String>,
  run: Run,
  /// Kept across restarts and reloads of the extension.
  usage: Arc<Usage>,
}

/// A folder that could not be loaded as an extension.
struct Invalid {
  dir: PathBuf,
  development: bool,
  error: String,
}

/// An open preview.
struct PreviewRecord {
  /// The extension's id.
  extension: String,
  info: PreviewInfo,
  content: Arc<PreviewContent>,
  /// The picture files its content shows.
  images: BTreeSet<PathBuf>,
  /// For a viewer, the file open in it. Viewers are the workbench's tabs,
  /// so they stay open when their extension stops (only their content
  /// goes) and aren't listed with the previews.
  file: Option<Viewed>,
  /// For a webview, its page.
  webview: Option<WebviewRecord>,
  /// For a layout's webview or file page pane: its tab and pane. Such a
  /// page is the tab's, so it isn't listed with the previews and stays
  /// when its extension stops. (1.15)
  pane: Option<(crate::layouts::TabId, String)>,
}

/// Most files one extension can have problems in by path (2.2).
pub const MAX_FILES_WITH_PROBLEMS: usize = 1_000;

/// A problem in a file by path (2.2): lines and byte columns in the file as
/// it was checked.
#[derive(Debug, Clone)]
pub struct StoredFileDiagnostic {
  pub start: (u32, u32),
  pub end: (u32, u32),
  pub severity: Severity,
  pub message: String,
  pub code: Option<String>,
}

/// A line and byte column as an offset in `buffer`, moved inside the text:
/// to the last line, the line's end, or a character's start.
fn clamped_offset(buffer: &TextBuffer, (line, column): (u32, u32)) -> usize {
  let lines = buffer.line_count();
  if lines == 0 {
    return 0;
  }
  let line = (line as usize).min(lines - 1);
  let start = buffer.line_start(line);
  let mut offset = (start + column as usize).min(buffer.line_end(line));
  while offset > start && !buffer.is_char_boundary(offset) {
    offset -= 1;
  }
  offset
}

/// A file open in a viewer.
struct Viewed {
  path: PathBuf,
  /// Its content went when its extension stopped: the extension hears of
  /// it again (`viewer-opened`) when it starts.
  stale: bool,
  /// In an editable viewer, the file's bytes once they're changed: kept
  /// while the tab is open, also when its extension stops. (2.2)
  edits: Option<crate::viewer_edits::ByteBuffer>,
  /// The version its bytes are at with no changes: past those of changes
  /// reverted, so a version the extension saw is never seen again.
  base_version: u64,
}

/// A prompt waiting for the user's answer.
struct PendingPrompt {
  id: u64,
  extension: String,
  generation: u64,
  answer: PromptAnswerTo,
}

/// Where a prompt's answer goes.
enum PromptAnswerTo {
  /// The extension, as a `prompt-answered` event.
  Extension,
  /// A thread waiting for it (a program asking for a password).
  Reply(mpsc::Sender<PromptReply>),
}

/// A path an extension watches (`workspace::watch`).
struct Watch {
  id: u64,
  extension: String,
  generation: u64,
  path: PathBuf,
  /// Leaves out changes in what ignore rules leave out, unless the watched
  /// path is in it (`watch-unignored`, 2.8).
  unignored: bool,
  /// For a path outside the open folder, its own watcher. Paths inside it
  /// get the workspace's changes ([`ExtensionHost::files_changed`]).
  own_watcher: Option<flareite_workspace::WorkspaceWatcher>,
}

struct State {
  options: HostOptions,
  decisions: Decisions,
  extensions: Vec<Entry>,
  invalid: Vec<Invalid>,
  documents: HashMap<DocumentId, DocumentRecord>,
  /// Problems in files by path, by extension id (2.2).
  file_diagnostics: BTreeMap<PathBuf, BTreeMap<String, Vec<StoredFileDiagnostic>>>,
  /// Status bar content set by extensions, by extension and item id:
  /// `None` hides the item. Items not here show their manifest text.
  status: BTreeMap<(String, String), Option<StatusContent>>,
  /// View content set by extensions, by full view id.
  views: BTreeMap<String, ViewContent>,
  /// Open previews, by preview id.
  previews: BTreeMap<String, PreviewRecord>,
  /// Explorer marks, by extension id.
  marks: BTreeMap<String, Arc<Vec<FileMark>>>,
  /// The prompt showing, if any.
  prompt: Option<PendingPrompt>,
  /// The file of the editor in use, as the workbench last said.
  active_file: Option<PathBuf>,
  /// Extensions' timers waiting to run.
  timers: Vec<crate::timers::Timer>,
  next_timer: u64,
  next_prompt: u64,
  watches: Vec<Watch>,
  next_watch: u64,
  next_generation: u64,
  shutting_down: bool,
  /// Open layout tabs. (1.15)
  layouts: BTreeMap<crate::layouts::TabId, layout_tabs::LayoutRecord>,
  /// The editor pane in use, when it's a layout's.
  active_pane: Option<layout_tabs::ActivePane>,
  next_pane_webview: u64,
  /// Schemas extensions' code set, by extension id. (1.16)
  schemas: BTreeMap<String, Vec<crate::schemas::RuntimeSchema>>,
  /// What extensions' code changed about their language servers, by
  /// extension id and server name. (1.16)
  servers: BTreeMap<String, BTreeMap<String, crate::language_servers::ServerChanges>>,
}

pub struct Shared {
  me: Weak<Shared>,
  pub embedder: Arc<dyn Embedder>,
  runtime: OnceLock<Result<Arc<Runtime>, String>>,
  /// Where programs' sign-in questions come, started on first use.
  askpass: OnceLock<Option<Arc<crate::askpass::Askpass>>>,
  /// Linear memory of all running extensions.
  memory: Arc<MemoryPool>,
  /// Extensions' stored values and webview tabs' states.
  pub storage: Storage,
  /// The workbench's theme, for webview pages.
  webview_theme: RwLock<WebviewTheme>,
  /// Development extensions' builds.
  builders: crate::development::Builders,
  state: Mutex<State>,
}

/// Notifications collected under the state lock, sent after it is released.
#[derive(Default)]
struct Outbox(Vec<Notification>);

impl Outbox {
  fn push(&mut self, notification: Notification) {
    self.0.push(notification);
  }

  fn send(self, embedder: &dyn Embedder) {
    for notification in self.0 {
      embedder.notify(notification);
    }
  }
}

impl Shared {
  fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// The environment that lets `extension`'s programs ask the user to sign
  /// in, if the embedder can (see [`crate::askpass`]).
  pub fn askpass_env(&self, extension: &str) -> Vec<(String, String)> {
    let Some(program) = self.embedder.askpass_program() else {
      return Vec::new();
    };
    let server = self.askpass.get_or_init(|| {
      crate::askpass::Askpass::start(self.me.clone())
        .inspect_err(|error| tracing::error!(%error, "can't listen for sign-in questions"))
        .ok()
    });
    server
      .as_ref()
      .map(|server| server.env(extension, &program))
      .unwrap_or_default()
  }

  pub fn memory_pool(&self) -> Arc<MemoryPool> {
    self.memory.clone()
  }

  /// The runtime, created on first use.
  pub fn runtime(&self) -> Result<Arc<Runtime>, String> {
    self
      .runtime
      .get_or_init(|| Runtime::new().map(Arc::new))
      .clone()
  }

  pub fn budgets(&self) -> Budgets {
    let limits = &self.lock().options.limits;
    Budgets {
      activation: limits.activation_time,
      command: limits.command_time,
      event: limits.event_time,
      memory: limits.memory_bytes,
    }
  }

  /// Starts the extension at `index` unless it is running, disabled,
  /// waiting for a permission decision, or the host is shutting down.
  fn start(&self, state: &mut State, index: usize, outbox: &mut Outbox) {
    let entry = &state.extensions[index];
    let decision = state.decisions.get(&entry.manifest.id);
    if state.shutting_down
      || entry.manifest.entrypoint.is_none()
      || decision.disabled
      || !decision.pending(&entry.manifest.permissions).is_empty()
      || matches!(entry.run, Run::Running { .. })
    {
      return;
    }
    let granted = decision.effective(&entry.manifest.permissions);
    let queue = Arc::new(Queue::new(
      state.options.limits.queue_capacity,
      entry.usage.clone(),
    ));
    if granted.contains(&Permission::DocumentsRead) {
      let mut infos: Vec<&DocumentInfo> = state
        .documents
        .values()
        .map(|record| &record.info)
        .collect();
      infos.sort_by_key(|info| info.id);
      for info in infos {
        queue.push_document(Event::Opened(info.clone()));
      }
    }
    state.next_generation += 1;
    let setup = Setup {
      manifest: entry.manifest.clone(),
      generation: state.next_generation,
      granted,
      config: entry.config.clone(),
      queue,
      cancel: Arc::new(AtomicBool::new(false)),
      usage: entry.usage.clone(),
      processes: Arc::new(ProcessTable::default()),
    };
    tracing::info!(extension = %setup.manifest.id, "starting extension");
    let worker = worker::spawn(self.me.clone(), setup);
    state.extensions[index].run = Run::Running {
      worker,
      active: false,
    };
    // Fill in again the viewers it showed before it stopped.
    let entry = &state.extensions[index];
    if let Run::Running { worker, .. } = &entry.run {
      let prefix = format!("{}.", entry.manifest.id);
      for (id, record) in &mut state.previews {
        let Some(viewed) = record.file.as_mut().filter(|viewed| viewed.stale) else {
          continue;
        };
        if record.extension != entry.manifest.id {
          continue;
        }
        viewed.stale = false;
        // `<extension id>.<viewer id>/<path>`.
        let Some(local) = id
          .split_once('/')
          .and_then(|(viewer, _)| viewer.strip_prefix(&prefix))
          .map(str::to_owned)
        else {
          continue;
        };
        // Nobody waits for the outcome: a failure leaves the tab without
        // content, and the log says why.
        worker
          .queue
          .push_background(Event::notice(WitEvent::ViewerOpened(ViewedFile {
            viewer: local,
            path: viewed.path.display().to_string(),
          })));
      }
    }
    Self::refill_layouts(state, index);
    outbox.push(Notification::ExtensionsChanged);
  }

  /// Stops the extension at `index` and forgets its diagnostics.
  fn stop(state: &mut State, index: usize, outbox: &mut Outbox) {
    let entry = &mut state.extensions[index];
    if let Run::Running { worker, .. } = std::mem::replace(&mut entry.run, Run::Idle) {
      worker.stop(true);
    }
    let id = entry.manifest.id.clone();
    Self::forget_output(state, &id, outbox);
    outbox.push(Notification::ExtensionsChanged);
  }

  /// Removes what a stopped extension showed: diagnostics, decorations,
  /// status bar content, view content, explorer marks, and previews. Its
  /// watches stop.
  fn forget_output(state: &mut State, id: &str, outbox: &mut Outbox) {
    state.watches.retain(|watch| watch.extension != id);
    outbox.push(crate::language_features::forgotten(id));
    if state.schemas.remove(id).is_some() {
      outbox.push(Notification::SchemasChanged);
    }
    if state.servers.remove(id).is_some() {
      outbox.push(Notification::LanguageServersChanged);
    }
    state.timers.retain(|timer| {
      let mine = timer.extension == id;
      if mine {
        timer.cancel();
      }
      !mine
    });
    if state.marks.remove(id).is_some() {
      outbox.push(Notification::FileMarksChanged);
    }
    if state
      .prompt
      .as_ref()
      .is_some_and(|prompt| prompt.extension == id)
      && let Some(prompt) = state.prompt.take()
    {
      outbox.push(Notification::PromptClosed(prompt.id));
    }
    let before = state.file_diagnostics.len();
    let mut file_problems = false;
    state.file_diagnostics.retain(|_, by_extension| {
      file_problems |= by_extension.remove(id).is_some();
      !by_extension.is_empty()
    });
    if file_problems || state.file_diagnostics.len() != before {
      outbox.push(Notification::FileDiagnosticsChanged);
    }
    for (&document, record) in &mut state.documents {
      if record.diagnostics.remove(id).is_some() {
        outbox.push(Notification::DiagnosticsChanged(document));
      }
      let before = record.decorations.len();
      record
        .decorations
        .retain(|(extension, _), _| extension != id);
      let lenses = record.lenses.remove(id).is_some();
      let annotations = record.annotations.remove(id).is_some();
      if record.decorations.len() != before || lenses || annotations {
        outbox.push(Notification::DecorationsChanged(document));
      }
    }
    let before = state.status.len();
    state.status.retain(|(extension, _), _| extension != id);
    if state.status.len() != before {
      outbox.push(Notification::StatusItemsChanged);
    }
    let prefix = format!("{id}.");
    let views: Vec<String> = state
      .views
      .keys()
      .filter(|view| view.starts_with(&prefix))
      .cloned()
      .collect();
    for view in views {
      state.views.remove(&view);
      outbox.push(Notification::ViewChanged(view));
    }
    let before = state.previews.len();
    state.previews.retain(|_, preview| {
      preview.extension != id || preview.file.is_some() || preview.pane.is_some()
    });
    if state.previews.len() != before {
      outbox.push(Notification::PreviewsChanged);
    }
    Self::forget_layouts(state, id, outbox);
    for (viewer, record) in &mut state.previews {
      if record.extension != id {
        continue;
      }
      let Some(viewed) = record.file.as_mut() else {
        continue;
      };
      viewed.stale = true;
      if !record.content.nodes.is_empty() {
        record.content = Arc::default();
        record.images.clear();
        outbox.push(Notification::PreviewChanged(viewer.clone()));
      }
    }
  }

  /// Extension diagnostics `wanted` selects by range, mapped to the current
  /// text. Call with the editor locked.
  pub fn collect_diagnostics(
    &self,
    document: &Document,
    wanted: impl Fn(&Range<usize>) -> bool,
  ) -> Vec<ExtensionDiagnostic> {
    let mut state = self.lock();
    let names: HashMap<String, String> = state
      .extensions
      .iter()
      .map(|entry| (entry.manifest.id.clone(), entry.manifest.name.clone()))
      .collect();
    let mut found = Vec::new();
    // Problems in its file by path (2.2), where they were.
    if let Some(by_extension) = document
      .path()
      .and_then(|path| state.file_diagnostics.get(path))
    {
      let buffer = document.buffer();
      for (id, items) in by_extension {
        let source = names.get(id).cloned().unwrap_or_else(|| id.clone());
        for item in items {
          let start = clamped_offset(buffer, item.start);
          let range = start..clamped_offset(buffer, item.end).max(start);
          if wanted(&range) {
            found.push(ExtensionDiagnostic {
              range,
              severity: item.severity,
              message: item.message.clone(),
              code: item.code.clone(),
              source: source.clone(),
            });
          }
        }
      }
    }
    let Some(record) = state.documents.get_mut(&document.id()) else {
      return found;
    };
    for (id, set) in &mut record.diagnostics {
      set.catch_up(document.buffer());
      let source = names.get(id).cloned().unwrap_or_else(|| id.clone());
      found.extend(
        set
          .items
          .iter()
          .filter(|item| wanted(&item.range))
          .map(|item| ExtensionDiagnostic {
            range: item.range.clone(),
            severity: item.severity,
            message: item.message.clone(),
            code: item.code.clone(),
            source: source.clone(),
          }),
      );
    }
    found
  }

  /// Replaces an extension's problems in a file by path (2.2); an empty
  /// list removes them. Fails past the most files an extension can have
  /// problems in.
  pub fn store_file_diagnostics(
    &self,
    extension: &str,
    path: PathBuf,
    items: Vec<StoredFileDiagnostic>,
  ) -> Result<(), ApiError> {
    {
      let mut state = self.lock();
      if items.is_empty() {
        if let Some(by_extension) = state.file_diagnostics.get_mut(&path) {
          by_extension.remove(extension);
          if by_extension.is_empty() {
            state.file_diagnostics.remove(&path);
          }
        }
      } else {
        let files = state
          .file_diagnostics
          .values()
          .filter(|by_extension| by_extension.contains_key(extension))
          .count();
        let known = state
          .file_diagnostics
          .get(&path)
          .is_some_and(|by_extension| by_extension.contains_key(extension));
        if !known && files >= MAX_FILES_WITH_PROBLEMS {
          return Err(ApiError::TooLarge(format!(
            "an extension can have problems in at most {MAX_FILES_WITH_PROBLEMS} files"
          )));
        }
        state
          .file_diagnostics
          .entry(path)
          .or_default()
          .insert(extension.to_owned(), items);
      }
    }
    self.embedder.notify(Notification::FileDiagnosticsChanged);
    Ok(())
  }

  /// Removes an extension's problems in every file by path (2.2).
  pub fn clear_file_diagnostics(&self, extension: &str) {
    let changed = {
      let mut state = self.lock();
      let mut changed = false;
      state.file_diagnostics.retain(|_, by_extension| {
        changed |= by_extension.remove(extension).is_some();
        !by_extension.is_empty()
      });
      changed
    };
    if changed {
      self.embedder.notify(Notification::FileDiagnosticsChanged);
    }
  }

  /// Queues `event` for an extension, if this start of it (`generation`)
  /// is still running.
  pub fn deliver(&self, extension: &str, generation: u64, event: Event) {
    let state = self.lock();
    let worker = state
      .extensions
      .iter()
      .find(|entry| entry.manifest.id == extension)
      .and_then(|entry| match &entry.run {
        Run::Running { worker, .. } if worker.generation == generation => Some(worker),
        _ => None,
      });
    if let Some(worker) = worker {
      worker.queue.push_background(event);
    }
  }

  /// The path the user set for one of an extension's programs, if any.
  pub fn program_path(&self, extension: &str, program: &str) -> Option<String> {
    self
      .lock()
      .options
      .programs
      .get(&format!("{extension}.{program}"))
      .filter(|path| !path.trim().is_empty())
      .cloned()
  }

  /// Starts watching `path` (resolved) for an extension. A path outside
  /// the open folder (`outside`) gets a watcher of its own. `unignored`
  /// leaves out changes in what ignore rules leave out (inside the open
  /// folder).
  pub fn add_watch(
    &self,
    extension: &str,
    generation: u64,
    path: PathBuf,
    outside: bool,
    unignored: bool,
  ) -> Result<u64, String> {
    let id = {
      let mut state = self.lock();
      let count = state
        .watches
        .iter()
        .filter(|watch| watch.extension == extension)
        .count();
      if count >= MAX_WATCHES {
        return Err(format!("at most {MAX_WATCHES} watches"));
      }
      state.next_watch += 1;
      state.next_watch
    };
    let watcher = if outside {
      let shared = self.me.clone();
      let watcher = flareite_workspace::WorkspaceWatcher::new(&path, move |changed| {
        if let Some(shared) = shared.upgrade() {
          shared.dispatch_changes(&changed, &[], |watch| watch.id == id);
        }
      })
      .map_err(|error| error.to_string())?;
      Some(watcher)
    } else {
      None
    };
    self.lock().watches.push(Watch {
      id,
      extension: extension.to_owned(),
      generation,
      path,
      unignored,
      own_watcher: watcher,
    });
    Ok(id)
  }

  pub fn remove_watch(&self, extension: &str, id: u64) {
    self
      .lock()
      .watches
      .retain(|watch| watch.extension != extension || watch.id != id);
  }

  /// Runs the commands of the watches `which` picks for the `changed`
  /// paths under them. Paths in one of the `ignored` folders or files (the
  /// topmost that ignore rules leave out) go only to watches that take
  /// them: those not `unignored`, and those watching inside it.
  fn dispatch_changes(
    &self,
    changed: &[PathBuf],
    ignored: &[PathBuf],
    which: impl Fn(&Watch) -> bool,
  ) {
    let ignored: HashSet<&Path> = ignored.iter().map(PathBuf::as_path).collect();
    let changed: Vec<(&PathBuf, Option<&Path>)> = changed
      .iter()
      .map(|path| {
        let under = (!ignored.is_empty())
          .then(|| path.ancestors().find(|folder| ignored.contains(folder)))
          .flatten();
        (path, under)
      })
      .collect();
    let state = self.lock();
    for watch in state.watches.iter().filter(|watch| which(watch)) {
      let mut paths: Vec<String> = changed
        .iter()
        .filter(|(path, under)| {
          path.starts_with(&watch.path)
            && (!watch.unignored || under.is_none_or(|folder| watch.path.starts_with(folder)))
        })
        .map(|(path, _)| path.display().to_string())
        .collect();
      if paths.is_empty() {
        continue;
      }
      paths.sort_unstable();
      paths.dedup();
      let overflow = paths.len() > MAX_PENDING_PATHS;
      if overflow {
        paths.clear();
      }
      let worker = state
        .extensions
        .iter()
        .find(|entry| entry.manifest.id == watch.extension)
        .and_then(|entry| match &entry.run {
          Run::Running { worker, .. } if worker.generation == watch.generation => Some(worker),
          _ => None,
        });
      if let Some(worker) = worker {
        worker
          .queue
          .push_background(Event::notice(WitEvent::FilesChanged(FileChanges {
            watch: watch.id,
            paths,
            overflow,
          })));
      }
    }
  }

  /// Replaces an extension's explorer marks.
  pub fn set_file_marks(&self, extension: &str, marks: Vec<FileMark>) {
    let changed = {
      let mut state = self.lock();
      let before = state.marks.get(extension);
      if before.map_or(marks.is_empty(), |before| **before == marks) {
        false
      } else {
        if marks.is_empty() {
          state.marks.remove(extension);
        } else {
          state.marks.insert(extension.to_owned(), Arc::new(marks));
        }
        true
      }
    };
    if changed {
      self.embedder.notify(Notification::FileMarksChanged);
    }
  }

  /// Sets (or hides, with `None`) one of an extension's status bar items.
  pub fn set_status_item(&self, extension: &str, item: &str, content: Option<StatusContent>) {
    let changed = {
      let mut state = self.lock();
      let key = (extension.to_owned(), item.to_owned());
      if state.status.get(&key) == Some(&content) {
        false
      } else {
        state.status.insert(key, content);
        true
      }
    };
    if changed {
      self.embedder.notify(Notification::StatusItemsChanged);
    }
  }

  /// Changes the content of a view.
  pub fn update_view<R>(&self, full_id: &str, change: impl FnOnce(&mut ViewContent) -> R) -> R {
    let (result, changed) = {
      let mut state = self.lock();
      let content = state.views.entry(full_id.to_owned()).or_default();
      let before = content.clone();
      let result = change(content);
      (result, *content != before)
    };
    if changed {
      self
        .embedder
        .notify(Notification::ViewChanged(full_id.to_owned()));
    }
    result
  }

  /// A view's content, as last set.
  pub fn view_snapshot(&self, full_id: &str) -> ViewContent {
    self.lock().views.get(full_id).cloned().unwrap_or_default()
  }

  /// Shows a prompt for an extension, cancelling the one showing (whose
  /// command runs with `cancelled`). Returns its id.
  pub fn show_prompt(&self, extension: &str, generation: u64, kind: PromptKind) -> u64 {
    self.show(extension, generation, PromptAnswerTo::Extension, kind)
  }

  /// Asks the user something for an extension's program, cancelling the
  /// prompt showing. Returns its id and where the reply arrives; the sender
  /// is dropped if the prompt is withdrawn.
  pub fn ask_user(&self, extension: &str, kind: PromptKind) -> (u64, mpsc::Receiver<PromptReply>) {
    let (sender, receiver) = mpsc::channel();
    // The reply goes to the receiver, not to a run of the extension.
    let id = self.show(extension, 0, PromptAnswerTo::Reply(sender), kind);
    (id, receiver)
  }

  /// Withdraws prompt `id` if it's still showing.
  pub fn withdraw_prompt(&self, id: u64) {
    let withdrawn = {
      let mut state = self.lock();
      if state.prompt.as_ref().is_some_and(|prompt| prompt.id == id) {
        state.prompt.take()
      } else {
        None
      }
    };
    if withdrawn.is_some() {
      self.embedder.notify(Notification::PromptClosed(id));
    }
  }

  fn show(
    &self,
    extension: &str,
    generation: u64,
    answer: PromptAnswerTo,
    kind: PromptKind,
  ) -> u64 {
    let (id, name, replaced) = {
      let mut state = self.lock();
      state.next_prompt += 1;
      let id = state.next_prompt;
      let name = state
        .extensions
        .iter()
        .find(|entry| entry.manifest.id == extension)
        .map_or_else(|| extension.to_owned(), |entry| entry.manifest.name.clone());
      let replaced = state.prompt.replace(PendingPrompt {
        id,
        extension: extension.to_owned(),
        generation,
        answer,
      });
      (id, name, replaced)
    };
    if let Some(replaced) = replaced {
      self.answer_prompt(replaced, PromptReply::Cancelled);
    }
    self.embedder.notify(Notification::Prompt(Prompt {
      id,
      extension: name,
      kind,
    }));
    id
  }

  /// Tells an extension its timer ran out (`timer-fired`) after `delay`,
  /// unless the timer is cleared or the extension stops first. `None` if
  /// the extension has as many timers as it may.
  pub fn set_timer(&self, extension: &str, generation: u64, delay: Duration) -> Option<u64> {
    let (id, wait) = {
      let mut state = self.lock();
      let waiting = state
        .timers
        .iter()
        .filter(|timer| timer.extension == extension)
        .count();
      if waiting >= crate::timers::MAX_TIMERS {
        return None;
      }
      state.next_timer += 1;
      let id = state.next_timer;
      let timer = crate::timers::Timer::new(id, extension.to_owned());
      let wait = timer.waiter(delay);
      state.timers.push(timer);
      (id, wait)
    };
    let shared = self.me.clone();
    let extension = extension.to_owned();
    let started = std::thread::Builder::new()
      .name("extension-timer".into())
      .spawn(move || {
        if !wait() {
          return;
        }
        let Some(shared) = shared.upgrade() else {
          return;
        };
        let due = {
          let mut state = shared.lock();
          let before = state.timers.len();
          state.timers.retain(|timer| timer.id != id);
          state.timers.len() != before
        };
        if due {
          shared.deliver(
            &extension,
            generation,
            Event::notice(WitEvent::TimerFired(id)),
          );
        }
      });
    if let Err(error) = started {
      tracing::error!(%error, "could not start a timer's thread");
      self.lock().timers.retain(|timer| timer.id != id);
      return None;
    }
    Some(id)
  }

  /// Adds or replaces a schema an extension's code set. Returns false if it
  /// already has `room` and this one is new.
  pub fn set_schema(
    &self,
    extension: &str,
    schema: crate::schemas::RuntimeSchema,
    room: usize,
  ) -> bool {
    {
      let mut state = self.lock();
      let schemas = state.schemas.entry(extension.to_owned()).or_default();
      match schemas.iter().position(|known| known.id == schema.id) {
        Some(index) => schemas[index] = schema,
        None if schemas.len() >= room => return false,
        None => schemas.push(schema),
      }
    }
    self.embedder.notify(Notification::SchemasChanged);
    true
  }

  /// Changes what an extension's code set for one of its language
  /// servers, telling the editor if that changed anything.
  pub fn change_server(
    &self,
    extension: &str,
    server: &str,
    change: impl FnOnce(&mut crate::language_servers::ServerChanges),
  ) {
    let changed = {
      let mut state = self.lock();
      let changes = state
        .servers
        .entry(extension.to_owned())
        .or_default()
        .entry(server.to_owned())
        .or_default();
      let before = changes.clone();
      change(changes);
      *changes != before
    };
    if changed {
      self.embedder.notify(Notification::LanguageServersChanged);
    }
  }

  /// Asks the editor to restart a language server's running instances.
  pub fn restart_server(&self, server: &str) {
    self.embedder.notify(Notification::RestartLanguageServer {
      name: server.to_owned(),
    });
  }

  /// Removes a schema an extension's code set; false if it had none.
  pub fn remove_schema(&self, extension: &str, id: &str) -> bool {
    let removed = {
      let mut state = self.lock();
      let Some(schemas) = state.schemas.get_mut(extension) else {
        return false;
      };
      let before = schemas.len();
      schemas.retain(|schema| schema.id != id);
      let removed = schemas.len() != before;
      if schemas.is_empty() {
        state.schemas.remove(extension);
      }
      removed
    };
    if removed {
      self.embedder.notify(Notification::SchemasChanged);
    }
    removed
  }

  /// Cancels an extension's timer; false if it had run or was cancelled.
  pub fn clear_timer(&self, extension: &str, id: u64) -> bool {
    let mut state = self.lock();
    match state
      .timers
      .iter()
      .position(|timer| timer.id == id && timer.extension == extension)
    {
      Some(index) => {
        state.timers.remove(index).cancel();
        true
      }
      None => false,
    }
  }

  /// The file of the editor in use, as the workbench last said.
  pub fn active_file(&self) -> Option<PathBuf> {
    self.lock().active_file.clone()
  }

  /// Whether a loaded extension provides addresses with `scheme`.
  pub fn provides(&self, scheme: &str) -> bool {
    self
      .lock()
      .extensions
      .iter()
      .any(|entry| entry.manifest.contributions.text_provider(scheme).is_some())
  }

  /// Hands the user's reply to a prompt to its extension, or to the thread
  /// waiting for it.
  fn answer_prompt(&self, prompt: PendingPrompt, reply: PromptReply) {
    match prompt.answer {
      PromptAnswerTo::Extension => self.deliver(
        &prompt.extension,
        prompt.generation,
        Event::notice(WitEvent::PromptAnswered(reply.into_answer(prompt.id))),
      ),
      PromptAnswerTo::Reply(sender) => {
        let _ = sender.send(reply);
      }
    }
  }

  /// Opens a preview, or updates its title, and asks to show it. A webview
  /// preview has `page`: the manifest's page, if any.
  pub fn show_preview(
    &self,
    extension: &str,
    info: PreviewInfo,
    page: Option<Option<String>>,
    beside: bool,
  ) {
    let id = info.id.clone();
    let changed = {
      let mut state = self.lock();
      match state.previews.get_mut(&id) {
        Some(record) if record.info == info => false,
        Some(record) => {
          record.info = info;
          true
        }
        None => {
          let webview = page.map(WebviewRecord::new);
          state.previews.insert(
            id.clone(),
            PreviewRecord {
              extension: extension.to_owned(),
              info,
              content: Arc::default(),
              images: BTreeSet::new(),
              file: None,
              webview,
              pane: None,
            },
          );
          true
        }
      }
    };
    if changed {
      self.embedder.notify(Notification::PreviewsChanged);
    }
    self
      .embedder
      .notify(Notification::ShowPreview { id, beside });
  }

  /// The document an open preview shows: `None` if it isn't open.
  pub fn preview_document(&self, id: &str) -> Option<Option<DocumentId>> {
    self
      .lock()
      .previews
      .get(id)
      .map(|record| record.info.document.map(DocumentId::from_raw))
  }

  /// The file open in a viewer: `None` if the viewer isn't open.
  pub fn viewed_file(&self, id: &str) -> Option<PathBuf> {
    Some(self.lock().previews.get(id)?.file.as_ref()?.path.clone())
  }

  /// Up to `length` bytes from `offset` of a viewer's file with its unsaved
  /// changes, and its size: `None` if it has none (read the disk). (2.2)
  pub fn edited_bytes(&self, id: &str, offset: u64, length: u64) -> Option<(u64, Vec<u8>)> {
    let state = self.lock();
    let edits = state.previews.get(id)?.file.as_ref()?.edits.as_ref()?;
    Some((edits.state().size, edits.slice(offset, length).to_vec()))
  }

  /// How a viewer's file stands: `None` if it has no unsaved changes
  /// buffered (it is as on disk). (2.2)
  pub fn viewer_edit_state(&self, id: &str) -> Option<EditState> {
    let state = self.lock();
    Some(
      state
        .previews
        .get(id)?
        .file
        .as_ref()?
        .edits
        .as_ref()?
        .state(),
    )
  }

  /// The version of a viewer's file with no changes buffered. (2.2)
  pub fn viewer_base_version(&self, id: &str) -> u64 {
    let state = self.lock();
    state
      .previews
      .get(id)
      .and_then(|record| record.file.as_ref())
      .map_or(0, |viewed| viewed.base_version)
  }

  /// Runs `change` on a viewer's buffered bytes, reading the file into a
  /// buffer first if needed, and tells the workbench how the file stands
  /// after. `Ok(None)` if the viewer isn't open. (2.2)
  pub fn change_viewer_bytes<R>(
    &self,
    id: &str,
    change: impl FnOnce(&mut ByteBuffer) -> R,
  ) -> Result<Option<R>, EditError> {
    let path = {
      let mut state = self.lock();
      let Some(viewed) = state.previews.get_mut(id).and_then(|r| r.file.as_mut()) else {
        return Ok(None);
      };
      match &mut viewed.edits {
        Some(edits) => {
          let result = change(edits);
          let after = edits.state();
          drop(state);
          self.viewer_edits_changed(id, after);
          return Ok(Some(result));
        }
        None => (viewed.path.clone(), viewed.base_version),
      }
    };
    // Read without the lock: it may be large.
    let buffer = ByteBuffer::read(&path.0, path.1)?;
    let mut state = self.lock();
    let Some(viewed) = state.previews.get_mut(id).and_then(|r| r.file.as_mut()) else {
      return Ok(None);
    };
    let edits = viewed.edits.get_or_insert(buffer);
    let result = change(edits);
    let after = edits.state();
    drop(state);
    self.viewer_edits_changed(id, after);
    Ok(Some(result))
  }

  fn viewer_edits_changed(&self, id: &str, state: EditState) {
    self.embedder.notify(Notification::ViewerEditsChanged {
      id: id.to_owned(),
      state,
    });
  }

  /// Undoes (or redoes) the last change to a viewer's file; `None` if
  /// there's nothing to undo or the viewer isn't open. (2.2)
  pub fn step_viewer(&self, id: &str, undo: bool) -> Option<(Stepped, EditState)> {
    let (stepped, after) = {
      let mut state = self.lock();
      let edits = state.previews.get_mut(id)?.file.as_mut()?.edits.as_mut()?;
      let stepped = if undo { edits.undo() } else { edits.redo() }?;
      (stepped, edits.state())
    };
    self.viewer_edits_changed(id, after);
    Some((stepped, after))
  }

  /// Replaces an open preview's content; false if it isn't open.
  pub fn set_preview_content(
    &self,
    id: &str,
    content: PreviewContent,
    images: BTreeSet<PathBuf>,
  ) -> bool {
    let changed = {
      let mut state = self.lock();
      let Some(record) = state.previews.get_mut(id) else {
        return false;
      };
      if *record.content == content {
        false
      } else {
        record.content = Arc::new(content);
        record.images = images;
        true
      }
    };
    if changed {
      self
        .embedder
        .notify(Notification::PreviewChanged(id.to_owned()));
    }
    true
  }

  /// Tells pages that a stored value changed, and the workbench that the
  /// extension's stored size did.
  pub fn storage_changed(
    &self,
    extension: &str,
    scope: &Scope,
    key: &str,
    value: Option<String>,
    source: Option<&str>,
  ) {
    self.embedder.notify(Notification::StorageChanged {
      extension: extension.to_owned(),
      scope: Some(
        match scope {
          Scope::Global => "global",
          Scope::Workspace(_) => "workspace",
        }
        .to_owned(),
      ),
      key: Some(key.to_owned()),
      value,
      source: source.map(str::to_owned),
    });
    self.embedder.notify(Notification::ExtensionsChanged);
  }

  /// Replaces the page an open webview shows; false if it isn't open.
  pub fn set_webview_html(&self, id: &str, html: String) -> bool {
    {
      let mut state = self.lock();
      let Some(webview) = state
        .previews
        .get_mut(id)
        .and_then(|record| record.webview.as_mut())
      else {
        return false;
      };
      webview.html = Some(html.into());
      webview.version += 1;
    }
    self
      .embedder
      .notify(Notification::WebviewChanged(id.to_owned()));
    true
  }

  /// Sends a message (JSON text) to an open webview's page; false if it
  /// isn't open.
  pub fn post_webview_message(&self, id: &str, message: String) -> bool {
    let open = self
      .lock()
      .previews
      .get(id)
      .is_some_and(|record| record.webview.is_some());
    if open {
      self.embedder.notify(Notification::WebviewMessage {
        id: id.to_owned(),
        message,
      });
    }
    open
  }

  /// Closes a preview, if it's open.
  pub fn close_preview(&self, id: &str) {
    let removed = self.lock().previews.remove(id);
    if removed.is_some_and(|record| record.file.is_none() && record.pane.is_none()) {
      self.embedder.notify(Notification::PreviewsChanged);
    }
  }

  pub fn worker_active(&self, id: &str, generation: u64) {
    let mut state = self.lock();
    let Some(entry) = state
      .extensions
      .iter_mut()
      .find(|entry| entry.manifest.id == id)
    else {
      return;
    };
    if let Run::Running { worker, active } = &mut entry.run
      && worker.generation == generation
    {
      *active = true;
      tracing::info!(extension = %id, "extension active");
      drop(state);
      self.embedder.notify(Notification::ExtensionsChanged);
    }
  }

  pub fn worker_finished(&self, id: &str, generation: u64, outcome: Result<(), Failure>) {
    let mut outbox = Outbox::default();
    let mut reply = None;
    {
      let mut state = self.lock();
      let index = state.extensions.iter().position(|entry| {
        entry.manifest.id == id
          && matches!(&entry.run, Run::Running { worker, .. } if worker.generation == generation)
      });
      if let Some(index) = index {
        let entry = &mut state.extensions[index];
        let name = entry.manifest.name.clone();
        let (run, stopped) = match outcome {
          Ok(()) => (Run::Idle, "The extension stopped.".to_owned()),
          Err(failure) => {
            tracing::warn!(extension = %id, reason = %failure.reason, "extension failed");
            reply = failure.reply.map(|reply| (reply, failure.reason.clone()));
            outbox.push(Notification::ExtensionFailed {
              id: id.to_owned(),
              name,
              reason: failure.reason.clone(),
            });
            let stopped = format!("The extension stopped: {}", failure.reason);
            (Run::Failed(failure.reason), stopped)
          }
        };
        if let Run::Running { worker, .. } = std::mem::replace(&mut entry.run, run) {
          worker.queue.stop(&stopped);
        }
        Self::forget_output(&mut state, id, &mut outbox);
        outbox.push(Notification::ExtensionsChanged);
      } else if let Err(failure) = outcome {
        // Stopped or restarted meanwhile.
        reply = failure.reply.map(|reply| (reply, failure.reason));
      }
    }
    if let Some((reply, reason)) = reply {
      reply.fail(&format!("The extension stopped: {reason}"));
    }
    outbox.send(self.embedder.as_ref());
  }

  /// Brings the host's view of `document` up to date and notifies
  /// extensions that read documents. Called with the editor locked.
  pub fn sync(&self, document: &Document) {
    let mut outbox = Outbox::default();
    {
      let mut guard = self.lock();
      let state = &mut *guard;
      if state.shutting_down {
        return;
      }
      let id = document.id();
      let buffer = document.buffer();
      // Most syncs (every view) find nothing new.
      if let Some(record) = state.documents.get(&id)
        && record.info.version == document.version().get()
        && record.info.dirty == document.is_dirty()
        && record.path.as_deref() == document.path()
        && record.choice.as_ref() == document.language_choice()
      {
        return;
      }
      // Renamed, moved, saved under another name, or set to another
      // language: to extensions, the document at the old path closed and one
      // at the new path opened (its language may differ), so their
      // diagnostics for it are dropped.
      if let Some(record) = state.documents.get(&id)
        && (record.path.as_deref() != document.path()
          || record.choice.as_ref() != document.language_choice())
      {
        state.documents.remove(&id);
        for entry in &state.extensions {
          if let Run::Running { worker, .. } = &entry.run
            && worker.reads_documents()
          {
            worker.queue.push_document(Event::Closed(id.get()));
          }
        }
      }
      let info = document_info(self, document);
      match state.documents.get_mut(&id) {
        None => {
          let language = info.language.clone();
          state.documents.insert(
            id,
            DocumentRecord {
              info: info.clone(),
              path: document.path().map(Path::to_path_buf),
              choice: document.language_choice().cloned(),
              history: VecDeque::from([buffer.snapshot()]),
              diagnostics: BTreeMap::new(),
              decorations: BTreeMap::new(),
              lenses: BTreeMap::new(),
              annotations: BTreeMap::new(),
            },
          );
          for entry in &state.extensions {
            if let Run::Running { worker, .. } = &entry.run
              && worker.reads_documents()
            {
              worker.queue.push_document(Event::Opened(info.clone()));
            }
          }
          if let Some(language) = language {
            let wanting: Vec<usize> = (0..state.extensions.len())
              .filter(|&index| {
                state.extensions[index]
                  .manifest
                  .activates_for_language(&language)
              })
              .collect();
            for index in wanting {
              self.start(state, index, &mut outbox);
            }
          }
        }
        Some(record) => {
          let synced_version = record.synced().map(TextSnapshot::version);
          record.info = info.clone();
          record.path = document.path().map(Path::to_path_buf);
          record.choice = document.language_choice().cloned();
          if synced_version != Some(buffer.version()) {
            let readers: Vec<&Worker> = state
              .extensions
              .iter()
              .filter_map(|entry| match &entry.run {
                Run::Running { worker, .. } if worker.reads_documents() => Some(worker),
                _ => None,
              })
              .collect();
            let changes = synced_version
              .filter(|_| !readers.is_empty())
              .and_then(|version| buffer.edits_since(version))
              .map(|edits| {
                edits
                  .into_iter()
                  .map(|edit| TextChange {
                    range: WitRange {
                      start: point(edit.start_point),
                      end: point(edit.old_end_point),
                    },
                    text: edit.text,
                  })
                  .collect::<Vec<_>>()
              })
              .filter(|changes| {
                changes
                  .iter()
                  .map(|change| change.text.len())
                  .sum::<usize>()
                  <= MAX_PENDING_CHANGE_BYTES
              });
            if record.history.len() == SYNC_HISTORY {
              record.history.pop_front();
            }
            record.history.push_back(buffer.snapshot());
            for worker in readers {
              worker.queue.push_document(Event::Changed {
                document: id.get(),
                version: info.version,
                changes: changes.clone(),
              });
            }
          }
        }
      }
    }
    outbox.send(self.embedder.as_ref());
  }

  /// Stores an extension's diagnostics, converting their ranges in the
  /// text at `version`: the current text, or a recently synced one.
  /// Called with the editor locked.
  pub fn store_diagnostics(
    &self,
    document: &Document,
    extension: &str,
    version: u64,
    convert: impl FnOnce(&TextBuffer) -> Result<Vec<StoredDiagnostic>, ApiError>,
  ) -> Result<(), ApiError> {
    let mut state = self.lock();
    let (items, at, record) = Self::convert_at(&mut state, document, extension, version, convert)?;
    record
      .diagnostics
      .insert(extension.to_owned(), DiagnosticSet { version: at, items });
    Ok(())
  }

  /// Stores an extension's ranges for one decoration type, like
  /// [`Self::store_diagnostics`].
  pub fn store_decorations(
    &self,
    document: &Document,
    extension: &str,
    decoration: &str,
    version: u64,
    convert: impl FnOnce(&TextBuffer) -> Result<Vec<Range<usize>>, ApiError>,
  ) -> Result<(), ApiError> {
    let mut state = self.lock();
    let (ranges, at, record) = Self::convert_at(&mut state, document, extension, version, convert)?;
    let key = (extension.to_owned(), decoration.to_owned());
    if ranges.is_empty() {
      record.decorations.remove(&key);
    } else {
      record.decorations.insert(
        key,
        DecorationSet {
          version: at,
          ranges,
        },
      );
    }
    Ok(())
  }

  /// Stores an extension's code lenses, each at the start of a line given
  /// as an offset into the text at `version`, like [`Self::store_diagnostics`].
  pub fn store_lenses(
    &self,
    document: &Document,
    extension: &str,
    version: u64,
    convert: impl FnOnce(&TextBuffer) -> Result<Vec<(usize, StoredLens)>, ApiError>,
  ) -> Result<(), ApiError> {
    let mut state = self.lock();
    let (lenses, at, record) = Self::convert_at(&mut state, document, extension, version, convert)?;
    if lenses.is_empty() {
      record.lenses.remove(extension);
    } else {
      let (anchors, lenses) = lenses
        .into_iter()
        .map(|(offset, lens)| (offset..offset, lens))
        .unzip();
      record.lenses.insert(
        extension.to_owned(),
        LensSet {
          version: at,
          anchors,
          lenses,
        },
      );
    }
    Ok(())
  }

  /// Stores an extension's line annotations, each at the start of a line
  /// given as an offset into the text at `version`.
  pub fn store_annotations(
    &self,
    document: &Document,
    extension: &str,
    version: u64,
    convert: impl FnOnce(&TextBuffer) -> Result<Vec<(usize, String, Option<String>)>, ApiError>,
  ) -> Result<(), ApiError> {
    let mut state = self.lock();
    let (found, at, record) = Self::convert_at(&mut state, document, extension, version, convert)?;
    if found.is_empty() {
      record.annotations.remove(extension);
    } else {
      let (anchors, annotations) = found
        .into_iter()
        .map(|(offset, text, tooltip)| (offset..offset, (text, tooltip)))
        .unzip();
      record.annotations.insert(
        extension.to_owned(),
        AnnotationSet {
          version: at,
          anchors,
          annotations,
        },
      );
    }
    Ok(())
  }

  /// Converts with the text at `version` (current or recently synced) for
  /// a running extension.
  fn convert_at<'s, T>(
    state: &'s mut State,
    document: &Document,
    extension: &str,
    version: u64,
    convert: impl FnOnce(&TextBuffer) -> Result<T, ApiError>,
  ) -> Result<(T, Version, &'s mut DocumentRecord), ApiError> {
    let current = document.version().get();
    let running = state
      .extensions
      .iter()
      .any(|entry| entry.manifest.id == extension && matches!(entry.run, Run::Running { .. }));
    if !running {
      return Err(ApiError::InvalidArgument(
        "the extension is not running".into(),
      ));
    }
    let record = state
      .documents
      .get_mut(&document.id())
      .ok_or(ApiError::UnknownDocument)?;
    if version == current {
      let converted = convert(document.buffer())?;
      return Ok((converted, document.version(), record));
    }
    let snapshot = record
      .history
      .iter()
      .find(|snapshot| snapshot.version().get() == version)
      .ok_or(ApiError::StaleVersion(current))?;
    let at = snapshot.version();
    let converted = convert(&TextBuffer::from_snapshot(snapshot))?;
    Ok((converted, at, record))
  }
}

fn point(point: flareite_text::TextPoint) -> crate::bindings::flareite::extension::types::Position {
  crate::bindings::flareite::extension::types::Position {
    line: u32::try_from(point.row).unwrap_or(u32::MAX),
    column: u32::try_from(point.column).unwrap_or(u32::MAX),
  }
}

/// A command run waiting for its result.
pub struct Ticket<T> {
  receiver: Receiver<Result<T, String>>,
  timeout: Duration,
}

/// The ticket of a command, or of an event someone waits for.
pub type CommandTicket = Ticket<()>;

impl Ticket<()> {
  /// A ticket for nothing to run.
  pub(crate) fn done() -> Self {
    let (reply, receiver) = mpsc::channel();
    let _ = reply.send(Ok(()));
    Self {
      receiver,
      timeout: Duration::ZERO,
    }
  }
}

impl<T: Send + 'static> Ticket<T> {
  /// A ticket whose answer is `then` of this one's: `then` runs on a
  /// thread of its own once this one's answer comes.
  pub(crate) fn then<U: Send + 'static>(
    self,
    then: impl FnOnce(T) -> Result<U, String> + Send + 'static,
  ) -> Ticket<U> {
    let (reply, receiver) = mpsc::channel();
    let timeout = self.timeout;
    let spawned = std::thread::Builder::new()
      .name("extension-ticket".into())
      .spawn(move || {
        let _ = reply.send(self.wait().and_then(then));
      });
    if let Err(error) = spawned {
      tracing::error!(%error, "could not wait for an extension");
    }
    Ticket { receiver, timeout }
  }

  /// Waits for the answer, but at most `limit`.
  pub fn wait_within(self, limit: Duration) -> Result<T, String> {
    match self.receiver.recv_timeout(self.timeout.min(limit)) {
      Ok(result) => result,
      Err(mpsc::RecvTimeoutError::Timeout) => Err("The extension took too long.".into()),
      Err(mpsc::RecvTimeoutError::Disconnected) => Err("The extension stopped.".into()),
    }
  }

  /// Waits for the command to finish. Fails with the extension's error, or
  /// if the extension stops.
  ///
  /// Every call into the extension has its own deadline, and the worker
  /// always replies, so this normally returns within those deadlines plus
  /// the time to compile the extension (which can't be interrupted). The
  /// timeout is only a safety net against a host bug.
  pub fn wait(self) -> Result<T, String> {
    match self.receiver.recv_timeout(self.timeout) {
      Ok(result) => result,
      Err(mpsc::RecvTimeoutError::Timeout) => Err("The extension did not respond.".into()),
      Err(mpsc::RecvTimeoutError::Disconnected) => Err("The extension stopped.".into()),
    }
  }
}

/// What a permission allows, for asking the user: for language servers,
/// the commands that would run, and for processes, the programs.
fn describe(permission: Permission, manifest: &Manifest) -> String {
  let description = permission.description();
  let contributions = &manifest.contributions;
  let programs: Vec<String> = match permission {
    Permission::LanguageServers => contributions
      .language_servers
      .iter()
      .map(|server| server.command_line())
      .collect(),
    Permission::Processes => contributions
      .programs
      .iter()
      .map(|program| match &program.workspace {
        Some(workspace) => format!("{} (or the folder's {workspace})", program.command),
        None => program.command.clone(),
      })
      .collect(),
    _ => return description.to_owned(),
  };
  format!("{description}: {}", programs.join("; "))
}

/// Loads and runs extensions for an editor. See the crate documentation.
pub struct ExtensionHost {
  pub(crate) shared: Arc<Shared>,
}

impl ExtensionHost {
  /// Creates a host. Nothing is loaded until [`Self::load`].
  pub fn new(embedder: Arc<dyn Embedder>, options: HostOptions) -> Self {
    let decisions = Decisions::load(options.permissions_file.clone());
    let memory = Arc::new(MemoryPool::new(options.limits.total_memory_bytes));
    let shared = Arc::new_cyclic(|me| Shared {
      me: me.clone(),
      embedder,
      runtime: OnceLock::new(),
      askpass: OnceLock::new(),
      memory,
      storage: Storage::new(options.storage_dir.clone()),
      webview_theme: RwLock::new(WebviewTheme::default()),
      builders: crate::development::Builders::default(),
      state: Mutex::new(State {
        options,
        decisions,
        extensions: Vec::new(),
        invalid: Vec::new(),
        documents: HashMap::new(),
        status: BTreeMap::new(),
        views: BTreeMap::new(),
        previews: BTreeMap::new(),
        marks: BTreeMap::new(),
        prompt: None,
        next_prompt: 0,
        active_file: None,
        timers: Vec::new(),
        next_timer: 0,
        watches: Vec::new(),
        next_watch: 0,
        next_generation: 0,
        shutting_down: false,
        layouts: BTreeMap::new(),
        active_pane: None,
        next_pane_webview: 0,
        file_diagnostics: BTreeMap::new(),
        schemas: BTreeMap::new(),
        servers: BTreeMap::new(),
      }),
    });
    Self { shared }
  }

  /// (Re)discovers extensions and starts those that activate on startup or
  /// for an open document's language. Running extensions are restarted.
  /// Reads the disk; call without holding the editor lock.
  pub fn load(&self) {
    let (dirs, editor_version) = {
      let state = self.shared.lock();
      let mut dirs: Vec<(PathBuf, bool)> = state
        .options
        .development
        .iter()
        .map(|dir| (dir.clone(), true))
        .collect();
      if let Some(root) = &state.options.extensions_dir {
        dirs.extend(installed_dirs(root).into_iter().map(|dir| (dir, false)));
      }
      (dirs, state.options.editor_version.clone())
    };
    let mut loaded: Vec<(Manifest, bool)> = Vec::new();
    let mut invalid = Vec::new();
    for (dir, development) in dirs {
      match manifest::load(&dir, &editor_version, development) {
        Ok(manifest) => {
          if loaded.iter().any(|(other, _)| other.id == manifest.id) {
            invalid.push(Invalid {
              dir,
              development,
              error: format!(
                "another extension with the id {:?} is already loaded",
                manifest.id
              ),
            });
          } else {
            tracing::info!(extension = %manifest.id, version = %manifest.version, development, "found extension");
            loaded.push((manifest, development));
          }
        }
        Err(error) => {
          tracing::warn!(dir = %dir.display(), %error, "invalid extension");
          invalid.push(Invalid {
            dir,
            development,
            error: error.to_string(),
          });
        }
      }
    }
    loaded.sort_by_key(|(manifest, _)| manifest.name.to_lowercase());

    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      if state.shutting_down {
        return;
      }
      for index in 0..state.extensions.len() {
        Shared::stop(&mut state, index, &mut outbox);
      }
      let mut usages: HashMap<String, Arc<Usage>> = state
        .extensions
        .drain(..)
        .map(|entry| (entry.manifest.id.clone(), entry.usage))
        .collect();
      state.extensions = loaded
        .into_iter()
        .map(|(manifest, development)| {
          let (values, config_errors) = config::resolve(
            &manifest.configuration,
            state.options.settings.get(&manifest.id),
          );
          let usage = usages.remove(&manifest.id).unwrap_or_default();
          Entry {
            manifest: Arc::new(manifest),
            development,
            config: Arc::new(RwLock::new(values)),
            config_errors,
            run: Run::Idle,
            usage,
          }
        })
        .collect();
      state.invalid = invalid;
      self.start_wanted(&mut state, &mut outbox);
      outbox.push(Notification::ExtensionsChanged);
    }
    outbox.send(self.shared.embedder.as_ref());
    self.start_for_folder(None);
    self.sync_builders();
  }

  pub(crate) fn from_shared(shared: Arc<Shared>) -> Self {
    Self { shared }
  }

  /// Starts, replaces, and stops development extensions' builders to match
  /// their manifests' `[build]`s. Reads the disk.
  fn sync_builders(&self) {
    let dirs = {
      let state = self.shared.lock();
      if state.shutting_down {
        return;
      }
      if state.options.builds {
        state.options.development.clone()
      } else {
        Vec::new()
      }
    };
    let folders = dirs
      .into_iter()
      .map(|dir| {
        let planned = match manifest::read_build_plan(&dir) {
          Ok(Some(plan)) => crate::development::Planned::Plan(plan),
          Ok(None) => crate::development::Planned::None,
          Err(error) => {
            tracing::debug!(dir = %dir.display(), %error, "can't read the build");
            crate::development::Planned::Unreadable
          }
        };
        (dir, planned)
      })
      .collect();
    self.shared.builders.sync(&self.shared.me, folders);
  }

  /// Builds a development extension (its manifest's `[build]`) and loads
  /// it again after, as when a file in its folder changes. If it's
  /// building, it builds again after. Returns whether it has a build.
  pub fn build_development(&self, dir: &Path) -> bool {
    self.shared.builders.build(dir)
  }

  /// Loads a development extension's folder again after it was built:
  /// reads its manifest and restarts it if it was running. Unless
  /// `changed`, only if it isn't loaded (it may have lacked the entry point
  /// the build made). Other extensions are left alone, unless the folder
  /// becomes valid or invalid or changes its id: then all are rediscovered.
  pub(crate) fn reload_development(&self, dir: &Path, changed: bool) {
    let editor_version = {
      let state = self.shared.lock();
      if state.shutting_down || !state.options.development.iter().any(|d| d == dir) {
        return;
      }
      let loaded = state
        .extensions
        .iter()
        .any(|entry| entry.development && entry.manifest.dir == dir);
      if loaded && !changed {
        return;
      }
      state.options.editor_version.clone()
    };
    let loaded = manifest::load(dir, &editor_version, true);
    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      if state.shutting_down {
        return;
      }
      let index = state
        .extensions
        .iter()
        .position(|entry| entry.development && entry.manifest.dir == dir);
      match (index, loaded) {
        (Some(index), Ok(manifest)) if manifest.id == state.extensions[index].manifest.id => {
          tracing::info!(extension = %manifest.id, version = %manifest.version, "loading the new build");
          let restart = !matches!(state.extensions[index].run, Run::Idle);
          Shared::stop(&mut state, index, &mut outbox);
          let (values, config_errors) = config::resolve(
            &manifest.configuration,
            state.options.settings.get(&manifest.id),
          );
          let entry = &mut state.extensions[index];
          entry.manifest = Arc::new(manifest);
          entry.config = Arc::new(RwLock::new(values));
          entry.config_errors = config_errors;
          if restart {
            self.shared.start(&mut state, index, &mut outbox);
          }
          self.start_wanted(&mut state, &mut outbox);
          state
            .extensions
            .sort_by_key(|entry| entry.manifest.name.to_lowercase());
        }
        (None, Err(error)) if state.invalid.iter().any(|invalid| invalid.dir == dir) => {
          tracing::warn!(dir = %dir.display(), %error, "invalid extension");
          for invalid in &mut state.invalid {
            if invalid.dir == dir {
              invalid.error = error.to_string();
            }
          }
        }
        _ => {
          drop(state);
          self.load();
          return;
        }
      }
      outbox.push(Notification::ExtensionsChanged);
    }
    outbox.send(self.shared.embedder.as_ref());
    self.start_for_folder(None);
    // Its `[build]` may have changed.
    self.sync_builders();
  }

  /// Starts idle extensions that activate on startup or for the language
  /// of an open document.
  fn start_wanted(&self, state: &mut State, outbox: &mut Outbox) {
    let languages: Vec<String> = state
      .documents
      .values()
      .filter_map(|record| record.info.language.clone())
      .collect();
    for index in 0..state.extensions.len() {
      let manifest = &state.extensions[index].manifest;
      let wanted = manifest.activates_on_startup()
        || languages
          .iter()
          .any(|language| manifest.activates_for_language(language));
      if wanted && matches!(state.extensions[index].run, Run::Idle) {
        self.shared.start(state, index, outbox);
      }
    }
  }

  /// Applies new options: rediscovers extensions if the folders changed,
  /// and updates configuration values in place otherwise.
  pub fn configure(&self, options: HostOptions) {
    let reload = {
      let mut guard = self.shared.lock();
      let state = &mut *guard;
      let reload = state.options.extensions_dir != options.extensions_dir
        || state.options.development != options.development
        || state.options.builds != options.builds;
      state.options = options;
      for entry in &mut state.extensions {
        let (values, errors) = config::resolve(
          &entry.manifest.configuration,
          state.options.settings.get(&entry.manifest.id),
        );
        let changed = {
          let mut config = entry.config.write().unwrap_or_else(PoisonError::into_inner);
          let changed = *config != values;
          *config = values;
          changed
        };
        entry.config_errors = errors;
        // Tell it, if it's running and wants to know.
        if changed
          && entry.manifest.hears(WorkbenchEvent::ConfigurationChanged)
          && let Run::Running { worker, .. } = &entry.run
        {
          worker
            .queue
            .push_background(Event::notice(WitEvent::ConfigurationChanged));
        }
      }
      reload
    };
    if reload {
      self.load();
    } else {
      self.shared.embedder.notify(Notification::ExtensionsChanged);
    }
  }

  /// Calls `f` with the manifest of each extension that may run: enabled,
  /// with no permission waiting for the user, and not failed. (1.18)
  pub(crate) fn each_usable(&self, mut f: impl FnMut(&Manifest)) {
    let state = self.shared.lock();
    for entry in &state.extensions {
      let decision = state.decisions.get(&entry.manifest.id);
      if decision.disabled
        || !decision.pending(&entry.manifest.permissions).is_empty()
        || matches!(entry.run, Run::Failed(_))
      {
        continue;
      }
      f(&entry.manifest);
    }
  }

  pub fn statuses(&self) -> Vec<ExtensionStatus> {
    let builds = self.shared.builders.statuses();
    let state = self.shared.lock();
    let mut statuses: Vec<ExtensionStatus> = state
      .extensions
      .iter()
      .map(|entry| {
        let manifest = &entry.manifest;
        let decision = state.decisions.get(&manifest.id);
        let (status, error) = match &entry.run {
          _ if decision.disabled => (ExtensionState::Disabled, None),
          Run::Idle if !decision.pending(&manifest.permissions).is_empty() => {
            (ExtensionState::AwaitingPermission, None)
          }
          _ if manifest.entrypoint.is_none() => (ExtensionState::Ready, None),
          Run::Idle => (ExtensionState::Inactive, None),
          Run::Running { active: false, .. } => (ExtensionState::Starting, None),
          Run::Running { active: true, .. } => (ExtensionState::Active, None),
          Run::Failed(reason) => (ExtensionState::Failed, Some(reason.clone())),
        };
        ExtensionStatus {
          id: manifest.id.clone(),
          name: manifest.name.clone(),
          version: manifest.version.to_string(),
          description: manifest.description.clone(),
          author: manifest.author.clone(),
          has_icon: manifest.icon.is_some(),
          has_readme: manifest.readme.is_some(),
          path: manifest.dir.to_string_lossy().into_owned(),
          development: entry.development,
          state: status,
          error,
          permissions: manifest
            .permissions
            .iter()
            .map(|&permission| PermissionStatus {
              permission,
              description: describe(permission, manifest),
              granted: decision.granted.contains(&permission),
              decided: decision.granted.contains(&permission)
                || decision.denied.contains(&permission),
            })
            .collect(),
          commands: manifest
            .commands
            .iter()
            .map(|command| CommandInfo {
              id: command.id.clone(),
              title: command.title.clone(),
              category: command.category.clone(),
              hidden: command.hidden,
            })
            .collect(),
          config_errors: entry.config_errors.clone(),
          has_settings: !manifest.configuration.is_empty(),
          contributions: manifest.contributions.clone(),
          usage: {
            let mut usage = entry.usage.snapshot();
            if !matches!(entry.run, Run::Running { .. }) {
              usage.memory_bytes = 0;
            }
            usage
          },
          stored_bytes: self.shared.storage.usage(&manifest.id),
          secrets: self.shared.storage.secret_keys(&manifest.id).len(),
          build: builds
            .get(&manifest.dir)
            .filter(|_| entry.development)
            .cloned(),
        }
      })
      .collect();
    statuses.extend(state.invalid.iter().map(|invalid| {
      let name = invalid.dir.file_name().map_or_else(
        || invalid.dir.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
      );
      ExtensionStatus {
        id: invalid.dir.to_string_lossy().into_owned(),
        name,
        version: String::new(),
        description: String::new(),
        author: None,
        has_icon: false,
        has_readme: false,
        path: invalid.dir.to_string_lossy().into_owned(),
        development: invalid.development,
        state: ExtensionState::Invalid,
        error: Some(invalid.error.clone()),
        permissions: Vec::new(),
        commands: Vec::new(),
        config_errors: Vec::new(),
        has_settings: false,
        contributions: crate::Contributions::default(),
        usage: ResourceUsage::default(),
        stored_bytes: 0,
        secrets: 0,
        build: builds
          .get(&invalid.dir)
          .filter(|_| invalid.development)
          .cloned(),
      }
    }));
    statuses
  }

  /// The settings each extension declares, with the values in effect, for
  /// a settings editor. Extensions that declare none are left out.
  pub fn configurations(&self) -> Vec<ExtensionConfiguration> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .filter(|entry| !entry.manifest.configuration.is_empty())
      .map(|entry| {
        let manifest = &entry.manifest;
        let values = entry.config.read().unwrap_or_else(PoisonError::into_inner);
        let user = state.options.settings.get(&manifest.id);
        ExtensionConfiguration {
          id: manifest.id.clone(),
          name: manifest.name.clone(),
          settings: manifest
            .configuration
            .iter()
            .map(|(key, property)| ConfiguredSetting {
              key: key.clone(),
              property: property.clone(),
              value: values
                .get(key)
                .cloned()
                .unwrap_or_else(|| property.default.clone()),
              problem: user
                .and_then(|user| user.get(key))
                .and_then(|value| property.check(value).err()),
            })
            .collect(),
        }
      })
      .collect()
  }

  /// The schemas extensions that aren't turned off provide: those their
  /// manifests declare, then those their code set. (1.16)
  pub fn schemas(&self) -> Vec<crate::schemas::ProvidedSchema> {
    use crate::contributions::SchemaSource;
    use crate::schemas::{Provided, ProvidedSchema};
    let state = self.shared.lock();
    let mut schemas = Vec::new();
    for entry in &state.extensions {
      let id = &entry.manifest.id;
      if state.decisions.get(id).disabled {
        continue;
      }
      for schema in &entry.manifest.contributions.schemas {
        schemas.push(ProvidedSchema {
          extension: id.clone(),
          files: schema.files.clone(),
          source: match &schema.source {
            SchemaSource::Path(path) => Provided::File(path.clone()),
            SchemaSource::Url(url) => Provided::Url(url.clone()),
          },
        });
      }
      for schema in state.schemas.get(id).into_iter().flatten() {
        schemas.push(ProvidedSchema {
          extension: id.clone(),
          files: schema.files.clone(),
          source: Provided::Content {
            id: schema.id.clone(),
            format: schema.format,
            text: schema.content.clone(),
          },
        });
      }
    }
    schemas
  }

  /// The languages contributed by extensions that aren't turned off, with
  /// their files' paths made absolute.
  pub fn languages(&self) -> Vec<LanguageContribution> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .filter(|entry| !state.decisions.get(&entry.manifest.id).disabled)
      .flat_map(|entry| {
        let dir = &entry.manifest.dir;
        entry
          .manifest
          .contributions
          .languages
          .iter()
          .map(move |language| LanguageContribution {
            grammar: dir.join(&language.grammar),
            highlights: dir.join(&language.highlights),
            injections: language.injections.as_ref().map(|path| dir.join(path)),
            folds: language.folds.as_ref().map(|path| dir.join(path)),
            symbols: language.symbols.as_ref().map(|path| dir.join(path)),
            ..language.clone()
          })
      })
      .collect()
  }

  /// Files extensions that aren't turned off add to other extensions'
  /// languages (1.16), in the order extensions load.
  pub fn language_files(&self) -> Vec<crate::contributions::LanguageFiles> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .filter(|entry| !state.decisions.get(&entry.manifest.id).disabled)
      .flat_map(|entry| entry.manifest.contributions.language_files.iter().cloned())
      .collect()
  }

  /// The language servers of extensions that aren't turned off and have
  /// been granted `language-servers`. Commands inside an extension's folder
  /// are made absolute.
  pub fn language_servers(&self) -> Vec<LanguageServerContribution> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .filter(|entry| {
        let decision = state.decisions.get(&entry.manifest.id);
        !decision.disabled && decision.granted.contains(&Permission::LanguageServers)
      })
      .flat_map(|entry| {
        let dir = &entry.manifest.dir;
        let changed = state.servers.get(&entry.manifest.id);
        entry
          .manifest
          .contributions
          .language_servers
          .iter()
          .map(move |server| {
            let changes = changed.and_then(|servers| servers.get(&server.name));
            LanguageServerContribution {
              command: if server.command.contains(['/', '\\']) {
                dir.join(&server.command).to_string_lossy().into_owned()
              } else {
                server.command.clone()
              },
              args: changes
                .and_then(|changes| changes.args.clone())
                .unwrap_or_else(|| server.args.clone()),
              settings: changes
                .and_then(|changes| changes.settings.clone())
                .unwrap_or_else(|| server.settings.clone()),
              folders: changes
                .and_then(|changes| changes.folders.clone())
                .unwrap_or_default(),
              ..server.clone()
            }
          })
      })
      .collect()
  }

  /// Whether the language server `name` should wait before starting, for
  /// the extension declaring it to activate and configure it: the
  /// extension has code, activates on startup or for one of the server's
  /// languages, and is starting (or will start, being idle with nothing to
  /// decide). Not once it failed, or is active.
  pub fn server_waits(&self, name: &str) -> bool {
    let state = self.shared.lock();
    state.extensions.iter().any(|entry| {
      let manifest = &entry.manifest;
      let Some(server) = manifest
        .contributions
        .language_servers
        .iter()
        .find(|server| server.name == name)
      else {
        return false;
      };
      let activates = manifest.activation.iter().any(|event| match event {
        manifest::Activation::Startup => true,
        manifest::Activation::Language(language) => server.languages.contains(language),
        _ => false,
      });
      let decision = state.decisions.get(&manifest.id);
      manifest.entrypoint.is_some()
        && activates
        && !decision.disabled
        && match &entry.run {
          Run::Running { active, .. } => !active,
          Run::Idle => decision.pending(&manifest.permissions).is_empty(),
          Run::Failed(_) => false,
        }
    })
  }

  /// An icon theme (`<extension id>.<icon theme id>`) from an extension that
  /// isn't turned off.
  /// A loaded extension's manifest.
  fn manifest(&self, id: &str) -> Option<Arc<Manifest>> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .find(|entry| entry.manifest.id == id)
      .map(|entry| entry.manifest.clone())
  }

  /// An extension's icon, as a `data:` URL; `None` if it has none.
  pub fn icon(&self, id: &str) -> Option<Result<String, String>> {
    let icon = self.manifest(id)?.icon.clone()?;
    Some(preview::load_image(&icon))
  }

  /// An extension's README, as preview content (links and pictures
  /// resolved from its folder); `None` if it has none.
  pub fn readme(&self, id: &str) -> Option<Result<PreviewContent, String>> {
    let manifest = self.manifest(id)?;
    let path = manifest.readme.as_ref()?;
    Some(crate::readme::render(path, &manifest.dir))
  }

  /// A picture in an extension's README, as a `data:` URL. Only pictures in
  /// its folder are shown.
  pub fn readme_image(&self, id: &str, path: &Path) -> Result<String, String> {
    let manifest = self.manifest(id).ok_or("no such extension")?;
    crate::readme::image(&manifest.dir, path)
  }

  pub fn icon_theme(&self, id: &str) -> Option<Arc<IconTheme>> {
    let state = self.shared.lock();
    state
      .extensions
      .iter()
      .filter(|entry| !state.decisions.get(&entry.manifest.id).disabled)
      .flat_map(|entry| &entry.manifest.contributions.icon_themes)
      .find(|theme| theme.id == id)
      .map(|theme| theme.theme.clone())
  }

  /// Looks up the languages of open documents again, after the embedder's
  /// languages changed (an extension contributed one), and starts
  /// extensions that activate for them.
  pub fn languages_changed(&self) {
    let mut outbox = Outbox::default();
    {
      let mut guard = self.shared.lock();
      let state = &mut *guard;
      if state.shutting_down {
        return;
      }
      for record in state.documents.values_mut() {
        record.info.language = api::language_of(
          self.shared.embedder.as_ref(),
          record.path.as_deref(),
          record.choice.as_ref(),
        );
      }
      self.start_wanted(state, &mut outbox);
    }
    outbox.send(self.shared.embedder.as_ref());
  }

  /// Runs an extension command, starting the extension if needed.
  /// `document` is the active document, whose selections are passed along.
  /// Call without holding the editor lock.
  pub fn run_command(
    &self,
    command: &str,
    document: Option<DocumentId>,
    argument: Option<String>,
  ) -> Result<CommandTicket, String> {
    self.run(command, document, argument, Vec::new(), None)
  }

  /// Finds the extension `find` picks, checks it can run, and starts it if
  /// needed: its queue, and how long to wait for one of its calls.
  fn queue_of(
    &self,
    find: impl Fn(&Manifest) -> bool,
    missing: impl FnOnce() -> String,
  ) -> Result<(Arc<Queue>, Duration), String> {
    let mut outbox = Outbox::default();
    let result = {
      let mut state = self.shared.lock();
      let index = state
        .extensions
        .iter()
        .position(|entry| find(&entry.manifest))
        .ok_or_else(missing)?;
      let entry = &state.extensions[index];
      let name = entry.manifest.name.clone();
      let decision = state.decisions.get(&entry.manifest.id);
      if decision.disabled {
        return Err(format!("{name} is disabled."));
      }
      if !decision.pending(&entry.manifest.permissions).is_empty() {
        return Err(format!(
          "{name} is waiting for you to allow or deny its permissions."
        ));
      }
      if let Run::Failed(reason) = &entry.run {
        return Err(format!(
          "{name} has stopped ({reason}). Restart it to try again."
        ));
      }
      self.shared.start(&mut state, index, &mut outbox);
      let limits = &state.options.limits;
      let timeout = limits.command_time + limits.activation_time + COMMAND_SAFETY_MARGIN;
      match &state.extensions[index].run {
        Run::Running { worker, .. } => Ok((worker.queue.clone(), timeout)),
        _ => Err(format!("{name} could not be started.")),
      }
    };
    outbox.send(self.shared.embedder.as_ref());
    result
  }

  /// Hands `event` to the extension `extension` (its id), starting it if
  /// needed; the ticket says when it's been handled.
  pub(crate) fn notify(&self, extension: &str, event: WitEvent) -> Result<CommandTicket, String> {
    let (queue, timeout) = self.queue_of(
      |manifest| manifest.id == extension,
      || format!("The extension {extension} isn't loaded."),
    )?;
    let (reply, receiver) = mpsc::channel();
    queue.push_command(Event::Notice {
      event,
      reply: Some(reply),
    })?;
    Ok(Ticket { receiver, timeout })
  }

  /// Calls the export `request` is for in the extension `extension` (its
  /// id), starting it if needed; the ticket brings the answer.
  pub(crate) fn call(&self, extension: &str, request: Request) -> Result<Ticket<Answer>, String> {
    let (queue, timeout) = self.queue_of(
      |manifest| manifest.id == extension,
      || format!("The extension {extension} isn't loaded."),
    )?;
    let (reply, receiver) = mpsc::channel();
    queue.push_command(Event::Call { request, reply })?;
    Ok(Ticket { receiver, timeout })
  }

  /// Runs an extension command, with what it's run with: a view item's
  /// argument, the view items selected, or the layout it's run from.
  fn run(
    &self,
    command: &str,
    document: Option<DocumentId>,
    argument: Option<String>,
    selection: Vec<String>,
    invoked_from: Option<InvokedFrom>,
  ) -> Result<CommandTicket, String> {
    let selections = document
      .and_then(|id| {
        api::with_editor(&self.shared, |editor| {
          editor.document(id).ok().map(|document| {
            let buffer = document.buffer();
            let selections = document.selections();
            let primary = selections.primary();
            std::iter::once(primary)
              .chain(selections.iter().copied().filter(|s| *s != primary))
              .map(|selection| {
                let range = selection.range();
                WitRange {
                  start: to_position(buffer, range.start),
                  end: to_position(buffer, range.end),
                }
              })
              .collect::<Vec<_>>()
          })
        })
        .flatten()
      })
      .unwrap_or_default();
    let (queue, timeout) = self.queue_of(
      |manifest| manifest.declares_command(command),
      || format!("No extension provides the command {command}."),
    )?;
    let (reply, receiver) = mpsc::channel();
    queue.push_command(Event::Command {
      command: command.to_owned(),
      context: CommandContext {
        document: document.map(DocumentId::get),
        selections,
        argument,
        selection,
        invoked_from,
      },
      reply,
    })?;
    Ok(Ticket { receiver, timeout })
  }

  /// Records the user's permission decision for an extension: `granted`
  /// are allowed, its other requested permissions denied. A running
  /// extension is restarted with the new permissions.
  pub fn set_permissions(&self, id: &str, granted: &[Permission]) {
    self.update_decision(id, |decision, requested| {
      decision.granted = requested
        .iter()
        .copied()
        .filter(|p| granted.contains(p))
        .collect();
      decision.denied = requested
        .iter()
        .copied()
        .filter(|p| !granted.contains(p))
        .collect();
    });
  }

  pub fn set_enabled(&self, id: &str, enabled: bool) {
    self.update_decision(id, |decision, _| decision.disabled = !enabled);
  }

  /// Forgets the user's decisions about an extension (its permissions, and
  /// whether it's turned off), as when it's uninstalled: installed again,
  /// it asks again. Takes effect for a loaded extension when it next loads.
  pub fn forget_decisions(&self, id: &str) {
    self
      .shared
      .lock()
      .decisions
      .set(id, crate::permissions::Decision::default());
  }

  fn update_decision(&self, id: &str, change: impl FnOnce(&mut Decision, &[Permission])) {
    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      let Some(index) = state
        .extensions
        .iter()
        .position(|entry| entry.manifest.id == id)
      else {
        return;
      };
      let mut decision = state.decisions.get(id);
      let before = decision.clone();
      change(&mut decision, &state.extensions[index].manifest.permissions);
      if decision == before {
        return;
      }
      state.decisions.set(id, decision);
      Shared::stop(&mut state, index, &mut outbox);
      self.start_wanted(&mut state, &mut outbox);
    }
    outbox.send(self.shared.embedder.as_ref());
    self.start_for_folder(None);
  }

  /// The status bar items to show, from enabled extensions that haven't
  /// failed.
  pub fn status_items(&self) -> Vec<StatusItem> {
    let state = self.shared.lock();
    let mut items = Vec::new();
    for entry in &state.extensions {
      let manifest = &entry.manifest;
      if state.decisions.get(&manifest.id).disabled || matches!(entry.run, Run::Failed(_)) {
        continue;
      }
      for declared in &manifest.contributions.status_items {
        let content = match state
          .status
          .get(&(manifest.id.clone(), declared.id.clone()))
        {
          Some(content) => content.clone(),
          None => declared.text.clone().map(|text| StatusContent {
            text,
            tooltip: declared.tooltip.clone(),
            command: declared.command.clone(),
          }),
        };
        if let Some(content) = content {
          items.push(StatusItem {
            id: format!("{}.{}", manifest.id, declared.id),
            extension: manifest.name.clone(),
            alignment: declared.alignment,
            priority: declared.priority,
            content,
          });
        }
      }
    }
    items
  }

  /// The content of a view (by full id), as last set by its extension.
  pub fn view_content(&self, full_id: &str) -> ViewContent {
    self
      .shared
      .lock()
      .views
      .get(full_id)
      .cloned()
      .unwrap_or_default()
  }

  /// The open previews, in the order of their ids. Viewers aren't listed.
  pub fn previews(&self) -> Vec<PreviewInfo> {
    self
      .shared
      .lock()
      .previews
      .values()
      .filter(|record| record.file.is_none() && record.pane.is_none())
      .map(|record| record.info.clone())
      .collect()
  }

  /// Opens `path` in the viewer `viewer` (`<extension id>.<viewer id>`),
  /// or shows it again, and tells the extension (`viewer-opened`) so it
  /// fills it in: when the tab opens, when the file changes, and when the
  /// extension starts again. Its content and
  /// pictures are then read like a preview's, by the viewer's preview id,
  /// `<viewer>/<path>` ([`viewer_id`]).
  pub fn open_viewer(&self, viewer: &str, path: &Path) -> Result<CommandTicket, String> {
    let (extension, name, local, page) = {
      let state = self.shared.lock();
      let entry = state
        .extensions
        .iter()
        .find(|entry| {
          entry
            .manifest
            .contributions
            .viewers
            .iter()
            .any(|v| v.full_id == viewer)
        })
        .ok_or_else(|| format!("No extension provides the viewer {viewer}."))?;
      let declared = entry
        .manifest
        .contributions
        .viewers
        .iter()
        .find(|v| v.full_id == viewer);
      (
        entry.manifest.id.clone(),
        entry.manifest.name.clone(),
        declared.map(|v| v.id.clone()).unwrap_or_default(),
        declared.and_then(|v| v.webview.as_ref().map(|webview| webview.page.clone())),
      )
    };
    let id = viewer_id(viewer, path);
    let id_for_state = id.clone();
    {
      let mut state = self.shared.lock();
      let record = state
        .previews
        .entry(id.clone())
        .or_insert_with(|| PreviewRecord {
          extension: extension.clone(),
          info: PreviewInfo {
            id,
            extension: name,
            title: path.file_name().map_or_else(
              || path.display().to_string(),
              |name| name.to_string_lossy().into_owned(),
            ),
            icon: "book".into(),
            document: None,
            webview: page.is_some(),
          },
          content: Arc::default(),
          images: BTreeSet::new(),
          file: Some(Viewed {
            path: path.to_path_buf(),
            stale: false,
            edits: None,
            base_version: 0,
          }),
          pane: None,
          webview: page.map(|page| {
            let mut webview = WebviewRecord::new(page);
            webview.state = self.shared.storage.tab_state(&id_for_state);
            webview
          }),
        });
      // It's about to be filled in.
      if let Some(viewed) = &mut record.file {
        viewed.stale = false;
      }
    }
    // A webview with a page can show the file by itself; its extension may
    // have no code.
    let has_code = self
      .shared
      .lock()
      .extensions
      .iter()
      .any(|entry| entry.manifest.id == extension && entry.manifest.entrypoint.is_some());
    if !has_code {
      return Ok(CommandTicket::done());
    }
    self.notify(
      &extension,
      WitEvent::ViewerOpened(ViewedFile {
        viewer: local,
        path: path.display().to_string(),
      }),
    )
  }

  /// How the workbench shows an open webview; `None` if it isn't open or
  /// isn't a webview.
  pub fn webview(&self, id: &str) -> Option<WebviewInfo> {
    let record = {
      let state = self.shared.lock();
      state.previews.get(id)?.webview.clone()?
    };
    Some(self.pane_webview_info(&record))
  }

  /// Answers a webview page's request for `path` (percent-encoded) under
  /// its address `token`. Reads the disk.
  pub fn webview_resource(&self, token: &str, path: &str) -> Result<Resource, String> {
    let file_page = {
      let state = self.shared.lock();
      state.previews.values().find_map(|record| {
        let webview = record.webview.as_ref()?;
        (webview.token == token)
          .then(|| {
            webview
              .file_page
              .clone()
              .map(|file| (webview.clone(), file, record.extension.clone()))
          })
          .flatten()
      })
    };
    if let Some((record, file, extension)) = file_page {
      return self.file_page_resource(&record, &file, &extension, path);
    }
    let (dir, record, file, network) = {
      let state = self.shared.lock();
      let (record, webview) = state
        .previews
        .values()
        .find_map(|record| {
          let webview = record.webview.as_ref()?;
          (webview.token == token).then_some((record, webview))
        })
        .ok_or("no webview has this address")?;
      let manifest = &state
        .extensions
        .iter()
        .find(|entry| entry.manifest.id == record.extension)
        .ok_or("the webview's extension isn't loaded")?
        .manifest;
      let network = state
        .decisions
        .get(&manifest.id)
        .effective(&manifest.permissions)
        .contains(&Permission::Network);
      (
        manifest.dir.clone(),
        webview.clone(),
        record.file.as_ref().map(|viewed| viewed.path.clone()),
        network,
      )
    };
    let theme = self
      .shared
      .webview_theme
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .clone();
    webview::serve(
      &webview::Site {
        dir: &dir,
        record: &record,
        file: file.as_deref(),
        network,
        theme: &theme,
      },
      path,
    )
  }

  /// The workbench's theme changed: pages loaded from now on get it. (Pages
  /// already loaded get it from the workbench.)
  pub fn set_webview_theme(
    &self,
    kind: &str,
    variables: BTreeMap<String, String>,
  ) -> Result<(), String> {
    let theme = WebviewTheme::new(kind, variables)?;
    *self
      .shared
      .webview_theme
      .write()
      .unwrap_or_else(PoisonError::into_inner) = theme;
    Ok(())
  }

  /// A webview's page saved its state (JSON text), which it gets back when
  /// it loads again: after its tab was hidden, and for a viewer, in the
  /// next session.
  pub fn set_webview_state(&self, id: &str, state: String) -> Result<(), String> {
    if state.len() > crate::storage::MAX_TAB_STATE_BYTES {
      return Err(format!(
        "a page's state must be at most {} KiB",
        crate::storage::MAX_TAB_STATE_BYTES / 1024
      ));
    }
    crate::storage::check_json(&state)?;
    let viewer = {
      let mut shared = self.shared.lock();
      let record = shared
        .previews
        .get_mut(id)
        .filter(|record| record.webview.is_some())
        .ok_or("the webview isn't open")?;
      if let Some(webview) = record.webview.as_mut() {
        webview.state = Some(state.clone());
      }
      record.file.is_some()
    };
    if viewer {
      self.shared.storage.set_tab_state(id, Some(state));
    }
    Ok(())
  }

  /// The extension that owns an open webview, and the storage scope a page
  /// names (`global` or `workspace`).
  fn webview_scope(&self, id: &str, scope: &str) -> Result<(String, Option<Scope>), String> {
    let extension = self
      .shared
      .lock()
      .previews
      .get(id)
      .filter(|record| record.webview.is_some())
      .map(|record| record.extension.clone())
      .ok_or("the webview isn't open")?;
    let scope = match scope {
      "global" => Some(Scope::Global),
      "workspace" => self.shared.embedder.workspace_key().map(Scope::Workspace),
      other => return Err(format!("no storage scope {other:?}")),
    };
    Ok((extension, scope))
  }

  /// A stored value (JSON text) of a webview's extension.
  pub fn webview_storage_get(
    &self,
    id: &str,
    scope: &str,
    key: &str,
  ) -> Result<Option<String>, String> {
    let (extension, scope) = self.webview_scope(id, scope)?;
    Ok(scope.and_then(|scope| self.shared.storage.get(&extension, &scope, key)))
  }

  /// Sets (or removes, with `None`) a stored value of a webview's extension.
  pub fn webview_storage_set(
    &self,
    id: &str,
    scope: &str,
    key: &str,
    value: Option<String>,
  ) -> Result<(), String> {
    let (extension, scope) = self.webview_scope(id, scope)?;
    let scope = scope.ok_or("no folder is open")?;
    self
      .shared
      .storage
      .set(&extension, &scope, key, value.clone())
      .map_err(|error| error.to_string())?;
    self
      .shared
      .storage_changed(&extension, &scope, key, value, Some(id));
    Ok(())
  }

  /// The keys of a webview's extension's stored values.
  pub fn webview_storage_keys(&self, id: &str, scope: &str) -> Result<Vec<String>, String> {
    let (extension, scope) = self.webview_scope(id, scope)?;
    Ok(scope.map_or_else(Vec::new, |scope| {
      self.shared.storage.keys(&extension, &scope)
    }))
  }

  /// Removes everything an extension stores, and its secrets (1.17).
  pub fn clear_storage(&self, id: &str) -> Result<(), String> {
    for key in self.shared.storage.secret_keys(id) {
      let account = crate::secrets::account(id, &key);
      if let Err(error) = self.shared.embedder.set_secret(&account, None) {
        return Err(format!("its secret {key:?} couldn't be removed: {error}"));
      }
      self.shared.storage.note_secret(id, &key, false)?;
    }
    self.shared.storage.clear(id)?;
    self.shared.embedder.notify(Notification::StorageChanged {
      extension: id.to_owned(),
      scope: None,
      key: None,
      value: None,
      source: None,
    });
    self.shared.embedder.notify(Notification::ExtensionsChanged);
    Ok(())
  }

  /// A webview's page sent a message (JSON text): the extension hears of
  /// it as a `webview-message` event, starting if needed.
  pub fn webview_message(&self, id: &str, data: String) -> Result<(), String> {
    if data.len() > webview::MAX_MESSAGE_BYTES {
      return Err(format!(
        "messages must be at most {} KiB",
        webview::MAX_MESSAGE_BYTES / 1024
      ));
    }
    serde_json::from_str::<serde::de::IgnoredAny>(&data)
      .map_err(|error| format!("the message isn't JSON: {error}"))?;
    let pane = self
      .shared
      .lock()
      .previews
      .get(id)
      .and_then(|record| record.pane.clone());
    if let Some((tab, pane)) = pane {
      return self.pane_message(tab, pane, data);
    }
    let (extension, source) = {
      let state = self.shared.lock();
      let record = state
        .previews
        .get(id)
        .filter(|record| record.webview.is_some())
        .ok_or("the webview isn't open")?;
      let manifest = &state
        .extensions
        .iter()
        .find(|entry| entry.manifest.id == record.extension)
        .ok_or("the webview's extension isn't loaded")?
        .manifest;
      // `<extension id>.<viewer or preview id>/<path or key>`.
      let (full, rest) = id.split_once('/').ok_or("not a webview id")?;
      let local = full
        .strip_prefix(&format!("{}.", manifest.id))
        .ok_or("not a webview id")?;
      let contributions = &manifest.contributions;
      let source = match &record.file {
        Some(viewed) if contributions.viewer(local).is_some() => WitWebview::Viewer(ViewedFile {
          viewer: local.to_owned(),
          path: viewed.path.display().to_string(),
        }),
        None if contributions.preview(local).is_some() => WitWebview::Preview(PreviewInstance {
          preview: local.to_owned(),
          key: rest.to_owned(),
        }),
        _ => return Err("not a webview of the extension".into()),
      };
      (manifest.id.clone(), source)
    };
    self.notify(
      &extension,
      WitEvent::WebviewMessage(WebviewMessage { source, data }),
    )?;
    Ok(())
  }

  /// A preview's content, as last set by its extension; `None` if it isn't
  /// open.
  pub fn preview_content(&self, id: &str) -> Option<Arc<PreviewContent>> {
    self
      .shared
      .lock()
      .previews
      .get(id)
      .map(|record| record.content.clone())
  }

  /// The user closed a preview's tab, or a viewer's, whose saved state goes.
  /// How the file open in a viewer stands: its unsaved changes, if it's in
  /// an editable viewer and has any. (2.2)
  pub fn viewer_edit_state(&self, id: &str) -> Option<EditState> {
    self.shared.viewer_edit_state(id)
  }

  /// The viewers whose files have unsaved changes: their preview ids and
  /// files. (2.2)
  pub fn unsaved_viewers(&self) -> Vec<(String, PathBuf)> {
    let state = self.shared.lock();
    state
      .previews
      .iter()
      .filter_map(|(id, record)| {
        let viewed = record.file.as_ref()?;
        let dirty = viewed.edits.as_ref()?.state().dirty;
        dirty.then(|| (id.clone(), viewed.path.clone()))
      })
      .collect()
  }

  /// Undoes (or redoes) the last change to a viewer's file, from the
  /// workbench, and has its extension show it anew. False if there was
  /// nothing to undo. (2.2)
  pub fn step_viewer(&self, id: &str, undo: bool) -> bool {
    if self.shared.step_viewer(id, undo).is_none() {
      return false;
    }
    self.show_viewer_again(id);
    true
  }

  /// Writes a viewer's changed bytes to its file. Nothing to write is
  /// success. (2.2)
  pub fn save_viewer(&self, id: &str) -> Result<(), String> {
    let saved = {
      let mut state = self.shared.lock();
      let Some(viewed) = state.previews.get_mut(id).and_then(|r| r.file.as_mut()) else {
        return Err("the viewer isn't open".into());
      };
      let path = viewed.path.clone();
      let Some(edits) = viewed.edits.as_mut().filter(|edits| edits.state().dirty) else {
        return Ok(());
      };
      // Written with the lock held, so no change slips in between.
      crate::viewer_edits::write_file(&path, edits.bytes())
        .map_err(|error| format!("{} couldn't be saved: {error}", path.display()))?;
      edits.saved();
      edits.state()
    };
    self.shared.viewer_edits_changed(id, saved);
    Ok(())
  }

  /// Drops a viewer's unsaved changes, and has its extension show the file
  /// as it is on disk. (2.2)
  pub fn revert_viewer(&self, id: &str) {
    let (path, version) = {
      let mut state = self.shared.lock();
      let Some(viewed) = state.previews.get_mut(id).and_then(|r| r.file.as_mut()) else {
        return;
      };
      let Some(edits) = viewed.edits.take() else {
        return;
      };
      viewed.base_version = edits.state().version + 1;
      (viewed.path.clone(), viewed.base_version)
    };
    let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    self
      .shared
      .viewer_edits_changed(id, EditState::unchanged(size, version));
    self.show_viewer_again(id);
  }

  /// Tells a viewer's extension to show its file again (`viewer-opened`).
  fn show_viewer_again(&self, id: &str) {
    // `<extension id>.<viewer id>/<path>`: viewer ids have no `/`.
    let Some((viewer, path)) = id.split_once('/') else {
      return;
    };
    if let Err(error) = self.open_viewer(viewer, Path::new(path)) {
      tracing::warn!(%error, viewer = %id, "couldn't show the viewer again");
    }
  }

  pub fn preview_closed(&self, id: &str) {
    let viewer = self
      .shared
      .lock()
      .previews
      .get(id)
      .is_some_and(|record| record.file.is_some());
    if viewer {
      self.shared.storage.set_tab_state(id, None);
    }
    self.shared.close_preview(id);
  }

  /// Whether a preview's content shows the picture file `path`, which the
  /// workbench may then load for it.
  pub fn preview_shows_image(&self, id: &str, path: &Path) -> bool {
    self
      .shared
      .lock()
      .previews
      .get(id)
      .is_some_and(|record| record.images.contains(path))
  }

  /// A picture a preview shows, as a `data:` URL. Only the files its
  /// content shows can be read. Reads the disk.
  pub fn preview_image(&self, id: &str, path: &Path) -> Result<String, String> {
    if !self.preview_shows_image(id, path) {
      return Err("the preview doesn't show this picture".into());
    }
    crate::preview::load_image(path)
  }

  /// Called when a view is shown: starts its extension if it activates for
  /// the view.
  pub fn view_opened(&self, full_id: &str) {
    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      let index = state.extensions.iter().position(|entry| {
        entry
          .manifest
          .contributions
          .views
          .iter()
          .any(|view| view.full_id == full_id && entry.manifest.activates_for_view(&view.id))
      });
      if let Some(index) = index
        && matches!(state.extensions[index].run, Run::Idle)
      {
        self.shared.start(&mut state, index, &mut outbox);
      }
    }
    outbox.send(self.shared.embedder.as_ref());
  }

  /// Extension decorations overlapping `bytes`, mapped to the current text.
  /// Call with the editor locked.
  pub fn decorations(&self, document: &Document, bytes: Range<usize>) -> Vec<ExtensionDecoration> {
    let mut state = self.shared.lock();
    let Some(record) = state.documents.get_mut(&document.id()) else {
      return Vec::new();
    };
    let mut found = Vec::new();
    for ((extension, name), set) in &mut record.decorations {
      set.catch_up(document.buffer());
      let key = format!("{extension}/{name}");
      found.extend(
        set
          .ranges
          .iter()
          .filter(|range| range.start <= bytes.end && range.end >= bytes.start)
          .map(|range| ExtensionDecoration {
            range: range.clone(),
            key: key.clone(),
          }),
      );
    }
    found
  }

  /// Extensions' code lenses in a document, mapped to the current text, in
  /// order. Call with the editor locked.
  pub fn code_lenses(&self, document: &Document) -> Vec<ExtensionLens> {
    let mut state = self.shared.lock();
    let Some(record) = state.documents.get_mut(&document.id()) else {
      return Vec::new();
    };
    let buffer = document.buffer();
    let mut found = Vec::new();
    for set in record.lenses.values_mut() {
      set.catch_up(buffer);
      for (anchor, lens) in set.anchors.iter().zip(&set.lenses) {
        // Edits may leave an anchor inside a line: it stays with that line.
        let line = buffer.line_of(anchor.start.min(buffer.len()));
        found.push(ExtensionLens {
          offset: buffer.line_start(line),
          title: lens.title.clone(),
          tooltip: lens.tooltip.clone(),
          command: lens.command.clone(),
          argument: lens.argument.clone(),
        });
      }
    }
    found.sort_by_key(|lens| lens.offset);
    found
  }

  /// Extensions' line annotations on lines starting in `bytes`, mapped to
  /// the current text. Call with the editor locked.
  pub fn line_annotations(
    &self,
    document: &Document,
    bytes: Range<usize>,
  ) -> Vec<ExtensionAnnotation> {
    let mut state = self.shared.lock();
    let Some(record) = state.documents.get_mut(&document.id()) else {
      return Vec::new();
    };
    let buffer = document.buffer();
    let mut found: Vec<ExtensionAnnotation> = Vec::new();
    for set in record.annotations.values_mut() {
      set.catch_up(buffer);
      for (anchor, (text, tooltip)) in set.anchors.iter().zip(&set.annotations) {
        let offset = buffer.line_start(buffer.line_of(anchor.start.min(buffer.len())));
        if bytes.contains(&offset) || offset == bytes.end {
          found.push(ExtensionAnnotation {
            offset,
            text: text.clone(),
            tooltip: tooltip.clone(),
          });
        }
      }
    }
    found.sort_by_key(|annotation| annotation.offset);
    found.dedup_by_key(|annotation| annotation.offset);
    found
  }

  /// The cursor moved to another line, or another document is in use:
  /// tells running extensions that hear of it (`selection-changed`). Call
  /// without holding the editor lock.
  pub fn selection_changed(&self, document: Option<DocumentId>) {
    let selections = document
      .and_then(|id| {
        api::with_editor(&self.shared, |editor| {
          editor.document(id).ok().map(|document| {
            let buffer = document.buffer();
            let primary = document.selections().primary().range();
            vec![WitRange {
              start: to_position(buffer, primary.start),
              end: to_position(buffer, primary.end),
            }]
          })
        })
        .flatten()
      })
      .unwrap_or_default();
    let state = self.shared.lock();
    for entry in &state.extensions {
      if entry.manifest.hears(WorkbenchEvent::SelectionChanged)
        && let Run::Running { worker, .. } = &entry.run
      {
        worker
          .queue
          .push_background(Event::notice(WitEvent::SelectionChanged(SelectionChange {
            document: document.map(DocumentId::get),
            selections: selections.clone(),
          })));
      }
    }
  }

  /// Runs a command from a view's menu or button, for the items selected
  /// (`selection`, their arguments). `argument` is the clicked item's.
  pub fn run_view_command(
    &self,
    command: &str,
    argument: Option<String>,
    selection: Vec<String>,
  ) -> Result<CommandTicket, String> {
    self.run(command, None, argument, selection, None)
  }

  /// The user opened a view item that has no children listed: its
  /// extension hears of it (`view-item-expanding`), starting if needed.
  pub fn expand_view_item(&self, view: &str, item: &str) -> Result<CommandTicket, String> {
    let (extension, local) = {
      let state = self.shared.lock();
      let (extension, declared) = state
        .extensions
        .iter()
        .find_map(|entry| {
          let declared = entry
            .manifest
            .contributions
            .views
            .iter()
            .find(|declared| declared.full_id == view)?;
          Some((entry.manifest.id.clone(), declared))
        })
        .ok_or_else(|| format!("No extension provides the view {view}."))?;
      (extension, declared.id.clone())
    };
    let argument = self
      .shared
      .view_snapshot(view)
      .items
      .into_iter()
      .find(|entry| entry.id == item)
      .ok_or_else(|| format!("The view has no item {item}."))?
      .argument;
    self.notify(
      &extension,
      WitEvent::ViewItemExpanding(ExpandingItem {
        view: local,
        item: item.to_owned(),
        argument,
      }),
    )
  }

  /// The extension providing addresses with `scheme`.
  fn provider_of(&self, scheme: &str) -> Option<String> {
    self
      .shared
      .lock()
      .extensions
      .iter()
      .find(|entry| entry.manifest.contributions.text_provider(scheme).is_some())
      .map(|entry| entry.manifest.id.clone())
  }

  /// The text at a provided address (`None` when there's nothing there),
  /// from the extension declaring its scheme (`provide-text`). Blocks until
  /// it answers, so call it off the UI thread.
  pub fn provide_text(&self, uri: &str) -> Result<Option<String>, String> {
    let scheme = crate::documents::scheme_of(uri)
      .ok_or_else(|| format!("{uri} isn't an address an extension provides."))?;
    let extension = self
      .provider_of(scheme)
      .ok_or_else(|| format!("No extension provides {scheme}: addresses."))?;
    match self
      .call(&extension, Request::Text(uri.to_owned()))?
      .wait()?
    {
      Answer::Text(Some(text)) if text.len() > crate::documents::MAX_PROVIDED_BYTES => {
        Err(format!(
          "{uri} is larger than {} MiB",
          crate::documents::MAX_PROVIDED_BYTES / 1024 / 1024
        ))
      }
      Answer::Text(text) => Ok(text),
      _ => Err(format!("The extension provided nothing for {uri}.")),
    }
  }

  /// The original of the file at `path` (an absolute path), from the first
  /// extension with `[quick_diff]` that names one (`provide-original`): an
  /// address it provides. Blocks while the extensions answer, so call it
  /// off the UI thread.
  pub fn original_of(&self, path: &str) -> Option<String> {
    let extensions: Vec<String> = self
      .shared
      .lock()
      .extensions
      .iter()
      .filter(|entry| entry.manifest.contributions.quick_diff.is_some())
      .map(|entry| entry.manifest.id.clone())
      .collect();
    extensions.into_iter().find_map(|extension| {
      match self
        .call(&extension, Request::Original(path.to_owned()))
        .and_then(Ticket::wait)
      {
        Ok(Answer::Original(found)) => found,
        Ok(_) => None,
        Err(message) => {
          tracing::debug!(%extension, %message, "asking for an original failed");
          None
        }
      }
    })
  }

  /// What applying changes to the original at `uri` is called (such as
  /// "Stage"), if its extension can.
  pub fn apply_title(&self, uri: &str) -> Option<String> {
    let scheme = crate::documents::scheme_of(uri)?;
    self
      .shared
      .lock()
      .extensions
      .iter()
      .find(|entry| entry.manifest.contributions.text_provider(scheme).is_some())?
      .manifest
      .contributions
      .quick_diff
      .as_ref()?
      .apply_title
      .clone()
  }

  /// Makes the original at `uri` `text`, by the extension providing it
  /// (`change-original`). Blocks until it's done.
  pub fn apply_to_original(&self, uri: &str, text: String) -> Result<(), String> {
    crate::quick_diff::check_applied(&text)?;
    if self.apply_title(uri).is_none() {
      return Err(format!("No extension can change {uri}."));
    }
    let extension = crate::documents::scheme_of(uri)
      .and_then(|scheme| self.provider_of(scheme))
      .ok_or_else(|| format!("No extension can change {uri}."))?;
    let applied = crate::bindings::flareite::extension::quick_diff::Applied {
      uri: uri.to_owned(),
      text,
    };
    self
      .call(&extension, Request::ChangeOriginal(applied))?
      .wait()
      .map(|_| ())
  }

  /// The user changed the text in a view's text box. Extensions read it
  /// when they need it, so they aren't told.
  pub fn set_view_input(&self, view: &str, text: String) {
    if text.len() <= 64 * 1024 {
      self
        .shared
        .lock()
        .views
        .entry(view.to_owned())
        .or_default()
        .input = text;
    }
  }

  /// The badges of views that have one, by full view id.
  pub fn view_badges(&self) -> BTreeMap<String, u32> {
    self
      .shared
      .lock()
      .views
      .iter()
      .filter(|(_, content)| content.badge > 0)
      .map(|(id, content)| (id.clone(), content.badge))
      .collect()
  }

  #[cfg(test)]
  pub(crate) fn shared(&self) -> &Arc<Shared> {
    &self.shared
  }

  /// The user answered a prompt (or closed it): runs its command. Answers
  /// to a prompt no longer showing are ignored.
  pub fn prompt_answered(&self, id: u64, reply: PromptReply) {
    let prompt = {
      let mut state = self.shared.lock();
      if state.prompt.as_ref().is_some_and(|prompt| prompt.id == id) {
        state.prompt.take()
      } else {
        None
      }
    };
    if let Some(prompt) = prompt {
      self.shared.answer_prompt(prompt, reply);
    }
  }

  /// Files in the open folder changed on disk: runs the commands of
  /// extensions watching them. `ignored` are the topmost folders and files
  /// that ignore rules leave out with changes in them (such as `target`),
  /// for watches that leave them out.
  pub fn files_changed(&self, changed: &[PathBuf], ignored: &[PathBuf]) {
    self
      .shared
      .dispatch_changes(changed, ignored, |watch| watch.own_watcher.is_none());
    // Created files may be what an extension starts for (1.17), though not
    // a build's output.
    if ignored.is_empty() {
      self.start_for_folder(Some(changed));
    } else {
      let ignored: HashSet<&Path> = ignored.iter().map(PathBuf::as_path).collect();
      let kept: Vec<PathBuf> = changed
        .iter()
        .filter(|path| !path.ancestors().any(|folder| ignored.contains(folder)))
        .cloned()
        .collect();
      if !kept.is_empty() {
        self.start_for_folder(Some(&kept));
      }
    }
  }

  /// The open folder, or whether it's trusted, changed: tells running
  /// extensions that hear of it (`folder-changed`), and starts those the
  /// new folder has files for.
  pub fn folder_changed(&self) {
    {
      let state = self.shared.lock();
      for entry in &state.extensions {
        if entry.manifest.hears(WorkbenchEvent::FolderChanged)
          && let Run::Running { worker, .. } = &entry.run
        {
          worker
            .queue
            .push_background(Event::notice(WitEvent::FolderChanged));
        }
      }
    }
    self.start_for_folder(None);
  }

  /// Starts idle extensions with `on-folder-contains` events (1.17) whose
  /// patterns match: one of `changed` (paths that changed on disk), or,
  /// without them, a file or folder in an open folder (any of a
  /// workspace's, ADR 0063). The folders are searched without the host
  /// locked.
  fn start_for_folder(&self, changed: Option<&[PathBuf]>) {
    let folders = self.shared.embedder.open_folders();
    if folders.is_empty() {
      return;
    }
    let waiting: Vec<(String, Vec<String>)> = {
      let state = self.shared.lock();
      if state.shutting_down {
        return;
      }
      state
        .extensions
        .iter()
        .filter(|entry| matches!(entry.run, Run::Idle))
        .map(|entry| {
          let patterns: Vec<String> = entry
            .manifest
            .folder_patterns()
            .map(str::to_owned)
            .collect();
          (entry.manifest.id.clone(), patterns)
        })
        .filter(|(_, patterns)| !patterns.is_empty())
        .collect()
    };
    if waiting.is_empty() {
      return;
    }
    let wanted: Vec<String> = waiting
      .into_iter()
      .filter(|(_, patterns)| {
        let Some(patterns) =
          crate::folder_contains::FolderPatterns::new(patterns.iter().map(String::as_str))
        else {
          return false;
        };
        folders.iter().any(|folder| match changed {
          Some(changed) => changed.iter().any(|path| {
            path.exists()
              && path
                .strip_prefix(&folder.root)
                .is_ok_and(|relative| patterns.matches(relative))
          }),
          None => patterns.found_in(&folder.root, &folder.exclude),
        })
      })
      .map(|(id, _)| id)
      .collect();
    if wanted.is_empty() {
      return;
    }
    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      for id in wanted {
        if let Some(index) = state
          .extensions
          .iter()
          .position(|entry| entry.manifest.id == id && matches!(entry.run, Run::Idle))
        {
          tracing::debug!(extension = %id, "starting for a file in the open folder");
          self.shared.start(&mut state, index, &mut outbox);
        }
      }
    }
    outbox.send(self.shared.embedder.as_ref());
  }

  /// The file of the editor in use changed (`None`: none shows a file):
  /// tells running extensions that hear of it (`active-file-changed`).
  pub fn active_file_changed(&self, path: Option<PathBuf>) {
    let mut state = self.shared.lock();
    if state.active_file == path {
      return;
    }
    let shown = path.as_ref().map(|path| path.display().to_string());
    state.active_file = path;
    for entry in &state.extensions {
      if entry.manifest.hears(WorkbenchEvent::ActiveFileChanged)
        && let Run::Running { worker, .. } = &entry.run
      {
        worker
          .queue
          .push_background(Event::notice(WitEvent::ActiveFileChanged(shown.clone())));
      }
    }
  }

  /// Every extension's explorer marks, from extensions that are running.
  pub fn file_marks(&self) -> Vec<ExtensionMarks> {
    let state = self.shared.lock();
    state
      .marks
      .iter()
      .map(|(id, marks)| ExtensionMarks {
        extension: id.clone(),
        marks: marks.clone(),
      })
      .collect()
  }

  /// Restarts an extension (e.g. after it failed, or was rebuilt).
  pub fn restart(&self, id: &str) {
    let mut outbox = Outbox::default();
    {
      let mut state = self.shared.lock();
      let Some(index) = state
        .extensions
        .iter()
        .position(|entry| entry.manifest.id == id)
      else {
        return;
      };
      Shared::stop(&mut state, index, &mut outbox);
      self.shared.start(&mut state, index, &mut outbox);
    }
    outbox.send(self.shared.embedder.as_ref());
  }

  /// Brings the host's view of `document` up to date: announces new
  /// documents and sends changes to extensions. Call with the editor
  /// locked, whenever a document may have changed (e.g. on every view).
  pub fn sync(&self, document: &Document) {
    self.shared.sync(document);
  }

  /// Forgets a closed document, closes its previews, and tells extensions.
  pub fn closed(&self, id: DocumentId) {
    let previews_closed = {
      let mut state = self.shared.lock();
      let before = state.previews.len();
      state
        .previews
        .retain(|_, preview| preview.info.document != Some(id.get()));
      let previews_closed = state.previews.len() != before;
      if state.documents.remove(&id).is_some() {
        for entry in &state.extensions {
          if let Run::Running { worker, .. } = &entry.run
            && worker.reads_documents()
          {
            worker.queue.push_document(Event::Closed(id.get()));
          }
        }
      }
      previews_closed
    };
    if previews_closed {
      self.shared.embedder.notify(Notification::PreviewsChanged);
    }
  }

  /// Extension diagnostics overlapping `bytes`, mapped to the current text.
  /// Call with the editor locked.
  pub fn diagnostics(&self, document: &Document, bytes: Range<usize>) -> Vec<ExtensionDiagnostic> {
    self.collect(document, |range| {
      range.start <= bytes.end && range.end >= bytes.start
    })
  }

  /// Extensions' problems in files by path (2.2) that aren't open in
  /// `open`: by path, with the extension's name.
  pub fn file_problems(&self, open: &[PathBuf]) -> Vec<(PathBuf, Vec<crate::FileProblem>)> {
    let state = self.shared.lock();
    let names: HashMap<&str, &str> = state
      .extensions
      .iter()
      .map(|entry| (entry.manifest.id.as_str(), entry.manifest.name.as_str()))
      .collect();
    state
      .file_diagnostics
      .iter()
      .filter(|(path, _)| !open.contains(path))
      .map(|(path, by_extension)| {
        let problems = by_extension
          .iter()
          .flat_map(|(id, items)| {
            let source = names.get(id.as_str()).copied().unwrap_or(id).to_owned();
            items.iter().map(move |item| crate::FileProblem {
              start: item.start,
              end: item.end,
              severity: item.severity,
              message: item.message.clone(),
              code: item.code.clone(),
              source: source.clone(),
            })
          })
          .collect();
        (path.clone(), problems)
      })
      .collect()
  }

  /// Extension diagnostics covering `offset`.
  pub fn diagnostics_at(&self, document: &Document, offset: usize) -> Vec<ExtensionDiagnostic> {
    self.collect(document, |range| {
      range.start <= offset && offset <= range.end
    })
  }

  fn collect(
    &self,
    document: &Document,
    wanted: impl Fn(&Range<usize>) -> bool,
  ) -> Vec<ExtensionDiagnostic> {
    self.shared.collect_diagnostics(document, wanted)
  }

  /// Stops every extension, giving each a moment to deactivate.
  pub fn shutdown(&self) {
    let workers: Vec<Worker> = {
      let mut state = self.shared.lock();
      state.shutting_down = true;
      state
        .extensions
        .iter_mut()
        .filter_map(|entry| match std::mem::replace(&mut entry.run, Run::Idle) {
          Run::Running { worker, .. } => Some(worker),
          other => {
            entry.run = other;
            None
          }
        })
        .collect()
    };
    self.shared.builders.stop_all();
    for worker in &workers {
      worker.stop(false);
    }
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    for mut worker in workers {
      let Some(thread) = worker.thread.take() else {
        continue;
      };
      while !thread.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
      }
      if thread.is_finished() {
        let _ = thread.join();
      } else {
        worker.stop(true);
        tracing::warn!("an extension did not stop in time");
      }
    }
  }
}

/// Subfolders of `root` that contain a manifest, sorted by name.
/// The preview id of a file open in a viewer: what the workbench fetches
/// its content and pictures by.
pub fn viewer_id(viewer: &str, path: &Path) -> String {
  format!("{viewer}/{}", path.display())
}

fn installed_dirs(root: &Path) -> Vec<PathBuf> {
  let Ok(entries) = std::fs::read_dir(root) else {
    return Vec::new();
  };
  let mut dirs: Vec<PathBuf> = entries
    .filter_map(Result::ok)
    .map(|entry| entry.path())
    .filter(|path| path.join(MANIFEST_FILE).is_file())
    .collect();
  dirs.sort();
  dirs
}
