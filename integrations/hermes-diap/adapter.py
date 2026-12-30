"""Hermes gateway platform adapter for the DIAP peer-to-peer agent network."""

from __future__ import annotations

import asyncio
import json
import logging
import os
from pathlib import Path
from collections.abc import Callable, Mapping
from dataclasses import dataclass

from hermes_sdk.platform import (
    ChatInfo,
    Inbound,
    Outbound,
    PlatformSettings,
    Receipt,
)

from .identity import Identity, load_identity
from .protocol import (
    HERMES_MESSAGE_TYPE,
    ChatMessage,
    Envelope,
    decode_ack,
    decode_chat_message,
    encode_ack,
    new_message_id,
    normalize_node_id,
    parse_peer_address,
    split_peers,
)
from .transport import BaseTransport, create_transport, transport_available

logger = logging.getLogger(__name__)

#: Config keys accepted under ``platforms.diap.extra`` (and seeded from env).
CONFIG_KEYS = ("peers", "topic", "transport", "identity_file", "loopback_network", "node_id")

_ENV_KEYS = (
    ("peers", "DIAP_PEERS"),
    ("topic", "DIAP_TOPIC"),
    ("transport", "DIAP_TRANSPORT"),
    ("identity_file", "DIAP_IDENTITY_FILE"),
    ("loopback_network", "DIAP_LOOPBACK_NETWORK"),
    ("node_id", "DIAP_NODE_ID"),
)


@dataclass(frozen=True, slots=True)
class DiapConfig:
    """Resolved settings for one DIAP transport connection."""

    peers: tuple[str, ...] = ()
    topic: str | None = None
    transport: str = "auto"
    identity_file: str | None = None
    loopback_network: str = "default"
    node_id: str | None = None


def _read_secret(services: object | None, name: str) -> str | None:
    """Read a declared env value through Hermes' scoped secret reader when available."""
    if services is not None:
        secrets = getattr(services, "secrets", None)
        getter = getattr(secrets, "get", None)
        if callable(getter):
            try:
                value = getter(name)
            except Exception:  # noqa: BLE001 - a missing secret scope behaves like unset
                value = None
            if isinstance(value, str) and value.strip():
                return value.strip()
    env_value = os.environ.get(name)
    return env_value.strip() if isinstance(env_value, str) and env_value.strip() else None


def _extra(settings: PlatformSettings | None) -> Mapping[str, object]:
    if settings is None:
        return {}
    extra = getattr(settings, "extra", None)
    return extra if isinstance(extra, Mapping) else {}


def _pick(extra: Mapping[str, object], services: object | None, key: str, env_name: str) -> object | None:
    value = extra.get(key)
    if value not in (None, ""):
        return value
    return _read_secret(services, env_name)


def seed_from_env(services: object | None) -> dict[str, object]:
    """Seed ``PlatformConfig.extra`` from declared DIAP_* environment values.

    Returning a non-empty mapping also lets the gateway auto-enable the platform on
    env-only setups; an empty mapping leaves it off unless ``platforms.diap.enabled``
    is set in ``config.yaml``.
    """
    seeded: dict[str, object] = {}
    for key, env_name in _ENV_KEYS:
        value = _read_secret(services, env_name)
        if value is None:
            continue
        if key == "peers":
            peers = split_peers(value)
            if peers:
                seeded[key] = list(peers)
        elif key == "transport":
            seeded[key] = value.lower()
        elif key == "loopback_network":
            seeded[key] = value
        elif key == "node_id":
            seeded[key] = value
        else:
            seeded[key] = value
    return seeded


