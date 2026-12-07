/**
 * What's open (a folder, or a workspace of folders, ADR 0063) and the
 * explorer tree. Directory listings are fetched lazily when a folder is
 * expanded and refreshed when the backend reports changes inside it.
 */
import * as ipc from '../ipc/workspace'
import type { DirectoryEntry, FolderInfo, WorkspaceInfo } from '../ipc/workspace'
import { layoutForNewFolder, layoutStore, saveLayoutNow, updateLayout } from './layout'
import { openQuickPick } from '../components/paletteState'
import { reportError } from './notifications'
import { createStore } from './store'

export type Listing = DirectoryEntry[] | { error: string }

export interface WorkspaceState {
  info: WorkspaceInfo | null
  /** Loaded directory listings by absolute path. */
  listings: ReadonlyMap<string, Listing>
  /** Whether the Go to File index is still being built. */
  indexing: boolean
}

export const workspaceStore = createStore<WorkspaceState>({
  info: null,
  listings: new Map(),
  indexing: false,
})

const expanded = () => new Set(layoutStore.get().expanded)

/** The open folders' paths, in order. */
export function workspaceRoots(info = workspaceStore.get().info): string[] {
  return info ? info.folders.map(folder => folder.root) : []
}

/** The innermost open folder holding `path` (or being it), if one does. */
export function workspaceFolderOf(
  path: string,
  info = workspaceStore.get().info,
): FolderInfo | null {
  let found: FolderInfo | null = null
  for (const folder of info?.folders ?? []) {
    if (isWithin(path, folder.root) && (!found || folder.root.length > found.root.length)) {
      found = folder
    }
  }
  return found
}

/** Whether `path` is one of the open folders themselves. */
export function isRoot(path: string, info = workspaceStore.get().info): boolean {
  return workspaceRoots(info).includes(path)
}

/**
 * Whether the explorer shows each folder as a row of its own: in a
 * workspace, rather than a folder open on its own.
 */
export function showsRoots(info = workspaceStore.get().info): boolean {
  return info?.workspace ?? false
}

/** Sets what's open and loads its folders and previously expanded folders. */
export function setWorkspace(info: WorkspaceInfo | null): void {
  workspaceStore.set({ info, listings: new Map(), indexing: info !== null })
  if (info) {
    const roots = workspaceRoots(info)
    roots.forEach(root => void load(root))
    for (const path of expanded()) {
      if (!roots.includes(path) && roots.some(root => isWithin(path, root))) {
        void load(path)
      }
    }
  }
}

/** Whether the user trusts the open folders changed; their listings stay. */
export function setWorkspaceTrustInfo(info: WorkspaceInfo): void {
  workspaceStore.update(state =>
    state.info && workspaceRoots(state.info).join('\n') === workspaceRoots(info).join('\n')
      ? { ...state, info }
      : state,
  )
}

export async function loadWorkspace(): Promise<void> {
  try {
    setWorkspace(await ipc.getWorkspace())
  } catch (error) {
    reportError('Loading the workspace', error)
  }
}

/**
 * The folder's part of the layout a folder opened for the first time
 * starts with, given the open folder's; set by the dock (which imports
 * this module) to keep the arrangement without the tabs.
 */
let newFolderLayout: (layout: Record<string, unknown>) => Record<string, unknown> = () => ({})

export function setNewFolderLayout(
  make: (layout: Record<string, unknown>) => Record<string, unknown>,
): void {
  newFolderLayout = make
}

/** Reloads the workbench, to show the folder switched to. Replaced in tests. */
let reloadWorkbench = () => window.location.reload()

export function setReloadWorkbench(replacement: () => void): void {
  reloadWorkbench = replacement
}

/**
 * Switches to another folder, or to none (ADR 0062): the open folder's
 * layout is saved, the user is asked about unsaved changes, and the
 * workbench loads again with the other folder's layout (or, the first time,
 * this arrangement without its tabs). `files` open in the other folder.
 * Resolves to whether it switched.
 */
