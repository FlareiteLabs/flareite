# ADR 0066: File changes during builds

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Building a large Rust project in the integrated terminal locked Flareite up. Cargo writes
thousands of files under `target/` while it builds, and the folder's watcher reported every one
of them, in batches every 250 ms, to everything that listens:

- **The Go to File index** decided whether each path was ignored by listing every folder from
  the path up to the root, with its ignore files, once per path. For `target/debug/deps/x.rlib`
  that listed `deps` (often tens of thousands of entries), then `debug`, then `target`, before
  the root's `.gitignore` said `target/` was ignored. It did this under the index's write lock.
- **Reloading** queued a High-priority task per path on the shared worker pool (256 queued tasks
  at most). Each took the editor lock to look for an open document of its file. The flood
  filled the queue, so other queued work (syntax parsing, searches) was dropped to make room.
- **The settings check** canonicalized each folder's settings file once per changed path.
- **Extensions** that watch the folder, Git among them, heard of every path: Git ran
  `git status` for the whole build, and a batch of more than 10,000 paths became an overflow
  that made it look again at every diff and change marker.
- **The frontend** kept a version per changed path, forever, copying the whole record on every
  batch, and every layout tab and viewer re-rendered.

## Decisions

- **Decide from the top down, once per batch.** `flareite_workspace::IgnoreCheck` decides
  whether a path is ignored (and, for the index, excluded) by checking the root's entry first,
  then each folder below it, stopping at the first that's left out. Each folder is listed once
  per batch, so changes under `target/` cost one listing of the root's entries. A path that
  doesn't exist (a deleted file) is decided by the folders it's in. The check is made per batch,
  not kept: a listing read before a file was created would take the file for ignored.
- **Reload only open files.** The watcher's thread takes the paths of open documents once per
  batch, and only changed files among them are queued to reload.
- **The settings files once.** The folders' settings files are worked out once per batch.
- **Extensions choose.** Extensions keep hearing of ignored files through `watch`: Rojo reads a
  `sourcemap.json` that projects usually ignore, and others may need generated files. A new
  function, `workspace::watch-unignored` (API 2.8), watches without them, unless the watched
  path is inside the ignored folder. The app passes the host each batch's topmost ignored
  folders and files (gitignore rules only: `files.exclude` hides `.git`, which Git watches), and
  the host leaves the paths in them out of those watches. Extensions don't start for files
  created in ignored folders (`on-folder-contains`).
- **The frontend keeps only what's shown.** Viewers and layout tabs register the files and
  folders they show (`watchFileChanges`); a batch bumps the versions of those it touches, and
  changes nothing when it touches none.

## Consequences

- A build's changes cost a listing of the root's entries per batch, and nothing per path beyond
  a few lookups, instead of listing large folders once per path.
- The worker pool's queue isn't flooded, so parses and searches aren't dropped during builds.
- Extensions that watch with `watch-unignored` need a Flareite with API 2.8; those built before it
  load unchanged and hear what they did.
- Files in ignored folders that are open in the editor still reload when they change.

## Alternatives considered

- **Leave ignored files out for every watch.** Simpler, but breaks extensions that read
  generated, ignored files, such as Rojo's sourcemap.
- **Keep listings between batches.** Saves the root's listing per batch, but a file created
  after its folder was listed would look ignored until something cleared the cache.
- **Exclude `target` by default.** Hides the folder from the explorer, and other build folders
  (`node_modules`, `dist`, `build`) would each need a pattern.
