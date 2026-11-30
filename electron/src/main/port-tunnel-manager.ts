import { createServer, type AddressInfo, type Server, type Socket } from 'node:net'
import type { ForwardedPort } from '../shared/types'

export const PORT_TUNNEL_SUBPROTOCOL = 'agentsdock-port-tunnel-v1'
export const PORT_TUNNEL_LOOPBACK_HOST = '127.0.0.1'
export const PORT_TUNNEL_MAX_LISTENERS_GLOBAL = 64
export const PORT_TUNNEL_MAX_LISTENERS_PER_SESSION = 16
export const PORT_TUNNEL_MAX_BRIDGES_GLOBAL = 64
export const PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL = 64
/** sshd's port: the one port below the 1024 floor a chat may forward, so Open in Zed reaches a remote's shell through the tunnel. */
export const PORT_TUNNEL_SSH_PORT = 22

const MAX_PENDING_BYTES = 4 * 1024 * 1024
// The WebSocket cannot pause the remote, so bytes a slow local reader has not taken stay in the
// socket's write buffer. A browser tab stops reading while it renders; a dashboard tab's loads failed
// on a 4 MB bound. Worst case is PORT_TUNNEL_MAX_BRIDGES_GLOBAL times this.
const MAX_LOCAL_WRITABLE_BYTES = 128 * 1024 * 1024
const WEBSOCKET_HIGH_WATER_BYTES = 1024 * 1024
const WEBSOCKET_LOW_WATER_BYTES = 256 * 1024
const BACKPRESSURE_POLL_MS = 10
const REMOTE_CONNECT_TIMEOUT_MS = 10_000

interface TunnelBridge {
  close(): void
}

type PortTunnelChangeListener = (ports: ForwardedPort[]) => void

interface ManagedTunnel {
  readonly key: string
  readonly sessionId: string
  readonly remotePort: number
  readonly preferredLocalPort: number | undefined
  readonly server: Server | null
  readonly createRemoteSocket: () => WebSocket
  readonly maxBridgesPerSession: number
  readonly bridges: Set<TunnelBridge>
  localPort: number
  state: ForwardedPort['state']
  error: string | null
  closed: boolean
  ready: Promise<void>
}

/**
 * Owns the desktop side of raw port forwarding. Every listener is explicitly
 * IPv4 loopback-only; callers cannot provide a bind address.
 */
export class PortTunnelManager {
  private readonly tunnels = new Map<string, ManagedTunnel>()
  private changeListener: PortTunnelChangeListener | null = null

  constructor(private readonly minimumRemotePort = 1_024) {}

  setChangeListener(listener: PortTunnelChangeListener | null): void {
    this.changeListener = listener
  }

  list(): ForwardedPort[] {
    return [...this.tunnels.values()]
      .filter(tunnel => !tunnel.closed && tunnel.server !== null)
      .sort((left, right) => left.remotePort - right.remotePort)
      .map(snapshot)
  }

  /**
   * Registers a listenerless tunnel slot used solely by `bridge()` (for example a browser tab's
   * SOCKS5 proxy, which already owns its own listener and does not need an extra raw loopback
   * listener opened on a synthetic port).
   */
  registerBridgeSlot(
    sessionId: string,
    remotePort: number,
    maxBridgesPerSession = PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
  ): void {
    requireSessionId(sessionId)
    requireRemotePort(remotePort, this.minimumRemotePort)
    const key = tunnelKey(sessionId, remotePort)
    const existing = this.tunnels.get(key)
    if (existing && !existing.closed) return
    const boundedSessionBridgeLimit = boundedBridgeLimit(maxBridgesPerSession)
    this.tunnels.set(key, {
      key,
      sessionId,
      remotePort,
      preferredLocalPort: undefined,
      server: null,
      createRemoteSocket: () => {
        throw new Error('Listenerless bridge slot requires an explicit remote socket factory.')
      },
      maxBridgesPerSession: boundedSessionBridgeLimit,
      bridges: new Set(),
      localPort: 0,
      state: 'open',
      error: null,
      closed: false,
      ready: Promise.resolve()
    })
  }

