"""Shared DIAP service used by the MCP server and CLI.

This module reuses the exact DIAP core from ../hermes-diap (identity, protocol,
transport) so there is one wire implementation for every agent adapter.
"""
from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
import time
import types
from dataclasses import dataclass
from pathlib import Path
from typing import Any


def _load_core():
    here = Path(__file__).resolve().parent
    candidates = [
        here / "hermes-diap",
        here / "hermes_diap",
        here.parent / "hermes-diap",
    ]
    for candidate in candidates:
        if (candidate / "transport.py").exists():
            if "hermes_diap" not in sys.modules:
                pkg = types.ModuleType("hermes_diap")
                pkg.__path__ = [str(candidate)]
                sys.modules["hermes_diap"] = pkg
            from hermes_diap import identity, protocol, transport  # type: ignore
            return identity, protocol, transport
    raise RuntimeError(
        "DIAP core not found next to diap_service.py; install with integrations/diap-agent/install.sh"
    )


identity_mod, protocol, transport_mod = _load_core()


@dataclass
class DiapConfig:
    identity_file: str
    peers: tuple[str, ...]
    topic: str | None
    transport: str
    relay: str

    @classmethod
    def from_env(cls) -> "DiapConfig":
        identity_file = os.environ.get("DIAP_IDENTITY_FILE") or str(
            Path.home() / ".hermes" / "diap_identity.json"
        )
        peers = protocol.split_peers(os.environ.get("DIAP_PEERS"))
        return cls(
            identity_file=identity_file,
            peers=peers,
            topic=os.environ.get("DIAP_TOPIC") or None,
            transport=(os.environ.get("DIAP_TRANSPORT") or "auto").lower(),
            relay=os.environ.get("DIAP_RELAY") or "https://euw1-1.relay.iroh.network.",
        )


def bridge_socket_path() -> str:
    explicit = os.environ.get("DIAP_BRIDGE_SOCKET")
    if explicit:
        return explicit
    home = os.environ.get("DIAP_HOME") or str(Path.home() / ".diap-agent")
    return str(Path(home) / "bridge.sock")


async def bridge_call(command: str, rpc_timeout: float = 30.0, **kwargs: Any) -> dict[str, Any] | None:
    """Call the local bridge daemon; return None when no bridge is running."""
    path = bridge_socket_path()
    if not os.path.exists(path):
        return None
    try:
        reader, writer = await asyncio.open_unix_connection(path)
        writer.write((json.dumps({"cmd": command, **kwargs}, ensure_ascii=False) + "\n").encode("utf-8"))
        await writer.drain()
        line = await asyncio.wait_for(reader.readline(), timeout=rpc_timeout)
        writer.close()
        try:
            await writer.wait_closed()
        except Exception:
            pass
        if not line:
            return None
        payload = json.loads(line.decode("utf-8"))
        if not payload.get("ok"):
            raise RuntimeError(str(payload.get("error") or "bridge error"))
        return payload.get("result") or {}
    except Exception:
        return None


