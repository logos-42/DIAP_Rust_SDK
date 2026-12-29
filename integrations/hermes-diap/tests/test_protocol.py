"""Protocol tests for the Hermes DIAP platform plugin (stdlib unittest only)."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

import importlib.util

PLUGIN_DIR = Path(__file__).resolve().parents[1]


def _load_pkg():
    name = "hermes_diap_under_test"
    if name in sys.modules:
        return sys.modules[name]
    spec = importlib.util.spec_from_file_location(
        name, PLUGIN_DIR / "__init__.py", submodule_search_locations=[str(PLUGIN_DIR)]
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


_load_pkg()

from hermes_diap_under_test import identity, protocol  # noqa: E402


class TopicTests(unittest.TestCase):
    def test_default_topic_matches_diap_python_sdk(self):
        # diap.iroh_communicator._make_topic(DEFAULT_TOPIC): 31-byte constant is hashed.
        import hashlib

        expected = hashlib.sha256(b"diap-agent-network-v1" + b"\x00" * 10).digest()
        self.assertEqual(len(protocol.DEFAULT_TOPIC_SEED), 31)
        self.assertEqual(protocol.topic_bytes(None), expected)
        self.assertEqual(len(protocol.topic_bytes(None)), 32)

    def test_hex_and_raw_topics(self):
        raw = bytes(range(32))
        self.assertEqual(protocol.topic_bytes(raw), raw)
        self.assertEqual(protocol.topic_bytes(raw.hex()), raw)
        self.assertEqual(
            protocol.topic_bytes("custom"),
            protocol.topic_bytes("custom".encode()),
        )
        self.assertNotEqual(protocol.topic_bytes("custom"), protocol.topic_bytes("Custom"))


class EnvelopeTests(unittest.TestCase):
    def test_envelope_round_trip(self):
        env = protocol.Envelope("a" * 64, "b" * 64, b"hello", "2026-01-01T00:00:00.000000Z", "hermes.message")
        raw = env.encode()
        doc = json.loads(raw)
        self.assertEqual(doc["from"], "a" * 64)
        self.assertEqual(doc["payload"], b"hello".hex())
        self.assertEqual(protocol.Envelope.decode(raw), env)

    def test_envelope_decode_rejects_garbage(self):
        for raw in (b"not json", b"[]", b'{"payload": "zz"}', b'{"from": 1}'):
            with self.assertRaises(ValueError):
                protocol.Envelope.decode(raw)

    def test_peer_address_round_trip(self):
        addr = "a" * 64 + "@https://relay.example./#10.0.0.1:1234,[::1]:5678"
        parsed = protocol.parse_peer_address(addr)
        self.assertEqual(parsed.node_id, "a" * 64)
        self.assertEqual(parsed.relay_url, "https://relay.example./")
        self.assertEqual(parsed.direct_addresses, ("10.0.0.1:1234", "[::1]:5678"))
        self.assertEqual(str(parsed), addr)
        self.assertEqual(protocol.parse_peer_address("diap:" + "b" * 64).node_id, "b" * 64)
        with self.assertRaises(ValueError):
            protocol.parse_peer_address("not-a-node-id")


class ChatPayloadTests(unittest.TestCase):
    def test_chat_round_trip(self):
        msg = protocol.ChatMessage(
            text="你好, DIAP",
            message_id="m1",
            thread_id="t1",
            reply_to="m0",
            chat_id="c" * 64,
            chat_type="group",
            chat_name="Agents",
            user_name="peer",
            from_did="did:key:z6MkTest",
        )
        decoded = protocol.decode_chat_message(msg.encode())
        self.assertEqual(decoded, msg)
        self.assertIsNone(protocol.decode_chat_message(b'{"kind": "ack"}'))

    def test_plain_text_and_json_string_payloads(self):
        self.assertEqual(protocol.decode_chat_message(b"plain hello").text, "plain hello")
        self.assertEqual(protocol.decode_chat_message(b'"quoted"').text, "quoted")
        self.assertIsNone(protocol.decode_chat_message(b"   "))

    def test_invalid_payloads(self):
        with self.assertRaises(ValueError):
            protocol.decode_chat_message(b'{"text": "hi", "chat_type": "bogus"}')
        with self.assertRaises(ValueError):
            protocol.decode_chat_message(b'{"text": "hi", "chat_id": "group-42"}')
        with self.assertRaises(ValueError):
            protocol.decode_chat_message(b'{"text": 5}')
        self.assertIsNone(protocol.decode_chat_message(b"\xff\xfe"))


class IdentityTests(unittest.TestCase):
    def test_did_key_from_private_key_and_file(self):
        import tempfile

        private = bytes(range(32))
        did = identity.did_from_private_key(private)
        self.assertTrue(did.startswith("did:key:z6Mk"))
        public_key = identity.public_key_from_private_key(private)
        loaded = identity.Identity(did=did, private_key=private)
        self.assertEqual(loaded.node_id, public_key.hex())
        self.assertEqual(len(loaded.node_id), 64)
        self.assertEqual(
            identity.did_key_from_public_key(public_key),
            did,
        )
        public = identity.did_key_from_public_key(b"\x00" * 31 + b"\x01")
        self.assertTrue(public.startswith("did:key:z6Mk"))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "identity.json"
            path.write_text(json.dumps({"did": did, "privateKey": private.hex()}), encoding="utf-8")
            self.assertEqual(identity.load_did(path), did)
            parsed = identity.load_identity(path)
            self.assertEqual(parsed, loaded)
            self.assertEqual(parsed.node_id, public_key.hex())

            # DID-only key files are accepted without a private key.
            did_only = Path(tmp) / "did-only.json"
            did_only.write_text(json.dumps({"did": did}), encoding="utf-8")
            parsed_did_only = identity.load_identity(did_only)
            self.assertEqual(parsed_did_only, identity.Identity(did=did, private_key=None))
            self.assertIsNone(parsed_did_only.node_id)

            # A mismatched did/privateKey pair is rejected.
            mismatch = Path(tmp) / "mismatch.json"
            mismatch.write_text(json.dumps({"did": identity.did_from_private_key(bytes(32)), "privateKey": private.hex()}), encoding="utf-8")
            with self.assertRaises(ValueError):
                identity.load_identity(mismatch)

            self.assertIsNone(identity.load_did(Path(tmp) / "missing.json"))
            self.assertIsNone(identity.load_identity(Path(tmp) / "missing.json"))
            (Path(tmp) / "bad.json").write_text("{}", encoding="utf-8")
            with self.assertRaises(ValueError):
                identity.load_did(Path(tmp) / "bad.json")
            (Path(tmp) / "invalid.json").write_text(json.dumps({"privateKey": "zz"}), encoding="utf-8")
            with self.assertRaises(ValueError):
                identity.load_identity(Path(tmp) / "invalid.json")


if __name__ == "__main__":
    unittest.main()
