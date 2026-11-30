import { lookup as dnsLookup, type LookupAddress } from 'node:dns'
import { createConnection, createServer, type AddressInfo, type LookupFunction, type Server, type Socket } from 'node:net'
import { isLoopbackHostname } from '../shared/team-hub-url'
import { PortTunnelManager } from './port-tunnel-manager'

/** The SOCKS5 reply "connected". No client reads the bound address in it. */
const CONNECTED = Buffer.from([5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
const REPLY_NO_AUTH_METHOD = Buffer.from([5, 255])
const REPLY_NOT_ALLOWED = Buffer.from([5, 2, 0, 1, 0, 0, 0, 0, 0, 0])
const REPLY_UNSUPPORTED = Buffer.from([5, 7, 0, 1, 0, 0, 0, 0, 0, 0])
/** Every connection of a tab to a host other than the server's loopback joins the tab's tunnel to this port. */
const HOST_TUNNEL_PORT = 443

const NUMERIC_LABEL_RE = /^(?:0[xX][0-9a-fA-F]+|[0-9]+)$/
const HEX_GROUP_RE = /^[0-9a-fA-F]{1,4}$/

type IPClassification = 'loopback' | 'unspecified' | 'link_local' | 'other'

function parseStrictIPv4(value: string): [number, number, number, number] | null {
  const parts = value.split('.')
  if (parts.length !== 4) return null
  const octets: number[] = []
  for (const part of parts) {
    if (!/^(?:0|[1-9][0-9]{0,2})$/.test(part)) return null
    const num = Number(part)
    if (num < 0 || num > 255) return null
    octets.push(num)
  }
  return [octets[0], octets[1], octets[2], octets[3]]
}

function parseIPv6Bytes(value: string): Uint8Array | null {
  if (!value || value.includes('%')) return null
  const doubleColon = value.split('::')
  if (doubleColon.length > 2) return null
  const parseSide = (side: string, allowEmbeddedIPv4: boolean): number[] | null => {
    if (!side) return []
    const tokens = side.split(':')
    const words: number[] = []
    for (let index = 0; index < tokens.length; index += 1) {
      const token = tokens[index]
      if (allowEmbeddedIPv4 && index === tokens.length - 1 && token.includes('.')) {
        const ipv4 = parseStrictIPv4(token)
        if (!ipv4) return null
        words.push((ipv4[0] << 8) | ipv4[1], (ipv4[2] << 8) | ipv4[3])
      } else if (HEX_GROUP_RE.test(token)) {
        words.push(parseInt(token, 16))
      } else {
        return null
      }
    }
    return words
  }
  const left = parseSide(doubleColon[0], doubleColon.length === 1)
  if (!left) return null
  let words: number[]
  if (doubleColon.length === 2) {
    const right = parseSide(doubleColon[1], true)
    if (!right || left.length + right.length >= 8) return null
    words = [...left, ...Array<number>(8 - left.length - right.length).fill(0), ...right]
  } else {
    if (left.length !== 8) return null
    words = left
  }
  const bytes = new Uint8Array(16)
  for (let index = 0; index < 8; index += 1) {
    bytes[index * 2] = words[index] >> 8
    bytes[index * 2 + 1] = words[index] & 0xff
  }
  return bytes
}

function classifyIPv4(octets: readonly [number, number, number, number]): IPClassification {
  if (octets[0] === 127) return 'loopback'
  if (octets[0] === 0) return 'unspecified'
  if (octets[0] === 169 && octets[1] === 254) return 'link_local'
  return 'other'
}

function classifyIPv6(bytes: Uint8Array): IPClassification {
  const isIPv4Mapped = bytes.subarray(0, 10).every(byte => byte === 0) && bytes[10] === 0xff && bytes[11] === 0xff
  if (isIPv4Mapped) return classifyIPv4([bytes[12], bytes[13], bytes[14], bytes[15]])
  if (bytes.every(byte => byte === 0)) return 'unspecified'
  if (bytes.subarray(0, 15).every(byte => byte === 0) && bytes[15] === 1) return 'loopback'
  if (bytes[0] === 0xfe && (bytes[1] & 0xc0) === 0x80) return 'link_local'
  // AWS IPv6 IMDS (fd00:ec2::254)
  if (
    bytes[0] === 0xfd && bytes[1] === 0x00 && bytes[2] === 0x0e && bytes[3] === 0xc2
    && bytes.subarray(4, 14).every(byte => byte === 0)
    && bytes[14] === 0x02 && bytes[15] === 0x54
  ) {
    return 'link_local'
  }
  return 'other'
}

function classifyIPLiteral(host: string): IPClassification | null {
  const ipv4 = parseStrictIPv4(host)
  if (ipv4) return classifyIPv4(ipv4)
  const ipv6 = parseIPv6Bytes(host)
  if (ipv6) return classifyIPv6(ipv6)
  return null
}

function isNonCanonicalNumericHost(host: string): boolean {
  if (!host) return false
  const labels = host.split('.')
  if (!labels.every(label => NUMERIC_LABEL_RE.test(label))) return false
  return parseStrictIPv4(host) === null
}

function isBlockedDirectDialIP(address: string): boolean {
  const clean = address.split('%', 1)[0]
  const classification = classifyIPLiteral(clean)
  return classification === 'loopback' || classification === 'unspecified' || classification === 'link_local'
}

const safeDirectLookup: LookupFunction = (hostname, options, callback) => {
  const opts = typeof options === 'number' ? { family: options } : (options ?? {})
  dnsLookup(hostname, { family: opts.family, hints: opts.hints, all: true }, (error, addresses) => {
    if (error) {
      callback(error, '', 4)
      return
    }
    if (!addresses.length || addresses.some(entry => isBlockedDirectDialIP(entry.address))) {
      callback(Object.assign(new Error('Direct browser connection target is not allowed.'), { code: 'EACCES' }), '', 4)
      return
    }
    if (opts.all) {
      ;(callback as (err: NodeJS.ErrnoException | null, addresses: LookupAddress[]) => void)(null, addresses)
    } else {
      callback(null, addresses[0].address, addresses[0].family)
    }
  })
}

/**
 * A browser tab's SOCKS5 proxy. It sends the tab's TCP connections through the authenticated server, so page
 * origins stay as typed. A loopback address is the server's loopback. Every other host is dialed by the server too
 * when the server takes a host for a tab's tunnel (browser_tunnel_hosts_v1), as in the phone app: this Mac may be
 * on another network than the server (a mirror of another Mac's hub, or a remote). A server without that
 * capability dials its loopback only, and other hosts are dialed from this Mac.
 *
 * Security boundary: Chromium does not support RFC 1929 SOCKS5 username/password authentication, so this
 * loopback listener accepts NO AUTH (0x00) and relies on same-UID local loopback isolation.
 */
export class BrowserProxy {
  private readonly tunnels = new PortTunnelManager(1)
  private readonly sockets = new Set<Socket>()
  private readonly upstreams = new Set<Socket>()
  private server: Server | null = null
  private disposed = false

  /**
   * `remoteSocket` opens the server's tunnel to `port` of its loopback, or of `host` when given. `allHosts`:
   * whether the server takes a host (browser_tunnel_hosts_v1).
   */
  async start(surfaceId: string, remoteSocket: (port: number, host?: string) => WebSocket, allHosts: boolean): Promise<{
    mode: 'fixed_servers'; proxyRules: string; proxyBypassRules: string
  }> {
    const server = createServer({ allowHalfOpen: true }, socket => this.accept(socket, surfaceId, remoteSocket, allHosts))
    this.server = server
    await new Promise<void>((resolve, reject) => {
      const onError = (error: Error): void => {
        server.removeListener('listening', onListening)
        reject(error)
      }
      const onListening = (): void => {
        server.removeListener('error', onError)
        // Keep a persistent listener so runtime listener errors (e.g. EMFILE) cannot crash the main process.
        server.on('error', () => undefined)
        resolve()
      }
      server.once('error', onError)
      server.once('listening', onListening)
      server.listen(0, '127.0.0.1')
    })
    if (this.disposed) {
      server.close()
      throw new Error('Browser connection was closed.')
    }
    const port = (server.address() as AddressInfo).port

    return {
      mode: 'fixed_servers',
      proxyRules: `socks5://127.0.0.1:${port}`,
      // PAC cannot override Chromium's implicit loopback bypass; this needs a fixed proxy.
      proxyBypassRules: '<-loopback>'
    }
  }

  closeConnections(): void {
    for (const socket of this.sockets) socket.destroy()
    this.sockets.clear()
    for (const upstream of this.upstreams) upstream.destroy()
    this.upstreams.clear()
    this.tunnels.disposeAll()
  }

  dispose(): void {
    this.disposed = true
    this.closeConnections()
    if (this.server?.listening) this.server.close()
  }

  private accept(socket: Socket, surfaceId: string, remoteSocket: (port: number, host?: string) => WebSocket, allHosts: boolean): void {
    if (this.disposed || this.sockets.size >= 64) { socket.destroy(); return }
    this.sockets.add(socket)
    socket.once('close', () => this.sockets.delete(socket))
    socket.on('error', () => socket.destroy())
    socket.setTimeout(10_000, () => socket.destroy())
    const abortEarly = (): void => { socket.destroy() }
    socket.once('end', abortEarly)
    let greeting = true
    let bytes = Buffer.alloc(0)
    const rejectAndClose = (reply: Buffer): void => {
      socket.removeListener('data', receive)
      socket.removeListener('end', abortEarly)
      socket.allowHalfOpen = false
      socket.end(reply)
    }
    const receive = (chunk: Buffer): void => {
      bytes = Buffer.concat([bytes, chunk])
      if (bytes.length > 512) { socket.destroy(); return }
      if (greeting) {
        if (bytes.length < 2 || bytes.length < 2 + bytes[1]) return
        if (bytes[0] !== 5 || !bytes.subarray(2, 2 + bytes[1]).includes(0)) {
          rejectAndClose(REPLY_NO_AUTH_METHOD)
          return
        }
        bytes = bytes.subarray(2 + bytes[1])
        socket.write(Buffer.from([5, 0]))
        greeting = false
      }
      if (bytes.length < 5) return
      const type = bytes[3]
      if (type === 3 && bytes[4] === 0) {
        rejectAndClose(REPLY_UNSUPPORTED)
        return
      }
      const addressSize = type === 1 ? 4 : type === 4 ? 16 : type === 3 ? 1 + bytes[4] : 0
      if (bytes[0] !== 5 || bytes[1] !== 1 || bytes[2] !== 0 || !addressSize) {
        rejectAndClose(REPLY_UNSUPPORTED)
        return
      }
      const size = 4 + addressSize + 2
      if (bytes.length < size) return
      const address = bytes.subarray(4, 4 + addressSize)
      const ipv4Mapped = type === 4
        && address.subarray(0, 10).every(byte => byte === 0)
        && address[10] === 0xff && address[11] === 0xff
      const host = type === 3 ? address.subarray(1).toString('utf8')
        : type === 1 ? [...address].join('.')
          : address.subarray(0, 15).every(byte => byte === 0) && address[15] === 1 ? '::1'
            : ipv4Mapped ? `::ffff:${address[12]}.${address[13]}.${address[14]}.${address[15]}`
              : Array.from({ length: 8 }, (_, index) => address.readUInt16BE(index * 2).toString(16)).join(':')
      const port = bytes.readUInt16BE(size - 2)
      if (port === 0) {
        rejectAndClose(REPLY_NOT_ALLOWED)
        return
      }
      const normalized = host.trim().replace(/\.+$/, '').toLowerCase()
      const unwrapped = normalized.replace(/^\[|\]$/g, '')
      if (!unwrapped || unwrapped.includes('%') || isNonCanonicalNumericHost(unwrapped)) {
        rejectAndClose(REPLY_NOT_ALLOWED)
        return
      }
      const ipClass = type === 1
        ? classifyIPv4([address[0], address[1], address[2], address[3]])
        : type === 4
          ? classifyIPv6(address)
          : classifyIPLiteral(unwrapped)
      if (ipClass === 'unspecified') {
        rejectAndClose(REPLY_NOT_ALLOWED)
        return
      }
      socket.pause()
      socket.removeListener('data', receive)
      socket.removeListener('end', abortEarly)
      const pending = bytes.subarray(size)
      const loopback = ipClass === 'loopback'
        || isLoopbackHostname(unwrapped)
        || unwrapped.endsWith('.localhost')
      if (loopback || allHosts) {
        // load-bearing: every tunneled connection of a tab joins one listenerless bridge slot, whatever
        // loopback port or host/port it goes to. A tab has at most 16 tunnels and keeps each until the tab
        // closes, so a tunnel per port would refuse the 17th port it visits; using registerBridgeSlot also
        // avoids binding an unused local TCP listener on synthetic port 443.
        socket.allowHalfOpen = false
        try {
          if (this.disposed || socket.destroyed) return
          this.tunnels.registerBridgeSlot(surfaceId, HOST_TUNNEL_PORT)
          // Bytes that arrived with the request go back into the socket: the bridge reads them first.
          if (pending.length) socket.unshift(pending)
          this.tunnels.bridge(surfaceId, HOST_TUNNEL_PORT, socket, () => (loopback ? remoteSocket(port) : remoteSocket(port, host)))
          if (socket.destroyed) return
          socket.setTimeout(0)
          socket.write(CONNECTED)
          socket.resume()
        } catch {
          socket.destroy()
        }
        return
      }
      if (ipClass === 'link_local') {
        socket.allowHalfOpen = false
        socket.end(REPLY_NOT_ALLOWED)
        return
      }
      // load-bearing: a server without the capability opens no tunnel to another host; one from before the capability
      // would dial its own loopback instead. So another host is dialed from this Mac, with DNS resolution guarded
      // against rebinding to this Mac's loopback, unspecified, or link-local addresses.
      const upstream = createConnection({ port, host: unwrapped, allowHalfOpen: true, lookup: safeDirectLookup })
      this.upstreams.add(upstream)
      upstream.once('close', hadError => {
        this.upstreams.delete(upstream)
        if (hadError || !upstream.readableEnded) socket.destroy()
      })
      upstream.on('error', () => socket.destroy())
      socket.once('close', hadError => {
        if (hadError || !socket.readableEnded || !socket.writableFinished) upstream.destroy()
      })
      upstream.once('connect', () => {
        if (this.disposed || socket.destroyed) {
          upstream.destroy()
          return
        }
        socket.setTimeout(0)
        socket.write(CONNECTED)
        if (pending.length) upstream.write(pending)
        socket.pipe(upstream).pipe(socket)
        socket.resume()
      })
    }
    socket.on('data', receive)
  }
}
