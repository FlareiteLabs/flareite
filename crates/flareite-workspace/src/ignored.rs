//! Which changed paths ignore rules leave out, for batches of file-change
//! notifications.
//!
//! A build writes thousands of files under one ignored folder (`target/`,
//! `node_modules/`). Deciding from the top down, with each folder's listing
//! read once per batch, costs one listing of that folder's parent for the
//! whole batch, however many files changed below it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::filters::ExcludeFilter;
use crate::tree::non_ignored_children;

/// Decides whether paths in folder `root` are ignored (by `.gitignore`,
/// `.ignore`, and git's excludes, as the explorer marks them) or excluded
/// (by `files.exclude`, when given). Folder listings are kept for the
/// check's life, so make one per batch of changes: a file created after
/// its folder was listed would be taken for ignored.
pub struct IgnoreCheck<'a> {
  root: PathBuf,
  exclude: Option<&'a ExcludeFilter>,
  listings: HashMap<PathBuf, HashSet<PathBuf>>,
  /// Whether an entry is left out, given that the folders it's in aren't.
  decided: HashMap<PathBuf, bool>,
}

impl<'a> IgnoreCheck<'a> {
  /// Ignore rules only (`exclude` `None`), or exclusions too.
  pub fn new(root: &Path, exclude: Option<&'a ExcludeFilter>) -> Self {
    Self {
      root: root.to_path_buf(),
      exclude,
      listings: HashMap::new(),
      decided: HashMap::new(),
    }
  }

  /// The topmost of `path` and the folders it's in (below the root) that's
  /// left out, or `None` if none is (or `path` isn't under the root). A
  /// path that doesn't exist, such as a deleted file, is decided by the
  /// folders it's in and by exclusions only.
  pub fn left_out_at(&mut self, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(&self.root).ok()?;
    let mut current = self.root.clone();
    for component in relative.components() {
      let parent = current.clone();
      current.push(component);
      if self.left_out(&parent, &current) {
        return Some(current);
      }
    }
    None
  }

  /// Whether `path` or a folder it's in is left out.
  pub fn is_left_out(&mut self, path: &Path) -> bool {
    self.left_out_at(path).is_some()
  }

  fn left_out(&mut self, parent: &Path, entry: &Path) -> bool {
    if let Some(&known) = self.decided.get(entry) {
      return known;
    }
    let excluded = self
      .exclude
      .is_some_and(|exclude| exclude.is_excluded(&self.root, entry));
    let left_out = excluded
      || (!self
        .listings
        .entry(parent.to_path_buf())
        .or_insert_with(|| non_ignored_children(parent))
        .contains(entry)
        // Not listed because it's gone, which says nothing about it.
        && entry.symlink_metadata().is_ok());
    self.decided.insert(entry.to_path_buf(), left_out);
    left_out
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).expect("mkdir");
    fs::create_dir_all(root.join("target/debug/deps")).expect("mkdir");
    fs::create_dir_all(root.join("src")).expect("mkdir");
    fs::write(root.join(".gitignore"), "target/\n*.log\n").expect("write");
    fs::write(root.join("target/debug/deps/a.rlib"), "").expect("write");
    fs::write(root.join("src/main.rs"), "").expect("write");
    fs::write(root.join("src/run.log"), "").expect("write");
    dir
  }

  #[test]
  fn finds_the_topmost_ignored_folder() {
    let dir = workspace();
    let root = dir.path();
    let mut check = IgnoreCheck::new(root, None);
    assert_eq!(
      check.left_out_at(&root.join("target/debug/deps/a.rlib")),
      Some(root.join("target"))
    );
    assert_eq!(
      check.left_out_at(&root.join("src/run.log")),
      Some(root.join("src/run.log"))
    );
    assert_eq!(check.left_out_at(&root.join("src/main.rs")), None);
    // Not excluded without the exclusions.
    assert_eq!(check.left_out_at(&root.join(".git")), None);
    assert_eq!(check.left_out_at(Path::new("/elsewhere/file")), None);
  }

  #[test]
  fn deleted_paths_go_by_their_folders() {
    let dir = workspace();
    let root = dir.path();
    let mut check = IgnoreCheck::new(root, None);
    assert_eq!(
      check.left_out_at(&root.join("target/debug/gone.rlib")),
      Some(root.join("target"))
    );
    assert_eq!(check.left_out_at(&root.join("src/gone.rs")), None);
  }

  #[test]
  fn exclusions_count_when_given() {
    let dir = workspace();
    let root = dir.path();
    let exclude = ExcludeFilter::new(&[".git"]).expect("valid");
    let mut check = IgnoreCheck::new(root, Some(&exclude));
    assert_eq!(
      check.left_out_at(&root.join(".git/index")),
      Some(root.join(".git"))
    );
    assert!(!check.is_left_out(&root.join("src/main.rs")));
  }
}
