"""DIAP transport backends for the Hermes platform plugin.

Three interchangeable transports implement the same small interface:

* ``IrohGossipTransport`` — native ``iroh==0.31.0`` gossip using the DIAP Python
  SDK's envelope, topic derivation, bootstrap (base32 node IDs) and filtering rules.
  This is the default: it only needs the single ``iroh`` wheel.
* ``DiapSdkTransport`` — wraps ``diap.iroh_communicator.IrohCommunicator`` from the
  full ``diap-sdk`` package when the user already has it installed.
* ``LoopbackTransport`` — in-process in-memory network for tests and local demos.

All three speak the same JSON envelope (see :mod:`protocol`).
"""

from __future__ import annotations

import asyncio
import hashlib
import importlib.util
import logging
import os
from pathlib import Path
from collections.abc import Awaitable, Callable
from typing import Any

from .protocol import (
    Envelope,
    HERMES_MESSAGE_TYPE,
    PeerAddress,
    hex_to_base32,
    normalize_node_id,
    parse_peer_address,
    topic_bytes,
    utc_now,
)

logger = logging.getLogger(__name__)

MessageHandler = Callable[[Envelope], Awaitable[None] | None]


def _describe_error(exc: BaseException) -> str:
    """UniFFI errors often hide their message in ``.e`` and have an empty ``str()``."""
    detail = getattr(exc, "e", None)
    return str(detail) if detail else (str(exc) or type(exc).__name__)


def module_available(name: str) -> bool:
    try:
        return importlib.util.find_spec(name) is not None
    except (ImportError, ValueError):
        return False


def transport_available(kind: str = "auto") -> bool:
    """Whether the requested transport backend can be imported right now."""
    kind = (kind or "auto").strip().lower()
    if kind in ("loopback", "memory"):
        return True
    if kind in ("auto", "native", "iroh"):
        return module_available("iroh")
    if kind in ("diap", "diap-sdk", "sdk"):
        return module_available("diap") and module_available("iroh")
    return False


class BaseTransport:
    """Shared handler bookkeeping for all transports."""

    def __init__(self, topic: str | bytes | None = None) -> None:
        self._topic = topic_bytes(topic)
        self._node_id = ""
        self._running = False
        self._handlers: dict[str, list[MessageHandler]] = {}
        self._tasks: set[asyncio.Task[Any]] = set()

    @property
    def node_id(self) -> str:
        return self._node_id

    @property
    def topic(self) -> bytes:
        return self._topic

    @property
    def running(self) -> bool:
        return self._running

    @property
    def peer_addr(self) -> str:
        return self._node_id

    def add_handler(self, message_type: str, handler: MessageHandler) -> None:
        handlers = self._handlers.setdefault(message_type, [])
        if handler not in handlers:
            handlers.append(handler)

    def remove_handler(self, message_type: str, handler: MessageHandler) -> None:
        handlers = self._handlers.get(message_type)
        if handlers and handler in handlers:
            handlers.remove(handler)

    def _clear_handlers(self) -> None:
        self._handlers.clear()

    def _cancel_tasks(self) -> None:
        for task in list(self._tasks):
            task.cancel()
        self._tasks.clear()

    def _emit(self, envelope: Envelope) -> None:
        if not self._running:
            return
        handlers = list(self._handlers.get(envelope.msg_type, ()))
        if envelope.msg_type != "*":
            handlers.extend(self._handlers.get("*", ()))
        for handler in handlers:
            try:
                result = handler(envelope)
            except Exception as exc:  # noqa: BLE001 - a bad handler must not kill the listener
                logger.warning("DIAP message handler failed: %s", _describe_error(exc))
                continue
            if asyncio.iscoroutine(result) or isinstance(result, Awaitable):
                self._schedule(result)

    def _schedule(self, awaitable: Awaitable[Any]) -> None:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            loop = None
        if loop is None:
            # No loop is running (unusual outside tests): run it to completion synchronously.
            try:
                asyncio.run(awaitable)  # type: ignore[arg-type]
            except Exception as exc:  # noqa: BLE001
                logger.warning("DIAP async handler failed: %s", _describe_error(exc))
            return
        task = loop.create_task(awaitable)  # type: ignore[arg-type]
        self._tasks.add(task)

        def _done(finished: asyncio.Task[Any]) -> None:
            self._tasks.discard(finished)
            if finished.cancelled():
                return
            exc = finished.exception()
            if exc is not None:
                logger.warning("DIAP async handler failed: %s", _describe_error(exc))

        task.add_done_callback(_done)

    async def start(self) -> None:  # pragma: no cover - interface
        raise NotImplementedError

    async def stop(self) -> None:  # pragma: no cover - interface
        raise NotImplementedError

    async def connect_peer(self, peer_addr: str) -> bool:  # pragma: no cover - interface
        raise NotImplementedError

    async def send(self, to_node: str, payload: bytes, message_type: str = HERMES_MESSAGE_TYPE) -> bool:
        raise NotImplementedError


