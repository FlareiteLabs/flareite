//! A program a terminal runs. Which ones are installed is up to
//! [`profiles`](crate::profiles).

use std::path::PathBuf;

/// A program to run in a terminal, with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
  pub program: String,
  pub args: Vec<String>,
}

/// The first file named `name` in a directory of Flareite's [search
/// path](flareite_process::search_path).
pub fn find_on_path(name: &str) -> Option<PathBuf> {
  let path = flareite_process::search_path()?;
  std::env::split_paths(&path)
    .map(|dir| dir.join(name))
    .find(|candidate| candidate.is_file())
}
