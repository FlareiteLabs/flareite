//! The file index behind Go to File: relative paths of the workspace's
//! non-ignored files, built in the background and kept up to date
//! incrementally from file-change notifications.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::WalkBuilder;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::filters::{ExcludeFilter, to_slash};
use crate::ignored::IgnoreCheck;

/// Most files indexed. Larger workspaces are indexed partially.
pub const MAX_INDEXED_FILES: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
  /// Path relative to the workspace root, with `/` separators.
  pub relative: String,
  /// UTF-16 indices of the matched characters in `relative`, for highlighting.
  pub indices: Vec<u32>,
}

#[derive(Debug, Default)]
pub struct FileIndex {
  root: PathBuf,
  files: BTreeSet<String>,
  truncated: bool,
}

/// Walks `root` for non-ignored, non-excluded files. Returns early (with what
/// it has) when `cancel` is set.
pub fn scan_files(root: &Path, exclude: &ExcludeFilter, cancel: &AtomicBool) -> FileIndex {
  let mut index = FileIndex {
    root: root.to_path_buf(),
    ..FileIndex::default()
  };
  index.add_tree(root, exclude, cancel);
  index
}

/// The files in `folder` (inside `root`) and its subfolders that the
/// exclusions and ignore rules leave in, as Go to File lists them: sorted, at
/// most `limit`, and whether more were left out.
pub fn files_in(
  root: &Path,
  folder: &Path,
  exclude: &ExcludeFilter,
  limit: usize,
) -> (Vec<PathBuf>, bool) {
  let (root, filter) = (root.to_path_buf(), exclude.clone());
  let mut files = Vec::new();
  let mut truncated = false;
  // Walked in order, so which files are left out doesn't depend on the
  // order the file system lists folders in (sorted only on Windows).
  let walker = WalkBuilder::new(folder)
    .hidden(false)
    .filter_entry(move |entry| !filter.is_excluded(&root, entry.path()))
    .sort_by_file_name(|a, b| a.cmp(b))
    .build();
  for entry in walker.filter_map(Result::ok) {
    if entry.file_type().is_some_and(|kind| kind.is_file()) {
      if files.len() == limit {
        truncated = true;
        break;
      }
      files.push(entry.into_path());
    }
  }
  files.sort();
  (files, truncated)
}

impl FileIndex {
  /// An index of the given relative paths (`/`-separated) without touching
  /// the disk, for tests and benchmarks.
  pub fn from_paths(root: &Path, paths: impl IntoIterator<Item = String>) -> Self {
    let mut index = Self {
      root: root.to_path_buf(),
      ..Self::default()
    };
    for path in paths {
      index.insert(path);
    }
    index
  }

  pub fn root(&self) -> &Path {
    &self.root
  }

  pub fn len(&self) -> usize {
    self.files.len()
  }

  pub fn is_empty(&self) -> bool {
    self.files.is_empty()
  }

  /// Whether the file limit was reached, so some files are missing.
  pub fn is_truncated(&self) -> bool {
    self.truncated
  }

  /// Applies file-change notifications for `paths` (absolute): new files and
  /// directories are added, deleted ones removed.
  pub fn update(&mut self, paths: &[PathBuf], exclude: &ExcludeFilter) {
    let root = self.root.clone();
    self.update_with(paths, exclude, &mut IgnoreCheck::new(&root, Some(exclude)));
  }

  /// [`Self::update`] deciding what's left out with `check`, made for this
  /// index's root with `exclude`, to share its listings with other users
  /// of the same batch of changes.
  pub fn update_with(
    &mut self,
    paths: &[PathBuf],
    exclude: &ExcludeFilter,
    check: &mut IgnoreCheck<'_>,
  ) {
    let never = AtomicBool::new(false);
    for path in paths {
      let Ok(relative) = path.strip_prefix(&self.root) else {
        continue;
      };
      if relative.as_os_str().is_empty() {
        continue;
      }
      let key = to_slash(relative);
      self.remove_tree(&key);
      if !path.exists() || check.is_left_out(path) {
        continue;
      }
      if path.is_dir() {
        self.add_tree(path, exclude, &never);
      } else {
        self.insert(key);
      }
    }
  }

  /// Fuzzy-matches `query` against the indexed paths. Returns the best
  /// `limit` matches, best first. An empty query returns the first files.
  pub fn query(&self, query: &str, limit: usize) -> Vec<FileMatch> {
    self
      .query_scored(query, limit)
      .into_iter()
      .map(|(_, found)| found)
      .collect()
  }

