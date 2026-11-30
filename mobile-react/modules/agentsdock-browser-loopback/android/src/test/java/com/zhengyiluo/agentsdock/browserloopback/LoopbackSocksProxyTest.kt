package com.zhengyiluo.agentsdock.browserloopback

import okhttp3.OkHttpClient
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okio.ByteString.Companion.encodeUtf8
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.DataInputStream
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

class LoopbackSocksProxyTest {
  private val server = MockWebServer()
  private val proxy = LoopbackSocksProxy(OkHttpClient())

  @After fun tearDown() {
    proxy.stop()
    server.shutdown()
  }

  @Test fun stopClosesOpenTunnels() {
    val ended = CountDownLatch(1)
    server.enqueue(
      MockResponse()
        .setHeader("Sec-WebSocket-Protocol", "agentsdock-port-tunnel-v1")
        .withWebSocketUpgrade(object : WebSocketListener() {
          override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            webSocket.close(1000, null) // as the server does; MockWebServer.shutdown() waits for it
            ended.countDown()
          }
          override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = ended.countDown()
        }),
    )
    proxy.route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = false)

    val page = Socket("127.0.0.1", proxy.start())
    val input = DataInputStream(page.getInputStream())
    // SOCKS5 greeting offering only "no authentication"; the proxy accepts it.
    page.getOutputStream().write(byteArrayOf(5, 1, 0))
    assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
    // CONNECT localhost:8265 by name (address type 3); reply byte 1 is the status, 0 = granted.
    val host = "localhost".toByteArray()
    page.getOutputStream().write(byteArrayOf(5, 1, 0, 3, host.size.toByte()) + host + byteArrayOf(0x20, 0x49))
    assertEquals(0.toByte(), ByteArray(10).also(input::readFully)[1])

    // The module's releaseAsync calls stop() while the page may still hold an idle connection.
    proxy.stop()

    assertTrue("the server-side tunnel stayed open", ended.await(5, TimeUnit.SECONDS))
  }

  @Test fun dropConnectionsRefusesNewConnectsWhileKeepingListenerAliveUntilRerouted() {
    val ended = CountDownLatch(1)
    server.enqueue(
      MockResponse()
        .setHeader("Sec-WebSocket-Protocol", "agentsdock-port-tunnel-v1")
        .withWebSocketUpgrade(object : WebSocketListener() {
          override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            webSocket.close(1000, null)
            ended.countDown()
          }
          override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = ended.countDown()
        }),
    )
    val route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = false)
    proxy.route = route
    val port = proxy.start()

    val page = Socket("127.0.0.1", port)
    val input = DataInputStream(page.getInputStream())
    page.getOutputStream().write(byteArrayOf(5, 1, 0))
    assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
    val host = "localhost".toByteArray()
    page.getOutputStream().write(byteArrayOf(5, 1, 0, 3, host.size.toByte()) + host + byteArrayOf(0x20, 0x49))
    assertEquals(0.toByte(), ByteArray(10).also(input::readFully)[1])

    // suspendAsync clears route and drops open connections while keeping the listener bound (fail-closed).
    proxy.route = null
    proxy.dropConnections()
    assertTrue("the server-side tunnel stayed open after dropConnections", ended.await(5, TimeUnit.SECONDS))
    assertEquals(port, proxy.start())

    // A new connection while suspended must be refused by the local proxy without contacting the server.
    Socket("127.0.0.1", port).use { blocked ->
      val blockedInput = DataInputStream(blocked.getInputStream())
      blocked.getOutputStream().write(byteArrayOf(5, 1, 0))
      assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(blockedInput::readFully).toList())
      blocked.getOutputStream().write(byteArrayOf(5, 1, 0, 3, host.size.toByte()) + host + byteArrayOf(0x20, 0x49))
      val reply = ByteArray(10).also(blockedInput::readFully)
      assertEquals(listOf<Byte>(5, 2, 0, 1, 0, 0, 0, 0, 0, 0), reply.toList())
      assertEquals(-1, blockedInput.read())
    }
    assertEquals(1, server.requestCount)
  }

  @Test fun immediateServerBytesFollowSocksReplyInOrder() {
    val payload = "HTTP/1.1 200 OK\r\n\r\nhello"
    server.enqueue(
      MockResponse()
        .setHeader("Sec-WebSocket-Protocol", "agentsdock-port-tunnel-v1")
        .withWebSocketUpgrade(object : WebSocketListener() {
          override fun onOpen(webSocket: WebSocket, response: Response) {
            // Send immediately on open to race with the SOCKS5 reply if unsynchronized.
            webSocket.send(payload.encodeUtf8())
            webSocket.close(1000, null)
          }
        }),
    )
    proxy.route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = false)

    Socket("127.0.0.1", proxy.start()).use { page ->
      val input = DataInputStream(page.getInputStream())
      page.getOutputStream().write(byteArrayOf(5, 1, 0))
      assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
      val host = "localhost".toByteArray()
      page.getOutputStream().write(byteArrayOf(5, 1, 0, 3, host.size.toByte()) + host + byteArrayOf(0x20, 0x49))
      val reply = ByteArray(10).also(input::readFully)
      assertEquals(listOf<Byte>(5, 0, 0, 1, 0, 0, 0, 0, 0, 0), reply.toList())
      val received = ByteArray(payload.length).also(input::readFully)
      assertEquals(payload, String(received, Charsets.UTF_8))
    }
  }

  @Test fun rejectedSubprotocolRepliesRefusedOnceAndCloses() {
    server.enqueue(
      MockResponse()
        .withWebSocketUpgrade(object : WebSocketListener() {}),
    )
    proxy.route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = false)

    Socket("127.0.0.1", proxy.start()).use { page ->
      val input = DataInputStream(page.getInputStream())
      page.getOutputStream().write(byteArrayOf(5, 1, 0))
      assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
      val host = "localhost".toByteArray()
      page.getOutputStream().write(byteArrayOf(5, 1, 0, 3, host.size.toByte()) + host + byteArrayOf(0x20, 0x49))
      val reply = ByteArray(10).also(input::readFully)
      assertEquals(listOf<Byte>(5, 2, 0, 1, 0, 0, 0, 0, 0, 0), reply.toList())
      assertEquals(-1, input.read())
    }
  }

  @Test fun emptySocks5DomainAndSocks4aHostReplyFailureAndCloseWithoutTunnel() {
    proxy.route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = true)
    val port = proxy.start()

    Socket("127.0.0.1", port).use { page ->
      val input = DataInputStream(page.getInputStream())
      page.getOutputStream().write(byteArrayOf(5, 1, 0))
      assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
      // SOCKS5 CONNECT with domain address type (3) and zero-length host.
      page.getOutputStream().write(byteArrayOf(5, 1, 0, 3, 0, 0, 80))
      val reply = ByteArray(10).also(input::readFully)
      assertEquals(listOf<Byte>(5, 1, 0, 1, 0, 0, 0, 0, 0, 0), reply.toList())
      assertEquals(-1, input.read())
    }

    Socket("127.0.0.1", port).use { page ->
      val input = DataInputStream(page.getInputStream())
      // SOCKS4a CONNECT (0.0.0.1) with empty userid and empty host name.
      page.getOutputStream().write(byteArrayOf(4, 1, 0, 80, 0, 0, 0, 1, 0, 0))
      val reply = ByteArray(8).also(input::readFully)
      assertEquals(listOf<Byte>(0, 0x5B, 0, 0, 0, 0, 0, 0), reply.toList())
      assertEquals(-1, input.read())
    }

    assertEquals(0, server.requestCount)
  }

  @Test fun isLoopbackParsesLiteralsWithoutDns() {
    for (host in listOf("localhost", "LOCALHOST.", "app.localhost.", "127.0.0.1", "127.1.2.3", "::1", "[::1]", "::ffff:127.0.0.1", "::ffff:127.1.2.3", "::ffff:7f00:1")) {
      assertTrue("expected loopback: $host", isLoopback(host))
    }
    for (host in listOf("999.999.999.999", "internal.corp:foo", "128.0.0.1", "127.0.0.01", "localhost.example", "::2", "::ffff:192.168.1.1", ":::1", "[::1")) {
      assertFalse("expected non-loopback: $host", isLoopback(host))
    }
    for (host in listOf("0.0.0.0", "0.1.2.3", "::", "[::]", "::ffff:0.0.0.0")) {
      assertTrue("expected unspecified: $host", isUnspecified(host))
    }
  }

  @Test fun unspecifiedAddressRefusedWithoutTunnel() {
    proxy.route = TunnelRoute("browser_test", server.url("/api/sessions/browser_test/ports/").toString(), "token", allHosts = true)
    Socket("127.0.0.1", proxy.start()).use { page ->
      val input = DataInputStream(page.getInputStream())
      page.getOutputStream().write(byteArrayOf(5, 1, 0))
      assertEquals(listOf<Byte>(5, 0), ByteArray(2).also(input::readFully).toList())
      page.getOutputStream().write(byteArrayOf(5, 1, 0, 1, 0, 0, 0, 0, 0, 80))
      val reply = ByteArray(10).also(input::readFully)
      assertEquals(listOf<Byte>(5, 2, 0, 1, 0, 0, 0, 0, 0, 0), reply.toList())
      assertEquals(-1, input.read())
    }
    assertEquals(0, server.requestCount)
  }
}
