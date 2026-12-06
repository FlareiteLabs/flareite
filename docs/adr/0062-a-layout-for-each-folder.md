# ADR 0062: A layout for each folder

- **Status:** Accepted
- **Date:** 2026-12-05

## Context

Flareite kept one session: `state.json` held the open folder, the open files, and the
frontend's layout (the dock's tree with its documents, terminals, extensions' layout tabs such as
Claude Code chats, and windows). Opening another folder only swapped the backend's root and
restarted the language servers. Every tab stayed open: files of the old folder, its terminals
(still in the old folder), its chats (still talking about the old folder).

The user wanted each folder's tabs saved as that folder's layout when another opens, and the
other folder's layout restored, or made the first time. Workspaces of several folders come next
(stage 2), and use the same sessions.

## Decisions

### A session per folder

`state.json` keeps what isn't a folder's: the open folder, the folders opened recently (at most
20), files' folded regions, update bookkeeping, and `shared`, the frontend's window-wide values
(zoom, the minimap). Each folder gets `sessions/<FNV-1a of its path>.json` holding the folder's
path (a hash collision reads as no session), its open files, the active file, and its layout:
the dock, expanded folders, section sizes, and where its windows are. Having no folder open is a
session too, `sessions/no-folder.json`.

The first launch moves `state.json`'s open files, active file, and layout into the open folder's
session; the layout's zoom and minimap become `shared`.

### Switching

Opening a folder (the dialog, a recent one, a dropped one, an extension's `open-folder`) and
closing it all go through `workspace_switch`:

1. The frontend saves its layout at once rather than after its 500 ms wait.
2. The backend asks about unsaved changes, as closing the window does (Save All, Don't Save,
   Cancel). Cancel stays put.
3. It switches to the other folder's session, starting a new **generation**. Layout saves carry
   the generation the workbench loaded, and saves from an earlier one are dropped, so the old
   workbench can't write its layout into the new folder's session.
4. It puts the open folder's tabs away: documents close (hidden ones too), terminals end,
   windows tabs were dragged into close, web page views close, and the extension host forgets
   layout tabs, previews, and viewers.
5. The folder opens (language servers restart, extensions hear `folder-changed`), then the
   session's files open as at launch, with any files dropped along with the folder, the last of
   them active.
6. The workbench reloads its page, and restores the session exactly as it does at launch.

Reloading reuses the launch path, which already rebuilds every piece of the workbench's state
(the dock, documents, terminals, previews, layout tabs, windows) from what the backend has. Taking
the workbench apart in place would mean resetting each module's state by hand, and missing one
would carry a tab or a listener into the other folder. VS Code reloads its window to switch
folders too. The reload takes a moment and shows the page loading.

**Terminals end.** A terminal belongs to its folder, and keeping shells running in the background
for folders that aren't shown would let them pile up unseen. Coming back to the folder starts a
fresh shell where its terminals were, as a launch does.

### A folder opened for the first time

It starts with the open folder's arrangement of views (the side bar, its groups and sizes, view
sections, windows still holding views), without tabs of documents, terminals, pages, viewers, or
layouts, with the explorer showing and no folders expanded. The frontend builds it
(`dockForNewFolder`) and sends it with the switch; the backend uses it only for a folder without
a session.

### Layout tabs are put away, not closed

A layout tab's `closed` fill tells its extension to forget it: Claude Code ends the chat and
forgets which session the tab holds. A switch doesn't close tabs, it puts them away, so they get
no fill. They leave `layouts::tabs()`, `folder-changed` follows, and when the folder opens again
its saved tabs come back `restored`, as they do at launch. Tab keys should stay unique across
folders (Claude Code numbers chats in global storage). The WIT is unchanged: `restored` already
covers a tab coming back without its layout.

Claude Code now stops the chats whose tabs are no longer listed when it hears `folder-changed`:
their CLI ends, and each tab's session stays recorded in the folder's storage, so the chat
continues (`--resume`) when the folder opens again.

### Open Recent

**File: Open Recent…** (Ctrl+R) lists the folders opened recently that still exist, besides the
open one, and the explorer lists the five most recent while no folder is open.
