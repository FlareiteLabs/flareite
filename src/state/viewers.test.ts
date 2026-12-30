import { describe, expect, it } from 'vitest'
import { fileVersions, filesChanged, watchFileChanges } from './viewers'

describe('file versions', () => {
  it('count changes to watched files and folders only', () => {
    const stopImage = watchFileChanges(['/w/img.png'])
    const stopFolder = watchFileChanges(['/w/site'])
    filesChanged(['/w/img.png', '/w', '/w/target/debug/app.exe', '/w/target/debug'])
    filesChanged(['/w/site/index.html', '/w/site', '/w/sitemap.xml', '/w/img.png.bak'])
    expect(fileVersions.get()).toEqual({ '/w/img.png': 1, '/w/site': 1 })

    const before = fileVersions.get()
    filesChanged(['/w/target/debug/app.exe'])
    expect(fileVersions.get()).toBe(before)

    stopImage()
    stopFolder()
    expect(fileVersions.get()).toEqual({})
    filesChanged(['/w/img.png'])
    expect(fileVersions.get()).toEqual({})
  })

  it('keep a path watched while anything still watches it', () => {
    const first = watchFileChanges(['C:\\w\\a.png'])
    const second = watchFileChanges(['C:\\w\\a.png'])
    first()
    filesChanged(['C:\\w\\a.png'])
    expect(fileVersions.get()).toEqual({ 'C:\\w\\a.png': 1 })
    second()
    expect(fileVersions.get()).toEqual({})
  })
})