  async start(
    sessionId: string,
    remotePort: number,
    preferredLocalPort: number | undefined,
    createRemoteSocket: () => WebSocket,
    maxBridgesPerSession = PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
  ): Promise<ForwardedPort> {
    requireSessionId(sessionId)
    requireRemotePort(remotePort, this.minimumRemotePort)
    if (preferredLocalPort !== undefined) requireTCPPort(preferredLocalPort, 'Local')
    if (typeof createRemoteSocket !== 'function') throw new Error('A remote port tunnel transport is required.')
    const boundedSessionBridgeLimit = boundedBridgeLimit(maxBridgesPerSession)

    const key = tunnelKey(sessionId, remotePort)
    const existing = this.tunnels.get(key)
    if (existing && !existing.closed) {
      await existing.ready
      if (!existing.closed && this.tunnels.get(key) === existing) {
        if (preferredLocalPort !== undefined && preferredLocalPort !== existing.localPort) {
          throw new Error(`Remote port ${remotePort} is already forwarded on local port ${existing.localPort}.`)
        }
        return snapshot(existing)
      }
    }

    if (this.tunnels.size >= PORT_TUNNEL_MAX_LISTENERS_GLOBAL) {
      throw new Error(`At most ${PORT_TUNNEL_MAX_LISTENERS_GLOBAL} port forwards can be active at once.`)
    }
    const sessionListenerCount = [...this.tunnels.values()]
      .filter(tunnel => tunnel.sessionId === sessionId && !tunnel.closed)
      .length
    if (sessionListenerCount >= PORT_TUNNEL_MAX_LISTENERS_PER_SESSION) {
      throw new Error(`At most ${PORT_TUNNEL_MAX_LISTENERS_PER_SESSION} ports can be forwarded for one chat.`)
    }

    const server = createServer(localSocket => this.acceptLocalSocket(tunnel, localSocket))
    const tunnel: ManagedTunnel = {
      key,
      sessionId,
      remotePort,
      preferredLocalPort,
      server,
      createRemoteSocket,
      maxBridgesPerSession: boundedSessionBridgeLimit,
      bridges: new Set(),
      localPort: 0,
      state: 'starting',
      error: null,
      closed: false,
      ready: Promise.resolve()
    }
    this.tunnels.set(key, tunnel)
    this.notifyChanged()
    tunnel.ready = this.listen(tunnel)

    try {
      await tunnel.ready
      return snapshot(tunnel)
    } catch (error) {
      if (this.tunnels.get(key) === tunnel) {
        this.tunnels.delete(key)
        this.notifyChanged()
      }
      tunnel.closed = true
      if (tunnel.server) void closeServer(tunnel.server)
      throw error
    }
  }

  async stop(sessionId: string, remotePort: number): Promise<void> {
    requireSessionId(sessionId)
    requireRemotePort(remotePort, this.minimumRemotePort)
    const tunnel = this.tunnels.get(tunnelKey(sessionId, remotePort))
    if (!tunnel) return
    this.tunnels.delete(tunnel.key)
    this.notifyChanged()
    await stopTunnel(tunnel)
  }

  /**
   * Invalidates only the tunnel created by the supplied transport factory.
   * This lets a caller clean up a post-start validation failure without
   * touching a same-chat tunnel created later by another profile generation.
   */
  disposeIfOwned(
    sessionId: string,
    remotePort: number,
    createRemoteSocket: () => WebSocket
  ): boolean {
    requireSessionId(sessionId)
    requireRemotePort(remotePort, this.minimumRemotePort)
    const tunnel = this.tunnels.get(tunnelKey(sessionId, remotePort))
    if (!tunnel || tunnel.createRemoteSocket !== createRemoteSocket) return false
    this.tunnels.delete(tunnel.key)
    this.notifyChanged()
    void stopTunnel(tunnel)
    return true
  }

