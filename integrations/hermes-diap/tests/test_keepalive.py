"""Regression tests for the DIAP_KEEPALIVE_SECONDS knob on IrohGossipTransport."""

from __future__ import annotations

import asyncio
import importlib.util
import os
import sys
import unittest
from pathlib import Path

PLUGIN_DIR = Path(__file__).resolve().parents[1]


def _load_pkg():
    name = "hermes_diap_keepalive_under_test"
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

from hermes_diap_keepalive_under_test import transport  # noqa: E402


class KeepaliveTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self._saved = os.environ.get("DIAP_KEEPALIVE_SECONDS")
        self.addCleanup(self._restore)

    def _restore(self):
        if self._saved is None:
            os.environ.pop("DIAP_KEEPALIVE_SECONDS", None)
        else:
            os.environ["DIAP_KEEPALIVE_SECONDS"] = self._saved

    def _transport(self):
        tr = transport.IrohGossipTransport()
        tr._running = True
        calls = {"sync": 0, "resub": 0}

        async def fake_sync():
            calls["sync"] += 1

        async def fake_resub():
            calls["resub"] += 1

        tr._sync_peer_file = fake_sync
        tr._resubscribe = fake_resub
        return tr, calls

    async def test_zero_disables_the_loop(self):
        os.environ["DIAP_KEEPALIVE_SECONDS"] = "0"
        tr, calls = self._transport()
        await asyncio.wait_for(tr._keepalive_loop(), timeout=0.5)
        self.assertEqual(calls, {"sync": 0, "resub": 0})

    async def test_positive_interval_syncs_peers_file_only(self):
        # Re-subscribing on every tick dropped inbound neighbour state (keepalive on ->
        # no inbound frames); the tick must only re-read the peers file.
        os.environ["DIAP_KEEPALIVE_SECONDS"] = "0.01"
        tr, calls = self._transport()
        task = asyncio.create_task(tr._keepalive_loop())
        await asyncio.sleep(0.06)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertGreaterEqual(calls["sync"], 1)
        self.assertEqual(calls["resub"], 0, "keepalive must not resubscribe")

    async def test_invalid_value_falls_back_to_60s(self):
        os.environ["DIAP_KEEPALIVE_SECONDS"] = "not-a-number"
        tr, calls = self._transport()
        task = asyncio.create_task(tr._keepalive_loop())
        await asyncio.sleep(0.05)
        self.assertFalse(task.done(), "invalid value should not spin the loop")
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(calls, {"sync": 0, "resub": 0})
