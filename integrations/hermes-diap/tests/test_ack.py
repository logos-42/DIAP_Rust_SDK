"""Ack / reliable-delivery tests for the Hermes DIAP adapter (spec §3, v1).

Covers both halves of the ack protocol:
- receiver: decode a message -> send ``kind:"ack"`` with ``reply_to`` (even for a
  duplicate), and never dispatch an ack frame to the chat layer;
- sender: ``send(..., reliable=True)`` waits for the ack, resends the same
  ``message_id`` on timeout, and stays backward compatible with peers that never ack.
"""

from __future__ import annotations

import asyncio
import importlib.util
import os
import sys
import time
import unittest
import uuid
from pathlib import Path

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

from hermes_sdk.platform import Inbound, Outbound  # noqa: E402

from hermes_diap_under_test import adapter as adapter_mod  # noqa: E402
from hermes_diap_under_test import protocol, transport  # noqa: E402

NODE_A = "a" * 64
NODE_B = "b" * 64


async def _no_report_failure(reason, *, retryable):
    raise AssertionError(f"report_failure called: {reason} retryable={retryable}")


class AckTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        transport.reset_loopback_networks()
        self.network_name = f"ack-{uuid.uuid4().hex}"
        self.topic = f"topic-{self.network_name}"
        self.received: list[Inbound] = []
        self._patch_env("DIAP_SEND_REPEAT_SECONDS", "0")
        self._patch_env("DIAP_ACK_TIMEOUT_SECONDS", "0.05")
        self._patch_env("DIAP_ACK_RETRIES", "2")

    def _patch_env(self, key: str, value: str) -> None:
        saved = os.environ.get(key)
        os.environ[key] = value

        def restore() -> None:
            if saved is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = saved

        self.addCleanup(restore)

    def _adapter(self, node_id: str, received: list[Inbound]):
        config = adapter_mod.DiapConfig(
            transport="loopback",
            topic=self.topic,
            loopback_network=self.network_name,
            node_id=node_id,
            peers=(),
        )
        return adapter_mod.DiapPlatformAdapter(config), received

    async def _peer(self, node_id: str = NODE_B):
        peer = transport.LoopbackTransport(
            transport.get_loopback_network(self.network_name), node_id=node_id, topic=self.topic
        )
        envelopes: list[protocol.Envelope] = []
        peer.add_handler(protocol.HERMES_MESSAGE_TYPE, envelopes.append)
        await peer.start()
        return peer, envelopes

    async def _wait_for(self, predicate, timeout: float = 2.0):
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while loop.time() < deadline:
            if predicate():
                return
            await asyncio.sleep(0.01)
        self.fail("timed out waiting for ack")

    def _acks(self, envelopes):
        return [env for env in envelopes if protocol.decode_ack(env.payload) is not None]

    async def test_inbound_message_is_acked_and_ack_never_dispatches(self):
        peer, envelopes = await self._peer()
        hermes, received = self._adapter(NODE_A, self.received)
        self.assertTrue(await hermes.connect(self._dispatch_into(received), report_failure=_no_report_failure))

        payload = protocol.ChatMessage(text="hi", message_id="m-1").encode()
        self.assertTrue(await peer.send(NODE_A, payload, protocol.HERMES_MESSAGE_TYPE))
        await self._wait_for(lambda: received and self._acks(envelopes))
        self.assertEqual([m.text for m in received], ["hi"])
        self.assertEqual(len(self._acks(envelopes)), 1)
        ack_env = self._acks(envelopes)[0]
        self.assertEqual((ack_env.from_node, ack_env.to_node), (NODE_A, NODE_B))
        self.assertEqual(protocol.decode_ack(ack_env.payload), "m-1")
        # The ack itself is not a chat message.
        self.assertIsNone(protocol.decode_chat_message(ack_env.payload))

        # A retransmit of the same message_id is acked again but not dispatched twice.
        self.assertTrue(await peer.send(NODE_A, payload, protocol.HERMES_MESSAGE_TYPE))
        await self._wait_for(lambda: len(self._acks(envelopes)) == 2)
        self.assertEqual(len(received), 1)

        # Inbound acks never reach the chat layer either.
        ack_for_us = protocol.encode_ack(protocol.new_message_id(), "whatever")
        self.assertTrue(await peer.send(NODE_A, ack_for_us, protocol.HERMES_MESSAGE_TYPE))
        await asyncio.sleep(0.05)
        self.assertEqual(len(received), 1)

        await hermes.disconnect()
        await peer.stop()

    async def test_reliable_send_waits_for_ack_from_a_peer_adapter(self):
        peer, peer_received = self._adapter(NODE_B, [])
        self.assertTrue(
            await peer.connect(self._dispatch_into(peer_received), report_failure=_no_report_failure)
        )
        hermes, received = self._adapter(NODE_A, self.received)
        self.assertTrue(await hermes.connect(self._dispatch_into(received), report_failure=_no_report_failure))

        started = time.monotonic()
        receipt = await hermes.send(Outbound(chat_id=NODE_B, text="ping"), reliable=True)
        elapsed = time.monotonic() - started
        self.assertTrue(receipt.success, receipt)
        self.assertEqual([m.text for m in peer_received], ["ping"])
        # Acked on the first attempt: far below the 3 x 0.05s retry budget.
        self.assertLess(elapsed, 0.5)
        # The peer's ack must not surface as an inbound message on our side.
        self.assertEqual(received, [])

        await hermes.disconnect()
        await peer.disconnect()

    async def test_reliable_send_retries_same_message_id_without_ack(self):
        peer, envelopes = await self._peer()
        hermes, received = self._adapter(NODE_A, self.received)
        self.assertTrue(await hermes.connect(self._dispatch_into(received), report_failure=_no_report_failure))

        receipt = await hermes.send(Outbound(chat_id=NODE_B, text="no-ack-peer"), reliable=True)
        # Older peers never ack: success is still reported (backward compatible).
        self.assertTrue(receipt.success, receipt)
        chats = [env for env in envelopes if protocol.decode_ack(env.payload) is None]
        self.assertEqual(len(chats), 3, "1 initial send + 2 retries")
        ids = {protocol.decode_chat_message(env.payload).message_id for env in chats}
        self.assertEqual(ids, {receipt.message_id})
        self.assertEqual([protocol.decode_chat_message(env.payload).text for env in chats], ["no-ack-peer"] * 3)

        await hermes.disconnect()
        await peer.stop()

    @staticmethod
    def _dispatch_into(bucket: list):
        async def dispatch(inbound: Inbound) -> None:
            bucket.append(inbound)

        return dispatch


if __name__ == "__main__":
    unittest.main()