# ─── Native iroh gossip (matches the DIAP Python SDK wire protocol) ───────────


class _IrohGossipCallback:
    def __init__(self, transport: "IrohGossipTransport") -> None:
        self._transport = transport

    async def on_message(self, msg: Any) -> None:
        transport = self._transport
        module = transport._iroh_module
        if module is None or not transport._running:
            return
        try:
            if msg.type() is not module.MessageType.RECEIVED:
                return
            content = bytes(msg.as_received().content)
        except Exception as exc:  # noqa: BLE001
            logger.debug("DIAP gossip callback error: %s", _describe_error(exc))
            return
        transport._receive_raw(content)


def _peers_file_path() -> str:
    explicit = os.environ.get("DIAP_PEERS_FILE")
    if explicit:
        return explicit
    home = os.environ.get("HERMES_HOME") or str(Path.home() / ".hermes")
    return str(Path(home) / "diap_peers.txt")


class IrohGossipTransport(BaseTransport):
    """Gossip transport built directly on ``iroh==0.31.0``.

    Wire-compatible with ``diap.iroh_communicator.IrohCommunicator``: same 32-byte
    topic, same JSON envelope, same base32 bootstrap list and self/``to`` filtering.
    """

    def __init__(
        self,
        topic: str | bytes | None = None,
        *,
        max_attempts: int = 3,
        secret_key: bytes | None = None,
    ) -> None:
        super().__init__(topic)
        self._iroh_module: Any = None
        self._node: Any = None
        self._net: Any = None
        self._gossip: Any = None
        self._sender: Any = None
        self._callback: _IrohGossipCallback | None = None
        self._peers: dict[str, PeerAddress] = {}
        self._relay_url: str | None = None
        self._direct_addresses: tuple[str, ...] = ()
        self._peer_registration_lock: asyncio.Lock | None = None
        self._max_attempts = max(1, int(max_attempts))
        if secret_key is not None and len(secret_key) != 32:
            raise ValueError("iroh secret_key must be 32 bytes")
        self._secret_key = bytes(secret_key) if secret_key is not None else None

    @property
    def peer_addr(self) -> str:
        if not self._node_id:
            return ""
        parts = [self._node_id]
        if self._relay_url or self._direct_addresses:
            parts.append("@" + (self._relay_url or ""))
        if self._direct_addresses:
            parts.append("#" + ",".join(self._direct_addresses))
        return "".join(parts)

    async def start(self) -> None:
        if self._running:
            return
        import iroh
        from iroh.iroh_ffi import uniffi_set_event_loop

        uniffi_set_event_loop(asyncio.get_running_loop())
        self._iroh_module = iroh
        if self._secret_key is not None:
            # NodeOptions.secret_key pins the iroh node ID to the Ed25519 identity key,
            # matching the identity's did:key public key across restarts.
            options = iroh.NodeOptions(secret_key=self._secret_key)
            node = await iroh.Iroh.memory_with_options(options)
        else:
            node = await iroh.Iroh.memory()
        self._node = node
        self._net = node.net()
        self._gossip = node.gossip()
        self._node_id = str(await self._net.node_id())
        self._relay_url = None
        self._direct_addresses = ()
        try:
            own = await self._net.node_addr()
            self._relay_url = own.relay_url()
            self._direct_addresses = tuple(own.direct_addresses())
        except Exception as exc:  # noqa: BLE001 - address info is informational
            logger.debug("DIAP could not read own node address: %s", _describe_error(exc))
        self._callback = _IrohGossipCallback(self)
        self._peer_registration_lock = asyncio.Lock()
        self._running = True
        try:
            await self._resubscribe()
        except Exception:
            self._running = False
            self._node = None
            self._net = None
            self._gossip = None
            self._sender = None
            self._callback = None
            raise
        # Optional dynamic peer file: lines are node_id@relay addresses. The
        # gateway does not need a restart when a new bridge is added.
        try:
            await self._sync_peer_file()
        except Exception as exc:  # noqa: BLE001
            logger.warning("DIAP peers file sync failed: %s", _describe_error(exc))
        # Gossip neighbours go stale after idle time: outbound broadcast still works while
        # inbound frames silently stop arriving. Re-subscribing periodically re-forms the
        # mesh. DIAP_KEEPALIVE_SECONDS=0 disables the loop.
        self._schedule(self._keepalive_loop())

    async def _sync_peer_file(self) -> None:
        path = _peers_file_path()
        try:
            lines = Path(path).read_text(encoding="utf-8").splitlines()
        except FileNotFoundError:
            return
        except OSError as exc:
            logger.warning("DIAP cannot read peers file %s: %s", path, exc)
            return
        seen_this_pass: set[str] = set()
        for raw in lines:
            spec = raw.strip()
            if not spec or spec.startswith("#"):
                continue
            try:
                peer = parse_peer_address(spec)
            except ValueError as exc:
                logger.warning("DIAP peers file ignored %r: %s", spec, exc)
                continue
            if peer.node_id in seen_this_pass:
                continue
            seen_this_pass.add(peer.node_id)
            if peer.node_id not in self._peers:
                logger.info("DIAP peers file adding peer %s", peer.node_id[:12])
            # Re-register known peers on every tick too. For a known peer
            # connect_peer only updates add_node_addr (no resubscribe), which
            # lets a bridge that started after the gateway be dialled later.
            await self.connect_peer(spec)

    async def _keepalive_loop(self) -> None:
        try:
            interval = float(os.environ.get("DIAP_KEEPALIVE_SECONDS", "60") or 60)
        except ValueError:
            interval = 60.0
        if interval <= 0:
            return
        while self._running:
            await asyncio.sleep(interval)
            if not self._running:
                return
            try:
                # Only re-read the peers file. Do NOT re-subscribe here: cancelling and
                # re-creating the gossip sender every tick drops the neighbour state that
                # inbound frames depend on (verified on 2026-12-30: keepalive on -> no
                # inbound frames from any peer; keepalive off -> inbound fine).
                await self._sync_peer_file()
                logger.debug("DIAP gossip keepalive: peers synced (%d peer(s))", len(self._peers))
            except Exception as exc:  # noqa: BLE001 - keepalive must never kill the transport
                logger.warning("DIAP gossip keepalive failed: %s", _describe_error(exc))

    async def _resubscribe(self) -> None:
        if not self._running or self._gossip is None or self._callback is None:
            return
        bootstrap = [hex_to_base32(peer.node_id) for peer in self._peers.values() if len(peer.node_id) == 64]
        sender = await self._gossip.subscribe(self._topic, bootstrap, self._callback)
        previous = self._sender
        self._sender = sender
        if previous is not None:
            try:
                await previous.cancel()
            except Exception:  # noqa: BLE001
                pass

    async def connect_peer(self, peer_addr: str) -> bool:
        if not self._running or self._net is None or self._iroh_module is None:
            return False
        peer = parse_peer_address(peer_addr)
        if peer.node_id == self._node_id:
            return True
        direct = list(peer.direct_addresses)
        relay = peer.relay_url
        if relay is None and not direct:
            try:
                relay = self._relay_url or await self._net.home_relay()
            except Exception:  # noqa: BLE001
                relay = None
        public_key = self._iroh_module.PublicKey.from_string(peer.node_id)
        node_addr = self._iroh_module.NodeAddr(public_key, relay, direct)
        lock = self._peer_registration_lock
        if lock is None:
            lock = self._peer_registration_lock = asyncio.Lock()
        async with lock:
            try:
                await asyncio.wait_for(self._net.add_node_addr(node_addr), timeout=5.0)
            except asyncio.TimeoutError:
                logger.warning("DIAP connect_peer timed out registering %s", peer.node_id[:12])
                return False
            known = peer.node_id in self._peers
            self._peers[peer.node_id] = peer
            if not known:
                # Only a first-time peer needs a fresh subscription. Re-subscribing for a
                # peer we already know cancels the live sender and drops the neighbour state
                # (same failure mode as the old keepalive resubscribe), which silently
                # breaks outbound delivery.
                try:
                    await self._resubscribe()
                except Exception as exc:  # noqa: BLE001 - keep the registered address for later gossip
                    logger.warning("DIAP gossip resubscribe after adding peer %s failed: %s", peer.node_id[:12], _describe_error(exc))
        return True

    async def send(self, to_node: str, payload: bytes, message_type: str = HERMES_MESSAGE_TYPE) -> bool:
        if not self._running or self._sender is None:
            return False
        try:
            target = normalize_node_id(to_node)
        except ValueError:
            return False
        envelope = Envelope(self._node_id, target, bytes(payload), utc_now(), message_type).encode()
        last_error: BaseException | None = None
        for attempt in range(self._max_attempts):
            try:
                await self._sender.broadcast(envelope)
                return True
            except Exception as exc:  # noqa: BLE001
                last_error = exc
                if attempt + 1 < self._max_attempts:
                    await asyncio.sleep(0.2 * (attempt + 1))
        logger.warning(
            "DIAP iroh broadcast to %s failed after %d attempt(s): %s",
            target[:12], self._max_attempts, _describe_error(last_error) if last_error else "unknown error",
        )
        return False

    def _receive_raw(self, raw: bytes) -> None:
        if not self._running:
            return
        debug_frames = os.environ.get("DIAP_DEBUG_FRAMES") == "1"
        try:
            envelope = Envelope.decode(raw)
        except ValueError as exc:
            if debug_frames:
                logger.info("DIAP gossip frame undecodable: %s", exc)
            else:
                logger.debug("DIAP gossip frame ignored: %s", exc)
            return
        if debug_frames:
            logger.info(
                "DIAP gossip frame in: from=%s to=%s type=%s self=%s",
                envelope.from_node[:12], (envelope.to_node or "-")[:12], envelope.msg_type, envelope.from_node == self._node_id,
            )
        if envelope.from_node == self._node_id:
            return
        if envelope.to_node and envelope.to_node != self._node_id:
            return
        self._emit(envelope)

    async def stop(self) -> None:
        self._running = False
        self._cancel_tasks()
        sender, self._sender = self._sender, None
        if sender is not None:
            try:
                await sender.cancel()
            except Exception:  # noqa: BLE001
                pass
        self._clear_handlers()
        self._peers.clear()
        self._node = None
        self._net = None
        self._gossip = None
        self._callback = None
        self._iroh_module = None
        self._node_id = ""
        self._relay_url = None
        self._direct_addresses = ()
        self._peer_registration_lock = None