def config_from_sources(
    services: object | None = None,
    settings: PlatformSettings | None = None,
) -> DiapConfig:
    """Resolve a :class:`DiapConfig` from ``platforms.diap.extra`` then declared env vars."""
    extra = _extra(settings)
    peers_value = _pick(extra, services, "peers", "DIAP_PEERS")
    peers = split_peers(peers_value)
    topic = _pick(extra, services, "topic", "DIAP_TOPIC")
    transport_value = _pick(extra, services, "transport", "DIAP_TRANSPORT")
    transport = str(transport_value or "auto").strip().lower()
    identity_file = _pick(extra, services, "identity_file", "DIAP_IDENTITY_FILE")
    loopback_value = _pick(extra, services, "loopback_network", "DIAP_LOOPBACK_NETWORK")
    loopback_network = str(loopback_value or "default")
    node_id_value = _pick(extra, services, "node_id", "DIAP_NODE_ID")
    return DiapConfig(
        peers=peers,
        topic=str(topic) if topic not in (None, "") else None,
        transport=transport,
        identity_file=str(identity_file) if identity_file not in (None, "") else None,
        loopback_network=loopback_network,
        node_id=str(node_id_value) if node_id_value not in (None, "") else None,
    )


def is_available(services: object | None = None, settings: PlatformSettings | None = None) -> bool:
    """Whether the configured DIAP transport backend can be imported."""
    try:
        config = config_from_sources(services, settings)
    except (TypeError, ValueError):
        return False
    return transport_available(config.transport)


def is_configured(services: object | None = None, settings: PlatformSettings | None = None) -> bool:
    """Whether the user has given DIAP any configuration (env or ``platforms.diap``)."""
    extra = _extra(settings)
    if any(extra.get(key) not in (None, "", (), []) for key in CONFIG_KEYS):
        return True
    home = getattr(settings, "home_channel", None) if settings is not None else None
    if home is not None:
        return True
    return any(_read_secret(services, env_name) is not None for _, env_name in _ENV_KEYS)


def create_adapter(services: object | None, settings: PlatformSettings | None) -> "DiapPlatformAdapter":
    return DiapPlatformAdapter(config_from_sources(services, settings))


def _send_socket_path() -> str:
    return os.environ.get("DIAP_SEND_SOCKET") or str(
        Path(os.environ.get("HERMES_HOME") or (Path.home() / ".hermes")) / "diap_send.sock"
    )


def _ack_wait_budget() -> float:
    """Total seconds a reliable send may spend waiting for acks (spec §3)."""
    try:
        timeout = float(os.environ.get("DIAP_ACK_TIMEOUT_SECONDS", "30") or 30)
    except ValueError:
        timeout = 30.0
    try:
        retries = int(os.environ.get("DIAP_ACK_RETRIES", "3") or 3)
    except ValueError:
        retries = 3
    return max(0.0, timeout) * (1 + max(0, retries))


async def _send_via_live_socket(outbound: Outbound) -> Receipt | None:
    """Ask the running gateway's live DIAP adapter to send over its existing node.

    Starting a second iroh node with the same Ed25519 identity conflicts with the
    gateway's node (both process it as the same node ID), so a standalone CLI must
    use the gateway's connection when it is available.
    """
    path = _send_socket_path()
    if not os.path.exists(path):
        return None
    try:
        reader, writer = await asyncio.open_unix_connection(path)
        request = {
            "chat_id": outbound.chat_id,
            "text": outbound.text,
            "thread_id": outbound.thread_id,
        }
        writer.write((json.dumps(request, ensure_ascii=False) + "\n").encode("utf-8"))
        await writer.drain()
        line = await asyncio.wait_for(reader.readline(), timeout=20 + _ack_wait_budget())
        writer.close()
        try:
            await writer.wait_closed()
        except Exception:
            pass
        if not line:
            return None
        data = json.loads(line.decode("utf-8"))
        success = bool(data.get("success"))
        return Receipt(
            success,
            message_id=data.get("message_id"),
            error=data.get("error"),
            never_sent=not success,
        )
    except Exception:
        return None


async def standalone_send(services: object | None, outbound: Outbound, settings: PlatformSettings | None = None):
    """Out-of-process delivery (``hermes send`` / cron): bring up a short-lived
    iroh transport with the configured identity, gossip one message to the
    peer node ID, then shut it down."""
    from hermes_sdk.platform import Receipt

    live = await _send_via_live_socket(outbound)
    if live is not None:
        return live

    adapter = create_adapter(services, settings)

    async def _noop_dispatch(_inbound: object) -> None:
        return None

    async def _noop_failure(*_args: object, **_kwargs: object) -> None:
        return None

    ok = await adapter.connect(_noop_dispatch, report_failure=_noop_failure)
    if not ok:
        return Receipt(False, error="DIAP standalone send: could not start transport", never_sent=True)
    try:
        return await adapter.send(outbound, reliable=True)
    finally:
        try:
            await adapter.disconnect()
        except Exception:  # noqa: BLE001
            pass


