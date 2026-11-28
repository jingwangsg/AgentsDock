import { closeSync, fstatSync, mkdtempSync, openSync, read, readFileSync, realpathSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Readable } from 'node:stream'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { FileUploadGrantRegistry } from './file-upload-grants'
import { AgentServerClient } from './server-client'

const roots: string[] = []
const scope = { profileId: 'profile-a', profileGeneration: 7, rendererId: 41 }

// setup.ts's safe default, which the upload test replaces.
const defaultFetch = globalThis.fetch

afterEach(() => {
  vi.stubGlobal('fetch', defaultFetch)
  vi.useRealTimers()
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true })
})

function fixture(): { root: string; first: string; second: string } {
  const root = mkdtempSync(join(tmpdir(), 'agentsdock-upload-grant-'))
  roots.push(root)
  const first = join(root, 'first.txt')
  const second = join(root, 'second.txt')
  writeFileSync(first, 'first')
  writeFileSync(second, 'second')
  return { root, first, second }
}

function admitPaths(
  grants: FileUploadGrantRegistry,
  paths: readonly string[],
  grantScope = scope,
  sessionId = 'chat-a'
): string[] {
  const admitted = grants.admit(paths, grantScope, sessionId)
  try {
    return admitted.map(file => file.canonicalPath)
  } finally {
    for (const file of admitted) file.close()
  }
}