  url(sessionId: string, remotePort: number): string {
    requireSessionId(sessionId)
    requireRemotePort(remotePort, this.minimumRemotePort)
    const tunnel = this.tunnels.get(tunnelKey(sessionId, remotePort))
    if (!tunnel || tunnel.closed || tunnel.localPort < 1) {
      throw new Error(`Remote port ${remotePort} is not forwarded for this chat.`)
    }
    return localURL(tunnel.localPort)
  }

  /** Synchronous invalidation used before a profile/client generation changes. */
  disposeAll(): void {
    const tunnels = [...this.tunnels.values()]
    if (!tunnels.length) return
    this.tunnels.clear()
    this.notifyChanged()
    for (const tunnel of tunnels) void stopTunnel(tunnel)
  }

  /** Synchronous invalidation used when a chat is archived or removed. */
  disposeSession(sessionId: string): void {
    requireSessionId(sessionId)
    let changed = false
    for (const tunnel of [...this.tunnels.values()]) {
      if (tunnel.sessionId !== sessionId) continue
      this.tunnels.delete(tunnel.key)
      changed = true
      void stopTunnel(tunnel)
    }
    if (changed) this.notifyChanged()
  }

  private listen(tunnel: ManagedTunnel): Promise<void> {
    const server = tunnel.server
    if (!server) return Promise.resolve()
    return new Promise((resolve, reject) => {
      let starting = true
      const fail = (error: Error): void => {
        if (starting) {
          starting = false
          reject(new Error(`Could not listen on ${PORT_TUNNEL_LOOPBACK_HOST}:${tunnel.preferredLocalPort ?? 0}: ${error.message}`))
          return
        }
        this.markError(tunnel, `Local port listener failed: ${error.message}`)
        for (const bridge of [...tunnel.bridges]) bridge.close()
      }
      server.on('error', fail)
      server.listen({
        host: PORT_TUNNEL_LOOPBACK_HOST,
        port: tunnel.preferredLocalPort ?? 0,
        exclusive: true
      }, () => {
        if (!starting) return
        starting = false
        if (tunnel.closed || this.tunnels.get(tunnel.key) !== tunnel) {
          void closeServer(server)
          reject(new Error('The server profile changed before the port forward was ready.'))
          return
        }
        const address = server.address()
        if (!address || typeof address === 'string' || address.address !== PORT_TUNNEL_LOOPBACK_HOST) {
          void closeServer(server)
          reject(new Error('The port forward could not verify its loopback-only listener.'))
          return
        }
        tunnel.localPort = (address as AddressInfo).port
        this.markOpen(tunnel)
        server.unref()
        resolve()
      })
    })
  }

  /**
   * Bridges `localSocket`, which the caller accepted itself, to the remote socket `createRemoteSocket` opens, as one
   * more connection of the session's started tunnel to `remotePort`: it counts toward that tunnel's limits and
   * closes with it. A browser tab's connection to a host other than the server's loopback comes this way; the
   * tunnel's own listener takes connections for the server's loopback only.
   */
  bridge(sessionId: string, remotePort: number, localSocket: Socket, createRemoteSocket: () => WebSocket): void {
    const tunnel = this.tunnels.get(tunnelKey(sessionId, remotePort))
    if (!tunnel) throw new Error(`Remote port ${remotePort} is not forwarded for this chat.`)
    this.acceptLocalSocket(tunnel, localSocket, createRemoteSocket)
  }

