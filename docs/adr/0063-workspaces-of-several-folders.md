# ADR 0063: Workspaces of several folders

- **Status:** Accepted
- **Date:** 2026-12-07

## Context

Flareite opened one folder at a time. A project that spans folders (an app and a library it
shares with others, a game and its tools) meant switching back and forth, which ADR 0062 made
cheap but not simultaneous. VS Code calls several folders opened together a workspace, saved as a
`.code-workspace` file.

One folder was assumed everywhere: the backend held one root (its file index, watcher, search,
the explorer's listings, trust, folder settings, language server roots), the frontend showed
paths relative to it, and extensions had `workspace::folder()`.

## Decisions

### What's open

What's open is a folder on its own, or a **workspace**: a `.flareite-workspace` file (TOML)
naming its folders, with `[settings]` for all of them.

```toml
[[folders]]
path = "app"           # relative to this file, or absolute

[[folders]]
path = "../shared"
name = "Shared code"   # what the explorer calls it

[settings]
files.exclude = ["**/target"]
```

- **Untitled workspaces.** Adding a folder to a folder open on its own makes an untitled
  workspace, kept in the app's data (`workspaces/<id>.flareite-workspace`) until **Save
  Workspace As…** writes it where the user chooses. Its session (ADR 0062) moves with it: the
  tabs stay open, and saving moves it again.
- **Identity.** Sessions and the recent list name what's open as a folder, a workspace file, or
  an untitled workspace (`WorkspaceId`). A path saved before workspaces reads as a folder.
- **Folders.** At most 64, in order, without repeats; folders the file names that are missing are
  left out (and logged), and a workspace with none fails to open. A workspace keeps at least one
  folder: the last can't be removed (close the workspace instead). Folders paths are written
  relative to the file where they can be, with `/`, so a workspace file can be committed with
  the project. Editing the folders keeps the rest of the file as written (`toml_edit`).
- **Changing it.** Adding and removing folders happens in place, without reloading the window:
  the folders' indexes and watchers are kept, new ones start, removed ones stop, and language
  servers restart. Saving the workspace file (in the editor, or another program changing it while
  it's inside one of its folders) applies its folders and settings.

### Each folder on its own

- **Index, watcher, search.** Each folder has its own Go to File index and file watcher. Go to
  File merges the folders' matches by score; search and replace go through every folder, the
  match limit counting them all. With several folders, paths are shown after their folder's name
  (`app/src/main.rs`), as two folders may hold files of the same name.
- **Explorer.** In a workspace, each folder is a row of its own, open unless the user collapsed
  it (`collapsedRoots` in the session's layout), with a menu to add folders or remove it. Rows
  of the folders themselves can't be renamed, moved, or deleted.
- **Trust** stays per folder, as decisions always were. A workspace asks once, listing every
  folder not decided yet; the dialog trusts or restricts them together. A folder's language
  servers start only when it's trusted. Outside every folder (a file opened from elsewhere),
  programs run only when all of them are.
- **Language servers** are per folder: a file's server is rooted at the folder holding it (the
  innermost, as folders may nest), else at its root markers, as before.

### Settings

As in VS Code. Settings for the whole workspace (files, search, schemas, language servers,
extensions' settings) are the workspace file's `[settings]`, which can set what a folder's
settings file can, and apply while every folder is trusted. Each folder's own
`.flareite/settings.toml` sets only `[editor]` in a workspace, for the files inside it; its
other settings are reported as ignored, to be set in the workspace file.

- **Per file.** The backend resolves settings for a path (`SettingsState::get_for`): indentation
  when a file opens (restored files now get theirs and their `.editorconfig`'s too), format on
  save, the formatter chosen for a language. Changing settings re-indents documents indented by
  them.
- **The editor.** The frontend gets each folder's display settings (wrap, rulers, whitespace,
  indent guides, line numbers, tab size) with the settings, and an editor shows its file's.
- **The settings editor's Workspace tab** shows and edits the workspace file's `[settings]`; a
  folder open on its own keeps its `.flareite/settings.toml` there.

A folder open on its own works as before: its settings file applies to everything.

### Extensions: API 2.6

- **`workspace::folders()`** returns every open folder with its name and trust. `folder()` is
  the first, so extensions built before 2.6 keep working on a workspace's first folder.
- What took the open folder takes any of them: `files` paths, `watch`, `open-externally`,
  `language-servers::set-folders`, file pages in layouts, and starting extensions for files in a
  folder (`on-folder-contains`). A program runs if the folder holding its cwd is trusted; without
  a cwd it runs in the first folder.
- **Storage.** The `workspace` scope is kept by the workspace file (an untitled one's too), and
  by the folder's path for a folder open on its own, as before.
- Git, Rust, Luau, and Rojo look at every folder.

## Consequences

- The workspace file is watched only when it's inside one of its folders, or saved in the
  editor. One kept elsewhere and changed by another program applies when the workspace next
  opens.
- Dropping a `.flareite-workspace` file on the window opens it; opening one from the explorer
  edits it as text. **File: Open Workspace from File…** opens one.
