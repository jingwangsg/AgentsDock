package com.zhengyiluo.agentsdock.browserloopback

import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import okio.ByteString.Companion.encodeUtf8
import okio.ByteString.Companion.toByteString
import java.io.DataInputStream
import java.io.IOException
import java.io.OutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.URLEncoder
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

private const val TUNNEL_PROTOCOL = "agentsdock-port-tunnel-v1"
private const val TOKEN_PROTOCOL_PREFIX = "agentsdock-token."
private const val HANDSHAKE_TIMEOUT_MS = 10_000
private const val TUNNEL_OPEN_TIMEOUT_SECONDS = 15L
private const val READ_CHUNK_BYTES = 64 * 1024
private const val MAX_CONCURRENT_TUNNELS = 64
// The server takes frames up to 1 MiB; past this much unsent data the local reader waits.
private const val SEND_HIGH_WATER_BYTES = 1024 * 1024L

/**
 * Where connections go: one browser tab's port tunnel on the selected server. `allHosts`
 * when that server dials a named host; otherwise only loopback destinations are carried.
 */
data class TunnelRoute(val tabId: String, val tunnelPrefix: String, val token: String, val allHosts: Boolean)

/**
 * A SOCKS4/SOCKS5 listener on 127.0.0.1 that carries each CONNECT over the server's
 * port tunnel: one WebSocket per TCP connection, raw bytes both ways, the destination
 * port kept. A loopback destination is the server's own localhost; any other host is
 * named to the server, which resolves and dials it, when the route allows that. Nothing
 * is dialed from the phone; a destination the route excludes is refused.
 */
class LoopbackSocksProxy(private val http: OkHttpClient) {
  @Volatile var route: TunnelRoute? = null
  private var listener: ServerSocket? = null
  private val connections = ConcurrentHashMap.newKeySet<Socket>()
  private val activeBridges = ConcurrentHashMap<WebSocket, TunnelBridge>()
  private val workers = ThreadPoolExecutor(
    0,
    MAX_CONCURRENT_TUNNELS,
    60L,
    TimeUnit.SECONDS,
    SynchronousQueue(),
  ) { task -> Thread(task, "browser-loopback").apply { isDaemon = true } }

  /** Starts listening if needed and returns the port. */
  @Synchronized fun start(): Int {
    listener?.let { return it.localPort }
    val socket = ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"))
    listener = socket
    Thread({
      while (!socket.isClosed) {
        val client = try { socket.accept() } catch (_: IOException) { break }
        // stop() may have run after accept() returned; a connection it missed would be served under the next tab's route.
        val tracked = synchronized(this) { listener === socket && connections.add(client) }
        if (!tracked) {
          closeQuietly(client)
          continue
        }
        try {
          workers.execute { serve(client) }
        } catch (_: RejectedExecutionException) {
          connections.remove(client)
          closeQuietly(client)
        }
      }
    }, "browser-loopback-accept").apply { isDaemon = true }.start()
    return socket.localPort
  }

  /** Drops every open and connecting tunnel while keeping the listener bound so new connects fail closed. */
  @Synchronized fun dropConnections() {
    for (client in connections) closeQuietly(client)
    connections.clear()
    for ((ws, bridge) in activeBridges.entries) {
      val wasOpening = bridge.abort()
      if (wasOpening) ws.cancel() else ws.close(1000, "Local connection closed")
    }
    activeBridges.clear()
  }

  /** Stops listening and drops every open connection. */
  @Synchronized fun stop() {
    listener?.close()
    listener = null
    dropConnections()
  }

  /** Permanently shuts down the proxy, its worker threads, and OkHttp's idle connections. */
  @Synchronized fun shutdown() {
    stop()
    workers.shutdownNow()
    http.dispatcher.executorService.shutdown()
    http.connectionPool.evictAll()
  }

