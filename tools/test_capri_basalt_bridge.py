import importlib.machinery
import importlib.util
import pathlib
import unittest

BRIDGE_PATH = pathlib.Path(__file__).resolve().parent / "capri-basalt-bridge"
loader = importlib.machinery.SourceFileLoader("capri_basalt_bridge", str(BRIDGE_PATH))
spec = importlib.util.spec_from_loader(loader.name, loader)
bridge = importlib.util.module_from_spec(spec)
loader.exec_module(bridge)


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


if __name__ == "__main__":
    unittest.main()
