"""Optional DIAP DID identity helpers.

Reads the JSON key file written by the DIAP Python SDK's ``KeyManager`` (for example
``~/.bolloon/identity.json``) and derives the matching ``did:key`` identifier without
requiring ``diap-sdk`` or PyNaCl to be installed: only ``cryptography`` is used, which
Hermes already ships.

The same Ed25519 key is also the iroh node secret key, so a configured identity gives
the Hermes gateway a stable node ID (the hex public key) alongside its ``did:key``.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

_ED25519_MULTICODEC_PREFIX = bytes([0xED, 0x01])
_BASE58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def base58btc_encode(data: bytes) -> str:
    """Encode bytes as base58btc (no multibase prefix)."""
    if not data:
        return ""
    leading_zeros = len(data) - len(data.lstrip(b"\x00"))
    number = int.from_bytes(data, "big")
    encoded: list[str] = []
    while number > 0:
        number, remainder = divmod(number, 58)
        encoded.append(_BASE58_ALPHABET[remainder])
    return "1" * leading_zeros + "".join(reversed(encoded))


def did_key_from_public_key(public_key: bytes) -> str:
    if len(public_key) != 32:
        raise ValueError("Ed25519 public key must be 32 bytes")
    return "did:key:z" + base58btc_encode(_ED25519_MULTICODEC_PREFIX + public_key)


def public_key_from_private_key(private_key: bytes) -> bytes:
    if len(private_key) != 32:
        raise ValueError("Ed25519 private key must be 32 bytes")
    return (
        Ed25519PrivateKey.from_private_bytes(private_key)
        .public_key()
        .public_bytes(Encoding.Raw, PublicFormat.Raw)
    )


def did_from_private_key(private_key: bytes) -> str:
    return did_key_from_public_key(public_key_from_private_key(private_key))


@dataclass(frozen=True, slots=True)
class Identity:
    """A DIAP identity loaded from a ``KeyManager`` JSON file."""

    did: str
    private_key: bytes | None = None

    @property
    def node_id(self) -> str | None:
        """The iroh node ID derived from the key, or ``None`` for a DID-only file."""
        if self.private_key is None:
            return None
        return public_key_from_private_key(self.private_key).hex()


def load_identity(path: str | Path) -> Identity | None:
    """Return the :class:`Identity` in a DIAP key file, or ``None`` when the file is absent.

    Raises ``ValueError`` when the file exists but cannot be parsed as a DIAP Ed25519
    identity.
    """
    key_file = Path(path).expanduser()
    try:
        raw = key_file.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise ValueError(f"cannot read DIAP identity file {key_file}: {exc}") from exc
    try:
        document = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"DIAP identity file {key_file} is not valid JSON: {exc}") from exc
    if not isinstance(document, dict):
        raise ValueError(f"DIAP identity file {key_file} must contain a JSON object")
    private_hex = document.get("privateKey")
    if isinstance(private_hex, str):
        try:
            private_key = bytes.fromhex(private_hex)
            did = did_from_private_key(private_key)
        except ValueError as exc:
            raise ValueError(f"DIAP identity file {key_file} has an invalid privateKey: {exc}") from exc
        stored_did = document.get("did")
        if isinstance(stored_did, str) and stored_did.startswith("did:key:") and stored_did != did:
            raise ValueError(f"DIAP identity file {key_file} has a did that does not match its privateKey")
        return Identity(did=did, private_key=private_key)
    did = document.get("did")
    if isinstance(did, str) and did.startswith("did:key:z"):
        return Identity(did=did, private_key=None)
    raise ValueError(f"DIAP identity file {key_file} has neither a privateKey nor a did:key")


def load_did(path: str | Path) -> str | None:
    """Return the ``did:key`` in a DIAP key file, or ``None`` when the file is absent."""
    identity = load_identity(path)
    return identity.did if identity is not None else None
