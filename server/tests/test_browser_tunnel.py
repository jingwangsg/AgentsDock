import asyncio
import unittest
from unittest.mock import AsyncMock, patch

from fastapi.testclient import TestClient

import agent_server
from tests.test_port_tunnel import DuplexWebSocket, RecordingWebSocket, authenticated_protocols


class BrowserTunnelTests(unittest.IsolatedAsyncioTestCase):
    async def test_browser_tab_reaches_server_loopback_without_a_chat(self) -> None:
        async def echo(reader, writer):
            try:
                writer.write(await reader.read(1024))
                await writer.drain()
            finally:
                writer.close()
                await writer.wait_closed()

        server = await asyncio.start_server(echo, "127.0.0.1", 0)
        self.addAsyncCleanup(server.wait_closed)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]
        socket = DuplexWebSocket(b"browser API and WebSocket bytes")
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()):
            await asyncio.wait_for(agent_server.session_port_tunnel("browser_test", str(port), socket), 5)
        self.assertEqual(b"".join(socket.inbound), socket.outbound)

    async def test_unknown_or_terminal_surface_cannot_open_browser_tunnels(self) -> None:
        for surfaces in ({}, {"browser_test": {"kind": "terminal"}}):
            socket = RecordingWebSocket(authenticated_protocols())
            with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
                 patch.object(agent_server, "SURFACES", surfaces), \
                 patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()):
                await agent_server.session_port_tunnel("browser_test", "8265", socket)
            self.assertEqual(socket.calls[-1][1], 4404)

    async def test_browser_tunnel_still_requires_server_authentication(self) -> None:
        socket = RecordingWebSocket(authenticated_protocols("wrong-token"))
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}):
            await agent_server.session_port_tunnel("browser_test", "8265", socket)
        self.assertEqual(socket.calls[-1][1], 4401)

    async def test_standard_browser_ports_are_admitted_but_zero_is_rejected(self) -> None:
        for port, code in (("80", 4502), ("443", 4502), ("0", 4400)):
            with self.subTest(port=port):
                socket = RecordingWebSocket(authenticated_protocols())
                connection = AsyncMock(side_effect=ConnectionRefusedError("test service is absent"))
                with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
                     patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
                     patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
                     patch.object(agent_server.asyncio, "open_connection", connection):
                    await agent_server.session_port_tunnel("browser_test", port, socket)
                self.assertEqual(socket.calls[-1][1], code)
                self.assertEqual(connection.await_count, 0 if port == "0" else 1)

    async def test_browser_tab_names_a_host_for_the_server_to_resolve_and_dial(self) -> None:
        import socket as stdlib_socket

        hosts = (
            ("intranet.example.", "intranet.example", "10.20.30.40"),  # trailing dot dropped & resolved IP dialed
            ("my_host.corp", "my_host.corp", "10.20.30.41"),  # Chromium accepts underscores in names
            ("[fd00::2]", None, "fd00::2"),  # bracketed IPv6 literal dialed directly
            ("192.0.2.7", None, "192.0.2.7"),  # IPv4 literal dialed directly
        )
        loop = asyncio.get_running_loop()
        for named, expected_lookup, dialed in hosts:
            with self.subTest(host=named):
                socket = RecordingWebSocket(authenticated_protocols())
                connection = AsyncMock(side_effect=ConnectionRefusedError("test host refuses"))
                fake_getaddrinfo = AsyncMock(
                    return_value=[
                        (
                            stdlib_socket.AF_INET,
                            stdlib_socket.SOCK_STREAM,
                            stdlib_socket.IPPROTO_TCP,
                            "",
                            (dialed, 80),
                        )
                    ]
                )
                with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
                     patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
                     patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
                     patch.object(loop, "getaddrinfo", fake_getaddrinfo), \
                     patch.object(agent_server.asyncio, "open_connection", connection):
                    await agent_server.session_port_tunnel("browser_test", "80", socket, host=named)
                if expected_lookup is not None:
                    self.assertEqual(fake_getaddrinfo.await_args.args[:2], (expected_lookup, 80))
                else:
                    fake_getaddrinfo.assert_not_awaited()
                self.assertEqual(connection.await_args.kwargs, {"host": dialed, "port": 80})
                self.assertEqual(socket.calls[-1][1], 4502)

    async def test_browser_tunnel_blocks_metadata_link_local_unspecified_zone_and_noncanonical_hosts(self) -> None:
        connection = AsyncMock()
        blocked_hosts = (
            "169.254.169.254",
            "169.254.169.254.",
            "[::ffff:169.254.169.254]",
            "[::ffff:a9fe:a9fe]",
            "[fe80::1]",
            "[fe80::1%en0]",
            "[fd00:ec2::254]",
            "0.0.0.0",
            "[::]",
            "224.0.0.1",
            "2852039166",
            "0xa9fea9fe",
            "0177.0.0.1",
            "127.1",
            "metadata.google.internal",
            "sub.metadata.goog",
            "instance-data",
        )
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
             patch.object(agent_server.asyncio, "open_connection", connection):
            for host in blocked_hosts:
                with self.subTest(host=host):
                    socket = RecordingWebSocket(authenticated_protocols())
                    await agent_server.session_port_tunnel("browser_test", "80", socket, host=host)
                    self.assertEqual(socket.calls[-1][1], 4400)
        connection.assert_not_awaited()

    async def test_browser_tunnel_blocks_dns_resolving_to_metadata_or_link_local(self) -> None:
        import socket as stdlib_socket

        loop = asyncio.get_running_loop()
        connection = AsyncMock()
        for resolved in (
            [(stdlib_socket.AF_INET, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("169.254.169.254", 80))],
            [
                (stdlib_socket.AF_INET, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("10.0.0.5", 80)),
                (stdlib_socket.AF_INET, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("169.254.169.254", 80)),
            ],
            [(stdlib_socket.AF_INET6, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("fd00:ec2::254", 80, 0, 0))],
            [(stdlib_socket.AF_INET6, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("fe80::1%en0", 80, 0, 1))],
            [(stdlib_socket.AF_INET, stdlib_socket.SOCK_STREAM, stdlib_socket.IPPROTO_TCP, "", ("0.0.0.0", 80))],
        ):
            with self.subTest(resolved=resolved):
                socket = RecordingWebSocket(authenticated_protocols())
                with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
                     patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
                     patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
                     patch.object(loop, "getaddrinfo", AsyncMock(return_value=resolved)), \
                     patch.object(agent_server.asyncio, "open_connection", connection):
                    await agent_server.session_port_tunnel("browser_test", "80", socket, host="rebind.example")
                self.assertEqual(socket.calls[-1][1], 4400)
        connection.assert_not_awaited()

    async def test_port_tunnel_registry_shutdown_admission_fence_and_drain_backpressure(self) -> None:
        registry = agent_server.PortTunnelRegistry()
        await registry.close_all(close_admission=True)
        socket = RecordingWebSocket(authenticated_protocols())
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.object(agent_server, "PORT_TUNNELS", registry):
            await agent_server.session_port_tunnel("browser_test", "80", socket)
        self.assertEqual(socket.calls[-1][1], 1012)
        await registry.reopen_admission()
        limit = await registry.reserve("browser_test", socket)
        self.assertIsNone(limit)
        await registry.release("browser_test", socket)

        # Verify downstream drain hook is awaited by bridge_port_tunnel when flow_control=False.
        drain_gate = asyncio.Event()
        drain_called = asyncio.Event()

        async def wait_drain() -> None:
            drain_called.set()
            await drain_gate.wait()

        class BackpressureWebSocket(DuplexWebSocket):
            def __init__(self) -> None:
                super().__init__(b"")
                self.scope["agentsdock.ws_wait_for_drain"] = wait_drain

        async def producer(reader, writer):
            try:
                writer.write(b"x" * 1024)
                await writer.drain()
                writer.write(b"y" * 1024)
                await writer.drain()
            finally:
                writer.close()
                await writer.wait_closed()

        server = await asyncio.start_server(producer, "127.0.0.1", 0)
        self.addAsyncCleanup(server.wait_closed)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]
        bp_socket = BackpressureWebSocket()
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        bridge_task = asyncio.create_task(
            agent_server.bridge_port_tunnel(bp_socket, reader, writer, flow_control=False)
        )
        await asyncio.wait_for(drain_called.wait(), timeout=2)
        self.assertFalse(bridge_task.done())
        drain_gate.set()
        await asyncio.wait_for(bridge_task, timeout=2)
        writer.close()
        await writer.wait_closed()
        self.assertEqual(b"".join(bp_socket.inbound), b"x" * 1024 + b"y" * 1024)

    async def test_only_a_browser_tab_names_a_host_and_only_a_well_formed_one(self) -> None:
        connection = AsyncMock()
        cases = (
            ("browser_test", "bad host"),  # space
            ("browser_test", "-x.example"),  # label starts with a hyphen
            ("browser_test", "a" * 254),  # longer than a DNS name
            ("browser_test", "http://x"),  # a URL, not a host
            ("browser_test", ""),  # ?host= with no value
            ("chat", "intranet.example"),  # a chat never names a host
        )
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.dict(agent_server.STORE.sessions, {"chat": {"id": "chat"}}), \
             patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
             patch.object(agent_server.asyncio, "open_connection", connection):
            for session_id, host in cases:
                with self.subTest(session=session_id, host=host):
                    socket = RecordingWebSocket(authenticated_protocols())
                    await agent_server.session_port_tunnel(session_id, "8265", socket, host=host)
                    self.assertEqual(socket.calls[-1][1], 4400)
        connection.assert_not_awaited()

    def test_the_route_binds_host_from_the_query_string(self) -> None:
        connection = AsyncMock(side_effect=ConnectionRefusedError("test host refuses"))
        with patch.object(agent_server, "AGENT_TOKEN", "server-token"), \
             patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.object(agent_server, "PORT_TUNNELS", agent_server.PortTunnelRegistry()), \
             patch.object(agent_server.asyncio, "open_connection", connection), \
             TestClient(agent_server.app).websocket_connect(
                 "/api/sessions/browser_test/ports/443/tunnel/ws?host=%5Bfd00%3A%3A2%5D",
                 subprotocols=list(authenticated_protocols()),
             ) as socket:
            closed = socket.receive()
        self.assertEqual((closed["type"], closed["code"]), ("websocket.close", 4502))
        self.assertEqual(connection.await_args.kwargs, {"host": "fd00::2", "port": 443})

    async def test_deleting_a_browser_retires_its_connections(self) -> None:
        registry = agent_server.PortTunnelRegistry()
        socket = RecordingWebSocket(authenticated_protocols())
        await registry.reserve("browser_test", socket)
        with patch.object(agent_server, "SURFACES", {"browser_test": {"kind": "browser"}}), \
             patch.object(agent_server, "PORT_TUNNELS", registry), \
             patch.object(agent_server, "save_surfaces"):
            await agent_server.delete_surface("browser_test")
        self.assertEqual(socket.calls[-1][1], 4404)
        self.assertEqual((await registry.snapshot())["active_connections"], 0)

    async def test_delete_surface_retires_tunnels_and_persists_across_cancellation(self) -> None:
        events: list[str] = []
        started = asyncio.Event()
        release = asyncio.Event()

        async def slow_retire(surface_id: str, **_kwargs) -> int:
            events.append(f"retire-start:{surface_id}")
            started.set()
            await release.wait()
            events.append(f"retire-done:{surface_id}")
            return 1

        surfaces = {"browser_cancel": {"kind": "browser"}}
        with patch.object(agent_server, "SURFACES", surfaces), \
             patch.object(agent_server, "save_surfaces", side_effect=lambda: events.append("save")), \
             patch.object(agent_server, "retire_session_port_tunnels", side_effect=slow_retire):
            task = asyncio.create_task(agent_server.delete_surface("browser_cancel"))
            await asyncio.wait_for(started.wait(), timeout=2)
            self.assertNotIn("browser_cancel", surfaces)
            task.cancel()
            await asyncio.sleep(0.02)
            release.set()
            with self.assertRaises(asyncio.CancelledError):
                await task
        self.assertEqual(events, ["retire-start:browser_cancel", "retire-done:browser_cancel", "save"])

    async def test_remote_proxy_route_requires_configured_and_matching_agent_token(self) -> None:
        proxy_route = next(
            route
            for route in agent_server.app.routes
            if getattr(route, "path", None) == "/api/remote/{remote_id}/{path:path}"
            and "GET" in (getattr(route, "methods", None) or set())
        )
        with patch.dict(agent_server.REMOTE_SERVERS.servers, {}, clear=True):
            # Missing hub token must reject even when a caller bypasses middleware.
            with patch.object(agent_server, "AGENT_TOKEN", ""):
                request = agent_server.Request({
                    "type": "http",
                    "method": "GET",
                    "path": "/api/remote/abcdef123456/api/health",
                    "query_string": b"",
                    "headers": [],
                })
                unconfigured = await proxy_route.endpoint(request, "abcdef123456", "api/health")
                self.assertEqual(unconfigured.status_code, 401)

            # Configured hub token must reject requests without a matching credential,
            # and admit requests with a matching credential past the auth gate (404 for unknown remote).
            with patch.object(agent_server, "AGENT_TOKEN", "hub-secret"):
                unauthorized_request = agent_server.Request({
                    "type": "http",
                    "method": "GET",
                    "path": "/api/remote/abcdef123456/api/health",
                    "query_string": b"",
                    "headers": [(b"authorization", b"Bearer wrong-secret")],
                })
                wrong_token = await proxy_route.endpoint(unauthorized_request, "abcdef123456", "api/health")
                self.assertEqual(wrong_token.status_code, 401)

                authorized_request = agent_server.Request({
                    "type": "http",
                    "method": "GET",
                    "path": "/api/remote/abcdef123456/api/health",
                    "query_string": b"",
                    "headers": [(b"authorization", b"Bearer hub-secret")],
                })
                admitted = await proxy_route.endpoint(authorized_request, "abcdef123456", "api/health")
                self.assertEqual(admitted.status_code, 404)
