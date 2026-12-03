#!/usr/bin/env python3
"""TDD unit tests for capri-vision-stream (XDG Desktop Portal ScreenCast restore_token,
GStreamer pipewiresrc pipeline builder, and lock-free CVR1 ring buffer)."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import os
import stat
import struct
import sys
import tempfile
import unittest
from pathlib import Path


def _load_stream():
    path = Path(__file__).resolve().parent / "capri-vision-stream"
    loader = importlib.machinery.SourceFileLoader("capri_vision_stream_mod", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = mod
    loader.exec_module(mod)
    return mod


class CapriVisionStreamTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mod = _load_stream()

    def test_restore_token_save_sets_0600_and_loads_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tok_path = Path(td) / "screencast.token"
            self.assertEqual(self.mod.load_restore_token(tok_path), "")
            self.mod.save_restore_token(tok_path, "tok-abc-123")
            mode = stat.S_IMODE(tok_path.stat().st_mode)
            self.assertEqual(mode, 0o600)
            self.assertEqual(self.mod.load_restore_token(tok_path), "tok-abc-123")

    def test_build_gst_pipeline_spec_validates_inputs(self) -> None:
        pipe = self.mod.build_gst_pipeline_spec(fd=9, node_id=42, max_fps=60)
        self.assertIn("pipewiresrc fd=9 path=42", pipe)
        self.assertIn("max-buffers=1 drop=true sync=false", pipe)
        self.assertIn("framerate=60/1", pipe)
        with self.assertRaises(ValueError):
            self.mod.build_gst_pipeline_spec(fd=-1, node_id=42, max_fps=60)
        with self.assertRaises(ValueError):
            self.mod.build_gst_pipeline_spec(fd=9, node_id=0, max_fps=60)

    def test_write_ring_frame_bytes_atomic_format(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ring = Path(td) / "live.ring"
            rgb = bytes([10, 20, 30] * (8 * 4))
            self.mod.write_ring_frame_bytes(ring, 8, 4, rgb, seq=12)
            raw = ring.read_bytes()
            magic, w, h, ch, seq, ts = struct.unpack(self.mod.RING_HEADER_FMT, raw[: self.mod.RING_HEADER_SIZE])
            self.assertEqual(magic, b"CVR1")
            self.assertEqual((w, h, ch, seq), (8, 4, 3, 12))
            self.assertGreater(ts, 0.0)
            self.assertEqual(raw[self.mod.RING_HEADER_SIZE :], rgb)
            self.assertEqual(stat.S_IMODE(ring.stat().st_mode), 0o600)


if __name__ == "__main__":
    unittest.main()
