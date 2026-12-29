"""Optional real-iroh end-to-end test for the Hermes DIAP plugin.

Skipped unless ``DIAP_RUN_IROH_TESTS=1`` and ``iroh==0.31.0`` is importable. It starts
two in-memory iroh nodes, pins their IDs to Ed25519 identities, registers their
addresses as bootstrap peers, and exchanges Hermes turns over real gossip. Requires
outbound UDP and (for address exchange here) the public iroh relay, so it is not part
of the offline default suite.
"""

from __future__ import annotations

import asyncio
import gc
import importlib.util
import json
import os
import sys
import tempfile
import unittest
import uuid
from pathlib import Path

PLUGIN_DIR = Path(__file__).resolve().parents[1]
PACKAGE_NAME = "hermes_diap_iroh_integration"


def _load_plugin():
    module = sys.modules.get(PACKAGE_NAME)
    if module is not None:
        return module
    spec = importlib.util.spec_from_file_location(
        PACKAGE_NAME, PLUGIN_DIR / "__init__.py", submodule_search_locations=[str(PLUGIN_DIR)]
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules[PACKAGE_NAME] = module
    spec.loader.exec_module(module)
    return module


def _iroh_available() -> bool:
    if os.environ.get("DIAP_RUN_IROH_TESTS") != "1":
        return False
    try:
        return importlib.util.find_spec("iroh") is not None
    except (ImportError, ValueError):
        return False


@unittest.skipUnless(_iroh_available(), "set DIAP_RUN_IROH_TESTS=1 with iroh==0.31.0 installed")
class IrohIntegrationTests(unittest.IsolatedAsyncioTestCase):
    async def test_two_adapters_exchange_messages_over_real_iroh(self):
        _load_plugin()
        from hermes_diap_iroh_integration import adapter as adapter_mod
        from hermes_diap_iroh_integration import identity as identity_mod
        from hermes_sdk.platform import Outbound

        received_a: list = []
        received_b: list = []

        async def report_failure(reason, *, retryable):
            raise AssertionError(f"unexpected report_failure: {reason} retryable={retryable}")

        async def dispatch_a(message):
            received_a.append(message)

        async def dispatch_b(message):
            received_b.append(message)

        topic = f"hermes-diap-iroh-test-{uuid.uuid4().hex}"
        private_a, private_b = bytes(range(32)), bytes(range(1, 33))
        did_a = identity_mod.did_from_private_key(private_a)
        did_b = identity_mod.did_from_private_key(private_b)
        node_a = identity_mod.public_key_from_private_key(private_a).hex()
        node_b = identity_mod.public_key_from_private_key(private_b).hex()

        with tempfile.TemporaryDirectory(prefix="hermes-diap-id-", dir="/tmp/opencode") as tmp:
            a_file = Path(tmp) / "a.json"
            b_file = Path(tmp) / "b.json"
            a_file.write_text(json.dumps({"privateKey": private_a.hex(), "did": did_a}), encoding="utf-8")
            b_file.write_text(json.dumps({"privateKey": private_b.hex(), "did": did_b}), encoding="utf-8")

            a = adapter_mod.DiapPlatformAdapter(
                adapter_mod.DiapConfig(transport="iroh", topic=topic, identity_file=str(a_file))
            )
            b = adapter_mod.DiapPlatformAdapter(
                adapter_mod.DiapConfig(transport="iroh", topic=topic, identity_file=str(b_file))
            )
            self.assertTrue(await a.connect(dispatch_a, report_failure=report_failure))
            self.assertTrue(await b.connect(dispatch_b, report_failure=report_failure))
            # The iroh node ID is derived from the Ed25519 identity key, so it is stable
            # across restarts and matches the key's did:key.
            self.assertEqual(a.node_id, node_a)
            self.assertEqual(b.node_id, node_b)
            try:
                self.assertTrue(await a.transport.connect_peer(b.peer_addr))
                self.assertTrue(await b.transport.connect_peer(a.peer_addr))
                await asyncio.sleep(2.0)

                receipt = None
                for attempt in range(5):
                    receipt = await a.send(Outbound(chat_id=b.node_id, text=f"hello B #{attempt}", thread_id="t-1"))
                    if receipt.success:
                        break
                    await asyncio.sleep(1.0)
                self.assertIsNotNone(receipt)
                self.assertTrue(receipt.success, receipt)
                await self._wait_for(lambda: received_b)
                self.assertTrue(received_b[0].text.startswith("hello B #"))
                self.assertEqual(received_b[0].user_id, node_a)
                self.assertEqual(received_b[0].user_id_alt, did_a)
                self.assertEqual(received_b[0].chat_id, node_a)
                self.assertEqual(received_b[0].thread_id, "t-1")

                reply = await b.send(Outbound(chat_id=a.node_id, text="hello A reply", reply_to=received_b[0].message_id))
                self.assertTrue(reply.success, reply)
                await self._wait_for(lambda: received_a)
                self.assertEqual(received_a[0].text, "hello A reply")
                self.assertEqual(received_a[0].user_id_alt, did_b)
                self.assertEqual(received_a[0].reply_to, received_b[0].message_id)
            finally:
                await a.disconnect()
                await b.disconnect()
                # Let iroh's UniFFI futures settle on this loop before the test loop closes.
                del a, b
                gc.collect()
                await asyncio.sleep(0.2)

    async def _wait_for(self, predicate, timeout: float = 15.0) -> None:
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while loop.time() < deadline:
            if predicate():
                return
            await asyncio.sleep(0.1)
        self.fail("timed out waiting for real iroh message")


if __name__ == "__main__":
    unittest.main()