class DiapPlatformAdapter:
    """One Hermes gateway connection to the DIAP network.

    Inbound DIAP gossip messages on ``hermes.message`` become :class:`Inbound`
    records for the gateway; :meth:`send` wraps Hermes replies in the same payload
    and gossip-broadcasts them to the peer's node ID.
    """

    def __init__(self, config: DiapConfig, *, transport: BaseTransport | None = None) -> None:
        self.config = config
        self._transport = transport
        self._identity: Identity | None = None
        self._did: str | None = None
        self._dispatch: Callable[[Inbound], object] | None = None
        self._report_failure: object | None = None
        self._connected = False
        self._chat_names: dict[str, str] = {}
        self._send_server: asyncio.AbstractServer | None = None
        self._send_socket: str | None = None
        self._seen_message_ids: set[str] = set()
        # (peer node_id, message_id) -> event set when that peer acks our message.
        self._pending_acks: dict[tuple[str, str], asyncio.Event] = {}

    @property
    def node_id(self) -> str:
        return self._transport.node_id if self._transport is not None else ""

    @property
    def transport(self) -> BaseTransport | None:
        return self._transport

    @property
    def peer_addr(self) -> str:
        return self._transport.peer_addr if self._transport is not None else ""

    def _load_identity(self) -> Identity | None:
        if not self.config.identity_file:
            return None
        try:
            return load_identity(self.config.identity_file)
        except ValueError as exc:
            logger.warning("DIAP identity disabled: %s", exc)
            return None

    def _get_transport(self) -> BaseTransport:
        if self._transport is None:
            identity = self._identity
            kind = (self.config.transport or "auto").strip().lower()
            node_id = self.config.node_id
            secret_key = None
            if identity is not None:
                if identity.private_key is not None:
                    if kind in ("loopback", "memory"):
                        node_id = node_id or identity.node_id
                    elif kind in ("auto", "iroh", "native"):
                        secret_key = identity.private_key
            self._transport = create_transport(
                self.config.transport,
                topic=self.config.topic,
                loopback_network=self.config.loopback_network,
                node_id=node_id,
                secret_key=secret_key,
            )
        return self._transport

    async def connect(
        self,
        dispatch: Callable[[Inbound], object],
        *,
        report_failure: object,
        is_reconnect: bool = False,
    ) -> bool:
        if self._connected:
            return True
        self._dispatch = dispatch
        self._report_failure = report_failure
        self._identity = self._load_identity()
        self._did = self._identity.did if self._identity is not None else None
        try:
            transport = self._get_transport()
        except (RuntimeError, ValueError, ImportError) as exc:
            logger.error("DIAP transport cannot be created: %s", exc)
            return False
        transport.add_handler(HERMES_MESSAGE_TYPE, self._on_transport_message)
        try:
            await transport.start()
        except Exception as exc:  # noqa: BLE001 - report a clean failed connect
            logger.error("DIAP transport failed to start: %s", exc, exc_info=True)
            try:
                await transport.stop()
            except Exception:  # noqa: BLE001
                pass
            return False
        for peer in self.config.peers:
            try:
                connected = await transport.connect_peer(peer)
            except Exception as exc:  # noqa: BLE001 - one bad peer must not kill the node
                logger.warning("DIAP bootstrap peer %s failed: %s", peer, exc)
                continue
            if not connected:
                logger.warning("DIAP bootstrap peer %s was not accepted", peer)
        self._connected = True
        try:
            await self._start_send_socket()
        except Exception as exc:  # noqa: BLE001 - a missing local socket must not stop DIAP
            logger.warning("DIAP local send socket unavailable: %s", exc)
        logger.info(
            "DIAP platform connected: node_id=%s transport=%s peers=%d did=%s",
            self.node_id,
            type(transport).__name__,
            len(self.config.peers),
            self._did or "(none)",
        )
        if self.peer_addr:
            logger.info("DIAP node address: %s", self.peer_addr)
        return True

    async def disconnect(self) -> None:
        self._connected = False
        self._dispatch = None
        self._report_failure = None
        if self._send_server is not None:
            self._send_server.close()
            try:
                await self._send_server.wait_closed()
            except Exception:
                pass
            self._send_server = None
        if self._send_socket:
            try:
                os.unlink(self._send_socket)
            except OSError:
                pass
            self._send_socket = None
        transport = self._transport
        if transport is not None:
            try:
                await transport.stop()
            except Exception as exc:  # noqa: BLE001 - disconnect must always succeed
                logger.warning("DIAP transport stop failed: %s", exc)

    async def _start_send_socket(self) -> None:
        path = _send_socket_path()
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        except OSError:
            pass
        self._send_server = await asyncio.start_unix_server(self._handle_send_client, path=path)
        self._send_socket = path
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass

    async def _handle_send_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            line = await asyncio.wait_for(reader.readline(), timeout=20)
            data = json.loads(line.decode("utf-8"))
            outbound = Outbound(
                chat_id=str(data.get("chat_id", "")),
                text=str(data.get("text", "")),
                thread_id=data.get("thread_id"),
            )
            receipt = await self.send(outbound, reliable=True)
            response = {
                "success": bool(receipt.success),
                "message_id": receipt.message_id,
                "error": receipt.error,
            }
        except Exception as exc:  # noqa: BLE001
            response = {"success": False, "error": f"local DIAP send failed: {exc}"}
        try:
            writer.write((json.dumps(response, ensure_ascii=False) + "\n").encode("utf-8"))
            await writer.drain()
        except Exception:
            pass
        try:
            writer.close()
            await writer.wait_closed()
        except Exception:
            pass

    async def _on_transport_message(self, envelope: Envelope) -> None:
        if not self._connected or self._dispatch is None:
            return
        try:
            sender = normalize_node_id(envelope.from_node)
        except ValueError:
            logger.debug("DIAP ignored envelope with invalid sender %r", envelope.from_node[:32])
            return
        if not sender or sender == self.node_id:
            return
        # Ack frames never reach the chat layer: they only resolve a pending send.
        acked_id = decode_ack(envelope.payload)
        if acked_id is not None:
            event = self._pending_acks.get((sender, acked_id))
            if event is not None and not event.is_set():
                event.set()
            return
        try:
            message = decode_chat_message(envelope.payload, fallback_message_id=new_message_id())
        except ValueError as exc:
            logger.debug("DIAP ignored malformed message from %s: %s", sender[:12], exc)
            return
        if message is None:
            return
        # Ack every decodable message, including duplicates: the previous ack may
        # have been lost, and the sender retries with the same message_id.
        await self._send_ack(sender, message.message_id)
        if message.message_id in self._seen_message_ids:
            return
        if len(self._seen_message_ids) > 1000:
            self._seen_message_ids.clear()
        self._seen_message_ids.add(message.message_id)
        chat_id = message.chat_id or sender
        if message.chat_name:
            self._chat_names[chat_id] = message.chat_name
        inbound = Inbound(
            chat_id=chat_id,
            user_id=sender,
            text=message.text,
            message_id=message.message_id,
            thread_id=message.thread_id,
            chat_type=message.chat_type,
            chat_name=message.chat_name,
            user_name=message.user_name,
            reply_to=message.reply_to,
            user_id_alt=message.from_did,
        )
        try:
            await self._dispatch(inbound)  # type: ignore[misc]
        except Exception as exc:  # noqa: BLE001 - dispatch raises only after the connection closes
            if self._connected:
                logger.warning("DIAP inbound dispatch failed: %s", exc)

    async def _send_ack(self, peer: str, reply_to: str) -> None:
        """Best-effort ack for one received message; never raises."""
        if self._transport is None:
            return
        try:
            payload = encode_ack(new_message_id(), reply_to)
            await self._transport.send(peer, payload, HERMES_MESSAGE_TYPE)
        except Exception as exc:  # noqa: BLE001 - ack is best effort
            logger.debug("DIAP ack to %s failed: %s", peer[:12], exc)

    async def _await_ack(self, peer: str, message_id: str, timeout: float) -> bool:
        event = asyncio.Event()
        key = (peer, message_id)
        self._pending_acks[key] = event
        try:
            await asyncio.wait_for(event.wait(), timeout=max(0.0, timeout))
            return True
        except asyncio.TimeoutError:
            return False
        finally:
            if self._pending_acks.get(key) is event:
                self._pending_acks.pop(key, None)

    def _ack_policy(self) -> tuple[float, int]:
        """(timeout seconds, rescans after the first send) from env, spec §3."""
        try:
            timeout = float(os.environ.get("DIAP_ACK_TIMEOUT_SECONDS", "30") or 30)
        except ValueError:
            timeout = 30.0
        try:
            retries = int(os.environ.get("DIAP_ACK_RETRIES", "3") or 3)
        except ValueError:
            retries = 3
        return max(0.0, timeout), max(0, retries)

    async def send(self, message: Outbound, *, reliable: bool = False) -> Receipt:
        if not self._connected or self._transport is None:
            return Receipt(False, error="DIAP platform is not connected", never_sent=True)
        if message.payload is not None:
            return Receipt(
                False,
                error="DIAP platform supports text messages only",
                never_sent=True,
                permanent=True,
            )
        try:
            peer = normalize_node_id(message.chat_id)
        except ValueError as exc:
            return Receipt(False, error=f"Invalid DIAP chat ID: {exc}", never_sent=True, permanent=True)
        text = message.text or ""
        if not text:
            return Receipt(False, error="DIAP platform cannot send an empty message", never_sent=True, permanent=True)
        # Re-register the configured peer address before broadcasting. A bridge
        # restarted after the gateway can drop its gossip neighbor; a local
        # broadcast would otherwise return success without reaching it.
        for configured in self.config.peers:
            try:
                if parse_peer_address(configured).node_id == peer:
                    await self._transport.connect_peer(configured)
                    break
            except ValueError:
                continue
        message_id = new_message_id()
        payload = ChatMessage(
            text=text,
            message_id=message_id,
            thread_id=message.thread_id,
            reply_to=message.reply_to,
            from_did=self._did,
        ).encode()
        try:
            repeat = float(os.environ.get("DIAP_SEND_REPEAT_SECONDS", "0") or 0)
        except ValueError:
            repeat = 0.0
        timeout, retries = self._ack_policy() if reliable else (0.0, 0)
        attempts = 1 + retries if reliable else 1
        sent = False
        acked = False
        try:
            for attempt in range(attempts):
                sent = await self._transport.send(peer, payload, HERMES_MESSAGE_TYPE)
                if sent and repeat > 0:
                    await asyncio.sleep(repeat)
                    await self._transport.send(peer, payload, HERMES_MESSAGE_TYPE)
                if not sent:
                    continue  # retry the same message_id on the next attempt
                if not reliable:
                    break
                if await self._await_ack(peer, message_id, timeout):
                    acked = True
                    break
        except Exception as exc:  # noqa: BLE001
            logger.warning("DIAP send to %s failed: %s", peer[:12], exc)
            sent = False
        if not sent:
            return Receipt(False, error="DIAP transport could not send the message", never_sent=True)
        if reliable and not acked:
            # Spec §3: an older peer never acks. Timeout falls back to a normal
            # send instead of failing; the caller only sees success.
            logger.warning(
                "DIAP message %s to %s not acknowledged after %d attempt(s); peer may be an older client",
                message_id,
                peer[:12],
                attempts,
            )
        return Receipt(True, message_id=message_id)

    async def get_chat_info(self, chat_id: str) -> ChatInfo:
        try:
            peer = normalize_node_id(chat_id)
        except ValueError:
            return ChatInfo(name=chat_id or "DIAP", kind="dm")
        return ChatInfo(name=self._chat_names.get(peer) or f"DIAP {peer[:8]}", kind="dm")
