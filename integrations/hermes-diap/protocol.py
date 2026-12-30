"""Wire protocol for the DIAP <-> Hermes gateway bridge.

The gossip envelope and topic derivation mirror ``diap.iroh_communicator`` from the
DIAP Python SDK (``diap-sdk``):

* topic: ``sha256(b"diap-agent-network-v1" + b"\\x00" * 10)``. The SDK's
  ``_make_topic`` only keeps bytes that are exactly 32 bytes long, so its 31-byte
  ``DEFAULT_TOPIC`` constant is hashed; we keep that behaviour byte-for-byte.
* envelope: ``{"from", "to", "payload" (hex), "ts", "type"}`` as UTF-8 JSON.

Hermes traffic rides INSIDE the envelope payload as a second UTF-8 JSON document
with ``message_type == "hermes.message"``. An omitted ``chat_id`` addresses the sender
as a 1:1 conversation; an explicit ``chat_id`` must be a node ID (for example the node
of a group or coordinator) because replies are gossiped to that node.
"""

from __future__ import annotations

import hashlib
import json
import re
import uuid
from dataclasses import dataclass
from datetime import datetime, timezone

DEFAULT_TOPIC_SEED = b"diap-agent-network-v1" + b"\x00" * 10
"""``diap.iroh_communicator.DEFAULT_TOPIC`` (31 bytes; the SDK hashes it)."""

HERMES_MESSAGE_TYPE = "hermes.message"
PAYLOAD_VERSION = 1

#: Guard rails against oversized gossip frames. Hermes messages are plain text.
MAX_PAYLOAD_BYTES = 4 * 1024 * 1024
MAX_ENVELOPE_BYTES = 8 * 1024 * 1024

_NODE_ID_RE = re.compile(r"^[0-9a-f]{64}$")
_CHAT_TYPES = ("dm", "group", "channel", "forum")


def utc_now() -> str:
    """ISO-8601 UTC timestamp with a trailing ``Z`` (the format the DIAP SDK uses)."""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f") + "Z"


def new_message_id() -> str:
    return f"hermes-{uuid.uuid4().hex}"


def topic_bytes(topic: str | bytes | None = None) -> bytes:
    """Return the 32-byte gossip topic for ``topic``.

    ``None`` selects the DIAP default topic. A 32-byte bytes object or a 64-char hex
    string is used verbatim; everything else is SHA-256 hashed like the DIAP SDK's
    ``_make_topic``.
    """
    value: str | bytes = DEFAULT_TOPIC_SEED if topic is None else topic
    if isinstance(value, bytes):
        if len(value) == 32:
            return value
        return hashlib.sha256(value).digest()
    text = value.strip()
    if len(text) == 64:
        try:
            return bytes.fromhex(text)
        except ValueError:
            pass
    return hashlib.sha256(text.encode("utf-8")).digest()


def normalize_node_id(value: str) -> str:
    """Validate an iroh node ID (64 hex chars), accepting an optional ``diap:`` prefix."""
    if not isinstance(value, str):
        raise ValueError("node ID must be a string")
    text = value.strip()
    if text.lower().startswith("diap:"):
        text = text[5:]
    text = text.lower()
    if not _NODE_ID_RE.fullmatch(text):
        raise ValueError("expected a 64-character hex node ID")
    return text


def split_peers(value: object) -> tuple[str, ...]:
    """Normalize a comma-separated string or sequence of peer specs into a tuple."""
    if value is None:
        return ()
    if isinstance(value, str):
        items = [part.strip() for part in value.split(",")]
    elif isinstance(value, (list, tuple, set, frozenset)):
        items = [str(part).strip() for part in value]
    else:
        raise ValueError("peers must be a comma-separated string or a list")
    return tuple(item for item in items if item)


@dataclass(frozen=True, slots=True)
class PeerAddress:
    """A DIAP/iroh peer address: ``node_id[@relay_url][#direct1,direct2]``."""

    node_id: str
    relay_url: str | None = None
    direct_addresses: tuple[str, ...] = ()

    def __str__(self) -> str:
        text = self.node_id
        if self.relay_url:
            text += f"@{self.relay_url}"
        if self.direct_addresses:
            text += "#" + ",".join(self.direct_addresses)
        return text


def parse_peer_address(value: str) -> PeerAddress:
    if not isinstance(value, str) or not value.strip():
        raise ValueError("peer address must not be empty")
    text = value.strip()
    direct: tuple[str, ...] = ()
    if "#" in text:
        text, direct_part = text.split("#", 1)
        direct = tuple(part.strip() for part in direct_part.split(",") if part.strip())
    relay: str | None = None
    if "@" in text:
        node_part, relay_part = text.split("@", 1)
        relay = relay_part.strip() or None
    else:
        node_part = text
    return PeerAddress(normalize_node_id(node_part), relay, direct)


def hex_to_base32(node_id: str) -> str:
    """Encode a hex node ID the way iroh gossip bootstrap entries expect (base32, no padding)."""
    import base64

    return base64.b32encode(bytes.fromhex(node_id)).decode("ascii").rstrip("=")