describe('FileUploadGrantRegistry', () => {
  it('bounds renderer batches and path strings before filesystem resolution', () => {
    const { first, second } = fixture()
    const realpath = vi.fn((path: string) => realpathSync(path))
    const grants = new FileUploadGrantRegistry({ maxEntries: 2, realpath })

    expect(() => grants.register([first, second, '/not-resolved'], scope)).toThrow(/too many files/i)
    expect(realpath).not.toHaveBeenCalled()
    expect(() => grants.admit([first, second, '/not-resolved'], scope, 'chat-a')).toThrow(/too many files/i)
    expect(() => grants.register(['x'.repeat(4_097)], scope)).toThrow(/choose this file again/i)
    expect(realpath).not.toHaveBeenCalled()
  })

  it('rejects arbitrary paths and atomically binds a chosen batch to one exact scope and chat', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    expect(() => grants.admit([first], scope, 'chat-a')).toThrow(/choose this file again/i)

    grants.register([first, second], scope)
    expect(admitPaths(grants, [first, second])).toEqual([realpathSync(first), realpathSync(second)])
    expect(admitPaths(grants, [first, second])).toEqual([realpathSync(first), realpathSync(second)])
    expect(() => grants.admit([first], scope, 'chat-b')).toThrow(/choose this file again/i)
    expect(() => grants.admit([second], { ...scope, profileGeneration: 8 }, 'chat-a')).toThrow(/choose this file again/i)
    expect(() => grants.admit([second], { ...scope, rendererId: 42 }, 'chat-a')).toThrow(/choose this file again/i)
  })

  it('lets a fresh trusted selection rebind idle files without permitting stale cross-chat replay', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.registerFreshSelection([first, second], scope)
    expect(admitPaths(grants, [first, second], scope, 'chat-a')).toEqual([
      realpathSync(first),
      realpathSync(second)
    ])

    expect(() => grants.admit([first, second], scope, 'chat-b')).toThrow(/choose this file again/i)

    grants.registerFreshSelection([first, second], scope)
    expect(admitPaths(grants, [first, second], scope, 'chat-b')).toEqual([
      realpathSync(first),
      realpathSync(second)
    ])
  })

  it('never replaces an active or managed grant during a fresh selection', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.registerFreshSelection([first], scope)
    const active = grants.admit([first], scope, 'chat-a')[0]

    expect(() => grants.registerFreshSelection([first], scope)).toThrow(/finish uploading/i)
    active.close()
    grants.registerFreshSelection([first], scope)
    expect(admitPaths(grants, [first], scope, 'chat-b')).toEqual([realpathSync(first)])

    grants.registerManaged(second, scope, vi.fn())
    expect(() => grants.registerFreshSelection([second], scope)).toThrow(/finish uploading/i)
    grants.releaseManaged(second, scope)
  })

  it('does not partially replace a fresh batch when one selected grant is busy', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.registerFreshSelection([first, second], scope)
    expect(admitPaths(grants, [first], scope, 'chat-a')).toEqual([realpathSync(first)])
    const busy = grants.admit([second], scope, 'chat-a')[0]

    expect(() => grants.registerFreshSelection([first, second], scope)).toThrow(/finish uploading/i)
    expect(admitPaths(grants, [first], scope, 'chat-a')).toEqual([realpathSync(first)])
    busy.close()
  })

  it('does not evict unrelated active grants or replace declaration-bound grants', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry({ maxEntries: 1 })
    grants.registerFreshSelection([first], scope)
    const active = grants.admit([first], scope, 'chat-a')[0]

    expect(() => grants.registerFreshSelection([second], scope)).toThrow(/uploads to finish/i)
    expect(readFileSync(active.fd, 'utf8')).toBe('first')
    active.close()
    expect(admitPaths(grants, [first], scope, 'chat-a')).toEqual([realpathSync(first)])

    const declarations = new FileUploadGrantRegistry()
    declarations.registerFreshSelection([first], scope)
    const reserved = declarations.reserveDeclaration(first, scope, 'team:team-a')
    declarations.bindDeclaration(first, scope, 'team:team-a', 'attachment-a')
    reserved.close()
    expect(() => declarations.registerFreshSelection([first], scope)).toThrow(/finish uploading/i)
    const retry = declarations.admit([first], scope, 'team:team-a', 'attachment-a')
    retry[0].close()
  })

  it('fences an upload against a newer trusted selection during asynchronous validation', () => {
    const { first } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.registerFreshSelection([first], scope)
    const captured = grants.captureAdmission([first], scope, 'chat-a')

    grants.registerFreshSelection([first], scope)

    expect(() => grants.admit([first], scope, 'chat-a', undefined, captured)).toThrow(/choose this file again/i)
    expect(admitPaths(grants, [first], scope, 'chat-b')).toEqual([realpathSync(first)])
  })

  it('allows only a bounded number of same-chat retries and expires grants', () => {
    const { first } = fixture()
    let now = 1_000
    const grants = new FileUploadGrantRegistry({ now: () => now, ttlMs: 100, maxAdmissions: 2 })
    grants.register([first], scope)
    expect(admitPaths(grants, [first])).toEqual([realpathSync(first)])
    expect(admitPaths(grants, [first])).toEqual([realpathSync(first)])
    expect(() => grants.admit([first], scope, 'chat-a')).toThrow(/choose this file again/i)

    grants.register([first], scope)
    now += 100
    expect(() => grants.admit([first], scope, 'chat-a')).toThrow(/choose this file again/i)
  })

  it('does not partially bind a batch when another path is unauthorized', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.register([first], scope)
    expect(() => grants.admit([first, second], scope, 'chat-a')).toThrow(/choose this file again/i)
    expect(admitPaths(grants, [first], scope, 'chat-b')).toEqual([realpathSync(first)])
  })

  it('rejects a chooser symlink if its target changes before upload and uploads the original canonical target', () => {
    const { root, first, second } = fixture()
    const link = join(root, 'chosen.txt')
    symlinkSync(first, link)
    const grants = new FileUploadGrantRegistry()
    grants.register([link], scope)
    const admitted = grants.admit([link], scope, 'chat-a')
    expect(admitted.map(file => file.canonicalPath)).toEqual([realpathSync(first)])
    expect(readFileSync(admitted[0].fd, 'utf8')).toBe('first')
    admitted[0].close()

    grants.register([link], scope)
    unlinkSync(link)
    symlinkSync(second, link)
    expect(() => grants.admit([link], scope, 'chat-a')).toThrow(/choose this file again/i)
  })

  it('binds a Team attachment grant to one renderer, profile generation, team, and declaration', () => {
    const { first } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.register([first], scope)
    grants.reserveDeclaration(first, scope, 'team:team-a').close()
    grants.bindDeclaration(first, scope, 'team:team-a', 'attachment-a')

    expect(() => grants.admit([first], scope, 'team:team-a', 'attachment-b')).toThrow(/choose this file again/i)
    expect(() => grants.admit([first], scope, 'team:team-b', 'attachment-a')).toThrow(/choose this file again/i)
    expect(() => grants.admit([first], { ...scope, rendererId: 42 }, 'team:team-a', 'attachment-a')).toThrow(/choose this file again/i)
    expect(() => grants.admit([first], { ...scope, profileGeneration: 8 }, 'team:team-a', 'attachment-a')).toThrow(/choose this file again/i)
    const admitted = grants.admit([first], scope, 'team:team-a', 'attachment-a')
    expect(admitted[0].canonicalPath).toBe(realpathSync(first))
    admitted[0].close()
  })

  it('serializes declaration creation while permitting a bounded deliberate retry', () => {
    const { first } = fixture()
    const grants = new FileUploadGrantRegistry({ maxAdmissions: 4 })
    grants.register([first], scope)

    const firstReservation = grants.reserveDeclaration(first, scope, 'team:team-a')
    expect(() => grants.reserveDeclaration(first, scope, 'team:team-a')).toThrow(/choose this file again/i)
    grants.bindDeclaration(first, scope, 'team:team-a', 'attachment-a')
    firstReservation.close()

    const retryReservation = grants.reserveDeclaration(first, scope, 'team:team-a')
    grants.bindDeclaration(first, scope, 'team:team-a', 'attachment-b')
    retryReservation.close()
    expect(() => grants.admit([first], scope, 'team:team-a', 'attachment-a')).toThrow(/choose this file again/i)
    const retryUpload = grants.admit([first], scope, 'team:team-a', 'attachment-b')
    retryUpload[0].close()
  })

  it('closes an admitted descriptor when its renderer grant is revoked', () => {
    const { first } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.register([first], scope)
    const admitted = grants.reserveDeclaration(first, scope, 'team:team-a')

    grants.revokeRenderer(scope.rendererId)

    expect(() => readFileSync(admitted.fd, 'utf8')).toThrow()
    expect(() => grants.bindDeclaration(first, scope, 'team:team-a', 'attachment-a'))
      .toThrow(/choose this file again/i)
  })

  it('revokes grants on renderer and profile teardown', () => {
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.register([first], scope)
    grants.register([second], { ...scope, rendererId: 42 })
    grants.revokeRenderer(scope.rendererId)
    expect(() => grants.admit([first], scope, 'chat-a')).toThrow(/choose this file again/i)
    expect(admitPaths(grants, [second], { ...scope, rendererId: 42 })).toEqual([realpathSync(second)])
    grants.clear()
    expect(() => grants.admit([second], { ...scope, rendererId: 42 }, 'chat-a')).toThrow(/choose this file again/i)
  })

  it('keeps an upload\'s descriptor when its grant expires mid-upload, so the next file chosen cannot take its number', async () => {
    const root = mkdtempSync(join(tmpdir(), 'agentsdock-upload-grant-'))
    roots.push(root)
    const size = 5 * 64 * 1024 // five 64 KiB reads, so the upload still reads the file after its grant expires
    const first = join(root, 'a.bin')
    const second = join(root, 'b.bin')
    writeFileSync(first, Buffer.alloc(size, 'A'))
    writeFileSync(second, Buffer.alloc(size, 'B'))
    let now = 1_000
    const grants = new FileUploadGrantRegistry({ now: () => now, ttlMs: 100 })
    grants.registerFreshSelection([first], scope)
    const [admitted] = grants.admit([first], scope, 'chat-a')

    let resumeBody!: () => void
    const bodyResumed = new Promise<void>(resolve => { resumeBody = resolve })
    let fileReadStarted!: () => void
    const fileReading = new Promise<void>(resolve => { fileReadStarted = resolve })
    let received = Buffer.alloc(0)
    vi.stubGlobal('fetch', vi.fn(async (_input: string | URL | Request, init: RequestInit = {}) => {
      const chunks: Buffer[] = []
      for await (const chunk of init.body as unknown as Readable) {
        chunks.push(chunk as Buffer)
        // The multipart head, then the file's first read: the upload is under way.
        if (chunks.length === 2) {
          fileReadStarted()
          await bodyResumed
        }
      }
      received = Buffer.concat(chunks)
      return new Response(JSON.stringify({ file: { id: 'file-a', filename: 'a.bin' } }), { status: 200, headers: { 'Content-Type': 'application/json' } })
    }))
    const client = new AgentServerClient('http://example.test:7850', 'secret', { timeoutSignal: () => new AbortController().signal })
    const sent = client.uploadOpened('chat-a', { fd: admitted.fd, byteSize: size, filename: 'a.bin', read: admitted.read })
    await fileReading
    // The grant expires mid-upload. A new descriptor gets the lowest free
    // number, which would be the upload's if releasing the grant had closed it.
    now += 100
    grants.registerFreshSelection([second], scope)
    const [next] = grants.admit([second], scope, 'chat-a')
    expect(next.fd).not.toBe(admitted.fd)
    resumeBody()
    await sent
    next.close()
    admitted.close() // as the upload's owner does when the upload ends

    const head = received.indexOf('\r\n\r\n') + 4
    expect(received.subarray(head, head + size).equals(readFileSync(first))).toBe(true)
    expect(() => fstatSync(admitted.fd)).toThrow(/EBADF/)
    expect(() => grants.admit([first], scope, 'chat-a')).toThrow(/choose this file again/i)
  })

  it('leaves a held descriptor to its owner when its grant is evicted or its staged file expires, and closes it at teardown', () => {
    vi.useFakeTimers()
    const { first, second } = fixture()
    const grants = new FileUploadGrantRegistry({ now: () => 1_000, ttlMs: 100, maxEntries: 1 })
    const firstCleanup = vi.fn()
    const secondCleanup = vi.fn()
    grants.registerManaged(first, scope, firstCleanup)
    const [evicted] = grants.admit([first], scope, 'chat-a')
    grants.registerManaged(second, scope, secondCleanup) // evicts the first: one entry at most
    const [expired] = grants.admit([second], scope, 'chat-a')
    vi.advanceTimersByTime(100) // the staged file's timer
    expect(firstCleanup).toHaveBeenCalledOnce()
    expect(secondCleanup).toHaveBeenCalledOnce()
    expect(readFileSync(evicted.fd, 'utf8')).toBe('first')
    expect(readFileSync(expired.fd, 'utf8')).toBe('second')
    evicted.close()
    expired.close()
    expect(() => fstatSync(evicted.fd)).toThrow(/EBADF/)
    expect(() => fstatSync(expired.fd)).toThrow(/EBADF/)

    grants.registerFreshSelection([first], scope)
    const [held] = grants.admit([first], scope, 'chat-a')
    grants.clear()
    expect(() => fstatSync(held.fd)).toThrow(/EBADF/)
  })

  it('closes an admitted descriptor only after its reads in progress return, so none reads a file that took its number', async () => {
    const { first, second } = fixture()
    const held: Array<() => void> = []
    // Each read waits, as one on the thread pool would, until the test lets it run.
    const grants = new FileUploadGrantRegistry({
      read: ((fd, buffer, offset, length, position, callback) => {
        held.push(() => read(fd, buffer, offset, length, position, callback))
      }) as typeof read
    })
    grants.registerFreshSelection([first], scope)
    const [admitted] = grants.admit([first], scope, 'chat-a')
    const reading = new Promise<string>((resolve, reject) => {
      admitted.read(Buffer.alloc(5), 0, 5, 0, (error, bytesRead, buffer) => (
        error ? reject(error) : resolve(buffer.subarray(0, bytesRead).toString())
      ))
    })
    grants.clear() // teardown while the read is in progress
    // A new descriptor gets the lowest free number, which would be the
    // admitted one's if the teardown had closed it.
    const next = openSync(second, 'r')
    try {
      expect(next).not.toBe(admitted.fd)
      held.shift()!() // the read in progress returns
      expect(await reading).toBe('first')
      expect(() => fstatSync(admitted.fd)).toThrow(/EBADF/)
      await expect(new Promise((resolve, reject) => {
        admitted.read(Buffer.alloc(1), 0, 1, 0, error => (error ? reject(error) : resolve(null)))
      })).rejects.toMatchObject({ code: 'EBADF' })
      expect(held).toEqual([]) // the read after close did not reach the descriptor
    } finally {
      closeSync(next)
    }
  })

  it('closes an admitted descriptor after a read that threw before it started', () => {
    const { first } = fixture()
    const grants = new FileUploadGrantRegistry()
    grants.registerFreshSelection([first], scope)
    const [admitted] = grants.admit([first], scope, 'chat-a')
    expect(() => admitted.read(Buffer.alloc(4), 0, 8, 0, () => undefined)).toThrow(/out of range/i)
    admitted.close()
    expect(() => fstatSync(admitted.fd)).toThrow(/EBADF/)
  })

  it('cleans managed staged files on release and expiry', () => {
    const { first, second } = fixture()
    let now = 1_000
    const firstCleanup = vi.fn()
    const secondCleanup = vi.fn()
    const grants = new FileUploadGrantRegistry({ now: () => now, ttlMs: 100 })
    grants.registerManaged(first, scope, firstCleanup)
    grants.registerManaged(second, scope, secondCleanup)
    for (const admitted of grants.admit([first], scope, 'chat-a')) admitted.close()
    grants.releaseManaged(first, scope)
    expect(firstCleanup).toHaveBeenCalledOnce()

    now += 100
    expect(() => grants.admit([second], scope, 'chat-a')).toThrow(/choose this file again/i)
    expect(secondCleanup).toHaveBeenCalledOnce()
  })
})
