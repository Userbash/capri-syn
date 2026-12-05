import http.client
import http.server
import importlib.machinery
import importlib.util
import json
import pathlib
import threading
import unittest

BRIDGE_PATH = pathlib.Path(__file__).resolve().parent / "capri-basalt-bridge"
loader = importlib.machinery.SourceFileLoader("capri_basalt_bridge", str(BRIDGE_PATH))
spec = importlib.util.spec_from_loader(loader.name, loader)
bridge = importlib.util.module_from_spec(spec)
loader.exec_module(bridge)


def _start_servers(upstream_handler_cls, max_body_bytes=None):
    upstream_srv = bridge.ThreadingHTTPServer(("127.0.0.1", 0), upstream_handler_cls)
    u_port = upstream_srv.server_address[1]
    u_thread = threading.Thread(target=upstream_srv.serve_forever, daemon=True)
    u_thread.start()

    kwargs = {}
    if max_body_bytes is not None:
        kwargs["max_body_bytes"] = max_body_bytes
    bridge_srv = bridge.ThreadingHTTPServer(
        ("127.0.0.1", 0),
        bridge.make_handler(f"http://127.0.0.1:{u_port}", **kwargs),
    )
    b_port = bridge_srv.server_address[1]
    b_thread = threading.Thread(target=bridge_srv.serve_forever, daemon=True)
    b_thread.start()
    return upstream_srv, bridge_srv, b_port