@dataclass(frozen=True, slots=True)
class Envelope:
    """One DIAP gossip message, wire-compatible with ``diap.iroh_communicator.IrohMessage``."""

    from_node: str
    to_node: str
    payload: bytes
    ts: str = ""
    msg_type: str = "default"

    def encode(self) -> bytes:
        doc = {
            "from": self.from_node,
            "to": self.to_node,
            "payload": self.payload.hex(),
            "ts": self.ts or utc_now(),
            "type": self.msg_type,
        }
        return json.dumps(doc, ensure_ascii=False, separators=(",", ":")).encode("utf-8")

    @classmethod
    def decode(cls, raw: bytes) -> "Envelope":
        if len(raw) > MAX_ENVELOPE_BYTES:
            raise ValueError("gossip envelope is too large")
        try:
            data = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ValueError(f"gossip envelope is not JSON: {exc}") from exc
        if not isinstance(data, dict):
            raise ValueError("gossip envelope must be a JSON object")
        from_node = data.get("from", "")
        to_node = data.get("to", "") or ""
        msg_type = data.get("type", "default") or "default"
        payload_hex = data.get("payload", "")
        ts = data.get("ts", "")
        if not isinstance(from_node, str) or not isinstance(to_node, str):
            raise ValueError("envelope sender/receiver must be strings")
        if not isinstance(payload_hex, str) or not isinstance(msg_type, str) or not isinstance(ts, str):
            raise ValueError("envelope payload/type/ts must be strings")
        try:
            payload = bytes.fromhex(payload_hex)
        except ValueError as exc:
            raise ValueError("envelope payload is not valid hex") from exc
        if len(payload) > MAX_PAYLOAD_BYTES:
            raise ValueError("envelope payload is too large")
        return cls(from_node, to_node, payload, ts, msg_type)


@dataclass(frozen=True, slots=True)
class ChatMessage:
    """The Hermes chat payload carried inside a DIAP envelope."""

    text: str
    message_id: str
    thread_id: str | None = None
    reply_to: str | None = None
    chat_id: str | None = None
    chat_type: str = "dm"
    chat_name: str | None = None
    user_name: str | None = None
    from_did: str | None = None

    def encode(self) -> bytes:
        doc: dict[str, object] = {
            "v": PAYLOAD_VERSION,
            "kind": "message",
            "text": self.text,
            "message_id": self.message_id,
            "chat_type": self.chat_type,
        }
        for key in ("thread_id", "reply_to", "chat_id", "chat_name", "user_name", "from_did"):
            value = getattr(self, key)
            if value is not None:
                doc[key] = value
        return json.dumps(doc, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def _optional_str(doc: dict[str, object], key: str) -> str | None:
    value = doc.get(key)
    if value is None:
        return None
    if not isinstance(value, (str, int, float)):
        raise ValueError(f"payload field {key!r} must be a string")
    text = str(value)
    return text if text != "" else None


def decode_chat_message(payload: bytes, *, fallback_message_id: str | None = None) -> ChatMessage | None:
    """Decode a Hermes chat payload.

    Plain UTF-8 text (a peer that does not speak JSON) becomes a text message. A JSON
    document without a ``text`` field (for example a future ack payload) returns
    ``None`` so it can be ignored. Malformed JSON typed as an object raises
    ``ValueError``.
    """
    message_id = fallback_message_id or new_message_id()
    try:
        text_payload = payload.decode("utf-8")
    except UnicodeDecodeError:
        return None
    try:
        doc = json.loads(text_payload)
    except json.JSONDecodeError:
        text = text_payload.strip()
        if not text:
            return None
        return ChatMessage(text=text, message_id=message_id)
    if isinstance(doc, str):
        text = doc
        return ChatMessage(text=text, message_id=message_id) if text else None
    if not isinstance(doc, dict):
        raise ValueError("message payload must be a JSON object or string")
    if "text" not in doc:
        return None
    text = doc.get("text")
    if not isinstance(text, str):
        raise ValueError("message text must be a string")
    kind = doc.get("kind", "message")
    if kind not in (None, "", "message"):
        return None
    chat_type = _optional_str(doc, "chat_type") or "dm"
    if chat_type not in _CHAT_TYPES:
        raise ValueError(f"unsupported chat_type {chat_type!r}")
    chat_id = _optional_str(doc, "chat_id")
    if chat_id is not None:
        # Hermes replies to ``chat_id``, so every conversation must be routable on DIAP:
        # either the sender (omitted) or a group/coordinator node ID.
        try:
            chat_id = normalize_node_id(chat_id)
        except ValueError as exc:
            raise ValueError(f"payload field 'chat_id' is not a DIAP node ID: {exc}") from exc
    return ChatMessage(
        text=text,
        message_id=_optional_str(doc, "message_id") or message_id,
        thread_id=_optional_str(doc, "thread_id"),
        reply_to=_optional_str(doc, "reply_to"),
        chat_id=chat_id,
        chat_type=chat_type,
        chat_name=_optional_str(doc, "chat_name"),
        user_name=_optional_str(doc, "user_name"),
        from_did=_optional_str(doc, "from_did"),
    )


def encode_ack(message_id: str, reply_to: str) -> bytes:
    """Encode an ack frame (spec §3, ``kind:"ack"`` v1)."""
    doc = {
        "v": PAYLOAD_VERSION,
        "kind": "ack",
        "message_id": message_id,
        "reply_to": reply_to,
    }
    return json.dumps(doc, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def decode_ack(payload: bytes) -> str | None:
    """Return ``reply_to`` when ``payload`` is an ack frame, else ``None``.

    ``decode_chat_message`` already returns ``None`` for non-message kinds; this
    helper is how the receiver/sender side recognises the ack itself.
    """
    try:
        doc = json.loads(payload.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(doc, dict) or doc.get("kind") != "ack":
        return None
    reply_to = doc.get("reply_to")
    if not isinstance(reply_to, str) or not reply_to:
        return None
    return reply_to
