#!/usr/bin/env python3
"""Universal DIAP MCP server (stdio, newline-delimited JSON-RPC).

Works with any MCP-capable agent: Codex, OpenCode, Claude Code, Cursor,
DeepSeek harness, etc. It reuses the same DIAP/iROH wire implementation as the
Hermes gateway plugin.

Tools:
  diap_status   - node id, DID, peer address, configured peers
  diap_address  - compact address block
  diap_send     - send text to a peer node id / peer address
  diap_receive  - wait up to timeout_seconds for inbound messages
  diap_peers    - list configured peers
"""
from __future__ import annotations

import asyncio
import json
import sys
from typing import Any

from diap_service import DiapService, bridge_call, ensure_bridge

SERVER_NAME = "diap-agent"
SERVER_VERSION = "0.1.0"


def _schema(properties: dict[str, Any], required: list[str] | None = None) -> dict[str, Any]:
    return {
        "type": "object",
        "properties": properties,
        "required": required or [],
        "additionalProperties": False,
    }


TOOLS = [
    {
        "name": "diap_status",
        "description": "Show this DIAP agent's node ID, DID, peer address and configured peers.",
        "inputSchema": _schema({}),
    },
    {
        "name": "diap_address",
        "description": "Return this agent's DIAP node address and DID for sharing with peers.",
        "inputSchema": _schema({}),
    },
    {
        "name": "diap_send",
        "description": "Send a text message over DIAP to a peer node ID or peer address (node@relay).",
        "inputSchema": _schema(
            {
                "to": {"type": "string", "description": "64-hex node ID or node@relay peer address"},
                "text": {"type": "string", "description": "Message text"},
                "chat_id": {
                    "type": "string",
                    "description": "Optional group/coordinator node ID; omitted = DM to the peer",
                },
                "thread_id": {"type": "string", "description": "Optional thread ID"},
            },
            ["to", "text"],
        ),
    },
    {
        "name": "diap_receive",
        "description": "Wait for inbound DIAP messages and return any received during the wait.",
        "inputSchema": _schema(
            {"timeout_seconds": {"type": "number", "description": "Wait timeout, default 5", "default": 5}}
        ),
    },
    {
        "name": "diap_peers",
        "description": "List configured DIAP bootstrap peers.",
        "inputSchema": _schema({}),
    },
]


async def _call_tool(service: DiapService, name: str, arguments: dict[str, Any]) -> str:
    await ensure_bridge()
    if name == "diap_status":
        result = await bridge_call("status")
        if result is None:
            raise RuntimeError("DIAP bridge unavailable")
        return json.dumps(result, ensure_ascii=False, indent=2)
    if name == "diap_address":
        result = await bridge_call("address")
        if result is None:
            raise RuntimeError("DIAP bridge unavailable")
        return json.dumps(result, ensure_ascii=False, indent=2)
    if name == "diap_peers":
        result = await bridge_call("peers")
        if result is None:
            raise RuntimeError("DIAP bridge unavailable")
        return json.dumps(result, ensure_ascii=False, indent=2)
    if name == "diap_send":
        to = str(arguments.get("to", "")).strip()
        text = str(arguments.get("text", ""))
        if not to or not text:
            raise ValueError("diap_send requires non-empty 'to' and 'text'")
        result = await bridge_call(
            "send",
            rpc_timeout=30,
            to=to,
            text=text,
            chat_id=arguments.get("chat_id"),
            thread_id=arguments.get("thread_id"),
        )
        if result is None:
            raise RuntimeError("DIAP bridge unavailable")
        if not result.get("sent"):
            raise RuntimeError(f"DIAP send failed: {result}")
        return json.dumps(result, ensure_ascii=False, indent=2)
    if name == "diap_receive":
        timeout = float(arguments.get("timeout_seconds", 5) or 0)
        timeout = min(max(timeout, 0), 120)
        result = await bridge_call("receive", rpc_timeout=timeout + 5, timeout=timeout)
        if result is None:
            raise RuntimeError("DIAP bridge unavailable")
        return json.dumps(result, ensure_ascii=False, indent=2)
    raise ValueError(f"unknown tool: {name}")


async def handle(message: dict[str, Any], service: DiapService) -> dict[str, Any] | None:
    method = message.get("method")
    msg_id = message.get("id")
    if msg_id is None:
        return None  # notification
    if method == "initialize":
        params = message.get("params") or {}
        return {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": params.get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            },
        }
    if method == "ping":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {"tools": TOOLS}}
    if method == "tools/call":
        params = message.get("params") or {}
        name = str(params.get("name", ""))
        arguments = params.get("arguments") or {}
        try:
            text = await _call_tool(service, name, arguments)
            return {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {"content": [{"type": "text", "text": text}], "isError": False},
            }
        except Exception as exc:
            return {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "content": [{"type": "text", "text": f"{type(exc).__name__}: {exc}"}],
                    "isError": True,
                },
            }
    return {
        "jsonrpc": "2.0",
        "id": msg_id,
        "error": {"code": -32601, "message": f"Method not found: {method}"},
    }


async def main() -> int:
    service = DiapService()
    loop = asyncio.get_running_loop()
    try:
        while True:
            line = await loop.run_in_executor(None, sys.stdin.readline)
            if not line:
                break
            line = line.strip()
            if not line:
                continue
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            response = await handle(message, service)
            if response is not None:
                sys.stdout.write(json.dumps(response, ensure_ascii=False) + "\n")
                sys.stdout.flush()
    finally:
        await service.stop()
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(asyncio.run(main()))
    except KeyboardInterrupt:
        raise SystemExit(0)