# ─── DIAP Python SDK wrapper ──────────────────────────────────────────────────


class DiapSdkTransport(BaseTransport):
    """Wraps ``diap.iroh_communicator.IrohCommunicator`` from the ``diap-sdk`` package."""

    def __init__(self, topic: str | bytes | None = None) -> None:
        super().__init__(topic)
        self._comm: Any = None

    async def start(self) -> None:
        if self._running:
            return
        from diap.iroh_communicator import IrohCommunicator

        comm = IrohCommunicator(topic=self._topic)
        await comm.start()
        self._comm = comm
        self._node_id = str(comm.node_id)
        comm.add_message_handler("*", self._on_sdk_message)
        self._running = True

    async def _on_sdk_message(self, message: Any) -> None:
        if not self._running:
            return
        envelope = Envelope(
            from_node=str(getattr(message, "from_node", "") or ""),
            to_node=str(getattr(message, "to_node", "") or ""),
            payload=bytes(getattr(message, "payload", b"") or b""),
            ts=str(getattr(message, "timestamp", "") or ""),
            msg_type=str(getattr(message, "message_type", "default") or "default"),
        )
        if envelope.from_node == self._node_id:
            return
        if envelope.to_node and envelope.to_node != self._node_id:
            return
        self._emit(envelope)

    async def connect_peer(self, peer_addr: str) -> bool:
        if not self._running or self._comm is None:
            return False
        peer = parse_peer_address(peer_addr)
        target = f"{peer.node_id}@{peer.relay_url}" if peer.relay_url else peer.node_id
        return bool(await self._comm.connect(target))

    async def send(self, to_node: str, payload: bytes, message_type: str = HERMES_MESSAGE_TYPE) -> bool:
        if not self._running or self._comm is None:
            return False
        return bool(await self._comm.send_message(to_node, bytes(payload), message_type))

    async def stop(self) -> None:
        self._running = False
        self._cancel_tasks()
        comm, self._comm = self._comm, None
        if comm is not None:
            try:
                await comm.stop()
            except Exception:  # noqa: BLE001
                pass
        self._clear_handlers()
        self._node_id = ""