  private fun serve(client: Socket) {
    var tunnel: WebSocket? = null
    try {
      client.soTimeout = HANDSHAKE_TIMEOUT_MS
      val input = DataInputStream(client.getInputStream())
      val output = client.getOutputStream()
      val request = readConnectRequest(input, output) ?: return
      val route = route
      if (route == null || isUnspecified(request.host) || !(route.allHosts || isLoopback(request.host))) {
        request.reply(output, granted = false)
        return
      }
      val hostQuery = if (isLoopback(request.host)) "" else "?host=${URLEncoder.encode(request.host, "UTF-8")}"
      val bridge = TunnelBridge(client, output, request)
      val openedTunnel = http.newWebSocket(
        Request.Builder()
          .url("${route.tunnelPrefix}${request.port}/tunnel/ws$hostQuery")
          .header("Sec-WebSocket-Protocol", "$TUNNEL_PROTOCOL, $TOKEN_PROTOCOL_PREFIX${route.token.encodeUtf8().base64Url().trimEnd('=')}")
          .build(),
        bridge,
      )
      tunnel = openedTunnel
      val stillTracked = synchronized(this) {
        if (connections.contains(client)) {
          activeBridges[openedTunnel] = bridge
          true
        } else {
          false
        }
      }
      if (!stillTracked) {
        bridge.abort()
        openedTunnel.cancel()
        return
      }
      if (!bridge.awaitOpen()) {
        openedTunnel.cancel()
        return
      }
      client.soTimeout = 0
      val buffer = ByteArray(READ_CHUNK_BYTES)
      while (true) {
        val count = input.read(buffer)
        if (count < 0 || !openedTunnel.send(buffer.toByteString(0, count))) break
        while (openedTunnel.queueSize() > SEND_HIGH_WATER_BYTES && !bridge.finished) Thread.sleep(10)
      }
    } catch (_: IOException) {
    } catch (_: InterruptedException) {
    } finally {
      // A destination such as Ray's dashboard never ends an idle tunnel itself, and the server
      // counts each open tunnel against the tab's limit.
      tunnel?.let { ws ->
        activeBridges.remove(ws)
        ws.close(1000, "Local connection closed")
      }
      connections.remove(client)
      closeQuietly(client)
    }
  }
}

/** Writes what the server sends to the local connection, and ends it when the tunnel ends. */
private class TunnelBridge(
  private val client: Socket,
  private val output: OutputStream,
  private val request: ConnectRequest,
) : WebSocketListener() {
  private enum class State { OPENING, OPEN, CLOSED }

  private val opened = CountDownLatch(1)
  private var state = State.OPENING
  private var granted = false
  @Volatile var finished = false
    private set

  fun awaitOpen(): Boolean {
    if (!opened.await(TUNNEL_OPEN_TIMEOUT_SECONDS, TimeUnit.SECONDS)) {
      finish()
      return false
    }
    return synchronized(this) { granted }
  }

  override fun onOpen(webSocket: WebSocket, response: Response) {
    val accepted = response.header("Sec-WebSocket-Protocol") == TUNNEL_PROTOCOL
    var cancelSocket = false
    synchronized(this) {
      if (state != State.OPENING) {
        cancelSocket = true
      } else if (!accepted) {
        state = State.CLOSED
        finished = true
        cancelSocket = true
        try { request.reply(output, granted = false) } catch (_: IOException) {}
        opened.countDown()
        closeQuietly(client)
      } else {
        try {
          // Write the SOCKS reply before returning to OkHttp's reader loop so the first binary frame cannot race ahead of it.
          request.reply(output, granted = true)
          granted = true
          state = State.OPEN
        } catch (_: IOException) {
          state = State.CLOSED
          finished = true
          cancelSocket = true
          closeQuietly(client)
        } finally {
          opened.countDown()
        }
      }
    }
    if (cancelSocket) webSocket.cancel()
  }

  override fun onMessage(webSocket: WebSocket, bytes: ByteString) {
    var failed = false
    synchronized(this) {
      if (state != State.OPEN) return
      try {
        output.write(bytes.toByteArray())
      } catch (_: IOException) {
        failed = true
      }
    }
    if (failed) {
      webSocket.cancel()
      finish()
    }
  }

  // The tunnel carries binary frames only.
  override fun onMessage(webSocket: WebSocket, text: String) {
    webSocket.close(1003, "Port tunnels carry binary frames only")
    finish()
  }

  override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
    webSocket.close(1000, null)
    finish()
  }

  override fun onClosed(webSocket: WebSocket, code: Int, reason: String) = finish()

  override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = finish()

  fun abort(): Boolean {
    synchronized(this) {
      if (state == State.CLOSED) return false
      val wasOpening = state == State.OPENING
      state = State.CLOSED
      finished = true
      opened.countDown()
      closeQuietly(client)
      return wasOpening
    }
  }

  private fun finish() {
    synchronized(this) {
      if (state == State.CLOSED) return
      val wasOpening = state == State.OPENING
      state = State.CLOSED
      finished = true
      if (wasOpening) {
        try { request.reply(output, granted = false) } catch (_: IOException) {}
      }
      opened.countDown()
      closeQuietly(client)
    }
  }
}