  private acceptLocalSocket(tunnel: ManagedTunnel, localSocket: Socket, createRemoteSocket = tunnel.createRemoteSocket): void {
    if (tunnel.closed || this.tunnels.get(tunnel.key) !== tunnel) {
      localSocket.destroy()
      return
    }
    if (
      tunnel.bridges.size >= PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
      || this.activeBridgeCount(tunnel.sessionId) >= this.bridgeLimitForSession(tunnel.sessionId)
      || this.activeBridgeCount() >= PORT_TUNNEL_MAX_BRIDGES_GLOBAL
    ) {
      localSocket.destroy()
      return
    }

    let closed = false
    let remoteSocket: WebSocket | null = null
    let finish: (closeLocal?: boolean, closeRemote?: boolean) => void = (closeLocal = true, closeRemote = true): void => {
      if (closed) return
      closed = true
      if (closeLocal && !localSocket.destroyed) localSocket.destroy()
      if (closeRemote && remoteSocket && remoteSocket.readyState < 2) {
        remoteSocket.close(1000, 'Local connection closed')
      }
    }
    // A socket ended after the remote's close stays registered until it closes, so stopping the
    // tunnel still destroys it instead of waiting on a reader that never closes.
    const bridge: TunnelBridge = { close: () => { finish(); localSocket.destroy() } }
    tunnel.bridges.add(bridge)
    localSocket.once('close', () => tunnel.bridges.delete(bridge))

    try {
      remoteSocket = createRemoteSocket()
    } catch (error) {
      this.markError(tunnel, `Remote port tunnel failed: ${errorText(error)}`)
      finish()
      return
    }
    if (closed || tunnel.closed || this.tunnels.get(tunnel.key) !== tunnel) {
      if (remoteSocket.readyState < 2) remoteSocket.close(1000, 'Port forward closed')
      finish()
      return
    }

    const transport = remoteSocket
    localSocket.setNoDelay(true)
    transport.binaryType = 'arraybuffer'

    let acceptedProtocol = false
    let opened = false
    let pendingBytes = 0
    const pending: Buffer[] = []
    let backpressureTimer: NodeJS.Timeout | null = null
    let connectTimer: NodeJS.Timeout | null = setTimeout(() => {
      connectTimer = null
      if (closed || opened) return
      this.markError(tunnel, 'Timed out connecting to the remote port tunnel.')
      finish()
    }, REMOTE_CONNECT_TIMEOUT_MS)
    connectTimer.unref?.()

    finish = (closeLocal = true, closeRemote = true): void => {
      if (closed) return
      closed = true
      if (backpressureTimer) clearTimeout(backpressureTimer)
      if (connectTimer) clearTimeout(connectTimer)
      backpressureTimer = null
      connectTimer = null
      pending.length = 0
      pendingBytes = 0
      if (closeLocal && !localSocket.destroyed) localSocket.destroy()
      if (closeRemote && transport.readyState < 2) transport.close(1000, 'Local connection closed')
    }

    const checkRemoteBackpressure = (): void => {
      if (closed || transport.readyState !== 1) return
      if (transport.bufferedAmount > MAX_PENDING_BYTES) {
        this.markError(tunnel, 'Port tunnel closed because the remote connection could not keep up.')
        finish()
        return
      }
      if (transport.bufferedAmount > WEBSOCKET_LOW_WATER_BYTES) {
        if (!backpressureTimer) {
          backpressureTimer = setTimeout(() => {
            backpressureTimer = null
            checkRemoteBackpressure()
          }, BACKPRESSURE_POLL_MS)
          backpressureTimer.unref?.()
        }
        return
      }
      localSocket.resume()
    }
    const sendRemote = (bytes: Uint8Array): void => {
      if (closed || !acceptedProtocol || transport.readyState !== 1) return
      try {
        const payload = new Uint8Array(bytes.byteLength)
        payload.set(bytes)
        transport.send(payload.buffer)
        if (transport.bufferedAmount > WEBSOCKET_HIGH_WATER_BYTES) {
          localSocket.pause()
          checkRemoteBackpressure()
        }
      } catch (error) {
        this.markError(tunnel, `Port tunnel write failed: ${errorText(error)}`)
        finish()
      }
    }

    localSocket.on('data', data => {
      if (closed) return
      const bytes = typeof data === 'string' ? Buffer.from(data) : data
      if (acceptedProtocol && transport.readyState === 1) {
        sendRemote(bytes)
        return
      }
      if (transport.readyState > 1) {
        finish()
        return
      }
      pendingBytes += bytes.byteLength
      pending.push(Buffer.from(bytes))
      // An upload must not outrun a remote socket that is still opening: nothing more is read until the held
      // bytes are sent. This bounds what is held; before, a connection that had sent 4 MB by then was closed.
      if (pendingBytes > WEBSOCKET_HIGH_WATER_BYTES) localSocket.pause()
    })
    localSocket.on('error', () => finish(false))
    localSocket.on('close', () => finish(false))

    transport.addEventListener('open', () => {
      if (closed) return
      opened = true
      if (connectTimer) clearTimeout(connectTimer)
      connectTimer = null
      if (transport.protocol !== PORT_TUNNEL_SUBPROTOCOL) {
        this.markError(tunnel, 'AgentsServer did not accept the authenticated port tunnel protocol.')
        finish(true, false)
        transport.close(1002, 'Port tunnel protocol was not accepted')
        return
      }
      acceptedProtocol = true
      this.markOpen(tunnel)
      for (const bytes of pending.splice(0)) sendRemote(bytes)
      pendingBytes = 0
      // Reads again, at once or when the remote socket has taken the held bytes, if the socket was paused above.
      checkRemoteBackpressure()
    })
    transport.addEventListener('message', event => {
      if (closed || !acceptedProtocol) return
      void binaryMessage(event.data).then(bytes => {
        if (closed || !bytes) {
          if (!closed && bytes === null) {
            this.markError(tunnel, 'AgentsServer sent a non-binary port tunnel packet.')
            finish()
          }
          return
        }
        if (localSocket.writableLength + bytes.byteLength > MAX_LOCAL_WRITABLE_BYTES) {
          this.markError(tunnel, 'Port tunnel closed because the local connection could not keep up.')
          finish()
          return
        }
        localSocket.write(bytes)
      }).catch(error => {
        if (!closed) {
          this.markError(tunnel, `Port tunnel packet failed: ${errorText(error)}`)
          finish()
        }
      })
    })
    transport.addEventListener('error', () => {
      if (!closed && !opened) this.markError(tunnel, 'Could not connect to the remote port tunnel.')
    })
    transport.addEventListener('close', event => {
      if (!closed && isFatalTunnelClose(event.code)) {
        this.disposeTunnel(tunnel)
        return
      }
      if (!closed) {
        const reason = event.reason?.trim() || closeReason(event.code)
        if (!acceptedProtocol) {
          this.markError(tunnel, `Remote port tunnel closed before it was ready${reason ? `: ${reason}` : '.'}`)
        } else if (event.code !== 1000 && event.code !== 1001) {
          this.markError(tunnel, `Remote port tunnel closed${reason ? `: ${reason}` : '.'}`)
        }
      }
      // end(), not destroy(): the remote's last bytes may still sit in the write buffer behind a
      // slow reader, and destroy() discards them. resume() lets the reader's FIN arrive even if
      // sendRemote paused the socket.
      const normalClose = event.code === 1000 || event.code === 1001
      if (normalClose && !closed && !localSocket.destroyed) localSocket.end().resume()
      finish(!normalClose, false)
    })
  }