# ─── In-process loopback network (tests / demos) ──────────────────────────────


class LoopbackNetwork:
    """A named in-memory gossip topic mesh shared by transports in one process."""

    def __init__(self, name: str = "default") -> None:
        self.name = name
        self._nodes: dict[str, "LoopbackTransport"] = {}

    def register(self, transport: "LoopbackTransport") -> None:
        self._nodes[transport.node_id] = transport

    def unregister(self, transport: "LoopbackTransport") -> None:
        if self._nodes.get(transport.node_id) is transport:
            del self._nodes[transport.node_id]

    def broadcast(self, sender: "LoopbackTransport", raw: bytes) -> None:
        for node in list(self._nodes.values()):
            if node is sender or not node.running or node.topic != sender.topic:
                continue
            node._receive_raw(raw)

    @property
    def node_ids(self) -> tuple[str, ...]:
        return tuple(self._nodes)


_LOOPBACK_NETWORKS: dict[str, LoopbackNetwork] = {}


def get_loopback_network(name: str = "default") -> LoopbackNetwork:
    key = name or "default"
    network = _LOOPBACK_NETWORKS.get(key)
    if network is None:
        network = _LOOPBACK_NETWORKS[key] = LoopbackNetwork(key)
    return network


def reset_loopback_networks() -> None:
    """Drop every in-memory network (tests only)."""
    _LOOPBACK_NETWORKS.clear()


