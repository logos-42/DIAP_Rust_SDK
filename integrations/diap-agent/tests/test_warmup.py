"""Regression tests for the DIAP_WARMUP_SECONDS knob in diap_service."""

from __future__ import annotations

import os
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import diap_service  # noqa: E402


class WarmupTests(unittest.TestCase):
    def setUp(self):
        self._saved = os.environ.get("DIAP_WARMUP_SECONDS")
        self.addCleanup(self._restore)

    def _restore(self):
        if self._saved is None:
            os.environ.pop("DIAP_WARMUP_SECONDS", None)
        else:
            os.environ["DIAP_WARMUP_SECONDS"] = self._saved

    def test_default_is_four_seconds(self):
        os.environ.pop("DIAP_WARMUP_SECONDS", None)
        self.assertEqual(diap_service.warmup_seconds(), 4.0)

    def test_env_override(self):
        os.environ["DIAP_WARMUP_SECONDS"] = "0"
        self.assertEqual(diap_service.warmup_seconds(), 0.0)
        os.environ["DIAP_WARMUP_SECONDS"] = "2.5"
        self.assertEqual(diap_service.warmup_seconds(), 2.5)

    def test_negative_and_invalid_fall_back(self):
        os.environ["DIAP_WARMUP_SECONDS"] = "-3"
        self.assertEqual(diap_service.warmup_seconds(), 0.0)
        os.environ["DIAP_WARMUP_SECONDS"] = "nope"
        self.assertEqual(diap_service.warmup_seconds(), 4.0)


if __name__ == "__main__":
    unittest.main()
