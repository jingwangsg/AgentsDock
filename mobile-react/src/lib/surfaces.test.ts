import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { Surface } from '../types'
import { browserAddressURL, promptSurfaceRename, surfaceSubline, surfaceTitle } from './surfaces'

const surface = (patch: Partial<Surface>): Surface => ({
  id: 'x', kind: 'terminal', name: null, folder: 'General', cwd: null, url: null, page_title: null, created_at: '', updated_at: '', ...patch,
})

test('surfaceTitle prefers the rename, then the page title, then the kind', () => {
  assert.equal(surfaceTitle(surface({ kind: 'terminal' })), 'Terminal')
  assert.equal(surfaceTitle(surface({ kind: 'browser' })), 'Browser')
  assert.equal(surfaceTitle(surface({ kind: 'browser', page_title: 'Example Domain' })), 'Example Domain')
  assert.equal(surfaceTitle(surface({ kind: 'browser', page_title: 'Example Domain', name: 'Docs' })), 'Docs')
  assert.equal(surfaceTitle(surface({ kind: 'terminal', name: 'Build' })), 'Build')
  assert.equal(surfaceTitle(surface({ kind: 'terminal' }), 'vim notes.md'), 'vim notes.md', 'a terminal tab shows its shell title')
  assert.equal(surfaceTitle(surface({ kind: 'terminal', name: 'Build' }), 'vim notes.md'), 'Build', 'the rename still wins')
})

test('surfaceSubline shows the shell directory tail or the page host', () => {
  assert.equal(surfaceSubline(surface({ kind: 'terminal', cwd: '/Users/me/WORKSPACE/opencli' })), 'WORKSPACE / opencli')
  assert.equal(surfaceSubline(surface({ kind: 'terminal' })), 'Terminal')
  assert.equal(surfaceSubline(surface({ kind: 'terminal', cwd: '/Users/me/start' }), '/Users/me/WORKSPACE/opencli'), 'WORKSPACE / opencli', 'the directory the shell last reported')
  assert.equal(surfaceSubline(surface({ kind: 'browser', url: 'https://github.com/manaflow-ai/cmux' })), 'github.com')
  assert.equal(surfaceSubline(surface({ kind: 'browser', url: 'http://localhost:8000/x' })), 'localhost:8000')
  assert.equal(surfaceSubline(surface({ kind: 'browser', url: 'not a valid url' })), 'not a valid url', 'a malformed URL falls back instead of crashing')
  assert.equal(surfaceSubline(surface({ kind: 'browser', url: 'http://[::1' })), 'http://[::1')
  assert.equal(surfaceSubline(surface({ kind: 'browser' })), 'Browser')
})

test('promptSurfaceRename asks with the current title and turns the answer into a patch', async () => {
  let asked: unknown
  const answer = (value: string | null) => async (options: unknown) => { asked = options; return value }
  const browser = surface({ kind: 'browser', page_title: 'Example Domain' })
  assert.deepEqual(await promptSurfaceRename(browser, answer('Docs')), { name: 'Docs' })
  assert.deepEqual(asked, { title: 'Rename Tab', initialValue: 'Example Domain', confirmLabel: 'Rename', placeholder: 'Browser', allowEmpty: true })
  assert.equal(await promptSurfaceRename(browser, answer(null)), null, 'cancel sends nothing')
  const named = surface({ kind: 'terminal', name: 'Build' })
  assert.deepEqual(await promptSurfaceRename(named, answer('  ')), { name: null }, 'an emptied name returns to the default title')
  assert.equal(await promptSurfaceRename(named, answer('Build')), null, 'the same name sends nothing')
  assert.equal(await promptSurfaceRename(surface({ kind: 'terminal' }), answer('')), null, 'emptying an unnamed tab sends nothing')
  assert.equal(await promptSurfaceRename(surface({ kind: 'terminal' }), answer('htop'), 'htop'), null, 'the shell title accepted unchanged sends nothing')
  assert.deepEqual(asked, { title: 'Rename Tab', initialValue: 'htop', confirmLabel: 'Rename', placeholder: 'Terminal', allowEmpty: true })
})

test('browserAddressURL keeps web URLs, adds a scheme to hosts, searches words, refuses other schemes', () => {
  assert.equal(browserAddressURL(' https://example.com/a?b=1 '), 'https://example.com/a?b=1')
  assert.equal(browserAddressURL('docs.python.org/3/'), 'https://docs.python.org/3/')
  assert.equal(browserAddressURL('example.com?a=1#top'), 'https://example.com?a=1#top')
  assert.equal(browserAddressURL('localhost:8000'), 'http://localhost:8000')
  assert.equal(browserAddressURL('localhost:8000?a=1'), 'http://localhost:8000?a=1')
  assert.equal(browserAddressURL('localhost#section'), 'http://localhost#section')
  assert.equal(browserAddressURL('[::1]:8000'), 'http://[::1]:8000')
  assert.equal(browserAddressURL('[::1]:8000/status?ok=1'), 'http://[::1]:8000/status?ok=1')
  assert.equal(browserAddressURL('gpu-box:8265'), 'http://gpu-box:8265')
  assert.equal(browserAddressURL('gpu-box:8265/metrics?a=1'), 'http://gpu-box:8265/metrics?a=1')
  assert.equal(browserAddressURL('ghostty terminal'), 'https://duckduckgo.com/?q=ghostty%20terminal')
  assert.equal(browserAddressURL('error: connection refused'), 'https://duckduckgo.com/?q=error%3A%20connection%20refused')
  assert.equal(browserAddressURL('http://'), null)
  assert.equal(browserAddressURL('https:///path'), null)
  assert.equal(browserAddressURL('http://[::1'), null)
  assert.equal(browserAddressURL('http://foo bar'), null)
  assert.equal(browserAddressURL('gpu-box:99999'), null)
  assert.equal(browserAddressURL('javascript:alert(1)'), null)
  assert.equal(browserAddressURL('file:///etc/passwd'), null)
  assert.equal(browserAddressURL('   '), null)
})
