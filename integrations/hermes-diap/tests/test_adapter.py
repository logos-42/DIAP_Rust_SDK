"""Adapter and transport tests using the in-process loopback DIAP network."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import unittest
import uuid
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

from hermes_sdk.platform import ChatInfo, HomeChat, Inbound, Media, Outbound, PlatformSettings  # noqa: E402

from hermes_diap_under_test import adapter as adapter_mod  # noqa: E402
from hermes_diap_under_test import protocol, transport  # noqa: E402

NODE_A = "a" * 64
NODE_B = "b" * 64
NODE_C = "c" * 64


class FakeSecrets:
    def __init__(self, values=None):
        self.values = dict(values or {})

    def get(self, name):
        return self.values.get(name)


class FakeServices:
    def __init__(self, values=None):
        self.secrets = FakeSecrets(values)


async def _no_report_failure(reason, *, retryable):
    raise AssertionError(f"report_failure called: {reason} retryable={retryable}")


class LoopbackAdapterTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        transport.reset_loopback_networks()
        # Hermetic: a gateway environment may enable the repeat broadcast
        # (DIAP_SEND_REPEAT_SECONDS), which would double every outbound message.
        saved_repeat = os.environ.get("DIAP_SEND_REPEAT_SECONDS")
        os.environ["DIAP_SEND_REPEAT_SECONDS"] = "0"
        self.addCleanup(
            lambda: os.environ.pop("DIAP_SEND_REPEAT_SECONDS", None)
            if saved_repeat is None
            else os.environ.__setitem__("DIAP_SEND_REPEAT_SECONDS", saved_repeat)
        )
        self.network_name = f"test-{uuid.uuid4().hex}"
        self.topic = f"topic-{self.network_name}"
        self.received: list[Inbound] = []

    async def _dispatch(self, inbound: Inbound) -> None:
        self.received.append(inbound)

    async def _wait_for(self, predicate, timeout=2.0):
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while loop.time() < deadline:
            if predicate():
                return
            await asyncio.sleep(0.01)
        self.fail("timed out waiting for DIAP message")

    def _adapter(self, *, node_id=NODE_A, **overrides):
        config = adapter_mod.DiapConfig(
            transport="loopback",
            topic=overrides.pop("topic", self.topic),
            loopback_network=self.network_name,
            node_id=node_id,
            peers=overrides.pop("peers", ()),
            **overrides,
        )
        return adapter_mod.DiapPlatformAdapter(config)

    async def test_loopback_round_trip_with_did(self):
        import tempfile

        from hermes_diap_under_test import identity

        with tempfile.TemporaryDirectory() as tmp:
            identity_path = Path(tmp) / "identity.json"
            private = bytes(range(32))
            did = identity.did_from_private_key(private)
            identity_path.write_text(json.dumps({"privateKey": private.hex(), "did": did}), encoding="utf-8")

            peer = transport.LoopbackTransport(
                transport.get_loopback_network(self.network_name), node_id=NODE_B, topic=self.topic
            )
            peer_envelopes: list[protocol.Envelope] = []

            def on_peer(env):
                peer_envelopes.append(env)

            peer.add_handler(protocol.HERMES_MESSAGE_TYPE, on_peer)
            await peer.start()

            hermes = self._adapter(peers=(NODE_B,), identity_file=str(identity_path))
            self.assertTrue(await hermes.connect(self._dispatch, report_failure=_no_report_failure))
            self.assertEqual(hermes.node_id, NODE_A)
            self.assertIn(NODE_A, transport.get_loopback_network(self.network_name).node_ids)

            # Peer -> Hermes
            payload = protocol.ChatMessage(
                text="hello from peer",
                message_id="peer-1",
                thread_id="thread-7",
                reply_to="prev",
                chat_name="Peer B",
                user_name="Bob",
                from_did="did:key:z6MkPeer",
            ).encode()
            self.assertTrue(await peer.send(NODE_A, payload, protocol.HERMES_MESSAGE_TYPE))
            await self._wait_for(lambda: self.received)
            inbound = self.received[0]
            self.assertEqual(inbound.chat_id, NODE_B)
            self.assertEqual(inbound.user_id, NODE_B)
            self.assertEqual(inbound.user_id_alt, "did:key:z6MkPeer")
            self.assertEqual(inbound.text, "hello from peer")
            self.assertEqual(inbound.message_id, "peer-1")
            self.assertEqual(inbound.thread_id, "thread-7")
            self.assertEqual(inbound.reply_to, "prev")
            self.assertEqual(inbound.chat_type, "dm")
            self.assertEqual(inbound.chat_name, "Peer B")
            self.assertEqual(inbound.user_name, "Bob")

            # Hermes acks the inbound message (spec §3) before replying.
            acks = [env for env in peer_envelopes if protocol.decode_ack(env.payload) is not None]
            self.assertEqual(len(acks), 1)
            self.assertEqual(protocol.decode_ack(acks[0].payload), "peer-1")
            self.assertEqual((acks[0].from_node, acks[0].to_node), (NODE_A, NODE_B))

            # Hermes -> Peer
            chat_envelopes = [env for env in peer_envelopes if protocol.decode_ack(env.payload) is None]
            receipt = await hermes.send(
                Outbound(chat_id=f"diap:{NODE_B}", text="hi back", reply_to="peer-1", thread_id="thread-7")
            )
            self.assertTrue(receipt.success, receipt)
            self.assertTrue(receipt.message_id and receipt.message_id.startswith("hermes-"))
            chat_envelopes = [env for env in peer_envelopes if protocol.decode_ack(env.payload) is None]
            self.assertEqual(len(chat_envelopes), 1)
            envelope = chat_envelopes[0]
            self.assertEqual(envelope.from_node, NODE_A)
            self.assertEqual(envelope.to_node, NODE_B)
            self.assertEqual(envelope.msg_type, protocol.HERMES_MESSAGE_TYPE)
            decoded = protocol.decode_chat_message(envelope.payload)
            self.assertEqual(decoded.text, "hi back")
            self.assertEqual(decoded.reply_to, "peer-1")
            self.assertEqual(decoded.thread_id, "thread-7")
            self.assertEqual(decoded.from_did, did)
            self.assertEqual(decoded.message_id, receipt.message_id)

            info = await hermes.get_chat_info(NODE_B)
            self.assertEqual(info, ChatInfo("Peer B", "dm"))
            self.assertEqual(await hermes.get_chat_info("not-a-node"), ChatInfo("not-a-node", "dm"))

            await hermes.disconnect()
            self.assertNotIn(NODE_A, transport.get_loopback_network(self.network_name).node_ids)
            self.assertFalse((await hermes.send(Outbound(chat_id=NODE_B, text="late"))).success)
            await peer.stop()

    async def test_filtering_group_plain_text_and_malformed_payloads(self):
        peer = transport.LoopbackTransport(
            transport.get_loopback_network(self.network_name), node_id=NODE_B, topic=self.topic
        )
        await peer.start()
        hermes = self._adapter()
        await hermes.connect(self._dispatch, report_failure=_no_report_failure)

        # Wrong destination: ignored.
        await peer.send(NODE_C, b"for someone else", protocol.HERMES_MESSAGE_TYPE)
        # Message from self: ignored.
        hermes.transport._node_id = NODE_A
        # Non-chat JSON: ignored.
        await peer.send(NODE_A, b'{"kind": "ack", "id": "1"}', protocol.HERMES_MESSAGE_TYPE)
        # Malformed chat JSON: ignored, listener stays healthy.
        await peer.send(NODE_A, b'{"text": 42}', protocol.HERMES_MESSAGE_TYPE)
        # Unroutable group chat ID: ignored, because Hermes could not reply to it.
        await peer.send(NODE_A, b'{"text": "hi", "chat_type": "group", "chat_id": "group-42"}', protocol.HERMES_MESSAGE_TYPE)
        # Wrong message type: ignored.
        await peer.send(NODE_A, b"wrong type", "something.else")
        await asyncio.sleep(0.05)
        self.assertEqual(self.received, [])

        # Plain UTF-8 text is accepted as a DM from the sender.
        await peer.send(NODE_A, "plain over diap".encode(), protocol.HERMES_MESSAGE_TYPE)
        await self._wait_for(lambda: self.received)
        self.assertEqual(self.received[-1].text, "plain over diap")
        self.assertEqual(self.received[-1].chat_id, NODE_B)

        # Group chat overrides the conversation ID with the group node ID and keeps the sender as user.
        group = protocol.ChatMessage(
            text="group hi",
            message_id="g1",
            chat_id=NODE_C,
            chat_type="group",
            chat_name="Ops",
        ).encode()
        await peer.send(NODE_A, group, protocol.HERMES_MESSAGE_TYPE)
        await self._wait_for(lambda: len(self.received) == 2)
        inbound = self.received[-1]
        self.assertEqual((inbound.chat_id, inbound.user_id, inbound.chat_type, inbound.chat_name), (NODE_C, NODE_B, "group", "Ops"))

        # Hermes can reply to that group through its node ID.
        reply = await hermes.send(Outbound(chat_id=NODE_C, text="group reply"))
        self.assertTrue(reply.success, reply)

        await hermes.disconnect()
        await peer.stop()

    async def test_send_validation_and_disconnected_state(self):
        hermes = self._adapter()
        before = await hermes.send(Outbound(chat_id=NODE_B, text="x"))
        self.assertFalse(before.success)
        self.assertTrue(before.never_sent)
        self.assertEqual(await hermes.get_chat_info(NODE_B), ChatInfo(f"DIAP {NODE_B[:8]}", "dm"))

        await hermes.connect(self._dispatch, report_failure=_no_report_failure)
        media_receipt = await hermes.send(Outbound(chat_id=NODE_B, text="x", payload=Media("image", "/tmp/x.png")))
        self.assertEqual((media_receipt.success, media_receipt.permanent), (False, True))
        bad_id = await hermes.send(Outbound(chat_id="peer-b", text="x"))
        self.assertEqual((bad_id.success, bad_id.permanent), (False, True))
        empty = await hermes.send(Outbound(chat_id=NODE_B, text=""))
        self.assertEqual((empty.success, empty.permanent), (False, True))
        await hermes.disconnect()

    async def test_other_topic_is_isolated(self):
        peer = transport.LoopbackTransport(
            transport.get_loopback_network(self.network_name), node_id=NODE_B, topic="another-topic"
        )
        await peer.start()
        hermes = self._adapter()
        await hermes.connect(self._dispatch, report_failure=_no_report_failure)
        await peer.send(NODE_A, b"cross-topic", protocol.HERMES_MESSAGE_TYPE)
        await asyncio.sleep(0.05)
        self.assertEqual(self.received, [])
        await hermes.disconnect()
        await peer.stop()

    async def test_connect_rejects_unknown_transport_backend(self):
        bad = adapter_mod.DiapPlatformAdapter(
            adapter_mod.DiapConfig(transport="bogus", loopback_network=self.network_name)
        )
        self.assertFalse(await bad.connect(self._dispatch, report_failure=_no_report_failure))
        self.assertIsNone(bad.transport)

    async def test_loopback_identity_pins_node_id_and_did(self):
        import tempfile

        from hermes_diap_under_test import identity

        private = bytes(range(1, 33))
        with tempfile.TemporaryDirectory() as tmp:
            identity_path = Path(tmp) / "identity.json"
            identity_path.write_text(json.dumps({"privateKey": private.hex()}), encoding="utf-8")
            adapter = adapter_mod.DiapPlatformAdapter(
                adapter_mod.DiapConfig(
                    transport="loopback",
                    topic=self.topic,
                    loopback_network=self.network_name,
                    identity_file=str(identity_path),
                )
            )
            await adapter.connect(self._dispatch, report_failure=_no_report_failure)
            self.assertEqual(adapter.node_id, identity.public_key_from_private_key(private).hex())
            self.assertEqual(adapter._did, identity.did_from_private_key(private))
            await adapter.disconnect()

            # A missing identity file is not an error: the loopback transport falls back
            # to a random node ID and messages carry no DID.
            missing = adapter_mod.DiapPlatformAdapter(
                adapter_mod.DiapConfig(
                    transport="loopback",
                    topic=self.topic,
                    loopback_network=self.network_name,
                    identity_file=str(Path(tmp) / "missing.json"),
                )
            )
            await missing.connect(self._dispatch, report_failure=_no_report_failure)
            self.assertEqual(len(missing.node_id), 64)
            self.assertIsNone(missing._did)
            await missing.disconnect()


class ConfigTests(unittest.IsolatedAsyncioTestCase):
    def test_seed_config_and_availability(self):
        services = FakeServices(
            {
                "DIAP_PEERS": f" {NODE_B} , {NODE_C}@https://relay.example. ",
                "DIAP_TRANSPORT": "LOOPBACK",
                "DIAP_TOPIC": "topic-x",
                "DIAP_IDENTITY_FILE": "/tmp/id.json",
                "DIAP_LOOPBACK_NETWORK": "net-1",
            }
        )
        seeded = adapter_mod.seed_from_env(services)
        self.assertEqual(seeded["peers"], [NODE_B, f"{NODE_C}@https://relay.example."])
        self.assertEqual(seeded["transport"], "loopback")

        settings = PlatformSettings(extra=seeded)
        cfg = adapter_mod.config_from_sources(services, settings)
        self.assertEqual(cfg.peers, (NODE_B, f"{NODE_C}@https://relay.example."))
        self.assertEqual(cfg.transport, "loopback")
        self.assertEqual(cfg.topic, "topic-x")
        self.assertEqual(cfg.loopback_network, "net-1")
        self.assertTrue(adapter_mod.is_configured(services, settings))
        self.assertTrue(adapter_mod.is_available(services, settings))

        # Explicit platforms.diap.extra wins over env.
        explicit = adapter_mod.config_from_sources(
            services,
            PlatformSettings(extra={"transport": "auto", "topic": "from-yaml", "peers": [NODE_A]}),
        )
        self.assertEqual((explicit.transport, explicit.topic, explicit.peers), ("auto", "from-yaml", (NODE_A,)))

        # Nothing configured stays disabled.
        empty = PlatformSettings(extra={})
        self.assertFalse(adapter_mod.is_configured(FakeServices(), empty))
        self.assertFalse(adapter_mod.is_configured(None, None))
        self.assertTrue(adapter_mod.is_available(None, PlatformSettings(extra={"transport": "loopback"})))
        self.assertFalse(adapter_mod.is_available(None, PlatformSettings(extra={"transport": "bogus"})))
        # A home channel alone counts as configured (cron delivery target).
        self.assertTrue(
            adapter_mod.is_configured(
                FakeServices(), PlatformSettings(extra={}, home_channel=HomeChat(NODE_B))
            )
        )


if __name__ == "__main__":
    unittest.main()
