//! The `PATH` programs are found on and started with.
//!
//! It's Flareite's own `PATH`, plus, on Windows, any folder from the
//! system and user `Path` in the registry that it's missing. Flareite
//! started by its installer (after installing or updating) inherits the
//! system `Path` only: Windows Installer builds that process's environment
//! without the user's. Flareite started from Explorer after a tool was
//! installed may have a `PATH` from before it. Folders are only ever added,
//! after the rest, so a `PATH` set before starting Flareite (a particular
//! Java first, say) still comes first.
//!
//! It's worked out once, as Flareite starts: restart Flareite to pick up a
//! change to the system's or user's `Path`, except in a new terminal, which
//! gets the [latest](latest_search_path).

use std::ffi::{OsStr, OsString};
use std::sync::OnceLock;

struct SearchPath {
  /// `None` when nothing was added: programs get Flareite's own `PATH`.
  path: Option<OsString>,
  added: Vec<String>,
}

static SEARCH_PATH: OnceLock<SearchPath> = OnceLock::new();

fn get() -> &'static SearchPath {
  SEARCH_PATH.get_or_init(|| {
    let current = std::env::var_os("PATH");
    let (path, added) = merge(current.as_deref(), &registry_path());
    SearchPath {
      path: (!added.is_empty()).then_some(path),
      added,
    }
  })
}

/// The `PATH` to find and start programs with.
pub fn search_path() -> Option<OsString> {
  get().path.clone().or_else(|| std::env::var_os("PATH"))
}

/// The search path with any folder added to the system's or user's `Path`
/// since Flareite started appended, for a terminal, where a tool installed
/// a moment ago should work in a new shell.
pub fn latest_search_path() -> Option<OsString> {
  let path = search_path();
  let (latest, added) = merge(path.as_deref(), &registry_path());
  if added.is_empty() { path } else { Some(latest) }
}

/// The folders the search path adds to Flareite's own `PATH`, in order.
/// Empty unless Flareite was started with some of the system's or user's
/// `Path` missing (only on Windows).
pub fn path_additions() -> &'static [String] {
  &get().added
}

/// The search path when it differs from Flareite's own `PATH`, so a program
/// must be given it.
pub(crate) fn changed_path() -> Option<&'static OsStr> {
  get().path.as_deref()
}

/// Whether `key` names the `PATH` variable (case-insensitive on Windows).
pub(crate) fn is_path_key(key: &OsStr) -> bool {
  if cfg!(windows) {
    key.eq_ignore_ascii_case("PATH")
  } else {
    key == "PATH"
  }
}

/// `current` with each folder of `extra` that it doesn't already have
/// appended, and the folders appended.
fn merge(current: Option<&OsStr>, extra: &[String]) -> (OsString, Vec<String>) {
  let mut seen: Vec<String> = current
    .map(|current| {
      std::env::split_paths(current)
        .map(|dir| folder_key(&dir.to_string_lossy()))
        .collect()
    })
    .unwrap_or_default();
  let mut path = current.map(OsStr::to_owned).unwrap_or_default();
  let mut added = Vec::new();
  for dir in extra {
    let key = folder_key(dir);
    if key.is_empty() || seen.contains(&key) {
      continue;
    }
    seen.push(key);
    if !path.is_empty() && !path.to_string_lossy().ends_with(';') {
      path.push(";");
    }
    if dir.contains(';') {
      path.push(format!("\"{dir}\""));
    } else {
      path.push(dir);
    }
    added.push(dir.clone());
  }
  (path, added)
}

/// What a `PATH` folder is compared by: Windows paths ignore case, either
/// slash, and a trailing slash.
fn folder_key(dir: &str) -> String {
  dir
    .trim()
    .replace('/', "\\")
    .trim_end_matches('\\')
    .to_lowercase()
}

/// Expands `%NAME%` in `value` as Windows does: a variable `lookup` doesn't
/// know is left as it is.
#[cfg(any(windows, test))]
fn expand(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
  let mut out = String::with_capacity(value.len());
  let mut rest = value;
  while let Some(start) = rest.find('%') {
    out.push_str(&rest[..start]);
    let after = &rest[start + 1..];
    match after.find('%') {
      Some(end) if end > 0 => match lookup(&after[..end]) {
        Some(found) => {
          out.push_str(&found);
          rest = &after[end + 1..];
        }
        None => {
          out.push_str(&rest[start..start + end + 2]);
          rest = &after[end + 1..];
        }
      },
      _ => {
        out.push('%');
        rest = after;
      }
    }
  }
  out.push_str(rest);
  out
}

