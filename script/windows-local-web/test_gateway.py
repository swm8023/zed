import asyncio
from pathlib import Path
import tempfile
import unittest

from gateway import SECURITY_HEADERS, SESSION_COOKIE, app_for


class GatewayTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        web = root / "web"
        web.mkdir()
        (web / "index.html").write_text(
            Path(__file__).with_name("index.html").read_text(encoding="utf-8"), encoding="utf-8"
        )
        self.bundle_version = "a" * 64
        (web / "bundle.version").write_text(self.bundle_version, encoding="ascii")
        grammars = web / "grammars"
        grammars.mkdir()
        (grammars / "cpp.wasm").write_bytes(b"grammar")
        (grammars / "cpp.wasm.br").write_bytes(b"compressed grammar")
        config = web / ".." / "config"
        config.mkdir()
        (config / "settings.json").write_text('{"theme":"Example"}', encoding="utf-8")
        self.app = app_for(
            "workspace.test", web, root, root / "remote-server.exe", root / "state",
            "test-token", "test-session", global_config=config,
        )

    async def request(self, host, path="/", headers=()):
        messages = []
        request_sent = False
        response_completed = asyncio.Event()

        async def receive():
            nonlocal request_sent
            if not request_sent:
                request_sent = True
                return {"type": "http.request", "body": b"", "more_body": False}
            await response_completed.wait()
            return {"type": "http.disconnect"}

        async def send(message):
            messages.append(message)
            if message["type"] == "http.response.body" and not message.get("more_body", False):
                response_completed.set()

        scope = {
            "type": "http",
            "asgi": {"version": "3.0", "spec_version": "2.4"},
            "http_version": "1.1",
            "method": "GET",
            "scheme": "http",
            "path": path,
            "root_path": "",
            "query_string": b"",
            "headers": [(b"host", host.encode("ascii")), *headers],
        }
        await asyncio.wait_for(self.app(scope, receive, send), timeout=5)
        response = next(message for message in messages if message["type"] == "http.response.start")
        response["body"] = b"".join(
            message.get("body", b"") for message in messages if message["type"] == "http.response.body"
        )
        return response

    async def test_expected_host_keeps_security_headers(self):
        response = await self.request("workspace.test")
        self.assertEqual(response["status"], 303)
        headers = dict(response["headers"])
        self.assertEqual(headers[b"location"], b"/workspace")
        for name, value in SECURITY_HEADERS.items():
            self.assertEqual(headers[name.lower().encode("ascii")], value.encode("ascii"))

    async def test_unexpected_host_is_rejected(self):
        response = await self.request("other.test")
        self.assertEqual(response["status"], 400)

    async def test_workspace_loads_grammars_from_the_versioned_bundle(self):
        cookie = (b"cookie", f"{SESSION_COOKIE}=test-session".encode("ascii"))
        bundle_url = f"/web/{self.bundle_version}/"
        response = await self.request("workspace.test", "/workspace", (cookie,))
        self.assertIn(f'new URL("{bundle_url}", location.href)'.encode(), response["body"])

        response = await self.request(
            "workspace.test", bundle_url + "grammars/cpp.wasm", ((b"accept-encoding", b"br"),)
        )
        self.assertEqual(response["status"], 200)
        headers = dict(response["headers"])
        self.assertEqual(headers[b"content-type"], b"application/wasm")
        self.assertEqual(headers[b"content-encoding"], b"br")
        self.assertIn(b"immutable", headers[b"cache-control"])
        self.assertEqual(response["body"], b"compressed grammar")

    async def test_startup_reads_configuration_through_a_noncanonical_path(self):
        cookie = (b"cookie", f"{SESSION_COOKIE}=test-session".encode("ascii"))
        async with self.app.router.lifespan_context(self.app):
            response = await self.request("workspace.test", "/global-config", (cookie,))
        self.assertEqual(response["status"], 200)
        self.assertEqual(dict(response["headers"])[b"content-type"], b"application/json")