async function switchTo(target: ipc.SwitchTarget, files: readonly string[] = []): Promise<boolean> {
  await saveLayoutNow().catch(() => {})
  const switched = await ipc.switchWorkspace(
    target,
    layoutForNewFolder(layout => ({ ...newFolderLayout(layout), expanded: [] })),
    files,
  )
  if (switched) {
    reloadWorkbench()
  }
  return switched
}

/**
 * Opens a folder the user picks, or `path` (a folder dropped on the
 * window), in place of the open one. Resolves to whether it did: not if the
 * user cancelled, or it's the open folder. `files` open in it.
 */
export async function openFolder(path?: string, files: readonly string[] = []): Promise<boolean> {
  try {
    return await switchTo(path === undefined ? { kind: 'pick' } : { kind: 'path', path }, files)
  } catch (error) {
    reportError('Opening the folder', error)
    return false
  }
}

/** Opens a workspace file the user picks, in place of what's open. */
export async function openWorkspaceFile(): Promise<void> {
  try {
    await switchTo({ kind: 'pickWorkspace' })
  } catch (error) {
    reportError('Opening the workspace', error)
  }
}

/**
 * Adds folders (`paths`, or folders the user picks) to what's open, which
 * becomes a workspace (ADR 0063). With nothing open, the first opens.
 */
export async function addFolderToWorkspace(paths?: readonly string[]): Promise<void> {
  if (!workspaceStore.get().info) {
    await openFolder(paths?.[0])
    return
  }
  try {
    const info = await ipc.addWorkspaceFolders(paths)
    if (info) {
      setWorkspace(info)
    }
  } catch (error) {
    reportError('Adding the folder', error)
  }
}

/** Takes a folder out of the open workspace; its documents stay open. */
export async function removeFolderFromWorkspace(path: string): Promise<void> {
  try {
    setWorkspace(await ipc.removeWorkspaceFolder(path))
  } catch (error) {
    reportError('Removing the folder', error)
  }
}

/** Saves the open workspace to a file the user picks. */
export async function saveWorkspaceAs(): Promise<void> {
  try {
    const info = await ipc.saveWorkspaceAs()
    if (info) {
      setWorkspace(info)
    }
  } catch (error) {
    reportError('Saving the workspace', error)
  }
}

export async function closeFolder(): Promise<void> {
  try {
    await switchTo({ kind: 'none' })
  } catch (error) {
    reportError('Closing the folder', error)
  }
}

/** Opens something opened before (Open Recent). */
export async function openRecentWorkspace(workspace: ipc.WorkspaceId): Promise<boolean> {
  try {
    return await switchTo({ kind: 'workspace', workspace })
  } catch (error) {
    reportError('Opening the folder', error)
    return false
  }
}

/** Shows the folders and workspaces opened recently, to open one. */
export async function openRecent(): Promise<void> {
  let recent: ipc.RecentWorkspace[]
  try {
    recent = await ipc.recentWorkspaces()
  } catch (error) {
    reportError('Listing recent folders', error)
    return
  }
  openQuickPick({
    placeholder:
      recent.length > 0 ? 'Open a recent folder or workspace' : 'Nothing opened recently',
    items: [
      ...recent.map(entry => ({
        label: entry.name,
        detail: entry.detail,
        run: () => void openRecentWorkspace(entry.workspace),
      })),
      { label: 'Open Folder…', run: () => void openFolder() },
      { label: 'Open Workspace from File…', run: () => void openWorkspaceFile() },
    ],
  })
}

async function load(path: string): Promise<void> {
  let listing: Listing
  try {
    listing = await ipc.listDirectory(path)
  } catch (error) {
    listing = { error: error instanceof Error ? error.message : String(error) }
  }
  workspaceStore.update(state => {
    if (!state.info || !workspaceFolderOf(path, state.info)) {
      return state
    }
    const listings = new Map(state.listings)
    listings.set(path, listing)
    return { ...state, listings }
  })
}