  private activeBridgeCount(sessionId?: string): number {
    let count = 0
    for (const tunnel of this.tunnels.values()) {
      if (sessionId !== undefined && tunnel.sessionId !== sessionId) continue
      count += tunnel.bridges.size
    }
    return count
  }

  private bridgeLimitForSession(sessionId: string): number {
    let limit = PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
    for (const tunnel of this.tunnels.values()) {
      if (!tunnel.closed && tunnel.sessionId === sessionId) {
        limit = Math.min(limit, tunnel.maxBridgesPerSession)
      }
    }
    return limit
  }

  private disposeTunnel(tunnel: ManagedTunnel): void {
    if (this.tunnels.get(tunnel.key) !== tunnel) return
    this.tunnels.delete(tunnel.key)
    this.notifyChanged()
    void stopTunnel(tunnel)
  }

  private markError(tunnel: ManagedTunnel, message: string): void {
    if (tunnel.closed || this.tunnels.get(tunnel.key) !== tunnel) return
    if (tunnel.state === 'error' && tunnel.error === message) return
    tunnel.state = 'error'
    tunnel.error = message
    this.notifyChanged()
  }

  private markOpen(tunnel: ManagedTunnel): void {
    if (tunnel.closed || this.tunnels.get(tunnel.key) !== tunnel) return
    if (tunnel.state === 'open' && tunnel.error === null) return
    tunnel.state = 'open'
    tunnel.error = null
    this.notifyChanged()
  }

