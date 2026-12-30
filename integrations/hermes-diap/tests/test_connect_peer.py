"""connect_peer must only re-subscribe the first time a peer is registered."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

PLUGIN_DIR = Path(__file__).resolve().parents[1]


def _load_pkg():
    name = "hermes_diap_connect_peer_under_test"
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

from hermes_diap_connect_peer_under_test import transport  # noqa: E402

NODE_B = "b" * 64
SPEC_B = f"{NODE_B}@https://aps1-1.relay.iroh.network."


class _FakeNet:
    def __init__(self):
        self.added = []

    async def add_node_addr(self, addr):
        self.added.append(addr)


class _FakePublicKey:
    @staticmethod
    def from_string(value):
        return value


class _FakeIroh:
    PublicKey = _FakePublicKey

    @staticmethod
    def NodeAddr(public_key, relay, direct):
        return {"public_key": public_key, "relay": relay, "direct": direct}


class ConnectPeerSubscribeTests(unittest.IsolatedAsyncioTestCase):
    async def test_resubscribes_only_on_first_registration(self):
        tr = transport.IrohGossipTransport()
        tr._running = True
        tr._net = _FakeNet()
        tr._iroh_module = _FakeIroh()
        tr._node_id = "a" * 64
        tr._relay_url = "https://aps1-1.relay.iroh.network."
        calls = {"resub": 0}

        async def fake_resubscribe():
            calls["resub"] += 1

        tr._resubscribe = fake_resubscribe

        self.assertTrue(await tr.connect_peer(SPEC_B))
        self.assertEqual(calls["resub"], 1)
        # Re-registering a known peer (the outbound re-register path) must NOT resubscribe:
        # cancelling the live sender drops neighbour state and breaks delivery.
        self.assertTrue(await tr.connect_peer(SPEC_B))
        self.assertEqual(calls["resub"], 1)
        self.assertEqual(len(tr._net.added), 2)


if __name__ == "__main__":
    unittest.main()