private class ConnectRequest(val version: Int, val host: String, val port: Int) {
  fun reply(output: OutputStream, granted: Boolean) {
    output.write(
      if (version == 4) byteArrayOf(0, if (granted) 0x5A else 0x5B, 0, 0, 0, 0, 0, 0)
      // SOCKS5 failure 0x02: connection not allowed by ruleset.
      else byteArrayOf(5, if (granted) 0 else 2, 0, 1, 0, 0, 0, 0, 0, 0),
    )
    output.flush()
  }
}

/** Reads a SOCKS4/4a or SOCKS5 (no authentication) CONNECT; null for anything else. */
private fun readConnectRequest(input: DataInputStream, output: OutputStream): ConnectRequest? {
  when (input.readUnsignedByte()) {
    4 -> {
      val command = input.readUnsignedByte()
      val port = input.readUnsignedShort()
      val address = ByteArray(4).also(input::readFully)
      readNulTerminated(input) // user id
      // SOCKS4a: an address of 0.0.0.x (x > 0) means the host name follows.
      val named = address[0] == 0.toByte() && address[1] == 0.toByte() && address[2] == 0.toByte() && address[3] != 0.toByte()
      val host = if (named) {
        readNulTerminated(input)
      } else {
        InetAddress.getByAddress(address).hostAddress!!
      }
      if (command != 1) return null
      if (host.isEmpty()) {
        // SOCKS4a failure 0x5B: request rejected or failed.
        output.write(byteArrayOf(0, 0x5B, 0, 0, 0, 0, 0, 0))
        output.flush()
        return null
      }
      return ConnectRequest(4, host, port)
    }
    5 -> {
      val methods = ByteArray(input.readUnsignedByte()).also(input::readFully)
      if (0.toByte() !in methods) {
        output.write(byteArrayOf(5, 0xFF.toByte()))
        output.flush()
        return null
      }
      output.write(byteArrayOf(5, 0))
      output.flush()
      if (input.readUnsignedByte() != 5) return null
      val command = input.readUnsignedByte()
      input.readUnsignedByte() // reserved
      val host = when (input.readUnsignedByte()) {
        1 -> InetAddress.getByAddress(ByteArray(4).also(input::readFully)).hostAddress!!
        3 -> {
          val length = input.readUnsignedByte()
          String(ByteArray(length).also(input::readFully), Charsets.US_ASCII)
        }
        4 -> InetAddress.getByAddress(ByteArray(16).also(input::readFully)).hostAddress!!
        else -> return null
      }
      val port = input.readUnsignedShort()
      if (command != 1) return null
      if (host.isEmpty()) {
        // SOCKS5 failure 0x01: general SOCKS server failure (empty domain name).
        output.write(byteArrayOf(5, 1, 0, 1, 0, 0, 0, 0, 0, 0))
        output.flush()
        return null
      }
      return ConnectRequest(5, host, port)
    }
    else -> return null
  }
}

private fun readNulTerminated(input: DataInputStream): String {
  val bytes = StringBuilder()
  while (true) {
    val next = input.readUnsignedByte()
    if (next == 0) return bytes.toString()
    if (bytes.length >= 255) throw IOException("SOCKS field is too long")
    bytes.append(next.toChar())
  }
}