  private notifyChanged(): void {
    if (!this.changeListener) return
    try {
      this.changeListener(this.list())
    } catch {
      // UI synchronization must never destabilize listener or bridge cleanup.
    }
  }
}

function boundedBridgeLimit(value: number): number {
  if (!Number.isFinite(value)) return PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
  return Math.max(1, Math.min(PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL, Math.floor(value)))
}

function snapshot(tunnel: ManagedTunnel): ForwardedPort {
  return {
    sessionId: tunnel.sessionId,
    remotePort: tunnel.remotePort,
    localPort: tunnel.localPort,
    localUrl: tunnel.localPort > 0 ? localURL(tunnel.localPort) : '',
    state: tunnel.state,
    error: tunnel.error
  }
}

async function stopTunnel(tunnel: ManagedTunnel): Promise<void> {
  if (tunnel.closed) return
  tunnel.closed = true
  for (const bridge of [...tunnel.bridges]) bridge.close()
  tunnel.bridges.clear()
  if (tunnel.server) await closeServer(tunnel.server)
}

function closeServer(server: Server): Promise<void> {
  if (!server.listening) return Promise.resolve()
  return new Promise(resolve => server.close(() => resolve()))
}

async function binaryMessage(value: unknown): Promise<Uint8Array | null> {
  if (value instanceof ArrayBuffer) return new Uint8Array(value)
  if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
  if (typeof Blob !== 'undefined' && value instanceof Blob) return new Uint8Array(await value.arrayBuffer())
  return null
}

function requireSessionId(value: string): void {
  if (typeof value !== 'string' || value.length < 1 || value.length > 2_048 || /[\u0000-\u001f\u007f]/.test(value)) {
    throw new Error('Invalid chat for port forwarding.')
  }
}

function requireRemotePort(value: number, minimum: number): void {
  if (value !== PORT_TUNNEL_SSH_PORT) requireTCPPort(value, 'Remote', minimum)
}

function requireTCPPort(value: number, label: string, minimum = 1_024): void {
  if (!Number.isSafeInteger(value) || value < minimum || value > 65_535) {
    throw new Error(`${label} port must be an integer from ${minimum} through 65535.`)
  }
}

/**
 * The server addresses a tunnel by chat (`/api/sessions/<id>/ports/<port>/tunnel/ws`),
 * so two chats forwarding one remote port must own separate listeners; otherwise the
 * second chat rides the first chat's socket and loses it when that chat is archived.
 */
function tunnelKey(sessionId: string, remotePort: number): string {
  return `${sessionId}:${remotePort}`
}

function localURL(localPort: number): string {
  return `http://${PORT_TUNNEL_LOOPBACK_HOST}:${localPort}`
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function closeReason(code: number): string {
  if (code === 4400) return 'the tunnel request was invalid'
  if (code === 4401) return 'authorization failed'
  if (code === 4404) return 'chat or remote port was not found'
  if (code === 4406) return 'the required tunnel protocol was rejected'
  if (code === 4409) return 'the chat is archived'
  if (code === 4429) return 'the server connection limit was reached'
  if (code === 4502) return 'the remote loopback service is unavailable'
  return code && code !== 1000 ? `WebSocket code ${code}` : ''
}

function isFatalTunnelClose(code: number): boolean {
  return code === 4401 || code === 4404 || code === 4409
}