  /// [`Self::query`] with each match's score (higher is better; 0 for an
  /// empty query), to merge several indexes' matches.
  pub fn query_scored(&self, query: &str, limit: usize) -> Vec<(u32, FileMatch)> {
    if query.trim().is_empty() {
      return self
        .files
        .iter()
        .take(limit)
        .map(|relative| {
          (
            0,
            FileMatch {
              relative: relative.clone(),
              indices: Vec::new(),
            },
          )
        })
        .collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buffer = Vec::new();
    let mut scored: Vec<(u32, &String)> = self
      .files
      .iter()
      .filter_map(|relative| {
        let score = pattern.score(Utf32Str::new(relative, &mut buffer), &mut matcher)?;
        Some((score, relative))
      })
      .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
    scored
      .into_iter()
      .take(limit)
      .map(|(score, relative)| {
        let mut indices = Vec::new();
        pattern.indices(
          Utf32Str::new(relative, &mut buffer),
          &mut matcher,
          &mut indices,
        );
        indices.sort_unstable();
        indices.dedup();
        (
          score,
          FileMatch {
            relative: relative.clone(),
            indices: char_to_utf16_indices(relative, &indices),
          },
        )
      })
      .collect()
  }

  fn add_tree(&mut self, dir: &Path, exclude: &ExcludeFilter, cancel: &AtomicBool) {
    let root = self.root.clone();
    let filter = exclude.clone();
    let walker = WalkBuilder::new(dir)
      .hidden(false)
      .filter_entry(move |entry| !filter.is_excluded(&root, entry.path()))
      .build();
    for entry in walker.filter_map(Result::ok) {
      if cancel.load(Ordering::Relaxed) || self.truncated {
        return;
      }
      if entry.file_type().is_some_and(|kind| kind.is_file())
        && let Ok(relative) = entry.path().strip_prefix(&self.root)
      {
        self.insert(to_slash(relative));
      }
    }
  }

  fn insert(&mut self, relative: String) {
    if self.files.len() >= MAX_INDEXED_FILES {
      self.truncated = true;
    } else {
      self.files.insert(relative);
    }
  }

  /// Removes `key` and everything below it.
  fn remove_tree(&mut self, key: &str) {
    self.files.remove(key);
    let prefix = format!("{key}/");
    let below: Vec<String> = self
      .files
      .range(prefix.clone()..)
      .take_while(|path| path.starts_with(&prefix))
      .cloned()
      .collect();
    for path in below {
      self.files.remove(&path);
    }
  }
}

fn char_to_utf16_indices(text: &str, char_indices: &[u32]) -> Vec<u32> {
  let mut utf16 = Vec::with_capacity(char_indices.len());
  let mut wanted = char_indices.iter().peekable();
  let mut offset = 0u32;
  for (index, c) in text.chars().enumerate() {
    if wanted.peek().is_some_and(|&&w| w as usize == index) {
      utf16.push(offset);
      wanted.next();
    }
    offset += c.len_utf16() as u32;
  }
  utf16
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    fs::create_dir_all(root.join("src/editor")).expect("mkdir");
    fs::create_dir_all(root.join(".git")).expect("mkdir");
    fs::create_dir_all(root.join("target/debug")).expect("mkdir");
    fs::write(root.join(".gitignore"), "target/\n").expect("write");
    fs::write(root.join("src/main.rs"), "").expect("write");
    fs::write(root.join("src/editor/view.rs"), "").expect("write");
    fs::write(root.join("target/debug/out.bin"), "").expect("write");
    fs::write(root.join("README.md"), "").expect("write");
    dir
  }

  fn files(index: &FileIndex) -> Vec<String> {
    index
      .query("", usize::MAX)
      .into_iter()
      .map(|m| m.relative)
      .collect()
  }

  #[test]
  fn indexes_non_ignored_files() {
    let dir = workspace();
    let exclude = ExcludeFilter::new(&[".git"]).expect("valid");
    let index = scan_files(dir.path(), &exclude, &AtomicBool::new(false));
    assert_eq!(
      files(&index),
      vec![
        ".gitignore",
        "README.md",
        "src/editor/view.rs",
        "src/main.rs"
      ]
    );
  }

  #[test]
  fn lists_a_folders_files_like_the_index() {
    let dir = workspace();
    let root = dir.path();
    let exclude = ExcludeFilter::new(&[".git"]).expect("valid");
    fs::write(root.join(".git/config"), "").expect("write");
    let (all, truncated) = files_in(root, root, &exclude, 10);
    assert!(!truncated);
    assert_eq!(
      all,
      vec![
        root.join(".gitignore"),
        root.join("README.md"),
        root.join("src/editor/view.rs"),
        root.join("src/main.rs"),
      ]
    );
    assert_eq!(
      files_in(root, &root.join("src"), &exclude, 1),
      (vec![root.join("src/editor/view.rs")], true)
    );
  }

  #[test]
  fn fuzzy_queries_rank_and_highlight_matches() {
    let dir = workspace();
    let exclude = ExcludeFilter::new(&[".git"]).expect("valid");
    let index = scan_files(dir.path(), &exclude, &AtomicBool::new(false));
    let results = index.query("edview", 10);
    assert_eq!(
      results.first().map(|m| m.relative.as_str()),
      Some("src/editor/view.rs")
    );
    assert!(!results[0].indices.is_empty());
    assert!(index.query("zzzz", 10).is_empty());
  }

  #[test]
  fn updates_follow_file_changes() {
    let dir = workspace();
    let root = dir.path();
    let exclude = ExcludeFilter::new(&[".git"]).expect("valid");
    let mut index = scan_files(root, &exclude, &AtomicBool::new(false));

    fs::create_dir_all(root.join("docs")).expect("mkdir");
    fs::write(root.join("docs/guide.md"), "").expect("write");
    fs::write(root.join("target/new.bin"), "").expect("write");
    fs::remove_dir_all(root.join("src/editor")).expect("rm");
    index.update(
      &[
        root.join("docs"),
        root.join("target/new.bin"),
        root.join("src/editor"),
      ],
      &exclude,
    );
    assert_eq!(
      files(&index),
      vec![".gitignore", "README.md", "docs/guide.md", "src/main.rs"]
    );
  }

  #[test]
  fn highlight_indices_are_utf16_offsets() {
    assert_eq!(char_to_utf16_indices("🦀ab", &[1, 2]), vec![2, 3]);
  }
}