private fun parseIpv4(value: String): ByteArray? {
  val parts = value.split('.')
  if (parts.size != 4) return null
  val out = ByteArray(4)
  for (i in 0 until 4) {
    val part = parts[i]
    if (part.isEmpty() || part.length > 3 || (part.length > 1 && part[0] == '0') || !part.all { it in '0'..'9' }) return null
    val octet = part.toInt()
    if (octet !in 0..255) return null
    out[i] = octet.toByte()
  }
  return out
}

private fun parseIpv6Groups(segment: String, allowIpv4Tail: Boolean): List<Int>? {
  if (segment.isEmpty()) return emptyList()
  val tokens = segment.split(':')
  val groups = ArrayList<Int>(8)
  for ((index, token) in tokens.withIndex()) {
    if (token.isEmpty()) return null
    if (allowIpv4Tail && index == tokens.lastIndex && '.' in token) {
      val ipv4 = parseIpv4(token) ?: return null
      groups.add(((ipv4[0].toInt() and 0xff) shl 8) or (ipv4[1].toInt() and 0xff))
      groups.add(((ipv4[2].toInt() and 0xff) shl 8) or (ipv4[3].toInt() and 0xff))
    } else {
      if (token.length !in 1..4 || !token.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }) return null
      groups.add(token.toInt(16))
    }
  }
  return groups
}

private fun parseIpv6(value: String): ByteArray? {
  if (value.isEmpty()) return null
  val doubleColon = value.indexOf("::")
  val groups = if (doubleColon < 0) {
    val full = parseIpv6Groups(value, allowIpv4Tail = true) ?: return null
    if (full.size != 8) return null
    full
  } else {
    if (value.indexOf("::", doubleColon + 2) >= 0) return null
    val left = parseIpv6Groups(value.substring(0, doubleColon), allowIpv4Tail = false) ?: return null
    val right = parseIpv6Groups(value.substring(doubleColon + 2), allowIpv4Tail = true) ?: return null
    val zeros = 8 - left.size - right.size
    if (zeros < 1) return null
    ArrayList<Int>(8).apply {
      addAll(left)
      repeat(zeros) { add(0) }
      addAll(right)
    }
  }
  val bytes = ByteArray(16)
  for (i in 0 until 8) {
    bytes[i * 2] = (groups[i] ushr 8).toByte()
    bytes[i * 2 + 1] = (groups[i] and 0xff).toByte()
  }
  return bytes
}

/** Unspecified addresses (0.0.0.0/8, ::, ::ffff:0.0.0.0/8) must never be dialed. */
internal fun isUnspecified(host: String): Boolean {
  val trimmed = host.lowercase().trimEnd('.')
  val name = if (trimmed.startsWith("[") && trimmed.endsWith("]")) trimmed.substring(1, trimmed.length - 1) else trimmed
  parseIpv4(name)?.let { return it[0] == 0.toByte() }
  if (':' !in name) return false
  val bytes = parseIpv6(name) ?: return false
  if (bytes.all { it == 0.toByte() }) return true
  val mapped = (0 until 10).all { bytes[it] == 0.toByte() } && bytes[10] == 0xff.toByte() && bytes[11] == 0xff.toByte()
  return mapped && bytes[12] == 0.toByte()
}

/** localhost names and loopback literals only; a name is never resolved here. */
internal fun isLoopback(host: String): Boolean {
  val trimmed = host.lowercase().trimEnd('.')
  val name = if (trimmed.startsWith("[") && trimmed.endsWith("]")) trimmed.substring(1, trimmed.length - 1) else trimmed
  if (name == "localhost" || name.endsWith(".localhost")) return true
  parseIpv4(name)?.let { return it[0] == 127.toByte() }
  if (':' !in name) return false
  val bytes = parseIpv6(name) ?: return false
  val isIpv6Loopback = (0 until 15).all { bytes[it] == 0.toByte() } && bytes[15] == 1.toByte()
  val isIpv4MappedLoopback = (0 until 10).all { bytes[it] == 0.toByte() } &&
    bytes[10] == 0xff.toByte() && bytes[11] == 0xff.toByte() && bytes[12] == 127.toByte()
  return isIpv6Loopback || isIpv4MappedLoopback
}

private fun closeQuietly(socket: Socket) {
  try { socket.close() } catch (_: IOException) {}
}