async def ensure_bridge(timeout: float = 15.0) -> str | None:
    """Start the bridge daemon if needed and return its socket path."""
    path = bridge_socket_path()
    if os.path.exists(path):
        return path
    script = Path(__file__).with_name("diap_bridge.py")
    try:
        subprocess.Popen(
            [sys.executable, str(script)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
            env=os.environ.copy(),
        )
    except Exception:
        return None
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if os.path.exists(path):
            return path
        await asyncio.sleep(0.2)
    return None


def warmup_seconds() -> float:
    try:
        value = float(os.environ.get("DIAP_WARMUP_SECONDS", "4"))
    except ValueError:
        value = 4.0
    return max(0.0, value)


class DiapService:
    """One long-lived iroh gossip node with a small inbox queue."""

    def __init__(self, config: DiapConfig | None = None) -> None:
        self.config = config or DiapConfig.from_env()
        self.identity = None
        self.transport = None
        self.inbox: list[dict[str, Any]] = []
        self._event = asyncio.Event()
        self._started = False
        self._started_at = 0.0
        self._seen_message_ids: set[str] = set()

    async def start(self) -> None:
        if self._started:
            return
        self.identity = identity_mod.load_identity(self.config.identity_file)
        secret = self.identity.private_key if self.identity and self.identity.private_key else None
        self.transport = transport_mod.create_transport(
            self.config.transport,
            topic=self.config.topic,
            secret_key=secret,
        )
        self.transport.add_handler(protocol.HERMES_MESSAGE_TYPE, self._on_message)
        await self.transport.start()
        for peer in self.config.peers:
            try:
                await self.transport.connect_peer(peer)
            except Exception:
                pass
        self._started = True
        self._started_at = time.monotonic()

    def _on_message(self, envelope: Any) -> None:
        if not self.transport or envelope.from_node == self.transport.node_id:
            return
        try:
            message = protocol.decode_chat_message(
                envelope.payload, fallback_message_id=protocol.new_message_id()
            )
        except ValueError:
            return
        if message is None:
            return
        if message.message_id in self._seen_message_ids:
            return
        if len(self._seen_message_ids) > 1000:
            self._seen_message_ids.clear()
        self._seen_message_ids.add(message.message_id)
        self.inbox.append(
            {
                "from": envelope.from_node,
                "text": message.text,
                "message_id": message.message_id,
                "thread_id": message.thread_id,
                "reply_to": message.reply_to,
                "chat_id": message.chat_id,
                "chat_type": message.chat_type,
                "from_did": message.from_did,
            }
        )
        self._event.set()

    def node_id(self) -> str:
        return self.transport.node_id if self.transport else ""

    def address(self) -> str:
        return self.transport.peer_addr if self.transport else ""

    def did(self) -> str | None:
        return self.identity.did if self.identity else None

    def resolve_peer(self, to: str) -> str:
        target = protocol.parse_peer_address(to)
        for configured in self.config.peers:
            try:
                candidate = protocol.parse_peer_address(configured)
            except ValueError:
                continue
            if candidate.node_id == target.node_id:
                return str(candidate)
        if target.relay_url is None:
            return f"{target.node_id}@{self.config.relay}"
        return str(target)

    async def send(
        self,
        to: str,
        text: str,
        chat_id: str | None = None,
        thread_id: str | None = None,
        reply_to: str | None = None,
    ) -> dict[str, Any]:
        await self.start()
        peer = self.resolve_peer(to)
        node = protocol.parse_peer_address(peer).node_id
        await self.transport.connect_peer(peer)
        # A freshly started gossip node needs a few seconds for the neighbour handshake over
        # the relay before a broadcast has anyone to reach (same race as standalone_send).
        wait = warmup_seconds() - (time.monotonic() - self._started_at)
        if wait > 0:
            await asyncio.sleep(wait)
        normalized_chat_id = (
            protocol.normalize_node_id(chat_id) if chat_id and str(chat_id).strip() else None
        )
        message = protocol.ChatMessage(
            text=text,
            message_id=protocol.new_message_id(),
            thread_id=(str(thread_id) if thread_id else None),
            reply_to=(str(reply_to) if reply_to else None),
            chat_id=normalized_chat_id,
            from_did=self.did(),
        )
        payload = message.encode()
        sent = await self.transport.send(node, payload, protocol.HERMES_MESSAGE_TYPE)
        try:
            repeat = float(os.environ.get("DIAP_SEND_REPEAT_SECONDS", "0") or 0)
        except ValueError:
            repeat = 0.0
        if sent and repeat > 0:
            await asyncio.sleep(repeat)
            await self.transport.send(node, payload, protocol.HERMES_MESSAGE_TYPE)
        return {"sent": bool(sent), "to": node, "peer": peer, "message_id": message.message_id}

    async def receive(self, timeout: float = 5.0) -> list[dict[str, Any]]:
        await self.start()
        if not self.inbox:
            try:
                await asyncio.wait_for(self._event.wait(), timeout=max(0.0, timeout))
            except asyncio.TimeoutError:
                pass
        out = list(self.inbox)
        self.inbox.clear()
        self._event.clear()
        return out

    async def status(self) -> dict[str, Any]:
        await self.start()
        return {
            "node_id": self.node_id(),
            "did": self.did(),
            "peer_addr": self.address(),
            "peers": list(self.config.peers),
            "inbox": len(self.inbox),
            "transport": type(self.transport).__name__ if self.transport else None,
        }

    async def stop(self) -> None:
        if self.transport is not None:
            try:
                await self.transport.stop()
            finally:
                self.transport = None
                self._started = False
