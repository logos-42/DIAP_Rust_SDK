"""Regression tests for the dynamic peers file (``DIAP_PEERS_FILE``).

A new bridge can be added to a running gateway without a restart: the transport
re-reads the peers file at start and on every keepalive tick, and registers any
peer that is not known yet via ``connect_peer``. These tests pin that behaviour
with a stubbed ``connect_peer`` (no iroh node required).
"""

from __future__ import annotations

import asyncio
import importlib.util
import os
import sys
import tempfile
import unittest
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

from hermes_diap_under_test import transport  # noqa: E402

NODE_B = "b" * 64
NODE_C = "c" * 64
SPEC_B = f"{NODE_B}@https://aps1-1.relay.iroh.network."
SPEC_C = f"{NODE_C}@https://use1-1.relay.iroh.network."


class PeersFileTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "diap_peers.txt"
        self.addCleanup(os.environ.pop, "DIAP_PEERS_FILE", None)
        os.environ["DIAP_PEERS_FILE"] = str(self.path)

    def _transport(self):
        """An unstarted iroh transport whose connect_peer only records calls."""
        tr = transport.IrohGossipTransport()
        calls: list[str] = []

        async def fake_connect(spec: str) -> bool:
            parsed = transport.parse_peer_address(spec)
            tr._peers[parsed.node_id] = parsed
            calls.append(spec)
            return True

        async def noop_resubscribe() -> None:
            return None

        tr.connect_peer = fake_connect
        tr._resubscribe = noop_resubscribe
        return tr, calls

    async def test_sync_adds_only_new_valid_peers(self):
        tr, calls = self._transport()
        self.path.write_text(
            "\n".join(
                [
                    "# peers added by the operator",
                    "",
                    "not-a-node-id",
                    SPEC_B,
                    SPEC_B,  # duplicate in the same pass
                ]
            )
            + "\n",
            encoding="utf-8",
        )

        await tr._sync_peer_file()
        self.assertEqual(calls, [SPEC_B], "valid peer registered once, bad lines skipped")
        self.assertIn(NODE_B, tr._peers)

        # A second pass re-registers the known peer (add_node_addr only; the
        # real connect_peer does not resubscribe a known peer).
        await tr._sync_peer_file()
        self.assertEqual(calls, [SPEC_B, SPEC_B])

        # Appending a new peer registers it; the known peer is re-registered.
        with self.path.open("a", encoding="utf-8") as fh:
            fh.write(SPEC_C + "\n")
        await tr._sync_peer_file()
        self.assertEqual(calls, [SPEC_B, SPEC_B, SPEC_B, SPEC_C])
        self.assertIn(NODE_C, tr._peers)

        # A missing file is not an error (peers may come from DIAP_PEERS only).
        self.path.unlink()
        await tr._sync_peer_file()
        self.assertEqual(calls, [SPEC_B, SPEC_B, SPEC_B, SPEC_C])

    async def test_keepalive_loop_picks_up_a_new_peer(self):
        self.path.write_text(SPEC_B + "\n", encoding="utf-8")
        self.addCleanup(os.environ.pop, "DIAP_KEEPALIVE_SECONDS", None)
        os.environ["DIAP_KEEPALIVE_SECONDS"] = "0.05"

        tr, calls = self._transport()
        tr._running = True
        task = asyncio.create_task(tr._keepalive_loop())
        try:
            # First tick: the peer that was already in the file gets registered.
            deadline = asyncio.get_running_loop().time() + 2.0
            while str(SPEC_B) not in calls and asyncio.get_running_loop().time() < deadline:
                await asyncio.sleep(0.01)
            self.assertIn(SPEC_B, calls)

            # New peer appended by the operator is picked up on a later tick.
            with self.path.open("a", encoding="utf-8") as fh:
                fh.write(SPEC_C + "\n")
            while str(SPEC_C) not in calls and asyncio.get_running_loop().time() < deadline + 2.0:
                await asyncio.sleep(0.01)
            self.assertIn(SPEC_C, calls)
        finally:
            tr._running = False
            await asyncio.wait_for(task, timeout=2.0)

    def test_peers_file_path_defaults_to_hermes_home(self):
        saved = {k: os.environ.pop(k, None) for k in ("DIAP_PEERS_FILE", "HERMES_HOME")}
        try:
            os.environ["HERMES_HOME"] = "/tmp/hermes-home-test"
            self.assertEqual(transport._peers_file_path(), "/tmp/hermes-home-test/diap_peers.txt")
        finally:
            os.environ.pop("DIAP_PEERS_FILE", None)
            os.environ.pop("HERMES_HOME", None)
            for key, value in saved.items():
                if value is not None:
                    os.environ[key] = value


if __name__ == "__main__":
    unittest.main()
