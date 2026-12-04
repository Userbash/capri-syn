#!/usr/bin/env python3
"""TDD unit & integration tests for capri-registry (dynamic skill/agent/MCP discovery,
SQLite FTS5 BM25 search, health verification, secret redaction, and MCP stdio)."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path


def _load_registry():
    path = Path(__file__).resolve().parent / "capri-registry"
    loader = importlib.machinery.SourceFileLoader("capri_registry_mod", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = mod
    loader.exec_module(mod)
    return mod


class CapriRegistryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mod = _load_registry()

    def _build_fixture_env(self, root: Path):
        skills_dir = root / "skills"
        (skills_dir / "docker-ops").mkdir(parents=True)
        (skills_dir / "docker-ops" / "SKILL.md").write_text(
            "---\nname: docker-ops\ndescription: Manage Docker and Podman containers safely.\n---\n# Docker Ops\nUse rootless podman.\n",
            encoding="utf-8",
        )
        (skills_dir / "postgres-tuning").mkdir(parents=True)
        (skills_dir / "postgres-tuning" / "SKILL.md").write_text(
            "---\nname: postgres-tuning\ndescription: PostgreSQL indexing and query performance.\n---\n# Postgres\nUse EXPLAIN ANALYZE.\n",
            encoding="utf-8",
        )

        agents_dir = root / "agents"
        agents_dir.mkdir(parents=True)
        (agents_dir / "code-reviewer.md").write_text(
            "---\nname: code-reviewer\ndescription: Reviews pull requests for security and bugs.\n---\nCheck diffs.\n",
            encoding="utf-8",
        )
        (agents_dir / "linux-ops.toml").write_text(
            'name = "linux-ops"\ndescription = "Systemd diagnostics and Linux troubleshooting"\nmodel = "fast"\n',
            encoding="utf-8",
        )

        mcp_json = root / "mcp.json"
        mcp_json.write_text(
            json.dumps({
                "mcpServers": {
                    "demo-vision": {
                        "command": "/usr/bin/python3",
                        "args": ["-c", "pass"],
                        "env": {"API_KEY": "super-secret-value-must-not-be-indexed"},
                    },
                    "broken-srv": {
                        "command": "/nonexistent/binary/xyz",
                        "args": [],
                    },
                }
            }),
            encoding="utf-8",
        )

        desc_json = root / "mcp-descriptors.json"
        desc_json.write_text(
            json.dumps({
                "servers": {
                    "demo-vision": {
                        "tools": [
                            {"name": "see_screen", "description": "Capture desktop screen and analyze UI"},
                        ]
                    }
                }
            }),
            encoding="utf-8",
        )

        db_path = root / "registry.db"
        return self.mod.RegistryPaths(
            skill_dirs=[skills_dir],
            agent_dirs=[agents_dir],
            mcp_json_files=[mcp_json],
            mcp_toml_files=[],
            mcp_descriptor_files=[desc_json],
            db_path=db_path,
        )

    def test_discover_index_and_bm25_search_skills_agents_mcps(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            paths = self._build_fixture_env(Path(td))
            stats = self.mod.refresh_registry(paths)
            self.assertEqual(stats["counts"]["skill"], 2)
            self.assertEqual(stats["counts"]["agent"], 2)
            self.assertEqual(stats["counts"]["mcp"], 2)
            self.assertEqual(stats["counts"]["mcp_tool"], 1)

            res_skill = self.mod.search_registry(paths, "podman containers", kind="skill")
            self.assertGreaterEqual(len(res_skill), 1)
            self.assertEqual(res_skill[0]["name"], "docker-ops")

            res_agent = self.mod.search_registry(paths, "systemd troubleshooting", kind="agent")
            self.assertEqual(res_agent[0]["name"], "linux-ops")

            res_tool = self.mod.search_registry(paths, "desktop screen", kind="mcp_tool")
            self.assertEqual(res_tool[0]["name"], "demo-vision:see_screen")

            # Secrets from MCP env must NEVER appear in the SQLite DB!
            db_bytes = paths.db_path.read_bytes()
            self.assertNotIn(b"super-secret-value-must-not-be-indexed", db_bytes)

    def test_verify_registry_detects_missing_mcp_binary(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            paths = self._build_fixture_env(Path(td))
            self.mod.refresh_registry(paths)
            report = self.mod.verify_registry(paths)
            self.assertFalse(report["ok"])
            broken = [i for i in report["issues"] if i["name"] == "broken-srv"]
            self.assertEqual(len(broken), 1)

    def test_read_skill_is_path_confined(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            paths = self._build_fixture_env(Path(td))
            self.mod.refresh_registry(paths)
            ok = self.mod.read_skill_content(paths, "docker-ops")
            self.assertTrue(ok["ok"])
            self.assertIn("Use rootless podman", ok["content"])

            missing = self.mod.read_skill_content(paths, "../../etc/passwd")
            self.assertFalse(missing["ok"])

    def test_mcp_register_dry_run_and_apply(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            paths = self._build_fixture_env(Path(td))
            mcp_file = paths.mcp_json_files[0]
            dry = self.mod.register_mcp_server(mcp_file, "new-tool", "/usr/bin/python3", ["mcp"], apply=False)
            self.assertTrue(dry["dry_run"])
            self.assertNotIn("new-tool", json.loads(mcp_file.read_text())["mcpServers"])

            applied = self.mod.register_mcp_server(mcp_file, "new-tool", "/usr/bin/python3", ["mcp"], apply=True)
            self.assertTrue(applied["ok"])
            self.assertFalse(applied["dry_run"])
            self.assertIn("new-tool", json.loads(mcp_file.read_text())["mcpServers"])

            bad = self.mod.register_mcp_server(mcp_file, "bad name!", "/usr/bin/python3", [], apply=True)
            self.assertFalse(bad["ok"])

    def test_mcp_stdio_protocol_tools_list_and_search(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            paths = self._build_fixture_env(Path(td))
            r_init = self.mod.handle_mcp_request(
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
                paths=paths,
            )
            self.assertEqual(r_init["result"]["serverInfo"]["name"], "capri-registry")

            r_list = self.mod.handle_mcp_request({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, paths=paths)
            names = {t["name"] for t in r_list["result"]["tools"]}
            self.assertTrue(
                {"registry_search", "registry_list", "registry_refresh", "registry_verify", "registry_read_skill"}.issubset(names)
            )

            r_search = self.mod.handle_mcp_request(
                {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "registry_search", "arguments": {"query": "postgres"}}},
                paths=paths,
            )
            payload = json.loads(r_search["result"]["content"][0]["text"])
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["results"][0]["name"], "postgres-tuning")

    def test_static_typing_security_and_english_comments_gate(self) -> None:
        """Enforce strict return annotations, zero bare excepts, zero dangerous calls,
        and English-only comments across all modern Capri Python tools."""
        import ast
        import re

        tools_dir = Path(__file__).resolve().parent
        checked = [
            tools_dir / "capri-vision",
            tools_dir / "capri-vision-stream",
            tools_dir / "capri-registry",
            tools_dir / "capri-basalt-bridge",
            tools_dir / "capri-pc",
        ]
        for p in checked:
            src = p.read_text(encoding="utf-8")
            tree = ast.parse(src, filename=str(p))
            for node in ast.walk(tree):
                if isinstance(node, ast.FunctionDef):
                    self.assertIsNotNone(node.returns, f"{p.name}:{node.lineno} {node.name}() missing return type")
                elif isinstance(node, ast.ExceptHandler):
                    self.assertIsNotNone(node.type, f"{p.name}:{node.lineno} bare except: forbidden")
                elif isinstance(node, ast.Call):
                    fn = node.func.id if isinstance(node.func, ast.Name) else (
                        node.func.attr if isinstance(node.func, ast.Attribute) else ""
                    )
                    self.assertNotIn(fn, ("eval", "exec", "system", "popen"), f"{p.name}:{node.lineno} unsafe {fn}()")
                    for kw in node.keywords:
                        if kw.arg == "shell" and isinstance(kw.value, ast.Constant):
                            self.assertNotEqual(kw.value.value, True, f"{p.name}:{node.lineno} shell=True forbidden")
            for idx, line in enumerate(src.splitlines(), 1):
                if "#" in line:
                    comment = line.split("#", 1)[1]
                    self.assertIsNone(
                        re.search(r"[А-Яа-яЁё]", comment),
                        f"{p.name}:{idx} non-English comment: {comment[:40]}",
                    )

    def test_persistent_fts5_memory_remember_recall_forget_and_mcp(self):
        mod = self.mod
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            paths = mod.RegistryPaths(
                skill_dirs=[],
                agent_dirs=[],
                mcp_json_files=[],
                mcp_toml_files=[],
                mcp_descriptor_files=[],
                db_path=root / "registry.db",
            )
            r1 = mod.memory_remember(paths, "gpu_budget", "Basalt uses 15.2 GB VRAM; voice and vision stay 0 VRAM", tags="hardware,vram")
            self.assertTrue(r1["ok"])
            self.assertEqual(r1["key"], "gpu_budget")

            # Verify Russian + English FTS5 BM25 recall
            mod.memory_remember(paths, "preferred_lang", "Пользователь предпочитает русский язык и краткие ответы", tags="prefs,ru")
            hits_en = mod.memory_recall(paths, "VRAM voice", limit=5)
            self.assertEqual(len(hits_en), 1)
            self.assertEqual(hits_en[0]["key"], "gpu_budget")

            hits_ru = mod.memory_recall(paths, "русский язык", limit=5)
            self.assertEqual(len(hits_ru), 1)
            self.assertEqual(hits_ru[0]["key"], "preferred_lang")

            # Verify MCP tools/list & tools/call integration
            listed = mod.handle_mcp_request({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}, paths=paths)
            names = {t["name"] for t in listed["result"]["tools"]}
            self.assertTrue({"memory_remember", "memory_recall", "memory_forget"}.issubset(names))

            mcp_recall = mod.handle_mcp_request(
                {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "memory_recall", "arguments": {"query": "VRAM"}}},
                paths=paths,
            )
            payload = json.loads(mcp_recall["result"]["content"][0]["text"])
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["count"], 1)

            # Forget removes the fact cleanly
            fg = mod.memory_forget(paths, "gpu_budget")
            self.assertTrue(fg["ok"])
            self.assertTrue(fg["deleted"])
            self.assertEqual(mod.memory_recall(paths, "VRAM", limit=5), [])


if __name__ == "__main__":
    unittest.main()
