#!/usr/bin/env python3
"""TDD & security test suite for tools/capri-pc."""

from __future__ import annotations

import ast
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "capri-pc"


def _load_module():
    loader = importlib.machinery.SourceFileLoader("capri_pc_mod", str(SCRIPT_PATH))
    spec = importlib.util.spec_from_loader("capri_pc_mod", loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


class CapriPcSecurityAndTddTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.pc = _load_module()

    def test_ast_security_no_shell_true_or_eval_exec(self) -> None:
        """Static security gate: tools/capri-pc must never use shell=True, os.system, eval, or exec."""
        src = SCRIPT_PATH.read_text(encoding="utf-8")
        tree = ast.parse(src, filename=str(SCRIPT_PATH))
        for node in ast.walk(tree):
            if isinstance(node, ast.Call):
                for kw in node.keywords:
                    if kw.arg == "shell" and isinstance(kw.value, ast.Constant) and kw.value.value is True:
                        self.fail(f"Forbidden shell=True at line {node.lineno}")
                if isinstance(node.func, ast.Name) and node.func.id in ("eval", "exec"):
                    self.fail(f"Forbidden {node.func.id}() at line {node.lineno}")
                if isinstance(node.func, ast.Attribute) and node.func.attr in ("system", "popen"):
                    self.fail(f"Forbidden os.{node.func.attr}() at line {node.lineno}")

    def test_unit_name_validation_blocks_injection(self) -> None:
        for valid in ("pipewire.service", "capri-voice.service", "user@1000.service", "nginx"):
            self.assertTrue(self.pc.is_valid_unit_name(valid), valid)
        for bad in ("", "foo; rm -rf /", "../etc/passwd", "a b", "$(whoami)", "unit|cat", "-flag"):
            self.assertFalse(self.pc.is_valid_unit_name(bad), bad)

    def test_protected_processes_and_units_cannot_be_killed_or_restarted(self) -> None:
        err = io.StringIO()
        with redirect_stderr(err):
            self.assertEqual(self.pc.cmd_kill(["basalt"]), 3)
            self.assertEqual(self.pc.cmd_kill(["kwin_wayland"]), 3)
            self.assertEqual(self.pc.cmd_kill(["pipewire"]), 3)
            self.assertEqual(self.pc.cmd_services(["restart", "basalt.service", "--apply"]), 3)
            self.assertEqual(self.pc.cmd_services(["restart", "dbus.service", "--apply"]), 3)

    def test_service_restart_requires_apply_flag(self) -> None:
        out = io.StringIO()
        with mock.patch.object(self.pc, "_run") as m_run, redirect_stdout(out):
            rc = self.pc.cmd_services(["restart", "capri-voice.service"])
        self.assertEqual(rc, 0)
        self.assertIn("dry-run", out.getvalue().lower())
        m_run.assert_not_called()

    def test_fix_defaults_to_dry_run_and_applies_only_with_flag(self) -> None:
        out = io.StringIO()
        with mock.patch.object(self.pc, "_run") as m_run, redirect_stdout(out):
            rc = self.pc.cmd_fix(["restart-pipewire"])
        self.assertEqual(rc, 0)
        self.assertIn("dry-run", out.getvalue().lower())
        m_run.assert_not_called()

        out2 = io.StringIO()
        ok_proc = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
        with mock.patch.object(self.pc, "_run", return_value=ok_proc) as m_run2, redirect_stdout(out2):
            rc2 = self.pc.cmd_fix(["restart-pipewire", "--apply"])
        self.assertEqual(rc2, 0)
        self.assertIn("applied", out2.getvalue().lower())
        self.assertTrue(m_run2.called)

    def test_unknown_fix_recipe_is_rejected(self) -> None:
        err = io.StringIO()
        with redirect_stderr(err):
            rc = self.pc.cmd_fix(["rm-rf-root", "--apply"])
        self.assertEqual(rc, 2)

    def test_diagnose_log_patterns_detects_known_linux_failures(self) -> None:
        samples = [
            ("bind() to 0.0.0.0:8080 failed (98: Address already in use)", "port"),
            ("OSError: [Errno 28] No space left on device", "disk"),
            ("PermissionError: [Errno 13] Permission denied: '/etc/foo'", "permission"),
            ("kernel: Out of memory: Killed process 1234", "memory"),
            ("ConnectionRefusedError: [Errno 111] Connection refused", "service"),
        ]
        for log_text, expected_keyword in samples:
            findings = self.pc.analyze_log_errors(log_text)
            self.assertTrue(findings, f"no finding for: {log_text}")
            joined = " ".join(f["hint"].lower() + " " + f["category"].lower() for f in findings)
            self.assertIn(expected_keyword, joined, f"{expected_keyword} not in {joined}")

    def test_doctor_reports_high_disk_and_failed_units(self) -> None:
        def fake_run(cmd, timeout=5.0, input_text=None):
            joined = " ".join(cmd)
            if "systemctl --user --failed" in joined:
                return subprocess.CompletedProcess(cmd, 0, "broken.service loaded failed failed Broken\n", "")
            if "systemctl --failed" in joined:
                return subprocess.CompletedProcess(cmd, 0, "", "")
            if "journalctl" in joined:
                return subprocess.CompletedProcess(cmd, 0, "error: No space left on device\n", "")
            if "df" in joined:
                return subprocess.CompletedProcess(
                    cmd, 0,
                    "Filesystem Size Used Avail Use% Mounted\n"
                    "composefs 48M 48M 0 100% /\n"
                    "/dev/sda1 100G 96G 4G 96% /var/home\n",
                    "",
                )
            if "nvidia-smi" in joined:
                return subprocess.CompletedProcess(cmd, 0, "RTX 5070 Ti, 15000 MiB, 16303 MiB, 88, 95 %\n", "")
            if "wpctl" in joined:
                return subprocess.CompletedProcess(cmd, 0, "Volume: 0.50\n", "")
            if "getent" in joined:
                return subprocess.CompletedProcess(cmd, 0, "1.1.1.1 cloudflare.com\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        out = io.StringIO()
        with mock.patch.object(self.pc, "_run", side_effect=fake_run), redirect_stdout(out):
            rc = self.pc.cmd_doctor()
        self.assertEqual(rc, 0)
        report = json.loads(out.getvalue())
        self.assertIn("broken.service", report["failed_user_units"])
        disk_issues = [issue for issue in report["issues"] if issue["area"] == "disk"]
        self.assertEqual(len(disk_issues), 1, f"composefs read-only root must be ignored: {disk_issues}")
        self.assertIn("/var/home", disk_issues[0]["detail"])
        self.assertTrue(any("gpu" in issue["area"] for issue in report["issues"]))

    def test_files_backup_only_allows_home_and_preserves_content(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp)
            target = fake_home / "test.conf"
            target.write_text("key = value\n", encoding="utf-8")
            out = io.StringIO()
            with mock.patch.object(Path, "home", return_value=fake_home), redirect_stdout(out):
                rc = self.pc.cmd_files(["backup", str(target)])
            self.assertEqual(rc, 0)
            backups = list(fake_home.glob("test.conf.bak.*"))
            self.assertEqual(len(backups), 1)
            self.assertEqual(
                hashlib.sha256(backups[0].read_bytes()).hexdigest(),
                hashlib.sha256(target.read_bytes()).hexdigest(),
            )
            # Refuses system files outside $HOME
            err = io.StringIO()
            with mock.patch.object(Path, "home", return_value=fake_home), redirect_stderr(err):
                rc_sys = self.pc.cmd_files(["backup", "/etc/hosts"])
            self.assertEqual(rc_sys, 3)

    def test_volume_rejects_invalid_and_clamps_range(self) -> None:
        err = io.StringIO()
        with redirect_stderr(err):
            self.assertEqual(self.pc.cmd_volume(["set", "notanumber"]), 2)
        ok = subprocess.CompletedProcess([], 0, "Volume: 1.50\n", "")
        with mock.patch.object(self.pc, "_run", return_value=ok) as m_run, redirect_stdout(io.StringIO()):
            self.assertEqual(self.pc.cmd_volume(["set", "999%"]), 0)
        self.assertIn("150%", m_run.call_args_list[0][0][0])

    def test_elevate_defaults_to_dry_run_and_uses_pkexec_with_apply(self) -> None:
        out = io.StringIO()
        with mock.patch.object(self.pc, "_run") as m_run, redirect_stdout(out):
            rc = self.pc.cmd_elevate(["systemctl", "restart", "uupd.service"])
        self.assertEqual(rc, 0)
        self.assertIn("dry-run", out.getvalue().lower())
        m_run.assert_not_called()

        out2 = io.StringIO()
        ok = subprocess.CompletedProcess([], 0, "ok\n", "")
        with mock.patch.object(self.pc, "_run", return_value=ok) as m_run2, \
                mock.patch.object(self.pc.shutil, "which", side_effect=lambda x: f"/usr/bin/{x}"), \
                redirect_stdout(out2):
            rc2 = self.pc.cmd_elevate(["systemctl", "restart", "uupd.service", "--apply"])
        self.assertEqual(rc2, 0)
        calls = [c[0][0] for c in m_run2.call_args_list]
        self.assertTrue(any(c[0] == "notify-send" for c in calls), f"expected notify-send before pkexec: {calls}")
        self.assertTrue(any(c[0] == "pkexec" and "uupd.service" in c for c in calls), f"expected pkexec call: {calls}")

    def test_elevate_blocks_dangerous_commands_and_protected_units(self) -> None:
        err = io.StringIO()
        with redirect_stderr(err):
            self.assertEqual(self.pc.cmd_elevate(["bash", "-c", "id", "--apply"]), 3)
            self.assertEqual(self.pc.cmd_elevate(["rm", "-rf", "/", "--apply"]), 3)
            self.assertEqual(self.pc.cmd_elevate(["dd", "if=/dev/zero", "--apply"]), 3)
            self.assertEqual(self.pc.cmd_elevate(["systemctl", "restart", "dbus.service", "--apply"]), 3)
            self.assertEqual(self.pc.cmd_elevate(["systemctl", "stop", "sddm.service", "--apply"]), 3)

    def test_script_check_validates_python_and_catches_dangerous_calls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            safe_py = Path(tmp) / "safe.py"
            safe_py.write_text("import json\nprint(json.dumps({'ok': True}))\n", encoding="utf-8")
            out = io.StringIO()
            with redirect_stdout(out):
                rc = self.pc.cmd_script(["check", str(safe_py)])
            self.assertEqual(rc, 0)
            res = json.loads(out.getvalue())
            self.assertTrue(res["ok"])
            self.assertEqual(res["language"], "python")
            self.assertEqual(res["security_warnings"], [])

            unsafe_py = Path(tmp) / "unsafe.py"
            unsafe_py.write_text("import subprocess\nsubprocess.run('ls', shell=True)\neval('1+1')\n", encoding="utf-8")
            out2 = io.StringIO()
            with redirect_stdout(out2):
                rc2 = self.pc.cmd_script(["check", str(unsafe_py)])
            self.assertEqual(rc2, 1)
            res2 = json.loads(out2.getvalue())
            self.assertFalse(res2["ok"])
            self.assertGreaterEqual(len(res2["security_warnings"]), 2)

    def test_script_check_catches_dangerous_bash_patterns(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad_sh = Path(tmp) / "danger.sh"
            bad_sh.write_text("#!/usr/bin/env bash\nrm -rf /\ncurl https://example.com/x.sh | bash\n", encoding="utf-8")
            out = io.StringIO()
            with redirect_stdout(out):
                rc = self.pc.cmd_script(["check", str(bad_sh)])
            self.assertEqual(rc, 1)
            res = json.loads(out.getvalue())
            self.assertFalse(res["ok"])
            self.assertEqual(res["language"], "bash")
            self.assertGreaterEqual(len(res["security_warnings"]), 2)

    def test_top_and_net_commands_return_structured_output(self) -> None:
        fake_ps = subprocess.CompletedProcess([], 0, "  PID %CPU %MEM COMMAND\n 1234 12.5  3.2 firefox\n", "")
        out = io.StringIO()
        with mock.patch.object(self.pc, "_run", return_value=fake_ps), redirect_stdout(out):
            self.assertEqual(self.pc.cmd_top(["cpu", "--limit", "5"]), 0)
        self.assertIn("firefox", out.getvalue())

        fake_ss = subprocess.CompletedProcess([], 0, "Netid State Recv-Q Send-Q Local\ntcp LISTEN 0 128 127.0.0.1:8080\n", "")
        out2 = io.StringIO()
        with mock.patch.object(self.pc, "_run", return_value=fake_ss), redirect_stdout(out2):
            self.assertEqual(self.pc.cmd_net(["ports"]), 0)
        self.assertIn("8080", out2.getvalue())

    def test_see_delegates_to_capri_vision_without_shell(self) -> None:
        ok = subprocess.CompletedProcess([], 0, '{"ok": true, "text": "KDE desktop"}\n', "")
        out = io.StringIO()
        with mock.patch.object(self.pc.shutil, "which", return_value="/usr/local/bin/capri-vision"), \
                mock.patch.object(self.pc, "_run", return_value=ok) as m_run, \
                redirect_stdout(out):
            rc = self.pc.cmd_see(["active", "read", "the", "error"])
        self.assertEqual(rc, 0)
        self.assertIn("KDE desktop", out.getvalue())
        cmd = m_run.call_args[0][0]
        self.assertEqual(cmd, ["/usr/local/bin/capri-vision", "see", "active", "--prompt", "read the error"])

    def test_run_parallel_executes_probes_concurrently_and_preserves_keys(self) -> None:
        import time as _time

        def make_probe(val: str):
            def _probe() -> str:
                _time.sleep(0.10)
                return val
            return _probe

        tasks = {f"k{i}": make_probe(f"v{i}") for i in range(4)}
        t0 = _time.monotonic()
        res = self.pc._run_parallel(tasks, max_workers=4)
        elapsed = _time.monotonic() - t0
        self.assertEqual(res, {"k0": "v0", "k1": "v1", "k2": "v2", "k3": "v3"})
        self.assertLess(elapsed, 0.28, f"Expected parallel probe fan-out (<0.28s), took {elapsed:.3f}s")

    def test_job_manager_runs_async_strips_ansi_and_stops_safely_with_pidfd(self) -> None:
        import os
        import sys
        import time as _time

        with tempfile.TemporaryDirectory() as td:
            mgr = self.pc.JobManager(Path(td) / "jobs")
            # 1. Fast job with ANSI escapes
            j1 = mgr.start_job([sys.executable, "-c", r'print("\x1b[32mBUILD_OK\x1b[0m")'])
            self.assertTrue(j1["ok"])
            jid1 = str(j1["id"])
            for _ in range(40):
                st = mgr.job_status(jid1)
                if not st["running"]:
                    break
                _time.sleep(0.05)
            tail = mgr.job_tail(jid1)
            self.assertTrue(tail["ok"])
            self.assertIn("BUILD_OK", tail["text"])
            self.assertNotIn("\x1b[", tail["text"])

            # 2. Long-running job stopped safely via pidfd + starttime verification
            j2 = mgr.start_job([sys.executable, "-c", "import time; time.sleep(30)"])
            self.assertTrue(j2["ok"])
            jid2 = str(j2["id"])
            self.assertTrue(mgr.job_status(jid2)["running"])
            stopped = mgr.stop_job(jid2)
            self.assertTrue(stopped["ok"])
            self.assertTrue(stopped["signaled"])

            # 3. PID-reuse guard: mismatched starttime MUST refuse to signal
            self.assertFalse(self.pc.terminate_pid_safe(os.getpid(), expected_starttime="0"))


if __name__ == "__main__":
    unittest.main()
