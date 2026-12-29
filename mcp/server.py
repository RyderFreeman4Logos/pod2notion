"""Stateless, single-worker Streamable HTTP gateway for pod2notion."""

import hashlib
import hmac
import json
import os
import re
import subprocess
import time
from collections import deque
from typing import Annotated

from mcp.server.mcpserver import MCPServer
from mcp.server.mcpserver.exceptions import ToolError
from mcp.server.transport_security import TransportSecuritySettings
from mcp.types import ToolAnnotations
from pydantic import Field
from starlette.datastructures import Headers
from starlette.responses import Response
from starlette.types import Receive, Scope, Send

_host = os.environ["POD2NOTION_MCP_HOST"]
_digest = os.environ["POD2NOTION_MCP_SHA256"]
if not re.fullmatch(r"[a-z0-9][a-z0-9.-]*", _host) or not re.fullmatch(
    r"[a-f0-9]{64}", _digest
):
    raise ValueError("Invalid MCP hostname or key digest")

_server = MCPServer("pod2notion", log_level="CRITICAL")
_recent: deque[float] = deque()
_READ = ToolAnnotations(readOnlyHint=True, destructiveHint=False)
_Url = Annotated[str, Field(min_length=1, max_length=2048)]
_JobId = Annotated[str, Field(pattern=r"^[a-f0-9]{64}$")]
_batch = Field(min_length=1, max_length=16)


def _cli(action: str, items: list[str] | None = None) -> dict[str, object]:
    try:
        proc = subprocess.run(
            ["pod2notion", "telegram", "mcp", action],
            input=json.dumps(items).encode() if items is not None else b"",
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=60,
            check=True,
        )
        result = json.loads(proc.stdout)
    except (OSError, ValueError, subprocess.SubprocessError):
        result = None
    if not isinstance(result, dict) or not isinstance(result.get("error", ""), str):
        raise ToolError("pod2notion unavailable")
    if "error" in result:
        raise ToolError(result["error"])
    return result


@_server.tool(annotations=ToolAnnotations(destructiveHint=False, openWorldHint=True))
def submit_episodes(urls: Annotated[list[_Url], _batch]) -> dict[str, object]:
    """Submit 1 to 16 public, finished episodes in order. This can spend transcription credits and deliver to a fixed Telegram group with automatic publication. Submit only links the user authorizes to share publicly. Repeated URLs return the existing job. Poll get_episodes for progress."""
    return _cli("submit", urls)


@_server.tool(annotations=_READ)
def get_episodes(job_ids: Annotated[list[_JobId], _batch]) -> dict[str, object]:
    """Check the status of 1 to 16 submitted episodes by job ID."""
    return _cli("status", job_ids)


@_server.tool(annotations=_READ)
def get_credits() -> dict[str, object]:
    """Read today's shared processing credit in seconds. Waiting episodes resume when credit is available."""
    return _cli("credits")


_mcp = _server.streamable_http_app(
    stateless_http=True,
    json_response=True,
    max_request_body_size=128 * 1024,
    transport_security=TransportSecuritySettings(
        allowed_hosts=[_host], allowed_origins=[]
    ),
)


def _authorized(headers: Headers) -> bool:
    values = headers.getlist("authorization")
    if len(values) != 1 or not re.fullmatch(
        r"(?i:Bearer) [A-Za-z0-9_-]{43,128}", values[0]
    ):
        return False
    return hmac.compare_digest(
        hashlib.sha256(values[0][7:].encode()).hexdigest(), _digest
    )


async def app(scope: Scope, receive: Receive, send: Send) -> None:
    if scope["type"] == "lifespan":
        return await _mcp(scope, receive, send)
    if scope["type"] != "http":
        return await send({"type": "websocket.close"})

    headers = Headers(scope=scope)
    if headers.getlist("host") != [_host] or "origin" in headers:
        response = Response(status_code=403)
    elif scope["path"] != "/mcp" or scope["query_string"]:
        response = Response(status_code=404)
    elif scope["method"] != "POST":
        response = Response(status_code=405, headers={"Allow": "POST"})
    elif not _authorized(headers):
        response = Response(status_code=401, headers={"WWW-Authenticate": "Bearer"})
    else:
        now = time.monotonic()
        while _recent and _recent[0] <= now - 60:
            _recent.popleft()
        if len(_recent) < 90:
            _recent.append(now)
            return await _mcp(scope, receive, send)
        response = Response(status_code=429, headers={"Retry-After": "60"})
    await response(scope, receive, send)
