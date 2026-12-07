# ADR 0064: The PATH programs get

- **Status:** Accepted
- **Date:** 2026-12-07

## Context

After installing or updating Flareite on Windows, extensions couldn't find their programs
(`cargo`, `node`, `git` from a user install) until Flareite was restarted. The MSI's launch
action (the **Launch Flareite** checkbox, and `AUTOLAUNCHAPP` when the updater installs) runs
inside Windows Installer, which builds the started process's environment with the system's
**Path** only: every folder from the user's **Path** was missing. The NSIS installer launches
through `ShellExecuteW` and inherits a full one.

Flareite passed its own environment to everything it started, so every program inherited the
short `PATH`. Terminals didn't: on Windows, `portable-pty` replaces a shell's `PATH` with the
registry's system and user **Path**, which also drops a `PATH` set before starting Flareite (a
particular Java first, say).

## Decisions

- **A search path.** `flareite-process` works out, once as Flareite starts, the `PATH` to find
  and start programs with: Flareite's own, with each folder of the registry's system then user
  **Path** it doesn't have appended (compared ignoring case, slash direction and a trailing
  slash). `%NAME%` references are expanded as Windows does for a new sign-in: the system's
  variables, then the user's, over Flareite's own. Folders are never removed or moved, so a
  `PATH` set before starting Flareite keeps its order.
- **Who gets it.** `ProcessGroup::spawn` (language servers, extension programs, development
  extension builds) sets it as `PATH` unless the command sets its own, and only when something
  was added, so nothing changes for a complete `PATH`. `find_on_path` searches it. A terminal
  gets it with anything added to the registry's **Path** since Flareite started also appended,
  so a tool installed a moment ago still works in a new shell; a terminal profile's own `PATH`
  wins.
- **Logged.** Startup logs the folders added, to tell this case from a missing install.
- **No `unsafe`.** The process's own environment isn't changed (`set_var` is `unsafe` in Rust
  2024, and the workspace denies `unsafe_code`); the registry is read with `windows-registry`,
  already in the tree.

## Consequences

- After installing or updating, programs are found without restarting Flareite.
- A change to the system's or user's **Path** reaches extensions' programs after a restart of
  Flareite, as before.
- On macOS and Linux nothing changes: the search path is Flareite's own `PATH`.

## Alternatives considered

- **Launch through Explorer from the MSI** (`explorer.exe flareite.exe`). The app would inherit
  Explorer's environment, but the arguments the updater passes the new instance are lost, and it
  relies on Explorer handing the launch to the running shell.
- **Make the per-user NSIS installer the update default.** It inherits a full environment, but
  moves where Flareite is installed for everyone on the MSI.
- **Replace `PATH` with the registry's.** Simpler, but drops a `PATH` set before starting
  Flareite, as terminals did.
