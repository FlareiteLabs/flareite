//! What's open in the workbench (ADR 0063): a folder on its own, or a
//! workspace of folders. A workspace is a `.flareite-workspace` file (TOML)
//! naming its folders and holding settings for the whole workspace, saved
//! where the user chose, or kept in the app's data until it's saved
//! ("untitled").
//!
//! ```toml
//! [[folders]]
//! path = "app"           # relative to this file, or absolute
//!
//! [[folders]]
//! path = "../shared"
//! name = "Shared code"   # what the explorer calls it
//!
//! [settings]
//! files.exclude = ["**/target"]
//! ```

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// A workspace file's extension, without the dot.
pub const EXTENSION: &str = "flareite-workspace";
/// Most folders in a workspace.
pub const MAX_FOLDERS: usize = 64;

/// What's open, as the session and recent folders remember it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(
  tag = "kind",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum WorkspaceId {
  /// A folder opened on its own.
  Folder { path: PathBuf },
  /// A workspace file the user saved.
  File { path: PathBuf },
  /// A workspace not saved yet, kept in the app's data by its id.
  Untitled { id: String },
}

/// `WorkspaceId` as saved; before workspaces (ADR 0063), a folder's path.
#[derive(Deserialize)]
#[serde(untagged)]
enum SavedId {
  Path(PathBuf),
  Id(TaggedId),
}

#[derive(Deserialize)]
#[serde(
  tag = "kind",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
enum TaggedId {
  Folder { path: PathBuf },
  File { path: PathBuf },
  Untitled { id: String },
}

impl<'de> Deserialize<'de> for WorkspaceId {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    Ok(match SavedId::deserialize(deserializer)? {
      SavedId::Path(path) | SavedId::Id(TaggedId::Folder { path }) => Self::Folder { path },
      SavedId::Id(TaggedId::File { path }) => Self::File { path },
      SavedId::Id(TaggedId::Untitled { id }) => Self::Untitled { id },
    })
  }
}

impl WorkspaceId {
  /// A stable name for its session's file, unique per workspace.
  pub fn key(&self) -> String {
    match self {
      Self::Folder { path } => format!("{:016x}", fnv1a(path.to_string_lossy().as_bytes())),
      Self::File { path } => format!("file-{:016x}", fnv1a(path.to_string_lossy().as_bytes())),
      Self::Untitled { id } => format!("untitled-{id}"),
    }
  }

  /// A new untitled workspace's id: unique, and safe in a file name.
  pub fn new_untitled() -> Self {
    let millis = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map_or(0, |since| since.as_millis());
    Self::Untitled {
      id: format!("{millis:x}"),
    }
  }

  /// The workspace's file, if it has one: a saved one's, or where an
  /// untitled one is kept under `data_dir`.
  pub fn file(&self, data_dir: Option<&Path>) -> Option<PathBuf> {
    match self {
      Self::Folder { .. } => None,
      Self::File { path } => Some(path.clone()),
      Self::Untitled { id } => Some(untitled_dir(data_dir?).join(format!("{id}.{EXTENSION}"))),
    }
  }
}

/// Where untitled workspaces are kept.
pub fn untitled_dir(data_dir: &Path) -> PathBuf {
  data_dir.join("workspaces")
}

/// Whether `path` names a workspace file.
pub fn is_workspace_file(path: &Path) -> bool {
  path
    .extension()
    .is_some_and(|extension| extension.eq_ignore_ascii_case(EXTENSION))
}

/// A stable 64-bit hash (FNV-1a), for file names.
pub fn fnv1a(bytes: &[u8]) -> u64 {
  bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
    (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
  })
}

/// A folder of a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFolder {
  /// Absolute.
  pub path: PathBuf,
  /// What the explorer calls it, if not its folder's name.
  pub name: Option<String>,
}

impl WorkspaceFolder {
  pub fn new(path: PathBuf) -> Self {
    Self { path, name: None }
  }

  /// What to call it.
  pub fn display_name(&self) -> String {
    self.name.clone().unwrap_or_else(|| folder_name(&self.path))
  }
}

