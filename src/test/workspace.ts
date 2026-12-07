import type { FolderInfo, Trust, WorkspaceInfo } from '../ipc/workspace'

/** A folder open on its own, as the backend describes it. */
export function folderInfo(root: string, trust: Trust = 'trusted', name?: string): WorkspaceInfo {
  const folderName = name ?? root.split(/[\/]/).filter(Boolean).at(-1) ?? root
  return {
    root,
    name: folderName,
    trust,
    folders: [{ root, name: folderName, trust }],
    workspace: false,
    file: null,
    untitled: false,
  }
}

/** A workspace of `folders` (roots, or folders with their trust and names). */
export function workspaceInfo(
  folders: readonly (string | FolderInfo)[],
  name = 'Untitled (Workspace)',
): WorkspaceInfo {
  const described: FolderInfo[] = folders.map(folder =>
    typeof folder === 'string'
      ? {
          root: folder,
          name: folder.split(/[\/]/).filter(Boolean).at(-1) ?? folder,
          trust: 'trusted',
        }
      : folder,
  )
  const trust: Trust = described.some(folder => folder.trust === 'unknown')
    ? 'unknown'
    : described.some(folder => folder.trust === 'untrusted')
      ? 'untrusted'
      : 'trusted'
  return {
    root: described[0]?.root ?? '',
    name,
    trust,
    folders: described,
    workspace: true,
    file: null,
    untitled: true,
  }
}
