import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Backend } from '@shared/types'
import { BackendMark } from './BackendMark'

// Typed by Backend: tsc rejects this table when a backend is added without deciding here whether it has an image.
const HAS_IMAGE: Record<Backend, boolean> = { claude: true, codex: true, cursor: true, gemini: true, opencode: false }
const withImage = (Object.keys(HAS_IMAGE) as Backend[]).filter(backend => HAS_IMAGE[backend])

const previousAPI = window.agentsDock
afterEach(() => {
  cleanup()
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: previousAPI })
})

describe('backend mark', () => {
  it.each(withImage)('shows the %s mark from a 48×48 PNG in the public directory', backend => {
    const { container } = render(<BackendMark backend={backend} />)
    expect(container.querySelector('img')?.getAttribute('src')).toBe(`./backend-${backend}.png`)
    const file = readFileSync(resolve(process.cwd(), 'src/renderer/public', `backend-${backend}.png`))
    expect(file.subarray(0, 8).toString('latin1')).toBe('\x89PNG\r\n\x1a\n')
    expect([file.readUInt32BE(16), file.readUInt32BE(20)]).toEqual([48, 48])
  })

  it('loads a mark from the shared chat page\'s asset route', () => {
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sharedChat: true } as unknown as AgentsDockAPI })
    const { container } = render(<BackendMark backend="gemini" />)
    expect(container.querySelector('img')?.getAttribute('src')).toBe('/interactive-chat/assets/backend-gemini.png')
  })

  it('leaves the icon in place when the image cannot be loaded', () => {
    const { container } = render(<BackendMark backend="gemini" />)
    const image = container.querySelector('img')!
    fireEvent.error(image)
    expect(image.style.display).toBe('none')
    expect(container.querySelector('.backend-fallback svg')).not.toBeNull()
  })

  it('shows only the icon for a backend without an image', () => {
    const { container } = render(<BackendMark backend="opencode" />)
    expect(container.querySelector('img')).toBeNull()
    expect(container.querySelector('.backend-fallback svg')).not.toBeNull()
  })
})