/// A folder's name, or its whole path for a drive's root.
pub fn folder_name(path: &Path) -> String {
  path
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_else(|| path.display().to_string())
}

/// A workspace file, read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceFile {
  /// In order, without repeats.
  pub folders: Vec<WorkspaceFolder>,
  /// For the whole workspace (`[settings]`), as written.
  pub settings: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
  #[serde(default)]
  folders: Vec<RawFolder>,
  #[serde(default)]
  settings: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFolder {
  path: String,
  name: Option<String>,
}

/// Reads a workspace file. Relative folder paths are resolved against the
/// file's folder, with `normalize` (the editor's path form) applied.
pub fn read(file: &Path, normalize: impl Fn(&Path) -> PathBuf) -> Result<WorkspaceFile, String> {
  let text = std::fs::read_to_string(file)
    .map_err(|error| format!("Couldn't read {}: {error}", file.display()))?;
  parse(&text, file.parent().unwrap_or(Path::new("")), normalize)
    .map_err(|error| format!("{} isn't a valid workspace: {error}", file.display()))
}

fn parse(
  text: &str,
  base: &Path,
  normalize: impl Fn(&Path) -> PathBuf,
) -> Result<WorkspaceFile, String> {
  let raw: RawFile = toml::from_str(text).map_err(|error| error.message().to_owned())?;
  if raw.folders.len() > MAX_FOLDERS {
    return Err(format!("it has more than {MAX_FOLDERS} folders"));
  }
  let mut folders: Vec<WorkspaceFolder> = Vec::new();
  for folder in raw.folders {
    let path = Path::new(&folder.path);
    let path = normalize(&if path.is_absolute() {
      path.to_path_buf()
    } else {
      base.join(path)
    });
    if !folders.iter().any(|known| known.path == path) {
      folders.push(WorkspaceFolder {
        path,
        name: folder.name.filter(|name| !name.trim().is_empty()),
      });
    }
  }
  Ok(WorkspaceFile {
    folders,
    settings: raw.settings,
  })
}

/// How a workspace file names its folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paths {
  /// Relative to the file where they can be, so it can be committed with
  /// the project: a file the user saved.
  Relative,
  /// Absolute: an untitled workspace kept in the app's data.
  Absolute,
}

/// Writes a new workspace file at `file`: `folders` and `settings`.
pub fn write(
  file: &Path,
  folders: &[WorkspaceFolder],
  settings: &toml::Table,
  paths: Paths,
) -> Result<(), String> {
  let mut document = toml_edit::DocumentMut::new();
  document.decor_mut().set_prefix(
    "# A Flareite workspace: the folders opened together, and settings for all\n\
     # of them. Each folder's own .flareite/settings.toml applies to its files.\n\n",
  );
  set_folders_in(&mut document, file, folders, paths);
  if !settings.is_empty() {
    let text = toml::to_string(settings).map_err(|error| error.to_string())?;
    let parsed: toml_edit::DocumentMut = text
      .parse()
      .map_err(|error: toml_edit::TomlError| error.to_string())?;
    let mut table = parsed.as_table().clone();
    table.set_implicit(false);
    document.insert("settings", toml_edit::Item::Table(table));
  }
  save(file, &document.to_string())
}

/// Replaces the folders a workspace file names, keeping the rest of it as
/// written.
pub fn set_folders(file: &Path, folders: &[WorkspaceFolder], paths: Paths) -> Result<(), String> {
  let text = std::fs::read_to_string(file)
    .map_err(|error| format!("Couldn't read {}: {error}", file.display()))?;
  let mut document: toml_edit::DocumentMut =
    text.parse().map_err(|error: toml_edit::TomlError| {
      format!("{} isn't valid TOML: {error}", file.display())
    })?;
  set_folders_in(&mut document, file, folders, paths);
  save(file, &document.to_string())
}

