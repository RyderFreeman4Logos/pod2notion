"""Run with TMPDIR=~/tmp python -B -m unittest discover -s mcp. No network or real CLI."""

import hashlib
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from starlette.testclient import TestClient

_KEY = "x" * 43
_HOST = "pod.example"
_AUTH = {"Authorization": f"Bearer {_KEY}"}

with patch.dict(
    os.environ,
    POD2NOTION_MCP_HOST=_HOST,
    POD2NOTION_MCP_SHA256=hashlib.sha256(_KEY.encode()).hexdigest(),
):
    import server


class GatewayTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = cls.enterClassContext(tempfile.TemporaryDirectory())
        cli = Path(tmp) / "pod2notion"
        cli.write_text(
            f"#!{sys.executable}\n"
            """
import json, sys
assert sys.argv[1:3] == ["telegram", "mcp"] and len(sys.argv) == 4
action = sys.argv[3]
raw = sys.stdin.read()
if action == "credits":
    assert not raw
    print('{"error":"credits unavailable"}')
else:
    values = json.loads(raw)
    if values == ["failed"]:
        print("private stderr", file=sys.stderr)
        sys.exit("private failure")
    if values == ["invalid"]:
        print("private stdout")
    else:
        print(json.dumps({"action": action, "items": values}))
"""
        )
        cli.chmod(0o700)
        cls.enterClassContext(patch.dict(os.environ, PATH=tmp))
        cls.client = cls.enterClassContext(
            TestClient(
                server.app,
                base_url=f"https://{_HOST}",
                headers={"Accept": "application/json, text/event-stream"},
            )
        )

    def setUp(self):
        server._recent.clear()

    def rpc(self, method, **params):
        response = self.client.post(
            "/mcp",
            headers=_AUTH,
            json={"jsonrpc": "2.0", "id": 1, "method": method, "params": params},
        )
        self.assertEqual(response.status_code, 200, response.text)
        return response.json()["result"]

    def call(self, name, **arguments):
        return self.rpc("tools/call", name=name, arguments=arguments)

    def test_http_boundary(self):
        post = self.client.post
        denied = post("/mcp")
        self.assertEqual(denied.status_code, 401)
        self.assertEqual(denied.headers["WWW-Authenticate"], "Bearer")
        for key, value, code in [
            ("Authorization", "Bearer " + "y" * 43, 401),
            ("Host", "other.example", 403),
            ("Origin", "null", 403),
        ]:
            self.assertEqual(
                post("/mcp", headers={**_AUTH, key: value}).status_code, code
            )
        self.assertEqual(post("/mcp", headers=list(_AUTH.items()) * 2).status_code, 401)
        for path in ("/", "/mcp/", "/mcp?a=1"):
            self.assertEqual(post(path, headers=_AUTH).status_code, 404)
        self.assertEqual(self.client.get("/mcp", headers=_AUTH).status_code, 405)
        big = post("/mcp", headers=_AUTH, content=b"x" * (128 * 1024 + 1))
        self.assertEqual(big.status_code, 413)

    def test_rate_limit(self):
        for _ in range(90):
            self.assertNotEqual(
                self.client.post("/mcp", headers=_AUTH).status_code, 429
            )
        self.assertEqual(self.client.post("/mcp", headers=_AUTH).status_code, 429)

    def test_telegram_cli(self):
        handshake = self.rpc(
            "initialize",
            protocolVersion="2025-11-25",
            capabilities={},
            clientInfo={"name": "test", "version": "1"},
        )
        self.assertEqual(handshake["serverInfo"]["name"], "pod2notion")
        tools = self.rpc("tools/list")["tools"]
        self.assertEqual(
            {t["name"] for t in tools},
            {"submit_episodes", "get_episodes", "get_credits"},
        )
        urls = ["https://example.org/show?a=1&b=2", "https://example.org/雪"]
        ids = ["a9" * 32] * 16
        self.assertEqual(
            self.call("submit_episodes", urls=urls)["structuredContent"],
            {"action": "submit", "items": urls},
        )
        self.assertEqual(
            self.call("get_episodes", job_ids=ids)["structuredContent"],
            {"action": "status", "items": ids},
        )
        error = self.call("get_credits")
        self.assertTrue(error["isError"])
        self.assertIn("credits unavailable", error["content"][0]["text"])

    def test_input_bounds(self):
        for urls in ([], ["x"] * 17, [""], ["x" * 2049], [123]):
            self.assertTrue(self.call("submit_episodes", urls=urls)["isError"])
        for ids in ([], ["a" * 64] * 17, ["a" * 63], ["A" * 64], ["g" * 64]):
            self.assertTrue(self.call("get_episodes", job_ids=ids)["isError"])

    def test_private_errors(self):
        for mode in ("failed", "invalid"):
            error = self.call("submit_episodes", urls=[mode])
            self.assertTrue(error["isError"])
            self.assertIn("pod2notion unavailable", str(error))
            self.assertNotIn("private", str(error))
