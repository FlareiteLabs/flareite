import { describe, expect, it, vi } from 'vitest'

vi.mock('../ipc', async importOriginal => ({
  ...(await importOriginal<typeof import('../ipc')>()),
  isDesktop: () => true,
}))
vi.mock('../ipc/workspace', async importOriginal => ({
  ...(await importOriginal<typeof import('../ipc/workspace')>()),
  getSavedUi: vi.fn(async () => ({
    layout: { expanded: ['/one/src'], zoom: 2 },
    shared: { zoom: 1.5, minimapVisible: false, stray: true },
    activeFile: '/one/a.rs',
    generation: 7,
  })),
  saveUi: vi.fn(async () => {}),
}))

const ipc = await import('../ipc/workspace')
const { layoutForNewFolder, layoutStore, restoreLayout, saveLayoutNow, updateLayout } =
  await import('./layout')

describe('saving the layout (ADR 0062)', () => {
  it("keeps zoom and the minimap for every folder, and the rest for the folder's session", async () => {
    expect(await restoreLayout()).toBe('/one/a.rs')
    // The shared values win over a folder's from before sessions.
    expect(layoutStore.get()).toMatchObject({
      expanded: ['/one/src'],
      zoom: 1.5,
      minimapVisible: false,
    })

    updateLayout({ expanded: ['/one/src', '/one/docs'] })
    await saveLayoutNow()
    const [folder, shared, active, generation] = vi.mocked(ipc.saveUi).mock.calls.at(-1)!
    expect(shared).toEqual({ zoom: 1.5, minimapVisible: false })
    expect(folder).toMatchObject({ expanded: ['/one/src', '/one/docs'] })
    expect(folder).not.toHaveProperty('zoom')
    expect(folder).not.toHaveProperty('minimapVisible')
    expect(active).toBeNull()
    // Sent back, so a save for a folder switched from is dropped.
    expect(generation).toBe(7)
  })

  it("starts a new folder's layout from the folder's part of this one", () => {
    const fresh = layoutForNewFolder(layout => ({ ...layout, dock: 'blank' }))
    expect(fresh).toMatchObject({ dock: 'blank', expanded: ['/one/src', '/one/docs'] })
    expect(fresh).not.toHaveProperty('zoom')
  })
})