fn set_folders_in(
  document: &mut toml_edit::DocumentMut,
  file: &Path,
  folders: &[WorkspaceFolder],
  paths: Paths,
) {
  let base = file.parent().unwrap_or(Path::new(""));
  let mut array = toml_edit::ArrayOfTables::new();
  for folder in folders {
    let mut table = toml_edit::Table::new();
    let path = match paths {
      Paths::Relative => relative_to(base, &folder.path).unwrap_or_else(|| folder.path.clone()),
      Paths::Absolute => folder.path.clone(),
    };
    // Forward slashes read the same on every system.
    let path = path.to_string_lossy().replace('\\', "/");
    table.insert(
      "path",
      toml_edit::value(if path.is_empty() {
        ".".to_owned()
      } else {
        path
      }),
    );
    if let Some(name) = &folder.name {
      table.insert("name", toml_edit::value(name.clone()));
    }
    array.push(table);
  }
  // Comments above the first folder (the file's own, at the top) stay there.
  let prefix = document
    .get("folders")
    .and_then(toml_edit::Item::as_array_of_tables)
    .and_then(|tables| tables.get(0))
    .and_then(|first| first.decor().prefix().cloned());
  if let (Some(prefix), Some(first)) = (prefix, array.get_mut(0)) {
    first.decor_mut().set_prefix(prefix);
  }
  // `folders` first, before `[settings]`.
  let settings = document.remove("settings");
  document.remove("folders");
  document.insert("folders", toml_edit::Item::ArrayOfTables(array));
  if let Some(settings) = settings {
    document.insert("settings", settings);
  }
}

fn save(file: &Path, text: &str) -> Result<(), String> {
  if let Some(parent) = file.parent() {
    std::fs::create_dir_all(parent)
      .map_err(|error| format!("Couldn't create {}: {error}", parent.display()))?;
  }
  flareite_workspace::write_file_atomically(file, text.as_bytes())
    .map_err(|error| format!("Couldn't save {}: {error}", file.display()))
}