class CapriBasaltBridgeTest(unittest.TestCase):
    def test_slugify_model_id(self):
        self.assertEqual(bridge.slugify_model_id("Qwen3.8-Flash-Next UD-IQ2_XS"), "Qwen3.8-Flash-Next-UD-IQ2_XS")
        self.assertEqual(bridge.slugify_model_id("qwen3:8b"), "qwen3:8b")
        self.assertEqual(bridge.slugify_model_id("  Model   Name  "), "Model-Name")

    def test_rewrite_models_payload_preserves_metadata_and_populates_cache(self):
        payload = {
            "object": "list",
            "data": [
                {
                    "id": "Qwen3.8-Flash-Next UD-IQ2_XS",
                    "owned_by": "basalt",
                    "status": {"value": "loaded"},
                    "meta": {"n_ctx": 65536},
                }
            ],
        }
        rewritten = bridge.rewrite_models_payload(payload)
        entry = rewritten["data"][0]
        self.assertEqual(entry["id"], "Qwen3.8-Flash-Next-UD-IQ2_XS")
        self.assertEqual(entry["basalt_raw_id"], "Qwen3.8-Flash-Next UD-IQ2_XS")
        self.assertEqual(entry["owned_by"], "basalt")
        self.assertEqual(entry["meta"]["n_ctx"], 65536)
        self.assertEqual(
            bridge.resolve_raw_model("Qwen3.8-Flash-Next-UD-IQ2_XS", "http://127.0.0.1:9"),
            "Qwen3.8-Flash-Next UD-IQ2_XS",
        )

    def test_trim_messages_preserves_system_and_tool_pairs(self):
        msgs = [
            {"role": "system", "content": "You are Capri."},
            {"role": "user", "content": "old " * 200},
            {"role": "assistant", "content": None, "tool_calls": [{"id": "1", "function": {"name": "bash"}}]},
            {"role": "tool", "tool_call_id": "1", "content": "old_out " * 200},
            {"role": "user", "content": "recent question"},
            {"role": "assistant", "content": None, "tool_calls": [{"id": "2", "function": {"name": "bash"}}]},
            {"role": "tool", "tool_call_id": "2", "content": "ok"},
            {"role": "user", "content": "latest question"},
        ]
        trimmed, dropped = bridge.trim_messages_for_context({"messages": msgs}, budget_tokens=200)
        self.assertGreater(dropped, 0)
        out = trimmed["messages"]
        self.assertEqual(out[0]["role"], "system")
        self.assertEqual(out[-1]["content"], "latest question")
        # Never start conversation with an orphaned tool message.
        self.assertNotEqual(out[1]["role"], "tool")

    def test_default_max_body_bytes_is_16_mib(self):
        self.assertEqual(bridge.MAX_BODY_BYTES, 16 * 1024 * 1024)

    def test_body_limit_under_exact_over_and_chunked(self):
        hits = []

        class OkUpstream(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(n)
                hits.append(len(body))
                resp = json.dumps({"ok": True, "size": len(body)}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(resp)))
                self.end_headers()
                self.wfile.write(resp)

        limit = 256
        u_srv, b_srv, b_port = _start_servers(OkUpstream, max_body_bytes=limit)
        try:
            # 1. Under limit -> 200
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.request("POST", "/v1/other", body=b"a" * (limit - 1), headers={"Content-Type": "application/octet-stream"})
            r = conn.getresponse()
            self.assertEqual(r.status, 200)
            r.read()
            conn.close()

            # 2. Exact limit -> 200
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.request("POST", "/v1/other", body=b"b" * limit, headers={"Content-Type": "application/octet-stream"})
            r = conn.getresponse()
            self.assertEqual(r.status, 200)
            r.read()
            conn.close()

            # 3. Over limit -> 413 (upstream not called)
            before = len(hits)
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.request("POST", "/v1/other", body=b"c" * (limit + 1), headers={"Content-Type": "application/octet-stream"})
            r = conn.getresponse()
            self.assertEqual(r.status, 413)
            r.read()
            conn.close()
            self.assertEqual(len(hits), before)

            # 4. Invalid Content-Length -> 400
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.putrequest("POST", "/v1/other")
            conn.putheader("Content-Length", "-5")
            conn.endheaders()
            r = conn.getresponse()
            self.assertEqual(r.status, 400)
            r.read()
            conn.close()

            # 5. Chunked streaming under/exact limit -> 200
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.putrequest("POST", "/v1/other")
            conn.putheader("Transfer-Encoding", "chunked")
            conn.endheaders()
            half = limit // 2
            conn.send(f"{half:x}\r\n".encode() + b"x" * half + b"\r\n")
            conn.send(f"{limit - half:x}\r\n".encode() + b"y" * (limit - half) + b"\r\n0\r\n\r\n")
            r = conn.getresponse()
            self.assertEqual(r.status, 200)
            data = json.loads(r.read().decode())
            self.assertEqual(data["size"], limit)
            conn.close()

            # 6. Chunked streaming over limit -> 413 (upstream not called)
            before = len(hits)
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.putrequest("POST", "/v1/other")
            conn.putheader("Transfer-Encoding", "chunked")
            conn.endheaders()
            conn.send(f"{half:x}\r\n".encode() + b"x" * half + b"\r\n")
            conn.send(f"{limit:x}\r\n".encode() + b"y" * limit + b"\r\n0\r\n\r\n")
            r = conn.getresponse()
            self.assertEqual(r.status, 413)
            r.read()
            conn.close()
            self.assertEqual(len(hits), before)
        finally:
            b_srv.shutdown()
            b_srv.server_close()
            u_srv.shutdown()
            u_srv.server_close()

    def test_retry_contract_overflow_stop_and_non_retryable(self):
        state = {"mode": "recover", "calls": 0}

        class MockBasalt(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                self.rfile.read(n)
                state["calls"] += 1
                mode = state["mode"]
                if mode == "recover" and state["calls"] == 1:
                    err = b'{"error":{"message":"prompt exceeds the context window (65536)"}}'
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(err)))
                    self.end_headers()
                    self.wfile.write(err)
                    return
                if mode == "always_overflow":
                    err = b'{"error":{"message":"prompt exceeds the context window (65536)"}}'
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(err)))
                    self.end_headers()
                    self.wfile.write(err)
                    return
                if mode in ("bad_param_400", "auth_401", "err_500"):
                    code = {"bad_param_400": 400, "auth_401": 401, "err_500": 500}[mode]
                    err = b'{"error":{"message":"non-retryable failure"}}'
                    self.send_response(code)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(err)))
                    self.end_headers()
                    self.wfile.write(err)
                    return
                ok = b'{"choices":[{"message":{"content":"ok"}}]}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(ok)))
                self.end_headers()
                self.wfile.write(ok)

        u_srv, b_srv, b_port = _start_servers(MockBasalt)
        big_payload = json.dumps({
            "model": "Qwen3.8-Flash-Next-UD-IQ2_XS",
            "messages": [
                {"role": "system", "content": "You are Capri."},
                {"role": "user", "content": "hello " * 100},
                {"role": "assistant", "content": "world " * 100},
                {"role": "user", "content": "latest"},
            ],
        }).encode()
        try:
            # 1. Transient context overflow -> retried ONCE -> 200 OK
            state.update(mode="recover", calls=0)
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.request("POST", "/v1/chat/completions", body=big_payload, headers={"Content-Type": "application/json"})
            r = conn.getresponse()
            self.assertEqual(r.status, 200)
            r.read()
            conn.close()
            self.assertEqual(state["calls"], 2)

            # 2. Persistent context overflow -> stops after 1 retry (max 2 calls), returns 400
            state.update(mode="always_overflow", calls=0)
            conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
            conn.request("POST", "/v1/chat/completions", body=big_payload, headers={"Content-Type": "application/json"})
            r = conn.getresponse()
            self.assertEqual(r.status, 400)
            r.read()
            conn.close()
            self.assertLessEqual(state["calls"], 2)

            # 3. Non-retryable 400, 401, 500 -> NEVER retried (exactly 1 upstream call)
            for mode, want in [("bad_param_400", 400), ("auth_401", 401), ("err_500", 500)]:
                state.update(mode=mode, calls=0)
                conn = http.client.HTTPConnection("127.0.0.1", b_port, timeout=5)
                conn.request("POST", "/v1/chat/completions", body=big_payload, headers={"Content-Type": "application/json"})
                r = conn.getresponse()
                self.assertEqual(r.status, want, mode)
                r.read()
                conn.close()
                self.assertEqual(state["calls"], 1, f"{mode} must not be retried")
        finally:
            b_srv.shutdown()
            b_srv.server_close()
            u_srv.shutdown()
            u_srv.server_close()


    def test_trim_preserves_kv_cache_anchor_across_turns(self) -> None:
        orig_budget, orig_target = bridge.CONTEXT_BUDGET_TOKENS, bridge.CONTEXT_TRIM_TARGET
        bridge._TRIM_ANCHOR = None
        bridge.CONTEXT_BUDGET_TOKENS = 200
        bridge.CONTEXT_TRIM_TARGET = 100
        try:
            msgs = [{"role": "system", "content": "sys"}]
            for i in range(10):
                msgs.append({"role": "user", "content": f"turn-{i} " + ("word " * 12)})
            trimmed1, dropped1 = bridge.trim_messages_for_context({"messages": msgs}, budget_tokens=200)
            self.assertGreater(dropped1, 0)
            first_kept_1 = trimmed1["messages"][1]["content"]

            # Add one more short user turn: must keep the exact same prefix anchor so KV cache hits!
            msgs2 = msgs + [{"role": "user", "content": "short followup"}]
            trimmed2, dropped2 = bridge.trim_messages_for_context({"messages": msgs2}, budget_tokens=200)
            self.assertEqual(dropped2, dropped1)
            self.assertEqual(trimmed2["messages"][1]["content"], first_kept_1)
        finally:
            bridge.CONTEXT_BUDGET_TOKENS = orig_budget
            bridge.CONTEXT_TRIM_TARGET = orig_target
            bridge._TRIM_ANCHOR = None

    def test_trim_separates_tools_cost_so_history_survives_large_mcp_schemas(self) -> None:
        bridge._TRIM_ANCHOR = None
        # Simulate large MCP tools payload (~20K tokens) + 6 conversation turns (~600 tokens).
        big_tools = [{"type": "function", "function": {"name": f"tool_{i}", "description": "desc " * 80}} for i in range(200)]
        msgs = [{"role": "system", "content": "sys"}]
        for i in range(6):
            msgs.append({"role": "user", "content": f"user turn {i} " + ("hello " * 15)})
            msgs.append({"role": "assistant", "content": f"assistant reply {i} " + ("world " * 15)})
        payload = {"tools": big_tools, "messages": msgs}
        trimmed, dropped = bridge.trim_messages_for_context(payload)
        # Conversation turns must NOT be crushed down to 1 turn just because tools > 16K!
        conv_kept = [m for m in trimmed["messages"] if m.get("role") != "system"]
        self.assertGreaterEqual(len(conv_kept), 6, f"expected multi-turn history preserved, got {len(conv_kept)} msgs (dropped={dropped})")

    def test_estimate_tokens_caches_repeated_messages(self) -> None:
        msg = {"role": "user", "content": "unique cache test payload " * 20}
        bridge._TOKEN_CACHE.clear()
        c1 = bridge._estimate_tokens(msg)
        self.assertGreater(c1, 10)
        self.assertGreater(len(bridge._TOKEN_CACHE), 0)
        c2 = bridge._estimate_tokens(msg)
        self.assertEqual(c1, c2)

    def test_vision_middleware_resolves_images_and_caches_by_sha256(self) -> None:
        calls: list[tuple[str, str]] = []

        def fake_vision(url: str, prompt: str) -> str:
            calls.append((url, prompt))
            return "Terminal window showing 0 errors"

        payload = {
            "model": "Qwen3.8-Flash-Next-UD-IQ2_XS",
            "messages": [
                {"role": "system", "content": "You are Capri."},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "What is on screen?"},
                        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUFBQQ=="}},
                    ],
                },
            ],
        }
        bridge._VISION_DESC_CACHE.clear()
        out1, count1 = bridge.resolve_multimodal_images(payload, vision_fn=fake_vision)
        self.assertEqual(count1, 1)
        self.assertEqual(len(calls), 1)
        parts = out1["messages"][1]["content"]
        self.assertTrue(all(p["type"] == "text" for p in parts))
        self.assertTrue(any("Terminal window showing 0 errors" in p["text"] for p in parts))

        # Second call with same image + prompt hits SHA-256 cache (no duplicate API call).
        out2, count2 = bridge.resolve_multimodal_images(payload, vision_fn=fake_vision)
        self.assertEqual(count2, 1)
        self.assertEqual(len(calls), 1)
        self.assertEqual(out1["messages"], out2["messages"])

        # Text-only payload passes through untouched with 0 overhead.
        text_only = {"model": "m", "messages": [{"role": "user", "content": "hi"}]}
        out3, count3 = bridge.resolve_multimodal_images(text_only, vision_fn=fake_vision)
        self.assertEqual(count3, 0)
        self.assertIs(out3, text_only)

    def test_vision_middleware_redacts_api_key_in_error_messages(self) -> None:
        def failing_vision(_url: str, _prompt: str) -> str:
            raise RuntimeError("HTTP 401 Bearer secret-token-xyz-987 rejected")

        payload = {
            "model": "m",
            "messages": [{
                "role": "user",
                "content": [{"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,Q0NDQw=="}}],
            }],
        }
        bridge._VISION_DESC_CACHE.clear()
        orig_env = bridge.os.environ.get("CAPRI_VISION_API_KEY")
        bridge.os.environ["CAPRI_VISION_API_KEY"] = "secret-token-xyz-987"
        try:
            out, count = bridge.resolve_multimodal_images(payload, vision_fn=failing_vision)
        finally:
            if orig_env is None:
                bridge.os.environ.pop("CAPRI_VISION_API_KEY", None)
            else:
                bridge.os.environ["CAPRI_VISION_API_KEY"] = orig_env
        self.assertEqual(count, 1)
        txt = out["messages"][0]["content"][0]["text"]
        self.assertNotIn("secret-token-xyz-987", txt)
        self.assertIn("<REDACTED>", txt)

    def test_strip_degenerate_short_turns_breaks_single_letter_loop(self) -> None:
        msgs = [
            {"role": "system", "content": "You are Capri."},
            {"role": "user", "content": "Привет"},
            {"role": "assistant", "content": "Привет, чумба! Всё отлично."},
            {"role": "user", "content": "Как дела?"},
            {"role": "assistant", "content": "Д"},
            {"role": "user", "content": "Почему по буквам?"},
            {"role": "assistant", "content": "С"},
            {"role": "user", "content": "Ответь нормально!"},
        ]
        cleaned, dropped = bridge.strip_degenerate_short_turns(msgs)
        self.assertGreaterEqual(dropped, 2)
        asst_texts = [m["content"] for m in cleaned if m.get("role") == "assistant"]
        self.assertEqual(asst_texts, ["Привет, чумба! Всё отлично."])
        self.assertEqual(cleaned[-1]["content"], "Ответь нормально!")

    def test_derive_session_id_is_stable_for_same_system_prompt_and_honors_header(self) -> None:
        p1 = {
            "messages": [
                {"role": "system", "content": "You are Capri, local Russian assistant."},
                {"role": "user", "content": "Привет"},
            ]
        }
        p2 = {
            "messages": [
                {"role": "system", "content": "You are Capri, local Russian assistant."},
                {"role": "user", "content": "Как дела?"},
                {"role": "assistant", "content": "Норм!"},
            ]
        }
        sid1 = bridge.derive_session_id(p1, {})
        sid2 = bridge.derive_session_id(p2, {})
        self.assertEqual(sid1, sid2, "Same system prompt must yield identical session_id for KV prefix reuse")
        self.assertTrue(sid1.startswith("capri-kv-"))

        # Explicit X-Session-Id header takes precedence
        sid_hdr = bridge.derive_session_id(p1, {"X-Session-Id": "custom-sess-42"})
        self.assertEqual(sid_hdr, "custom-sess-42")

    def test_bridge_injects_session_id_and_cache_prompt_over_keepalive_pool(self) -> None:
        captured: list[dict[str, object]] = []

        class MockBasalt(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                pass

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                captured.append(json.loads(raw.decode("utf-8")))
                out = json.dumps({"id": "cmpl-1", "choices": [{"message": {"role": "assistant", "content": "ok"}}]}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

        up = http.server.HTTPServer(("127.0.0.1", 0), MockBasalt)
        up_port = up.server_address[1]
        threading.Thread(target=up.serve_forever, daemon=True).start()

        br = bridge.ThreadingHTTPServer(("127.0.0.1", 0), bridge.make_handler(f"http://127.0.0.1:{up_port}"))
        br_port = br.server_address[1]
        threading.Thread(target=br.serve_forever, daemon=True).start()

        try:
            body = json.dumps({
                "model": "test-model",
                "messages": [
                    {"role": "system", "content": "Stable system prompt"},
                    {"role": "user", "content": "Hello"},
                ],
            }).encode("utf-8")
            conn = http.client.HTTPConnection("127.0.0.1", br_port, timeout=5.0)
            conn.request("POST", "/v1/chat/completions", body=body, headers={"Content-Type": "application/json"})
            resp = conn.getresponse()
            self.assertEqual(resp.status, 200)
            resp.read()
            conn.close()
        finally:
            br.shutdown()
            br.server_close()
            up.shutdown()
            up.server_close()

        self.assertEqual(len(captured), 1)
        self.assertTrue(str(captured[0].get("session_id", "")).startswith("capri-kv-"))
        self.assertIs(captured[0].get("cache_prompt"), True)

    def test_resolve_multimodal_images_runs_concurrently_and_preserves_order(self) -> None:
        import time as _time

        bridge._VISION_DESC_CACHE.clear()

        def slow_vision(url: str, prompt: str) -> str:
            _time.sleep(0.15)
            return f"desc:{url}"

        payload = {
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Compare all three frames"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,BBB"}},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,CCC"}},
                    ],
                }
            ]
        }
        t0 = _time.monotonic()
        out, count = bridge.resolve_multimodal_images(payload, vision_fn=slow_vision)
        elapsed = _time.monotonic() - t0
        self.assertEqual(count, 3)
        self.assertLess(elapsed, 0.35, f"Expected parallel vision fan-out (<0.35s), took {elapsed:.3f}s")
        texts = [p["text"] for p in out["messages"][0]["content"][1:]]
        self.assertEqual(
            texts,
            [
                "[Visual context from vision model]: desc:data:image/png;base64,AAA",
                "[Visual context from vision model]: desc:data:image/png;base64,BBB",
                "[Visual context from vision model]: desc:data:image/png;base64,CCC",
            ],
        )

    def test_cap_oversized_tool_results_is_deterministic_and_preserves_head_tail(self) -> None:
        big = "HEAD_MARKER_" + ("x" * 9000) + "_TAIL_MARKER"
        msgs = [
            {"role": "system", "content": "You are Capri."},
            {"role": "user", "content": "Check logs"},
            {"role": "tool", "tool_call_id": "tc1", "content": big},
            {"role": "tool", "tool_call_id": "tc2", "content": "small ok output"},
        ]
        out1, capped1 = bridge.cap_oversized_tool_results(msgs, max_chars=2000)
        out2, capped2 = bridge.cap_oversized_tool_results(msgs, max_chars=2000)
        self.assertEqual(capped1, 1)
        self.assertEqual(capped2, 1)
        self.assertEqual(out1[2]["content"], out2[2]["content"], "Truncation must be byte-identical for KV cache reuse")
        self.assertLessEqual(len(out1[2]["content"]), 2100)
        self.assertIn("HEAD_MARKER_", out1[2]["content"])
        self.assertIn("_TAIL_MARKER", out1[2]["content"])
        self.assertEqual(out1[3]["content"], "small ok output")

    def test_trim_anchors_isolated_per_session_id(self) -> None:
        orig_budget, orig_target = bridge.CONTEXT_BUDGET_TOKENS, bridge.CONTEXT_TRIM_TARGET
        bridge._TRIM_ANCHORS.clear()
        bridge.CONTEXT_BUDGET_TOKENS = 200
        bridge.CONTEXT_TRIM_TARGET = 100
        try:
            msgs_a = [{"role": "system", "content": "Sys A"}] + [
                {"role": "user" if i % 2 == 0 else "assistant", "content": f"A-turn-{i} " + ("alpha " * 18)}
                for i in range(10)
            ]
            msgs_b = [{"role": "system", "content": "Sys B"}] + [
                {"role": "user" if i % 2 == 0 else "assistant", "content": f"B-turn-{i} " + ("beta " * 18)}
                for i in range(10)
            ]
            t_a1, _ = bridge.trim_messages_for_context({"session_id": "sess-A", "messages": msgs_a}, budget_tokens=200)
            anchor_a = bridge._TRIM_ANCHORS.get("sess-A")
            self.assertIsNotNone(anchor_a)
            # Trimming session B must not overwrite session A's KV anchor
            bridge.trim_messages_for_context({"session_id": "sess-B", "messages": msgs_b}, budget_tokens=200)
            self.assertEqual(bridge._TRIM_ANCHORS.get("sess-A"), anchor_a)
            self.assertIsNotNone(bridge._TRIM_ANCHORS.get("sess-B"))
            # Session A keeps exact same anchor on next small turn
            msgs_a2 = msgs_a + [{"role": "user", "content": "short"}]
            t_a2, _ = bridge.trim_messages_for_context({"session_id": "sess-A", "messages": msgs_a2}, budget_tokens=200)
            self.assertEqual(t_a1["messages"][1], t_a2["messages"][1])
        finally:
            bridge.CONTEXT_BUDGET_TOKENS = orig_budget
            bridge.CONTEXT_TRIM_TARGET = orig_target
            bridge._TRIM_ANCHORS.clear()

    def test_default_context_hysteresis_bounds_reprefill_cost(self) -> None:
        self.assertLessEqual(bridge.CONTEXT_BUDGET_TOKENS, 12000)
        self.assertLessEqual(bridge.CONTEXT_TRIM_TARGET, 5000)
        self.assertGreaterEqual(bridge.CONTEXT_BUDGET_TOKENS - bridge.CONTEXT_TRIM_TARGET, 5000)

    def test_strip_degenerate_short_turns_catches_2_to_6_char_stubs_and_recovers(self) -> None:
        msgs = [
            {"role": "system", "content": "You are Capri."},
            {"role": "user", "content": "Расскажи про проект"},
            {"role": "assistant", "content": "Капри работает локально на Wayland и Basalt."},
            {"role": "user", "content": "Что ещё?"},
            {"role": "assistant", "content": "Ну"},
            {"role": "user", "content": "Почему молчишь?"},
            {"role": "assistant", "content": "Да."},
            {"role": "user", "content": "Ответь нормально!"},
            {"role": "assistant", "content": "Ага."},
            {"role": "user", "content": "Эй!"},
        ]
        cleaned, dropped = bridge.strip_degenerate_short_turns(msgs)
        self.assertEqual(dropped, 3)
        asst = [m["content"] for m in cleaned if m.get("role") == "assistant"]
        self.assertEqual(asst, ["Капри работает локально на Wayland и Basalt."])
        self.assertEqual(cleaned[-1]["content"], "Эй!")

        payload = {"session_id": "capri-kv-abc", "messages": cleaned}
        recovered = bridge.apply_degeneration_recovery(payload, dropped)
        self.assertNotEqual(recovered["session_id"], "capri-kv-abc")
        # KV-cache stability regression: varying dropped counts MUST map to the exact same recovery slot
        # so Basalt never suffers 0% KV-cache hits (7-8s stalls) on consecutive turns.
        recovered_6 = bridge.apply_degeneration_recovery(payload, 6)
        self.assertEqual(recovered["session_id"], recovered_6["session_id"])
        self.assertGreater(float(recovered.get("presence_penalty", 0.0)), 0.0)
        self.assertIn("полных предложениях", str(recovered["messages"][0]["content"]).lower())

    def test_native_vision_passthrough_detected_from_models_modalities(self) -> None:
        bridge.rewrite_models_payload({
            "object": "list",
            "data": [{
                "id": "Inkling 2 Mini NVFP4-MX8",
                "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
            }],
        })
        self.assertTrue(bridge.upstream_supports_native_vision())

        bridge.rewrite_models_payload({
            "object": "list",
            "data": [{
                "id": "Qwen3.8-Flash-Next UD-IQ2_XS",
                "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
            }],
        })
        self.assertFalse(bridge.upstream_supports_native_vision())

    def test_trim_context_accounts_for_system_prompt_so_kv_anchor_stays_stable(self) -> None:
        # Reproduces real bug: when system prompt is large (> CONTEXT_TRIM_TARGET),
        # forgetting sys_msgs in target_budget caused trimming down to 1 turn on EVERY turn.
        orig_budget = bridge.CONTEXT_BUDGET_TOKENS
        orig_target = bridge.CONTEXT_TRIM_TARGET
        orig_max = bridge.MODEL_MAX_CONTEXT
        bridge._TRIM_ANCHORS.clear()
        try:
            bridge.MODEL_MAX_CONTEXT = 65536
            bridge.CONTEXT_BUDGET_TOKENS = 400
            bridge.CONTEXT_TRIM_TARGET = 200
            big_sys = {"role": "system", "content": "System instruction block. " * 220}  # > 200 tokens!
            msgs: list[dict[str, object]] = [big_sys]
            for i in range(12):
                msgs.append({"role": "user", "content": f"User turn {i}: " + ("word " * 18)})
                msgs.append({"role": "assistant", "content": f"Assistant reply {i}: " + ("reply " * 18)})
            t1, dropped1 = bridge.trim_messages_for_context({"session_id": "kv-sys", "messages": msgs})
            self.assertGreater(dropped1, 0)
            # Must keep multiple recent turns (> 2 non-system messages), not collapse to 1 message!
            conv1 = [m for m in t1["messages"] if m.get("role") != "system"]
            self.assertGreaterEqual(len(conv1), 4, f"Expected >=4 conv messages kept, got {len(conv1)}")
            # Next turn must reuse the EXACT same anchor (0 KV cache shift!)
            msgs2 = msgs + [{"role": "user", "content": "Short follow-up"}]
            t2, _ = bridge.trim_messages_for_context({"session_id": "kv-sys", "messages": msgs2})
            self.assertEqual(t1["messages"][1], t2["messages"][1], "KV anchor must not shift on small follow-up")
        finally:
            bridge.CONTEXT_BUDGET_TOKENS = orig_budget
            bridge.CONTEXT_TRIM_TARGET = orig_target
            bridge.MODEL_MAX_CONTEXT = orig_max
            bridge._TRIM_ANCHORS.clear()

    def test_strip_echoed_voice_tags_cleans_history_and_exposes_short_stubs(self) -> None:
        msgs = [
            {"role": "system", "content": "You are Capri."},
            {"role": "user", "content": "[voice: spoken; read aloud.] Привет"},
            {"role": "assistant", "content": "[voice: Привет, чумба! Всё работает отлично.]"},
            {"role": "user", "content": "[voice: spoken; read aloud.] Посмотри экран"},
            {"role": "assistant", "content": "[voice: Да]"},
            {"role": "user", "content": "[voice: spoken; read aloud.] Что там?"},
            {"role": "assistant", "content": "[voice: ]"},
            {"role": "user", "content": "[voice: spoken; read aloud.] Ответь нормально"},
        ]
        cleaned, stripped_count = bridge.strip_echoed_voice_tags(msgs)
        self.assertEqual(stripped_count, 3)
        # User [voice: ...] prompt must remain untouched
        self.assertTrue(str(cleaned[1]["content"]).startswith("[voice:"))
        # Assistant echoed tag must be stripped cleanly
        self.assertEqual(cleaned[2]["content"], "Привет, чумба! Всё работает отлично.")
        # Exposed short stubs ("Да" and "") are now caught by strip_degenerate_short_turns
        final_msgs, degen_dropped = bridge.strip_degenerate_short_turns(cleaned)
        self.assertEqual(degen_dropped, 2)
        asst_texts = [m["content"] for m in final_msgs if m.get("role") == "assistant"]
        self.assertEqual(asst_texts, ["Привет, чумба! Всё работает отлично."])

        # Leading `---\n\n` divider in assistant reply must also be stripped so TTS is never silenced
        hr_msgs = [
            {"role": "user", "content": "Скажи что-то"},
            {"role": "assistant", "content": "---\n\nОтвечаю вслух: всё работает."},
        ]
        hr_clean, hr_cnt = bridge.strip_echoed_voice_tags(hr_msgs)
        self.assertEqual(hr_cnt, 1)
        self.assertEqual(hr_clean[1]["content"], "Отвечаю вслух: всё работает.")

    def test_inject_durable_memory_is_kv_stable_and_idempotent(self) -> None:
        import sqlite3
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as td:
            db = Path(td) / "memory.db"
            # Missing DB -> silent no-op
            base_msgs = [
                {"role": "system", "content": "You are Capri."},
                {"role": "user", "content": "Привет"},
            ]
            out_miss, cnt_miss = bridge.inject_durable_memory(base_msgs, db_path=str(db))
            self.assertEqual(cnt_miss, 0)
            self.assertEqual(out_miss, base_msgs)

            # Populate facts out of alphabetical order
            conn = sqlite3.connect(str(db))
            conn.execute(
                "CREATE TABLE facts (key TEXT PRIMARY KEY, fact TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '', updated_at REAL NOT NULL)"
            )
            conn.execute("INSERT INTO facts VALUES ('z.os', 'Bazzite Fedora 45', 'os', 100.0)")
            conn.execute("INSERT INTO facts VALUES ('a.gpu', 'RTX 5070 Ti 16GB', 'hw', 200.0)")
            conn.commit()
            conn.close()

            out1, cnt1 = bridge.inject_durable_memory(base_msgs, db_path=str(db))
            out2, cnt2 = bridge.inject_durable_memory(base_msgs, db_path=str(db))
            self.assertEqual(cnt1, 2)
            self.assertEqual(cnt2, 2)
            self.assertEqual(out1[0]["content"], out2[0]["content"], "Injected block must be byte-identical for KV cache")
            # Sorted by key ASC (a.gpu before z.os)
            self.assertLess(out1[0]["content"].index("a.gpu"), out1[0]["content"].index("z.os"))
            # Idempotent: calling again on already-injected messages does not duplicate
            out3, cnt3 = bridge.inject_durable_memory(out1, db_path=str(db))
            self.assertEqual(cnt3, 0)
            self.assertEqual(out3[0]["content"], out1[0]["content"])

    def test_auto_inject_screen_context_triggers_on_visual_query_preserves_prefix_and_redacts_passwords(self) -> None:
        base_msgs = [
            {"role": "system", "content": "Ты Капри."},
            {"role": "user", "content": "Привет, как дела?"},
        ]
        # Non-visual query -> no-op
        out0, added0 = bridge.auto_inject_screen_context(base_msgs, capture_fn=lambda: "Firefox: Новости дня")
        self.assertFalse(added0)
        self.assertEqual(out0, base_msgs)

        # Visual query -> injects ONLY into latest user message (system prompt untouched for KV cache!)
        vis_msgs = [
            {"role": "system", "content": "Ты Капри."},
            {"role": "user", "content": "Посмотри что у меня сейчас на экране"},
        ]
        out1, added1 = bridge.auto_inject_screen_context(vis_msgs, capture_fn=lambda: "Konsole: cargo test OK")
        self.assertTrue(added1)
        self.assertEqual(out1[0]["content"], "Ты Капри.")
        self.assertIn("Авто-зрение экрана (RapidOCR", out1[1]["content"])
        self.assertIn("cargo test OK", out1[1]["content"])

        # Sensitive screen (password prompt) -> blocked by privacy guard
        out_priv, added_priv = bridge.auto_inject_screen_context(vis_msgs, capture_fn=lambda: "KeePassXC: введите пароль")
        self.assertFalse(added_priv)
        self.assertEqual(out_priv, vis_msgs)

        # Developer code mentioning api_key must NOT falsely blind auto-vision
        out_dev, added_dev = bridge.auto_inject_screen_context(
            [{"role": "user", "content": "Ну-ка, что у меня на дисплее?"}],
            capture_fn=lambda: "Окно: Konsole | Текст: def load(api_key): return True",
        )
        self.assertTrue(added_dev)
        self.assertIn("def load(api_key)", out_dev[0]["content"])

        # Visual follow-up continuity: short follow-up after vision turn still gets live screen context
        followup_msgs = [
            {"role": "user", "content": "Озвучь, что ты видишь"},
            {"role": "assistant", "content": "Сейчас гляну экран."},
            {"role": "user", "content": "Ну, давай"},
        ]
        out_fu, added_fu = bridge.auto_inject_screen_context(followup_msgs, capture_fn=lambda: "Окно: Firefox | Ссылки: 74.ru")
        self.assertTrue(added_fu)
        self.assertIn("74.ru", out_fu[-1]["content"])

    def test_capture_auto_vision_escalates_to_vlm_on_garbled_ocr_and_blocks_sensitive(self) -> None:
        from unittest import mock

        # Case 1: RapidOCR returns garbled text -> auto-escalate to `capri-vision see full`
        calls: list[list[str]] = []

        def fake_run(cmd, **_kw):
            calls.append(list(cmd))
            cp = mock.MagicMock()
            cp.returncode = 0
            if "fast" in cmd:
                cp.stdout = json.dumps({
                    "ok": True,
                    "text": "Bключая nponyщeno Hовыe T0D-теcты",
                    "ocr_low_quality": True,
                    "active_app": "brave",
                    "active_window": "YouTube",
                    "links": ["youtube.com"],
                    "elements": [],
                })
            else:
                cp.stdout = json.dumps({
                    "ok": True,
                    "text": "На экране открыт ролик на YouTube с красной кнопкой подписки.",
                })
            return cp

        with mock.patch.object(bridge.subprocess, "run", side_effect=fake_run):
            txt, kind = bridge._capture_auto_vision_text(ttl_s=0.0, user_prompt="Что на экране?")
        self.assertEqual(kind, "Vision")
        self.assertIn("YouTube", txt)
        self.assertIn("Анализ Vision:", txt)
        self.assertEqual(len(calls), 2)
        self.assertIn("see", calls[1])

        # Case 2: Sensitive KeePassXC window -> MUST NOT escalate to Vision VLM
        calls_priv: list[list[str]] = []

        def fake_run_priv(cmd, **_kw):
            calls_priv.append(list(cmd))
            cp = mock.MagicMock()
            cp.returncode = 0
            cp.stdout = json.dumps({
                "ok": True,
                "text": "",
                "ocr_low_quality": True,
                "active_app": "keepassxc",
                "active_window": "KeePassXC - Passwords",
            })
            return cp

        with mock.patch.object(bridge.subprocess, "run", side_effect=fake_run_priv):
            txt_p, kind_p = bridge._capture_auto_vision_text(ttl_s=0.0, user_prompt="Что на экране?")
        self.assertEqual(txt_p, "")
        self.assertEqual(kind_p, "blocked")
        self.assertEqual(len(calls_priv), 1, "Sensitive window must NEVER escalate to Vision VLM")

    def test_auto_vision_never_flashes_back_to_stale_frame_and_triggers_on_next_or_refresh(self) -> None:
        from unittest import mock

        # Prove default ttl_s=0.0 captures a fresh frame on consecutive calls (zero stale RAM cache)
        frame_n = {"n": 0}

        def fake_run(cmd, **_kw):
            cp = mock.MagicMock()
            cp.returncode = 0
            if "fast" in cmd:
                frame_n["n"] += 1
                cp.stdout = json.dumps({
                    "ok": True,
                    "text": f"Уникальный контент экрана номер {frame_n['n']} для проверки свежести",
                    "ocr_low_quality": False,
                    "active_app": "firefox",
                    "active_window": f"Tab {frame_n['n']}",
                })
            else:
                cp.stdout = json.dumps({"ok": True, "text": f"Новый ролик #{frame_n['n']}"})
            return cp

        with mock.patch.object(bridge.subprocess, "run", side_effect=fake_run):
            t1, _ = bridge._capture_auto_vision_text(user_prompt="Что на экране?")
            t2, _ = bridge._capture_auto_vision_text(user_prompt="Что на экране?")
        self.assertIn("номер 1", t1)
        self.assertIn("номер 2", t2)
        self.assertNotEqual(t1, t2)

        # Prove "Вот это что?" and "Обнови экран" trigger fresh Vision capture + anti-flashback notice
        for q in ("Вот это что?", "Обнови экран, пожалуйста."):
            out, added = bridge.auto_inject_screen_context(
                [{"role": "user", "content": q}],
                capture_fn=lambda: ("Новый ролик про кота", "Vision"),
            )
            self.assertTrue(added, f"Expected auto-vision trigger for: {q}")
            self.assertIn("СВЕЖИЙ КАДР", out[0]["content"])
            self.assertIn("НЕ повторяй старые ролики", out[0]["content"])

    def test_vision_never_loops_on_assistant_text_or_hijacks_web_search_and_context_reset_works(self) -> None:
        # 1. Screen negation + web search must NEVER trigger auto-vision
        neg_msgs = [
            {"role": "user", "content": "Сергей Соседов"},
            {"role": "assistant", "content": "Вижу свежий кадр: TikTok на экране."},
            {"role": "user", "content": "Так не на экране смотри, а в интернете ищи."},
        ]
        out_vis, added_vis = bridge.auto_inject_screen_context(neg_msgs, capture_fn=lambda: ("TikTok", "Vision"))
        self.assertFalse(added_vis, "Screen negation / web search must block auto-vision")

        # 2. Auto-web-search triggers and borrows the topic from the previous user message
        queries: list[str] = []

        def fake_search(q: str) -> str:
            queries.append(q)
            return "- Сергей Соседов — музыкальный критик (https://example.org): биография"

        out_web, added_web = bridge.auto_inject_web_search(neg_msgs, search_fn=fake_search)
        self.assertTrue(added_web)
        self.assertEqual(queries, ["Сергей Соседов"])
        self.assertIn("Авто-веб-поиск", out_web[-1]["content"])

        # 3. Normal non-visual turn after assistant said "Вижу свежий кадр..." must NOT loop into vision!
        loop_msgs = [
            {"role": "user", "content": "Ну, ищи через ве поиск."},
            {"role": "assistant", "content": "Вижу свежий кадр: TikTok на экране."},
            {"role": "user", "content": "Сергей Беседов."},
        ]
        _, added_loop = bridge.auto_inject_screen_context(loop_msgs, capture_fn=lambda: ("TikTok", "Vision"))
        self.assertFalse(added_loop, "Assistant screen reply must never cause a self-feeding vision loop")

        # 4. Explicit voice/text context reset drops all prior history immediately
        rst_payload = {
            "session_id": "capri-reset-test",
            "messages": [
                {"role": "system", "content": "Ты Капри."},
                {"role": "user", "content": "Старый вопрос 1"},
                {"role": "assistant", "content": "Старый ответ 1"},
                {"role": "user", "content": "Старый вопрос 2"},
                {"role": "assistant", "content": "Старый ответ 2"},
                {"role": "user", "content": "[voice: spoken] Сбрось контекст, начнём с чистого листа."},
            ],
        }
        trimmed, dropped = bridge.trim_messages_for_context(rst_payload)
        self.assertEqual(dropped, 4)
        self.assertEqual(len(trimmed["messages"]), 2)
        self.assertEqual(trimmed["messages"][0]["role"], "system")
        self.assertIn("Сбрось контекст", trimmed["messages"][1]["content"])

    def test_ephemeral_screen_alert_compaction_and_difflib_repetition_loop_breaker(self) -> None:
        # 1. Stale watch:screen_alert events older than keep_tail are dropped while recent ones stay
        ev_msgs = [
            {"role": "system", "content": "Ты Капри."},
            {"role": "user", "content": '<event id="1" source="watch:screen_alert">[watch] old screen 1</event>'},
            {"role": "assistant", "content": "Ок, вижу."},
            {"role": "user", "content": "Как дела?"},
            {"role": "assistant", "content": "Отлично!"},
            {"role": "user", "content": '<event id="2" source="watch:screen_alert">[watch] fresh screen 2</event>'},
        ]
        compacted, dropped_ev = bridge.strip_stale_ephemeral_events(ev_msgs, keep_tail=2)
        self.assertEqual(dropped_ev, 1)
        self.assertNotIn("old screen 1", json.dumps(compacted, ensure_ascii=False))
        self.assertIn("fresh screen 2", json.dumps(compacted, ensure_ascii=False))

        # 2. difflib.SequenceMatcher repetition-loop breaker drops earlier duplicate assistant turns
        loop_msgs = [
            {"role": "system", "content": "Ты Капри."},
            {"role": "user", "content": "Дальше, вот это что?"},
            {"role": "assistant", "content": "Смотрю. Ролик Лемми Хэнговер в TikTok: женщина с платком в деревянной комнате, рядом комод."},
            {"role": "user", "content": "Обнови экран"},
            {"role": "assistant", "content": "Смотрю. Ролик Лемми Хэнговер в TikTok: женщина с платком в деревянной комнате, рядом комод и бумаги."},
            {"role": "user", "content": "Найди погоду в интернете"},
        ]
        cleaned, dup_cnt = bridge.break_repetition_loops(loop_msgs)
        self.assertEqual(dup_cnt, 1)
        # Earlier duplicate turn is dropped; newest state and latest user prompt remain intact
        self.assertEqual(len(cleaned), 4)
        self.assertIn("Найди погоду", cleaned[-1]["content"])

    def test_run_auto_web_search_uses_no_optimize_and_max_results_flags(self) -> None:
        from unittest import mock

        seen_cmds: list[list[str]] = []

        def fake_run(cmd, **_kw):
            seen_cmds.append(list(cmd))
            cp = mock.MagicMock()
            cp.returncode = 0
            cp.stdout = json.dumps({
                "results": [
                    {"title": "Test Result", "url": "https://example.org", "snippet": "Verified live search."}
                ]
            })
            return cp

        with mock.patch.object(bridge.subprocess, "run", side_effect=fake_run):
            txt = bridge._run_auto_web_search("Сергей Соседов")
        self.assertEqual(len(seen_cmds), 1)
        self.assertIn("--no-optimize", seen_cmds[0])
        self.assertIn("--max-results", seen_cmds[0])
        self.assertNotIn("--limit", seen_cmds[0])
        self.assertIn("Test Result", txt)

    def test_system_and_mcp_commands_never_hijacked_by_auto_vision(self) -> None:
        system_prompts = [
            "Вчера ты могла нормально обновить систему через себя, а сейчас нет.",
            "Да не через Vision, а через MCP!",
            "Используй MCP или терминал, обнови систему, обнови флатпаки.",
            "Открой консоль, зайди и обнови.",
            "Перезапусти сервис через capri-pc и проверь логи.",
        ]
        for q in system_prompts:
            msgs = [
                {"role": "user", "content": "Что на экране?"},
                {"role": "assistant", "content": "Вижу рабочий стол."},
                {"role": "user", "content": q},
            ]
            out, added = bridge.auto_inject_screen_context(msgs, capture_fn=lambda: ("Desktop", "Vision"))
            self.assertFalse(added, f"Auto-vision must NEVER hijack system/MCP command: {q}")
            self.assertEqual(out, msgs)

    def test_web_search_engine_routing_query_cleaning_cache_and_anti_hallucination(self) -> None:
        from unittest import mock

        self.assertEqual(bridge._select_web_search_engine("последние новости про Linux сегодня"), "news")
        self.assertEqual(bridge._select_web_search_engine("github репозиторий capri-syn"), "github")
        self.assertEqual(bridge._select_web_search_engine("википедия квантовая запутанность"), "wikipedia")
        self.assertEqual(bridge._select_web_search_engine("как настроить wireguard на fedora"), "web")

        # Empty/timeout search MUST inject explicit anti-hallucination note instead of silently failing
        msgs_fail = [{"role": "user", "content": "Капри, поищи в интернете погоду в Москве"}]
        out_fail, injected_fail = bridge.auto_inject_web_search(msgs_fail, search_fn=lambda _q: "")
        self.assertTrue(injected_fail)
        self.assertIn("НЕ выдумывай", str(out_fail[-1]["content"]))

        # Successful search MUST inject anti-re-search directive so Capri speaks results immediately
        msgs_ok = [{"role": "user", "content": "Загугли пожалуйста свежую версию Rust"}]
        out_ok, injected_ok = bridge.auto_inject_web_search(
            msgs_ok, search_fn=lambda _q: "- Rust 1.88 (https://rust-lang.org): Released."
        )
        self.assertTrue(injected_ok)
        self.assertIn("НЕ вызывай повторно", str(out_ok[-1]["content"]))

        # System/MCP commands MUST NOT trigger web search
        msgs_sys = [{"role": "user", "content": "Найди и перезапусти сервис через capri-pc и mcp"}]
        out_sys, injected_sys = bridge.auto_inject_web_search(msgs_sys, search_fn=lambda _q: "should not run")
        self.assertFalse(injected_sys)
        self.assertEqual(out_sys, msgs_sys)

        # TTL cache prevents redundant subprocess crawls for identical query
        bridge._AUTO_WEB_CACHE.clear()
        calls = 0

        def fake_run(cmd, **_kw):
            nonlocal calls
            calls += 1
            cp = mock.MagicMock()
            cp.returncode = 0
            cp.stdout = json.dumps({"results": [{"title": "Cached Hit", "url": "https://example.org", "snippet": "Fast"}]})
            return cp

        with mock.patch.object(bridge.subprocess, "run", side_effect=fake_run):
            t1, st1 = bridge._run_auto_web_search_ex("cached query rust 2026")
            t2, st2 = bridge._run_auto_web_search_ex("cached query rust 2026")
        self.assertEqual((st1, st2), ("ok", "ok"))
        self.assertEqual(t1, t2)
        self.assertEqual(calls, 1)


if __name__ == "__main__":
    unittest.main()