export function toggleFolder(path: string): void {
  if (showsRoots() && isRoot(path)) {
    // A workspace's folders are open unless collapsed.
    const collapsed = new Set(layoutStore.get().collapsedRoots)
    if (!collapsed.delete(path)) {
      collapsed.add(path)
    }
    updateLayout({ collapsedRoots: [...collapsed] })
    return
  }
  const open = expanded()
  if (open.has(path)) {
    open.delete(path)
  } else {
    open.add(path)
    if (!workspaceStore.get().listings.has(path)) {
      void load(path)
    }
  }
  updateLayout({ expanded: [...open] })
}

/**
 * Creates a file or folder in `parent` and expands the folders down to it,
 * returning its path. Failures are thrown for the caller to show.
 */
export async function createEntry(
  parent: string,
  name: string,
  directory: boolean,
): Promise<string> {
  const created = await ipc.createEntry(parent, name, directory)
  const open = expanded()
  for (const path of created.directories) {
    if (!isRoot(path)) {
      open.add(path)
    }
  }
  updateLayout({ expanded: [...open] })
  // Re-list now rather than waiting for the file watcher.
  await Promise.all(created.directories.map(load))
  return created.path
}

/** Whether `path` is `folder` or inside it. */
export function isWithin(path: string, folder: string): boolean {
  return path === folder || path.startsWith(folder + pathSeparator(folder))
}

/** The folder that holds `path`. */
export function parentOf(path: string): string {
  const index = path.lastIndexOf(pathSeparator(path))
  return index > 0 ? path.slice(0, index) : path
}

/** Where `path` is after `from` (a file or folder) moved to `to`; `null` if it didn't move. */
export function movedPath(path: string, from: string, to: string): string | null {
  return isWithin(path, from) ? to + path.slice(from.length) : null
}

/**
 * Follows a file or folder that moved from `from` to `to`: expanded folders
 * stay expanded under their new paths, and the listings that changed are
 * fetched again.
 */
async function afterMove(from: string, to: string): Promise<void> {
  const before = layoutStore.get().expanded
  const after = before.map(path => movedPath(path, from, to) ?? path)
  if (after.some((path, index) => path !== before[index])) {
    updateLayout({ expanded: after })
  }
  forget(from)
  const moved = after.filter(path => isWithin(path, to))
  await Promise.all([parentOf(from), parentOf(to), ...moved].map(reload))
}

/** Drops the listings of `path` and what's inside it, which no longer exist there. */
function forget(path: string): void {
  workspaceStore.update(state => {
    const listings = new Map(state.listings)
    for (const listed of state.listings.keys()) {
      if (isWithin(listed, path)) {
        listings.delete(listed)
      }
    }
    return { ...state, listings }
  })
}

/** Lists `path` again if it's loaded, or expanded (as a moved folder is). */
function reload(path: string): Promise<void> {
  const { listings } = workspaceStore.get()
  return listings.has(path) || isRoot(path) || expanded().has(path) ? load(path) : Promise.resolve()
}

/**
 * Renames a file or folder, returning its new path; `name` may name new
 * subfolders, which are expanded. Failures are thrown for the caller to
 * show.
 */
export async function renameEntry(path: string, name: string): Promise<string> {
  const renamed = await ipc.renameEntry(path, name)
  const created = renamed.directories.filter(folder => !isRoot(folder) && !expanded().has(folder))
  if (created.length > 0) {
    updateLayout({ expanded: [...expanded(), ...created] })
  }
  await afterMove(path, renamed.path)
  await Promise.all(renamed.directories.map(reload))
  return renamed.path
}

/** Moves files and folders into `folder`, returning their new paths. */
export async function moveEntries(paths: readonly string[], folder: string): Promise<string[]> {
  const moved = await ipc.moveEntries([...paths], folder)
  await Promise.all(paths.map((path, index) => afterMove(path, moved[index] ?? path)))
  return moved
}

/** Copies files and folders into `folder`, returning the copies' paths. */
export async function copyEntries(paths: readonly string[], folder: string): Promise<string[]> {
  const copies = await ipc.copyEntries([...paths], folder)
  await reload(folder)
  return copies
}