/// `path` relative to `base`, through `..` if need be; `None` if they're on
/// different drives (or either isn't absolute).
pub fn relative_to(base: &Path, path: &Path) -> Option<PathBuf> {
  if !base.is_absolute() || !path.is_absolute() {
    return None;
  }
  let same = |a: &Component, b: &Component| {
    if cfg!(windows) {
      a.as_os_str().to_string_lossy().to_lowercase()
        == b.as_os_str().to_string_lossy().to_lowercase()
    } else {
      a == b
    }
  };
  let base: Vec<Component> = base.components().collect();
  let target: Vec<Component> = path.components().collect();
  // Different drives (or roots) have nothing in common.
  if !(base.first().zip(target.first())).is_some_and(|(a, b)| same(a, b)) {
    return None;
  }
  let common = base
    .iter()
    .zip(&target)
    .take_while(|(a, b)| same(a, b))
    .count();
  let mut relative = PathBuf::new();
  for _ in common..base.len() {
    relative.push("..");
  }
  for component in &target[common..] {
    relative.push(component.as_os_str());
  }
  Some(relative)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn absolute(path: &str) -> PathBuf {
    if cfg!(windows) {
      PathBuf::from(format!("C:{}", path.replace('/', "\\")))
    } else {
      PathBuf::from(path)
    }
  }

  #[test]
  fn folders_resolve_against_the_file_and_repeats_go() {
    let base = absolute("/work/project");
    let text = format!(
      "[[folders]]\npath = \"app\"\n\n[[folders]]\npath = \"../shared\"\nname = \"Shared\"\n\n\
       [[folders]]\npath = \"app\"\n\n[[folders]]\npath = '{}'\n\n[settings]\nfiles.exclude = [\"x\"]\n",
      absolute("/elsewhere").display()
    );
    let file = parse(&text, &base, |path| {
      // Resolves `..` as normalizing does.
      let mut out = PathBuf::new();
      for component in path.components() {
        match component {
          Component::ParentDir => {
            out.pop();
          }
          other => out.push(other.as_os_str()),
        }
      }
      out
    })
    .expect("parses");
    assert_eq!(
      file.folders,
      vec![
        WorkspaceFolder::new(base.join("app")),
        WorkspaceFolder {
          path: absolute("/work/shared"),
          name: Some("Shared".into()),
        },
        WorkspaceFolder::new(absolute("/elsewhere")),
      ]
    );
    assert_eq!(file.settings["files"]["exclude"][0].as_str(), Some("x"));
  }

  #[test]
  fn untitled_workspaces_name_their_folders_by_absolute_paths() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("kept").join("u1.flareite-workspace");
    let folder = WorkspaceFolder::new(dir.path().join("app"));
    write(
      &file,
      std::slice::from_ref(&folder),
      &toml::Table::new(),
      Paths::Absolute,
    )
    .expect("writes");
    let text = std::fs::read_to_string(&file).expect("reads");
    assert!(!text.contains(".."), "{text}");
    assert_eq!(
      read(&file, Path::to_path_buf).expect("reads").folders,
      [folder]
    );
  }

  #[test]
  fn unknown_keys_are_mistakes() {
    assert!(
      parse(
        "[[folders]]\npaths = \"a\"\n",
        Path::new("/"),
        Path::to_path_buf
      )
      .is_err()
    );
    assert!(parse("folder = 1\n", Path::new("/"), Path::to_path_buf).is_err());
  }

  #[test]
  fn files_are_written_relative_and_edited_in_place() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("all.flareite-workspace");
    let folders = vec![
      WorkspaceFolder::new(dir.path().join("app")),
      WorkspaceFolder {
        path: dir.path().join("lib"),
        name: Some("Library".into()),
      },
    ];
    let mut settings = toml::Table::new();
    settings.insert("search".into(), toml::Value::Table(toml::Table::new()));
    write(&file, &folders, &settings, Paths::Relative).expect("writes");
    let text = std::fs::read_to_string(&file).expect("reads");
    assert!(text.contains("path = \"app\""), "{text}");
    assert!(text.contains("name = \"Library\""), "{text}");
    assert_eq!(
      read(&file, Path::to_path_buf).expect("reads").folders,
      folders
    );

    // A comment the user added stays when the folders change.
    std::fs::write(&file, format!("# mine\n{text}")).expect("writes");
    set_folders(&file, &folders[1..], Paths::Relative).expect("edits");
    let text = std::fs::read_to_string(&file).expect("reads");
    assert!(text.contains("# mine"), "{text}");
    assert!(!text.contains("\"app\""), "{text}");
    assert!(text.find("[[folders]]") < text.find("[settings]"), "{text}");
    assert_eq!(
      read(&file, Path::to_path_buf).expect("reads").folders,
      folders[1..]
    );
  }

  #[test]
  fn relative_paths_climb_to_the_common_folder() {
    let base = absolute("/a/b/c");
    assert_eq!(
      relative_to(&base, &absolute("/a/b/c/d")),
      Some(PathBuf::from("d"))
    );
    assert_eq!(
      relative_to(&base, &absolute("/a/x")),
      Some(Path::new("..").join("..").join("x"))
    );
    assert_eq!(relative_to(&base, &base), Some(PathBuf::new()));
    if cfg!(windows) {
      assert_eq!(relative_to(&base, Path::new(r"D:\a")), None);
    }
  }

  #[test]
  fn ids_read_paths_saved_before_workspaces() {
    let id: WorkspaceId = serde_json::from_str(r#""/projects/demo""#).expect("reads");
    assert_eq!(
      id,
      WorkspaceId::Folder {
        path: "/projects/demo".into()
      }
    );
    let file = WorkspaceId::File {
      path: "/w.flareite-workspace".into(),
    };
    let text = serde_json::to_string(&file).expect("writes");
    assert_eq!(
      serde_json::from_str::<WorkspaceId>(&text).expect("reads"),
      file
    );
    assert_ne!(
      file.key(),
      WorkspaceId::Folder {
        path: "/w.flareite-workspace".into()
      }
      .key()
    );
  }
}
