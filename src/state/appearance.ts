/**
 * Settings from `settings.toml` that the frontend applies: theme (built-in
 * or contributed by an extension) and color overrides, file icon theme, editor font,
 * terminal options, and keybinding overrides. The editor's line height derives from the
 * font size.
 */
import { useSyncExternalStore } from 'react'
import { linkSettings } from './links'
import { setKeybindingOverrides } from '../commands/registry'
import type {
  FolderEditorSettings,
  FrontendSettings,
  Theme,
  WrappingIndent,
} from '../ipc/workspace'
import { applyTheme, followSystemTheme, type ThemeKind } from '../themes/theme'
import { extensionsStore, usableExtensions } from './extensions'
import { setActiveIconTheme } from './iconTheme'
import { documentsStore } from './documents'
import { createStore, useStore } from './store'

export interface Appearance {
  theme: Theme
  fontSize: number
  fontFamily: string
  tabSize: number
  /** Editor line height in pixels. */
  lineHeight: number
  terminalScrollback: number
  terminalScreenReader: boolean
  /** Which section headers the minimap labels. */
  minimapRegionHeaders: boolean
  minimapMarkHeaders: boolean
  /** Where lines wrap (see `state/wordWrap.ts`). */
  wordWrap: FrontendSettings['wordWrap']
  wordWrapColumn: number
  wrappingIndent: WrappingIndent
  renderWhitespace: FrontendSettings['renderWhitespace']
  renderIndentGuides: boolean
  rulers: readonly number[]
  lineNumbers: FrontendSettings['lineNumbers']
  autoSave: FrontendSettings['autoSave']
  autoSaveDelay: number
  /** How files in workspace folders with settings of their own show (ADR 0063). */
  folders: readonly FolderEditorSettings[]
}

const lineHeightFor = (fontSize: number) => Math.round(fontSize * 1.45)

export const appearance = createStore<Appearance>({
  theme: 'system',
  fontSize: 14,
  fontFamily: '',
  tabSize: 4,
  lineHeight: lineHeightFor(14),
  terminalScrollback: 1000,
  terminalScreenReader: false,
  minimapRegionHeaders: true,
  minimapMarkHeaders: true,
  wordWrap: 'off',
  wordWrapColumn: 80,
  wrappingIndent: 'same',
  renderWhitespace: 'selection',
  renderIndentGuides: true,
  rulers: [],
  lineNumbers: 'on',
  autoSave: 'off',
  autoSaveDelay: 1000,
  folders: [],
})

/** Each appearance's, per folder (`''` for none), so the same object comes back. */
const forFolder = new WeakMap<Appearance, Map<string, Appearance>>()

/**
 * How the file at `path` shows: `base`, with the settings of the workspace
 * folder holding it laid over (ADR 0063). The same `base` and folder give
 * the same object.
 */
export function appearanceFor(base: Appearance, path: string | null): Appearance {
  let folder: FolderEditorSettings | null = null
  for (const candidate of path === null ? [] : base.folders) {
    const separator = candidate.root.includes('\\') ? '\\' : '/'
    const inside = path === candidate.root || path!.startsWith(candidate.root + separator)
    if (inside && (!folder || candidate.root.length > folder.root.length)) {
      folder = candidate
    }
  }
  if (!folder) {
    return base
  }
  let cached = forFolder.get(base)
  if (!cached) {
    cached = new Map()
    forFolder.set(base, cached)
  }
  let merged = cached.get(folder.root)
  if (!merged) {
    const { root: _root, ...settings } = folder
    merged = { ...base, ...settings }
    cached.set(folder.root, merged)
  }
  return merged
}

/** How the document `documentId`'s file shows (`appearanceFor`), following changes. */
export function useDocumentAppearance(documentId: number): Appearance {
  const base = useStore(appearance)
  const path = useSyncExternalStore(
    documentsStore.subscribe,
    () => documentsStore.get().documents.find(document => document.id === documentId)?.path ?? null,
  )
  return appearanceFor(base, path)
}

let stopFollowingSystem: (() => void) | null = null
let current: FrontendSettings | null = null

/** A theme's base and colors: built in, or from an enabled extension. */
function resolveTheme(id: Theme): { kind: ThemeKind | 'system'; colors: Record<string, string> } {
  if (id === 'system' || id === 'dark' || id === 'light') {
    return { kind: id, colors: {} }
  }
  for (const extension of usableExtensions(extensionsStore.get())) {
    const theme = extension.contributions.themes.find(candidate => candidate.id === id)
    if (theme) {
      return { kind: theme.kind, colors: theme.colors }
    }
  }
  // Not loaded (yet): extensions load after settings, and this runs again.
  return { kind: 'system', colors: {} }
}

function applyColors(settings: FrontendSettings): void {
  const theme = resolveTheme(settings.theme)
  const colors = { ...theme.colors, ...settings.colors }
  stopFollowingSystem?.()
  stopFollowingSystem = null
  if (theme.kind === 'system') {
    stopFollowingSystem = followSystemTheme(colors)
  } else {
    applyTheme(theme.kind, colors)
  }
}

export function applySettings(settings: FrontendSettings): void {
  current = settings
  appearance.set({
    theme: settings.theme,
    fontSize: settings.fontSize,
    fontFamily: settings.fontFamily,
    tabSize: settings.tabSize,
    lineHeight: lineHeightFor(settings.fontSize),
    terminalScrollback: settings.terminalScrollback,
    terminalScreenReader: settings.terminalScreenReader,
    minimapRegionHeaders: settings.minimapRegionHeaders,
    minimapMarkHeaders: settings.minimapMarkHeaders,
    wordWrap: settings.wordWrap,
    wordWrapColumn: settings.wordWrapColumn,
    wrappingIndent: settings.wrappingIndent,
    renderWhitespace: settings.renderWhitespace,
    renderIndentGuides: settings.renderIndentGuides,
    rulers: settings.rulers,
    lineNumbers: settings.lineNumbers,
    autoSave: settings.autoSave,
    autoSaveDelay: settings.autoSaveDelay,
    folders: settings.folders ?? [],
  })
  applyColors(settings)
  setActiveIconTheme(settings.iconTheme)
  setKeybindingOverrides(settings.keybindings)
  linkSettings.set({ web: settings.openWebLinks, file: settings.openFileLinks })

  const root = document.documentElement.style
  root.setProperty('--font-size-editor', `${settings.fontSize}px`)
  root.setProperty('--editor-line-height', `${lineHeightFor(settings.fontSize)}px`)
  root.setProperty('--editor-tab-size', String(settings.tabSize))
  if (settings.fontFamily.trim()) {
    root.setProperty('--font-mono', `${JSON.stringify(settings.fontFamily.trim())}, monospace`)
  } else {
    root.removeProperty('--font-mono')
  }
}

// A contributed theme may load (or be disabled) after settings are applied.
extensionsStore.subscribe(() => {
  if (current) {
    applyColors(current)
  }
})