/**
 * Copies the files and folders of a drop from another program into
 * `folder`, returning the copies' paths. The backend copies what was dropped
 * (`dropId` names the drop), so nothing outside the open folder can be named.
 */
export async function copyDropped(dropId: number, folder: string): Promise<string[]> {
  const copies = await ipc.copyDropped(dropId, folder)
  await reload(folder)
  return copies
}

/**
 * Deletes files and folders after the backend asks: to the trash, or
 * permanently. Returns false if the user cancelled.
 */
export async function deleteEntries(
  paths: readonly string[],
  permanent: boolean,
): Promise<boolean> {
  if (!(await ipc.deleteEntries([...paths], permanent))) {
    return false
  }
  const gone = (folder: string) => paths.some(path => isWithin(folder, path))
  if (layoutStore.get().expanded.some(gone)) {
    updateLayout({ expanded: layoutStore.get().expanded.filter(folder => !gone(folder)) })
  }
  paths.forEach(forget)
  await Promise.all(paths.map(path => reload(parentOf(path))))
  return true
}

/** The folders between the open folder holding `path` and it (see `foldersBetween`). */
export function foldersTo(path: string): string[] | null {
  const folder = workspaceFolderOf(path)
  return folder ? foldersBetween(folder.root, path) : null
}

/**
 * `path` relative to the open folder holding it, with `/`, and after that
 * folder's name when the explorer shows folders as rows (several may hold
 * files of the same name); `null` outside them.
 */
export function workspaceRelative(path: string, info = workspaceStore.get().info): string | null {
  const folder = workspaceFolderOf(path, info)
  if (!folder || folder.root === path) {
    return null
  }
  const relative = path.slice(folder.root.length + 1).replaceAll('\\', '/')
  return showsRoots(info) ? `${folder.name}/${relative}` : relative
}

/** The separator in a path from the backend, which uses the platform's form. */
export function pathSeparator(path: string): string {
  return path.includes('\\') ? '\\' : '/'
}

/**
 * The folders between `root` and `path`, outermost first and not counting
 * `root`; `null` if `path` isn't inside `root`.
 */
export function foldersBetween(root: string, path: string): string[] | null {
  const separator = pathSeparator(root)
  const prefix = root.endsWith(separator) ? root : root + separator
  if (!path.startsWith(prefix) || path.length === prefix.length) {
    return null
  }
  const names = path.slice(prefix.length).split(separator).slice(0, -1)
  return names.map((_, index) => prefix + names.slice(0, index + 1).join(separator))
}

/**
 * Expands the folders down to `path` (a file or folder in the workspace)
 * and loads their listings. Returns whether `path` is in the workspace.
 */
export async function revealPath(path: string): Promise<boolean> {
  const folders = foldersTo(path)
  if (!folders) {
    return false
  }
  const open = expanded()
  if (folders.some(folder => !open.has(folder))) {
    updateLayout({ expanded: [...new Set([...open, ...folders])] })
  }
  // Its workspace folder's row opens too.
  const root = workspaceFolderOf(path)?.root
  if (root && layoutStore.get().collapsedRoots.includes(root)) {
    updateLayout({ collapsedRoots: layoutStore.get().collapsedRoots.filter(r => r !== root) })
  }
  const { listings } = workspaceStore.get()
  await Promise.all(folders.filter(folder => !listings.has(folder)).map(load))
  return true
}

export function collapseAll(): void {
  updateLayout(showsRoots() ? { expanded: [], collapsedRoots: workspaceRoots() } : { expanded: [] })
}

/** Re-lists loaded directories among `directories` (absolute paths). */
export function refreshDirectories(directories: readonly string[]): void {
  const { listings } = workspaceStore.get()
  for (const directory of directories) {
    if (listings.has(directory)) {
      void load(directory)
    }
  }
}

export function setIndexing(indexing: boolean): void {
  workspaceStore.update(state => ({ ...state, indexing }))
}