class LoopbackTransport(BaseTransport):
    """In-memory transport that exercises the same envelope encoding and filtering."""

    def __init__(
        self,
        network: LoopbackNetwork | None = None,
        *,
        node_id: str | None = None,
        topic: str | bytes | None = None,
    ) -> None:
        super().__init__(topic)
        if node_id:
            self._node_id = normalize_node_id(node_id)
        else:
            self._node_id = hashlib.sha256(os.urandom(32)).hexdigest()
        self._network = network or get_loopback_network("default")
        self._peers: dict[str, str] = {}

    @property
    def network(self) -> LoopbackNetwork:
        return self._network

    async def start(self) -> None:
        if self._running:
            return
        self._network.register(self)
        self._running = True

    async def stop(self) -> None:
        self._running = False
        self._network.unregister(self)
        self._cancel_tasks()
        self._clear_handlers()
        self._peers.clear()

    async def connect_peer(self, peer_addr: str) -> bool:
        if not self._running:
            return False
        peer = parse_peer_address(peer_addr)
        self._peers[peer.node_id] = str(peer)
        return True

    async def send(self, to_node: str, payload: bytes, message_type: str = HERMES_MESSAGE_TYPE) -> bool:
        if not self._running:
            return False
        try:
            target = normalize_node_id(to_node)
        except ValueError:
            return False
        raw = Envelope(self._node_id, target, bytes(payload), utc_now(), message_type).encode()
        self._network.broadcast(self, raw)
        return True

    def _receive_raw(self, raw: bytes) -> None:
        if not self._running:
            return
        try:
            envelope = Envelope.decode(raw)
        except ValueError:
            return
        if envelope.from_node == self._node_id:
            return
        if envelope.to_node and envelope.to_node != self._node_id:
            return
        self._emit(envelope)


# ─── Factory ──────────────────────────────────────────────────────────────────


def create_transport(
    kind: str = "auto",
    *,
    topic: str | bytes | None = None,
    loopback_network: str = "default",
    node_id: str | None = None,
    secret_key: bytes | None = None,
) -> BaseTransport:
    """Build a transport backend by name.

    ``auto`` prefers native iroh (one wheel); ``diap`` uses the full DIAP Python SDK
    when installed; ``loopback`` is the in-memory test/demo transport. ``secret_key``
    pins the native iroh node ID to an Ed25519 private key.
    """
    name = (kind or "auto").strip().lower()
    if name in ("loopback", "memory"):
        return LoopbackTransport(get_loopback_network(loopback_network), node_id=node_id, topic=topic)
    if name in ("diap", "diap-sdk", "sdk"):
        if not (module_available("diap") and module_available("iroh")):
            raise RuntimeError("DIAP SDK transport requires the 'diap-sdk' and 'iroh==0.31.0' packages")
        return DiapSdkTransport(topic=topic)
    if name in ("auto", "iroh", "native"):
        if not module_available("iroh"):
            raise RuntimeError("DIAP transport requires the 'iroh==0.31.0' Python package")
        return IrohGossipTransport(topic=topic, secret_key=secret_key)
    raise ValueError(f"unknown DIAP transport {kind!r} (expected auto, iroh, diap or loopback)")
