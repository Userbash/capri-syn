#!/usr/bin/env python3
"""Unit & integration tests for capri-vision (Wayland capture, Pillow optimization,
frame differencing, OpenAI Chat/Responses vision client, caching, and MCP stdio)."""

from __future__ import annotations

import base64
import importlib.machinery
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from PIL import Image


def _load_capri_vision():
    path = Path(__file__).resolve().parent / "capri-vision"
    loader = importlib.machinery.SourceFileLoader("capri_vision_mod", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = mod
    loader.exec_module(mod)
    return mod


def _make_png_bytes(size: tuple[int, int] = (320, 200), color: tuple[int, int, int] = (20, 120, 220), mode: str = "RGB") -> bytes:
    buf = io.BytesIO()
    if mode == "RGBA":
        img = Image.new("RGBA", size, (*color, 255))
    else:
        img = Image.new("RGB", size, color)
    img.save(buf, format="PNG")
    return buf.getvalue()


class CapriVisionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mod = _load_capri_vision()

    def setUp(self) -> None:
        self.mod.clear_vision_cache()

    def test_optimize_image_downscales_and_converts_rgba_to_jpeg(self) -> None:
        raw_png = _make_png_bytes(size=(2560, 1440), color=(40, 180, 90), mode="RGBA")
        data_url, meta = self.mod.optimize_image_bytes(raw_png, max_dim=1280, quality=80)
        self.assertTrue(data_url.startswith("data:image/jpeg;base64,"))
        self.assertEqual(meta["orig_width"], 2560)
        self.assertEqual(meta["orig_height"], 1440)
        self.assertLessEqual(meta["width"], 1280)
        self.assertLessEqual(meta["height"], 720)
        self.assertEqual(meta["width"], 1280)
        self.assertEqual(meta["height"], 720)
        decoded = base64.b64decode(data_url.split(",", 1)[1])
        with Image.open(io.BytesIO(decoded)) as out_img:
            self.assertEqual(out_img.format, "JPEG")
            self.assertEqual(out_img.mode, "RGB")
            self.assertEqual(out_img.size, (1280, 720))

    def test_optimize_image_preserves_small_image_dimensions(self) -> None:
        raw_png = _make_png_bytes(size=(320, 200), color=(200, 50, 50), mode="RGB")
        data_url, meta = self.mod.optimize_image_bytes(raw_png, max_dim=1280, quality=82)
        self.assertEqual((meta["width"], meta["height"]), (320, 200))
        self.assertTrue(data_url.startswith("data:image/jpeg;base64,"))

    def test_frame_diff_mad_identical_and_changed(self) -> None:
        a = _make_png_bytes(size=(320, 180), color=(10, 10, 10))
        b = _make_png_bytes(size=(320, 180), color=(10, 10, 10))
        c = _make_png_bytes(size=(320, 180), color=(210, 210, 210))
        self.assertAlmostEqual(self.mod.compute_frame_diff_mad(a, b), 0.0, places=3)
        self.assertGreater(self.mod.compute_frame_diff_mad(a, c), 150.0)

    def test_select_distinct_frames_deduplicates_static_burst(self) -> None:
        f1 = _make_png_bytes(size=(200, 120), color=(20, 20, 20))
        f2 = _make_png_bytes(size=(200, 120), color=(20, 20, 20))
        f3 = _make_png_bytes(size=(200, 120), color=(220, 40, 40))
        f4 = _make_png_bytes(size=(200, 120), color=(220, 40, 40))
        kept = self.mod.select_distinct_frames([f1, f2, f3, f4], diff_threshold=5.0)
        self.assertEqual(len(kept), 2)
        self.assertEqual(kept[0][0], 0)
        self.assertEqual(kept[1][0], 2)

    def test_load_env_file_parses_export_and_quotes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env_path = Path(td) / "vision.env"
            env_path.write_text(
                '# comment\n'
                'export CAPRI_VISION_BASE_URL="https://example.invalid/v1"\n'
                "CAPRI_VISION_MODEL='vision-test-1'\n"
                'CAPRI_VISION_API_KEY=tok_test_12345\n',
                encoding="utf-8",
            )
            parsed = self.mod.parse_env_file(env_path)
            self.assertEqual(parsed["CAPRI_VISION_BASE_URL"], "https://example.invalid/v1")
            self.assertEqual(parsed["CAPRI_VISION_MODEL"], "vision-test-1")
            self.assertEqual(parsed["CAPRI_VISION_API_KEY"], "tok_test_12345")

    def test_build_chat_completions_payload_and_extract_text(self) -> None:
        cfg = self.mod.VisionConfig(
            base_url="https://example.invalid/v1",
            api_key="secret-key",
            model="test-vision",
            wire_api="chat_completions",
            detail="high",
            max_dim=1280,
            timeout_s=30.0,
        )
        url, payload = self.mod.build_vision_request(cfg, ["data:image/jpeg;base64,AAA"], "Describe screen")
        self.assertEqual(url, "https://example.invalid/v1/chat/completions")
        self.assertEqual(payload["model"], "test-vision")
        content = payload["messages"][0]["content"]
        self.assertEqual(content[0]["type"], "text")
        self.assertEqual(content[1]["type"], "image_url")
        self.assertEqual(content[1]["image_url"]["detail"], "high")
        extracted = self.mod.extract_response_text({
            "choices": [{"message": {"content": "Terminal showing pytest green"}}]
        })
        self.assertEqual(extracted, "Terminal showing pytest green")

    def test_build_responses_payload_and_extract_text(self) -> None:
        cfg = self.mod.VisionConfig(
            base_url="https://example.invalid/v1",
            api_key="secret-key",
            model="test-vision",
            wire_api="responses",
            detail="low",
            max_dim=1280,
            timeout_s=30.0,
        )
        url, payload = self.mod.build_vision_request(cfg, ["data:image/jpeg;base64,BBB"], "What app is open?")
        self.assertEqual(url, "https://example.invalid/v1/responses")
        self.assertEqual(payload["model"], "test-vision")
        parts = payload["input"][0]["content"]
        self.assertEqual(parts[0]["type"], "input_text")
        self.assertEqual(parts[1]["type"], "input_image")
        self.assertEqual(parts[1]["image_url"], "data:image/jpeg;base64,BBB")
        extracted = self.mod.extract_response_text({
            "output": [
                {"type": "message", "content": [{"type": "output_text", "text": "VS Code editor"}]}
            ]
        })
        self.assertEqual(extracted, "VS Code editor")

    def test_analyze_images_uses_sha256_cache(self) -> None:
        cfg = self.mod.VisionConfig(
            base_url="https://example.invalid/v1",
            api_key="secret-key",
            model="test-vision",
            wire_api="chat_completions",
            detail="auto",
            max_dim=640,
            timeout_s=15.0,
        )
        img_bytes = _make_png_bytes((120, 80), (10, 200, 10))
        fake_resp = mock.Mock()
        fake_resp.status_code = 200
        fake_resp.json.return_value = {"choices": [{"message": {"content": "Green box"}}]}
        fake_resp.text = ""

        with mock.patch.object(self.mod._HTTP_SESSION, "post", return_value=fake_resp) as post_mock:
            r1 = self.mod.analyze_images(cfg, [img_bytes], prompt="What color?")
            r2 = self.mod.analyze_images(cfg, [img_bytes], prompt="What color?")
            self.assertEqual(r1["text"], "Green box")
            self.assertFalse(r1["cached"])
            self.assertEqual(r2["text"], "Green box")
            self.assertTrue(r2["cached"])
            self.assertEqual(post_mock.call_count, 1)

    def test_analyze_file_rejects_missing_and_oversized(self) -> None:
        cfg = self.mod.VisionConfig(
            base_url="https://example.invalid/v1",
            api_key="secret-key",
            model="test-vision",
        )
        with self.assertRaises(FileNotFoundError):
            self.mod.read_image_file("/nonexistent/path/to/image.png")

        with tempfile.TemporaryDirectory() as td:
            big = Path(td) / "huge.png"
            big.write_bytes(b"0" * 128)
            with self.assertRaises(ValueError):
                self.mod.read_image_file(str(big), max_bytes=64)

    def test_redact_secrets_never_leaks_api_key(self) -> None:
        redacted = self.mod.redact_secret("Error calling Bearer dummy-api-token-999 endpoint", "dummy-api-token-999")
        self.assertNotIn("dummy-api-token-999", redacted)
        self.assertIn("<REDACTED>", redacted)

    def test_mcp_protocol_initialize_list_and_status(self) -> None:
        resp_init = self.mod.handle_mcp_request({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2024-11-05"},
        })
        self.assertEqual(resp_init["result"]["protocolVersion"], "2024-11-05")
        self.assertEqual(resp_init["result"]["serverInfo"]["name"], "capri-vision")

        resp_list = self.mod.handle_mcp_request({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
        })
        names = {t["name"] for t in resp_list["result"]["tools"]}
        self.assertTrue({"vision_status", "vision_see_screen", "vision_watch_burst", "vision_analyze_file"}.issubset(names))

        resp_ping = self.mod.handle_mcp_request({"jsonrpc": "2.0", "id": 3, "method": "ping"})
        self.assertEqual(resp_ping["result"], {})

        resp_unknown = self.mod.handle_mcp_request({"jsonrpc": "2.0", "id": 4, "method": "unknown/method"})
        self.assertIn("error", resp_unknown)

    def test_needs_visual_escalation_heuristic(self) -> None:
        self.assertFalse(self.mod.prompt_needs_visual_model("Прочитай ошибку в терминале"))
        self.assertFalse(self.mod.prompt_needs_visual_model("What app is open right now?"))
        self.assertTrue(self.mod.prompt_needs_visual_model("Что происходит на видео и какого цвета кнопка?"))
        self.assertTrue(self.mod.prompt_needs_visual_model("Describe the chart and image layout"))

    def test_fast_cascade_early_exits_on_rich_atspi_without_ocr(self) -> None:
        rich_atspi = {
            "ok": True,
            "apps": ["Konsole (1 win)"],
            "active_app": "Konsole",
            "active_window": "bash — Konsole",
            "text": "ERROR: connection refused on port 8081 while connecting to local bridge service. Check systemctl --user status.",
            "nodes": 14,
            "elapsed_ms": 18,
        }
        ocr_calls: list[bytes] = []

        def fake_ocr(_raw: bytes) -> dict:
            ocr_calls.append(_raw)
            return {"ok": True, "text": "ocr fallback", "lines": 1, "elapsed_ms": 200}

        res = self.mod.read_screen_fast(
            mode="active",
            atspi_fn=lambda: rich_atspi,
            capture_fn=lambda _m: _make_png_bytes((200, 120), (30, 30, 30)),
            ocr_fn=fake_ocr,
        )
        self.assertTrue(res["ok"])
        self.assertEqual(res["tier"], "atspi")
        self.assertIn("connection refused", res["text"])
        self.assertEqual(len(ocr_calls), 0, "OCR must be skipped when AT-SPI2 already has rich text")

    def test_fast_cascade_runs_ocr_when_atspi_sparse_and_caches_frame(self) -> None:
        sparse_atspi = {"ok": True, "apps": ["resources (1 win)"], "active_app": "", "active_window": "", "text": "", "nodes": 0, "elapsed_ms": 20}
        frame = _make_png_bytes((240, 140), (15, 45, 90))
        ocr_calls = 0

        def fake_ocr(_raw: bytes) -> dict:
            nonlocal ocr_calls
            ocr_calls += 1
            return {"ok": True, "text": "Память: 18.4 ГиБ из 47.0 ГиБ", "lines": 2, "elapsed_ms": 140}

        r1 = self.mod.read_screen_fast(
            mode="active",
            atspi_fn=lambda: sparse_atspi,
            capture_fn=lambda _m: frame,
            ocr_fn=fake_ocr,
        )
        r2 = self.mod.read_screen_fast(
            mode="active",
            atspi_fn=lambda: sparse_atspi,
            capture_fn=lambda _m: frame,
            ocr_fn=fake_ocr,
        )
        self.assertEqual(r1["tier"], "ocr")
        self.assertIn("Память: 18.4", r1["text"])
        self.assertFalse(r1["ocr_cached"])
        self.assertTrue(r2["ocr_cached"])
        self.assertEqual(ocr_calls, 1, "Identical frame must hit OCR SHA-256 cache")

    def test_smart_cascade_uses_local_first_and_escalates_for_visual_prompts(self) -> None:
        cfg = self.mod.VisionConfig(base_url="https://example.invalid/v1", api_key="dummy-key", model="v1")
        frame = _make_png_bytes((240, 140), (80, 20, 20))
        sparse_atspi = {"ok": True, "apps": ["Brave (1 win)"], "active_app": "Brave", "active_window": "Docs", "text": "", "nodes": 0, "elapsed_ms": 15}
        vision_calls = 0

        def fake_vision(_cfg, _imgs, prompt="", **_kw):
            nonlocal vision_calls
            vision_calls += 1
            return {"ok": True, "text": "Red video player with play button", "cached": False, "model": "v1"}

        # 1. Text query -> stays local (0 Vision API calls!)
        r_text = self.mod.smart_see(
            cfg,
            mode="active",
            prompt="Прочитай текст ошибки в окне",
            atspi_fn=lambda: sparse_atspi,
            capture_fn=lambda _m: frame,
            ocr_fn=lambda _b: {"ok": True, "text": "TypeError: undefined is not a function at line 42", "lines": 2, "elapsed_ms": 120},
            vision_fn=fake_vision,
        )
        self.assertEqual(r_text["tier"], "ocr")
        self.assertEqual(vision_calls, 0)

        # 2. Visual query -> escalates to Codex Vision (reusing already-captured frame!)
        r_vis = self.mod.smart_see(
            cfg,
            mode="active",
            prompt="Что нарисовано на картинке в видео?",
            atspi_fn=lambda: sparse_atspi,
            capture_fn=lambda _m: frame,
            ocr_fn=lambda _b: {"ok": True, "text": "YouTube", "lines": 1, "elapsed_ms": 120},
            vision_fn=fake_vision,
        )
        self.assertEqual(r_vis["tier"], "vision")
        self.assertEqual(vision_calls, 1)
        self.assertIn("Red video player", r_vis["text"])

    def test_mcp_exposes_fast_and_smart_tools(self) -> None:
        resp_list = self.mod.handle_mcp_request({"jsonrpc": "2.0", "id": 9, "method": "tools/list"})
        names = {t["name"] for t in resp_list["result"]["tools"]}
        self.assertTrue({"vision_read_fast", "vision_smart"}.issubset(names))

    def test_run_local_ocr_hits_perceptual_mad_cache_on_minor_jitter(self) -> None:
        f1 = _make_png_bytes((200, 120), (40, 40, 40))
        f2 = _make_png_bytes((200, 120), (41, 40, 40))  # 1-level jitter, different SHA-256, MAD < 1.5
        fake_res = mock.Mock(txts=["Build passed"])
        fake_eng = mock.Mock(return_value=fake_res)
        with mock.patch.object(self.mod, "_get_ocr_engine", return_value=fake_eng):
            if self.mod._np is None:
                return
            r1 = self.mod.run_local_ocr(f1)
            r2 = self.mod.run_local_ocr(f2)
            self.assertFalse(r1["ocr_cached"])
            self.assertTrue(r2["ocr_cached"])
            self.assertEqual(r2["text"], "Build passed")
            self.assertEqual(fake_eng.call_count, 1)

    def test_decode_kwin_raw_buffer_handles_rgba_and_bgra_formats(self) -> None:
        # 2x2 red pixel in RGBA (fmt=18)
        raw_rgba = bytes([255, 10, 20, 255] * 4)
        img_rgba = self.mod.decode_kwin_raw_buffer(raw_rgba, 2, 2, 8, 18)
        self.assertEqual(img_rgba.mode, "RGB")
        self.assertEqual(img_rgba.getpixel((0, 0)), (255, 10, 20))

        # 2x2 blue-first BGRA (fmt=6 -> QImage::Format_ARGB32_Premultiplied)
        raw_bgra = bytes([20, 10, 255, 255] * 4)
        img_bgra = self.mod.decode_kwin_raw_buffer(raw_bgra, 2, 2, 8, 6)
        self.assertEqual(img_bgra.getpixel((0, 0)), (255, 10, 20))

        with self.assertRaises(ValueError):
            self.mod.decode_kwin_raw_buffer(b"short", 4, 4, 16, 18)

    def test_tile_diff_catches_localized_change_that_global_mad_missed(self) -> None:
        # 640x360 dark screen; change ONLY a small 64x36 patch (~1% of screen) by +60 brightness.
        # Global average MAD would be 0.01 * 60 = 0.6 (< 1.5), previously causing stale buffer!
        base = Image.new("RGB", (640, 360), (20, 20, 20))
        changed = base.copy()
        patch = Image.new("RGB", (64, 36), (120, 120, 120))
        changed.paste(patch, (500, 280))

        same = self.mod.compute_tile_diff(base, base)
        self.assertFalse(same["changed"])
        self.assertEqual(same["dirty_tiles"], [])

        diff = self.mod.compute_tile_diff(base, changed)
        self.assertTrue(diff["changed"], "Localized 1% change MUST trigger dirty tile detection")
        self.assertLessEqual(diff["dirty_ratio"], 0.40)
        x1, y1, x2, y2 = diff["dirty_bbox"]
        self.assertLessEqual(x1, 500)
        self.assertGreaterEqual(x2, 564)
        self.assertLessEqual(y1, 280)
        self.assertGreaterEqual(y2, 316)

    def test_ocr_image_dirty_crop_mode_isolation_and_ttl(self) -> None:
        if self.mod._np is None:
            return
        self.mod.clear_vision_cache()
        base = Image.new("RGB", (800, 600), (15, 15, 15))
        updated = base.copy()
        updated.paste(Image.new("RGB", (120, 60), (230, 230, 230)), (50, 50))

        seen_shapes: list[tuple[int, int]] = []

        def fake_engine(arr):
            h, w = arr.shape[:2]
            seen_shapes.append((w, h))
            if len(seen_shapes) == 1:
                return mock.Mock(txts=["Header line", "Old status"])
            return mock.Mock(txts=["NEW ERROR: disk full"])

        with mock.patch.object(self.mod, "_get_ocr_engine", return_value=fake_engine):
            # 1. Initial full OCR
            r1 = self.mod.run_local_ocr_image(base, cache_key="active", ttl_s=10.0)
            self.assertEqual(r1["ocr_mode"], "full")
            self.assertFalse(r1["ocr_cached"])

            # 2. Identical frame within TTL -> cache hit
            r2 = self.mod.run_local_ocr_image(base, cache_key="active", ttl_s=10.0)
            self.assertTrue(r2["ocr_cached"])
            self.assertEqual(len(seen_shapes), 1)

            # 3. Different mode ("full") MUST NOT return "active" cached buffer
            r_other_mode = self.mod.run_local_ocr_image(base, cache_key="full", ttl_s=10.0)
            self.assertFalse(r_other_mode["ocr_cached"])
            self.assertEqual(len(seen_shapes), 2)

            # 4. Localized change in "active" -> runs DIRTY CROP OCR (much smaller than 800x600!)
            r3 = self.mod.run_local_ocr_image(updated, cache_key="active", ttl_s=10.0)
            self.assertFalse(r3["ocr_cached"])
            self.assertEqual(r3["ocr_mode"], "dirty_crop")
            self.assertIn("NEW ERROR: disk full", r3["text"])
            crop_w, crop_h = seen_shapes[-1]
            self.assertLess(crop_w * crop_h, 800 * 600 * 0.5, f"Expected dirty crop, got {crop_w}x{crop_h}")

            # 5. Expired TTL (ttl_s=0) forces fresh OCR even on identical frame
            r_exp = self.mod.run_local_ocr_image(updated, cache_key="active", ttl_s=0.0)
            self.assertFalse(r_exp["ocr_cached"])

    def test_read_live_ring_frame_validates_freshness_and_bounds(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ring_path = Path(td) / "live.ring"
            img = Image.new("RGB", (64, 32), (10, 200, 30))
            self.mod.write_live_ring_frame(ring_path, img, seq=7)
            loaded = self.mod.read_live_ring_frame(ring_path, max_age_s=2.0)
            self.assertIsNotNone(loaded)
            assert loaded is not None
            self.assertEqual(loaded.size, (64, 32))
            self.assertEqual(loaded.getpixel((0, 0)), (10, 200, 30))
            # Stale frame check (max_age_s=0)
            self.assertIsNone(self.mod.read_live_ring_frame(ring_path, max_age_s=0.0))

    def test_clean_ocr_lines_strips_single_char_noise_and_bounds_length(self) -> None:
        raw_lines = ["о", "х", "≡", "  ", "Terminal: pytest passed", "Terminal: pytest passed", "Error 502", "x" * 5000]
        cleaned = self.mod.clean_ocr_lines(raw_lines, max_chars=200)
        self.assertNotIn("о", cleaned)
        self.assertNotIn("≡", cleaned)
        self.assertIn("Terminal: pytest passed", cleaned)
        self.assertIn("Error 502", cleaned)
        self.assertLessEqual(len("\n".join(cleaned)), 210)

    def test_optimize_pil_image_encodes_jpeg_directly(self) -> None:
        img = Image.new("RGB", (2560, 1440), (30, 90, 180))
        data_url, meta = self.mod.optimize_pil_image(img, max_dim=1280, quality=80)
        self.assertTrue(data_url.startswith("data:image/jpeg;base64,"))
        self.assertEqual((meta["width"], meta["height"]), (1280, 720))

    def test_align_dim_for_vit_snaps_to_40px_multiples(self) -> None:
        w, h = self.mod.align_dim_for_vit(1920, 1080, max_dim=1280, patch=40)
        self.assertEqual((w, h), (1280, 720))
        self.assertEqual(w % 40, 0)
        self.assertEqual(h % 40, 0)

        w2, h2 = self.mod.align_dim_for_vit(1366, 768, max_dim=1280, patch=40)
        self.assertLessEqual(w2, 1280)
        self.assertEqual(w2 % 40, 0)
        self.assertEqual(h2 % 40, 0)

    def test_discover_local_vision_backend_detects_multimodal_basalt(self) -> None:
        fake_ok = mock.MagicMock()
        fake_ok.status_code = 200
        fake_ok.json.return_value = {
            "data": [{
                "id": "Inkling-2-Mini-NVFP4-MX8",
                "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
            }]
        }
        with mock.patch.object(self.mod.requests, "get", return_value=fake_ok):
            cfg = self.mod.discover_local_vision_backend("http://127.0.0.1:8081/v1", force=True)
        self.assertIsNotNone(cfg)
        assert cfg is not None
        self.assertEqual(cfg.model, "Inkling-2-Mini-NVFP4-MX8")
        self.assertEqual(cfg.base_url, "http://127.0.0.1:8081/v1")

        # Text-only Basalt must return None so cloud Vision fallback is used
        fake_text = mock.MagicMock()
        fake_text.status_code = 200
        fake_text.json.return_value = {
            "data": [{
                "id": "Qwen3.8-Flash-Next-UD-IQ2_XS",
                "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
            }]
        }
        with mock.patch.object(self.mod.requests, "get", return_value=fake_text):
            cfg2 = self.mod.discover_local_vision_backend("http://127.0.0.1:8081/v1", force=True)
        self.assertIsNone(cfg2)

    def test_vision_request_default_max_tokens_and_40px_alignment_on_non_oversized_images(self) -> None:
        cfg = self.mod.VisionConfig(
            base_url="http://127.0.0.1:8081/v1",
            api_key="local-basalt",
            model="Inkling-2-Mini",
        )
        _, payload = self.mod.build_vision_request(cfg, ["data:image/jpeg;base64,AA=="], "Describe")
        self.assertGreaterEqual(int(payload.get("max_tokens", 0)), 1024)
        self.assertIs(payload.get("cache_prompt"), False)
        import inspect as _inspect
        self.assertGreaterEqual(int(_inspect.signature(self.mod.analyze_images).parameters["max_tokens"].default), 1024)

        # Even when dimensions are <= max_dim, non-40px height (692) snaps cleanly to 40px multiple (680)
        img = Image.new("RGB", (1280, 692), (10, 20, 30))
        _, meta = self.mod.optimize_pil_image(img, max_dim=1280, quality=80)
        self.assertEqual(meta["width"] % 40, 0)
        self.assertEqual(meta["height"] % 40, 0)

    def test_ensure_dbus_session_env_recovers_missing_env_in_mcp_sandbox(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bus_sock = Path(td) / "bus"
            bus_sock.write_text("", encoding="utf-8")
            with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": td}, clear=False):
                os.environ.pop("DBUS_SESSION_BUS_ADDRESS", None)
                addr = self.mod._ensure_dbus_session_env()
                self.assertEqual(addr, f"unix:path={bus_sock}")
                self.assertEqual(os.environ.get("DBUS_SESSION_BUS_ADDRESS"), f"unix:path={bus_sock}")

    def test_capture_screen_image_falls_back_active_to_full_kwin_before_spectacle(self) -> None:
        fake_img = Image.new("RGB", (160, 120), (40, 50, 60))
        calls: list[str] = []

        def fake_kwin(mode: str = "full", timeout_s: float = 4.0) -> Image.Image:
            calls.append(mode)
            if mode == "active":
                raise RuntimeError("no active window")
            return fake_img

        with mock.patch.object(self.mod, "_HAS_JEEPNEY", True), \
                mock.patch.object(self.mod, "_ensure_dbus_session_env", return_value="unix:path=/run/user/1000/bus"), \
                mock.patch.object(self.mod, "capture_screen_kwin_dbus", side_effect=fake_kwin), \
                mock.patch.object(self.mod, "capture_screen_bytes", side_effect=AssertionError("must not call spectacle")):
            out = self.mod.capture_screen_image(mode="active")
        self.assertEqual(calls, ["active", "full"])
        self.assertEqual(out.size, (160, 120))

    def test_load_config_prefers_external_vision_over_local_basalt_by_default_to_protect_kv_cache(self) -> None:
        fake_local = self.mod.VisionConfig(
            base_url="http://127.0.0.1:8081/v1",
            api_key="local-basalt",
            model="Inkling-2-Mini",
        )
        # When external Vision API is configured, default mode must NOT hijack it with local Basalt
        # (prevents evicting Capri's 44K KV cache on parallel=1 Basalt during screenshot/subtitle calls).
        env = {
            "CAPRI_VISION_BASE_URL": "https://vision.example.invalid/v1",
            "CAPRI_VISION_API_KEY": "test-ext-key",
            "CAPRI_VISION_MODEL": "vision-ext",
        }
        with mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(self.mod, "parse_env_file", return_value={}), \
                mock.patch.object(self.mod, "discover_local_vision_backend", return_value=fake_local):
            cfg = self.mod.load_config()
            self.assertEqual(cfg.base_url, "https://vision.example.invalid/v1")
            self.assertEqual(cfg.model, "vision-ext")

        # When NO external Vision API is configured, it must still fall back to local Basalt Vision!
        with mock.patch.dict(os.environ, {}, clear=True), \
                mock.patch.object(self.mod, "parse_env_file", return_value={}), \
                mock.patch.object(self.mod, "discover_local_vision_backend", return_value=fake_local):
            cfg_fb = self.mod.load_config()
            self.assertEqual(cfg_fb.base_url, "http://127.0.0.1:8081/v1")
            self.assertEqual(cfg_fb.model, "Inkling-2-Mini")

    def test_parse_kscreen_monitors_and_select_by_position_or_name(self) -> None:
        sample = (
            "Output: 1 DP-3 uuid-1\n"
            "\tenabled\n\tconnected\n\tpriority 1\n\tGeometry: 0,0 1920x1080\n\tScale: 1.0\n"
            "Output: 2 HDMI-A-1 uuid-2\n"
            "\tenabled\n\tconnected\n\tpriority 2\n\tGeometry: 1920,0 1280x1024\n\tScale: 1.0\n"
        )
        mons = self.mod.parse_kscreen_outputs(sample)
        self.assertEqual(len(mons), 2)
        self.assertEqual(self.mod.select_monitor(mons, "left")["name"], "DP-3")
        self.assertEqual(self.mod.select_monitor(mons, "right")["name"], "HDMI-A-1")
        self.assertEqual(self.mod.select_monitor(mons, "primary")["name"], "DP-3")
        self.assertEqual(self.mod.select_monitor(mons, "HDMI-A-1")["name"], "HDMI-A-1")
        self.assertEqual(self.mod.select_monitor(mons, "2")["name"], "HDMI-A-1")

        # Crop a combined 3200x1080 desktop image to the right monitor (1920..3200, 0..1024)
        desktop = Image.new("RGB", (3200, 1080), (10, 10, 10))
        desktop.paste(Image.new("RGB", (1280, 1024), (200, 40, 50)), (1920, 0))
        cropped = self.mod.crop_image_to_monitor(desktop, mons, self.mod.select_monitor(mons, "right"))
        self.assertEqual(cropped.size, (1280, 1024))
        self.assertEqual(cropped.getpixel((10, 10)), (200, 40, 50))

    def test_capture_generation_ticket_is_monotonic_and_lock_free(self) -> None:
        t1 = self.mod.next_capture_ticket()
        self.assertTrue(self.mod.is_capture_ticket_current(t1))
        t2 = self.mod.next_capture_ticket()
        self.assertGreater(t2, t1)
        self.assertFalse(self.mod.is_capture_ticket_current(t1))
        self.assertTrue(self.mod.is_capture_ticket_current(t2))

    def test_read_document_extracts_docx_txt_and_pdf_and_exposes_mcp_tool(self) -> None:
        import zipfile

        with tempfile.TemporaryDirectory() as td:
            docx_path = Path(td) / "spec.docx"
            xml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
                '<w:body><w:p><w:r><w:t>Hello Capri</w:t></w:r></w:p>'
                '<w:p><w:r><w:t>Second line</w:t></w:r></w:p></w:body></w:document>'
            )
            with zipfile.ZipFile(docx_path, "w") as zf:
                zf.writestr("word/document.xml", xml)
            res = self.mod.read_document(str(docx_path))
            self.assertTrue(res["ok"])
            self.assertEqual(res["format"], "docx")
            self.assertIn("Hello Capri", res["text"])
            self.assertIn("Second line", res["text"])

            # PDF extraction via pdftotext (mocked subprocess)
            pdf_path = Path(td) / "report.pdf"
            pdf_path.write_bytes(b"%PDF-1.4\n%%EOF\n")
            fake_cp = mock.MagicMock(returncode=0, stdout="Page 1 summary text\n", stderr="")
            with mock.patch.object(self.mod.subprocess, "run", return_value=fake_cp):
                res_pdf = self.mod.read_document(str(pdf_path))
            self.assertTrue(res_pdf["ok"])
            self.assertEqual(res_pdf["format"], "pdf")
            self.assertIn("Page 1 summary text", res_pdf["text"])

            # MCP tool exposure
            tool_names = {t["name"] for t in self.mod.MCP_TOOLS}
            self.assertIn("vision_read_document", tool_names)

    def test_mcp_stdio_dispatches_tool_calls_concurrently_without_head_of_line_blocking(self) -> None:
        import io as _io
        import time as _time

        def slow_see(*_a, **_kw):
            _time.sleep(0.35)
            return {"ok": True, "text": "slow"}

        req1 = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "vision_see_screen", "arguments": {}}})
        req2 = json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "vision_status", "arguments": {}}})
        fake_in = _io.StringIO(req1 + "\n" + req2 + "\n")
        fake_out = _io.StringIO()
        with mock.patch.object(self.mod, "prewarm_ocr_async"), \
                mock.patch.object(self.mod, "see_screen", side_effect=slow_see), \
                mock.patch.object(self.mod, "vision_status_report", return_value={"ok": True}), \
                mock.patch.object(self.mod.sys, "stdin", fake_in), \
                mock.patch.object(self.mod.sys, "stdout", fake_out):
            self.mod.run_mcp_stdio()
        resps = [json.loads(ln) for ln in fake_out.getvalue().splitlines() if ln.strip()]
        self.assertEqual(len(resps), 2)
        self.assertEqual(resps[0]["id"], 2, "Fast vision_status (id=2) must finish BEFORE slow vision_see_screen (id=1)")

    def test_vision_status_reports_false_ocr_ready_when_rapidocr_missing(self) -> None:
        cfg = self.mod.VisionConfig(base_url="https://api.example.invalid/v1", api_key="k", model="m")
        with mock.patch.object(self.mod.importlib.util, "find_spec", return_value=None), \
                mock.patch.object(self.mod, "discover_local_vision_backend", return_value=None), \
                mock.patch.object(self.mod, "detect_capture_backend", return_value="kwin_dbus"):
            rep = self.mod.vision_status_report(cfg)
        self.assertFalse(rep["ocr_ready"])

    def test_read_screen_fast_marks_ok_false_and_sets_ocr_error_when_both_empty_and_ocr_failed(self) -> None:
        res = self.mod.read_screen_fast(
            mode="full",
            atspi_fn=lambda: {"ok": True, "text": "", "apps": ["App"], "active_app": "", "active_window": ""},
            capture_fn=lambda _m: b"fake-frame-bytes",
            ocr_fn=lambda _b: {"ok": False, "text": "", "lines": 0, "ocr_mode": "unavailable", "elapsed_ms": 0},
        )
        self.assertFalse(res["ok"])
        self.assertEqual(res.get("ocr_error"), "unavailable")

    def test_mcp_request_propagates_is_error_when_tool_returns_ok_false(self) -> None:
        req = {"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {"name": "vision_read_document", "arguments": {"path": "/nonexistent/file.txt"}}}
        resp = self.mod.handle_mcp_request(req)
        assert resp is not None
        self.assertTrue(resp["result"]["isError"])

    def test_analyze_images_falls_back_to_local_basalt_when_external_api_fails(self) -> None:
        self.mod.clear_vision_cache()
        img = Image.new("RGB", (64, 64), (30, 60, 90))
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        raw = buf.getvalue()

        ext_cfg = self.mod.VisionConfig(base_url="https://ext.example.invalid/v1", api_key="ext-key", model="ext-vlm")
        local_cfg = self.mod.VisionConfig(base_url="http://127.0.0.1:8081/v1", api_key="local-basalt", model="Inkling-2-Mini")

        calls: list[str] = []

        def fake_post(url, headers=None, json=None, timeout=None):
            calls.append(url)
            resp = mock.MagicMock()
            if "ext.example.invalid" in url:
                resp.status_code = 500
                resp.text = "upstream down"
                return resp
            resp.status_code = 200
            resp.json.return_value = {"choices": [{"message": {"content": "Local fallback ok"}}]}
            return resp

        with mock.patch.object(self.mod._HTTP_SESSION, "post", side_effect=fake_post), \
                mock.patch.object(self.mod, "discover_local_vision_backend", return_value=local_cfg):
            out = self.mod.analyze_images(ext_cfg, [raw], prompt="Describe")
        self.assertTrue(out["ok"])
        self.assertEqual(out["text"], "Local fallback ok")
        self.assertEqual(out["model"], "Inkling-2-Mini")
        self.assertTrue(any("127.0.0.1:8081" in u for u in calls))

    def test_extract_screen_entities_finds_links_and_deduplicates_ui_elements(self) -> None:
        text = "Открыт сайт https://74.ru/text/gorod/ и зеркало github.com/Userbash/capri-syn (74.ru)"
        raw_els = [
            {"role": "push button", "label": "Copy"},
            {"role": "push button", "label": "copy"},
            {"role": "link", "label": "Новости дня"},
            {"role": "page tab", "label": "Terminal 1"},
        ]
        ent = self.mod.extract_screen_entities(text, ui_elements=raw_els)
        self.assertIn("https://74.ru/text/gorod/", ent["links"])
        self.assertIn("github.com/Userbash/capri-syn", ent["links"])
        self.assertEqual(len(ent["elements"]), 3)
        self.assertEqual(ent["elements"][0], {"role": "push button", "label": "Copy"})

    def test_is_ocr_low_quality_and_smart_see_auto_escalates_on_garbled_ocr(self) -> None:
        self.assertTrue(self.mod.is_ocr_low_quality("", ok=True))
        self.assertTrue(self.mod.is_ocr_low_quality("Valid text here but failed flag", ok=False))
        self.assertTrue(self.mod.is_ocr_low_quality("@@@ ### ||| $$$ %%% ^^^ &&& ***", ok=True))
        # Mixed Cyrillic+Latin gibberish produced by OCR on tiny/blurry fonts
        self.assertTrue(self.mod.is_ocr_low_quality("Bключая nponyщeno Hовыe T0D-теcты", ok=True))
        # Clean readable Russian text stays on local RapidOCR
        self.assertFalse(self.mod.is_ocr_low_quality("Открыт браузер Firefox с новостями Челябинска на сайте 74.ru", ok=True))

        # smart_see must auto-escalate to Vision VLM when RapidOCR returns garbled text!
        cfg = self.mod.VisionConfig(base_url="https://ext.example.invalid/v1", api_key="k", model="vlm")
        vlm_calls = []

        def fake_vlm(c, imgs, prompt="", detail=None):
            vlm_calls.append(len(imgs))
            return {"ok": True, "text": "На экране открыт видеоплеер YouTube."}

        res = self.mod.smart_see(
            cfg,
            mode="full",
            prompt="Что сейчас на экране?",
            atspi_fn=lambda: {"ok": False, "text": "", "apps": [], "active_app": "", "active_window": ""},
            capture_fn=lambda _m: b"raw-frame-bytes",
            ocr_fn=lambda _b: {"ok": True, "text": "Bключая nponyщeno Hовыe T0D-теcты", "lines": 1, "elapsed_ms": 12},
            vision_fn=fake_vlm,
        )
        self.assertEqual(vlm_calls, [1])
        self.assertEqual(res["tier"], "vision")
        self.assertTrue(res.get("escalated_from_ocr"))
        self.assertIn("YouTube", res["text"])

    def test_optimize_image_bytes_skips_double_jpeg_recompression_for_aligned_rgb_jpeg(self) -> None:
        img = Image.new("RGB", (320, 240), (45, 90, 135))
        raw = self.mod._pil_to_jpeg_bytes(img, max_dim=1280, quality=82)
        data_url, meta = self.mod.optimize_image_bytes(raw, max_dim=1280)
        self.assertEqual(meta["jpeg_bytes"], len(raw), "Aligned RGB JPEG must pass through without lossy re-encoding")
        self.assertEqual(data_url, "data:image/jpeg;base64," + base64.b64encode(raw).decode("ascii"))


if __name__ == "__main__":
    unittest.main()