/// The folders of the system `Path` then the user `Path` in the registry,
/// expanded as Windows does for a new sign-in: each variable from the
/// system's then the user's, in that order, over Flareite's own.
#[cfg(windows)]
fn registry_path() -> Vec<String> {
  use std::collections::HashMap;

  use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE, Type};

  fn strings(root: &Key, path: &str) -> Vec<(String, String)> {
    let Ok(key) = root.open(path) else {
      return Vec::new();
    };
    let Ok(values) = key.values() else {
      return Vec::new();
    };
    values
      .filter(|(_, value)| matches!(value.ty(), Type::String | Type::ExpandString))
      .filter_map(|(name, value)| Some((name, String::try_from(value).ok()?)))
      .collect()
  }

  let mut vars: HashMap<String, String> = std::env::vars_os()
    .map(|(name, value)| {
      (
        name.to_string_lossy().to_uppercase(),
        value.to_string_lossy().into_owned(),
      )
    })
    .collect();
  let mut paths = Vec::new();
  for (root, key) in [
    (
      LOCAL_MACHINE,
      r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    ),
    (CURRENT_USER, "Environment"),
  ] {
    let values = strings(root, key);
    for (name, raw) in &values {
      if !name.eq_ignore_ascii_case("PATH") {
        let value = expand(raw, |name| vars.get(&name.to_uppercase()).cloned());
        vars.insert(name.to_uppercase(), value);
      }
    }
    if let Some((_, raw)) = values
      .iter()
      .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
    {
      paths.push(raw.clone());
    }
  }
  paths
    .iter()
    .flat_map(|raw| {
      let path = expand(raw, |name| vars.get(&name.to_uppercase()).cloned());
      std::env::split_paths(&path)
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
    })
    .collect()
}

#[cfg(not(windows))]
fn registry_path() -> Vec<String> {
  Vec::new()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn strings(dirs: &[&str]) -> Vec<String> {
    dirs.iter().map(|dir| (*dir).to_owned()).collect()
  }

  #[test]
  fn missing_folders_are_appended_after_the_current_path() {
    let (path, added) = merge(
      Some(OsStr::new(r"C:\jdk-17\bin;C:\Windows")),
      &strings(&[r"C:\jdk-25\bin", r"C:\Windows", r"C:\Users\me\.cargo\bin"]),
    );
    assert_eq!(
      path,
      OsString::from(r"C:\jdk-17\bin;C:\Windows;C:\jdk-25\bin;C:\Users\me\.cargo\bin")
    );
    assert_eq!(
      added,
      strings(&[r"C:\jdk-25\bin", r"C:\Users\me\.cargo\bin"])
    );
  }

  #[test]
  fn folders_already_there_are_kept_where_they_are() {
    // The terminal moved one of the registry's folders to the front.
    let current = r"C:\jdk-17\bin;C:\Windows\system32;C:\jdk-25\bin";
    let (path, added) = merge(
      Some(OsStr::new(current)),
      &strings(&[r"c:\JDK-25\bin\", r"C:/Windows/System32", r"C:\jdk-17\bin"]),
    );
    assert_eq!(path, OsString::from(current));
    assert!(added.is_empty());
  }

  #[test]
  fn registry_folders_are_added_once_and_empties_skipped() {
    let (path, added) = merge(None, &strings(&[r"C:\a", "", r"C:\b", r"C:\A\", "  "]));
    assert_eq!(path, OsString::from(r"C:\a;C:\b"));
    assert_eq!(added, strings(&[r"C:\a", r"C:\b"]));
  }

  #[test]
  fn a_trailing_separator_is_not_doubled() {
    let (path, _) = merge(Some(OsStr::new(r"C:\a;")), &strings(&[r"C:\b"]));
    assert_eq!(path, OsString::from(r"C:\a;C:\b"));
  }

  #[test]
  fn a_folder_with_a_separator_is_quoted() {
    let (path, _) = merge(Some(OsStr::new(r"C:\a")), &strings(&[r"C:\b;c"]));
    assert_eq!(path, OsString::from(r#"C:\a;"C:\b;c""#));
  }

  #[test]
  fn variables_expand_and_unknown_ones_stay() {
    let lookup = |name: &str| match name {
      "USERPROFILE" => Some(r"C:\Users\me".to_owned()),
      "PNPM_HOME" => Some(r"C:\pnpm".to_owned()),
      _ => None,
    };
    assert_eq!(
      expand(r"%USERPROFILE%\.cargo\bin;%PNPM_HOME%\bin", lookup),
      r"C:\Users\me\.cargo\bin;C:\pnpm\bin"
    );
    assert_eq!(expand(r"%NOPE%\bin", lookup), r"%NOPE%\bin");
    assert_eq!(expand("100%", lookup), "100%");
    assert_eq!(expand("%%USERPROFILE%", lookup), r"%C:\Users\me");
  }

  #[test]
  fn path_keys() {
    assert!(is_path_key(OsStr::new("PATH")));
    assert_eq!(is_path_key(OsStr::new("Path")), cfg!(windows));
    assert!(!is_path_key(OsStr::new("PATHEXT")));
  }
}
