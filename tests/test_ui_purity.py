"""UI purity and IPC offline-handling tests (zero external dependencies)."""

from __future__ import annotations

import ast
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
SRC_GIGAMATE = REPO_ROOT / "src" / "gigamate"
UI_ROOT = SRC_GIGAMATE / "ui"
DATA_DIR = REPO_ROOT / "data"

DELETED_BACKEND_MODULES = frozenset(
    {
        "acpi",
        "battery",
        "capabilities",
        "config",
        "dgpu_gate",
        "dgpu_tune",
        "doctor",
        "gpu",
        "hardware",
        "hotkeys",
        "idle",
        "lamparray",
        "paths",
        "power_limits",
        "protocol",
        "system_power",
        "updates",
        "usbc_power",
    }
)

DELETED_DATA_FILES = (
    "gigamate-dgpu-gate",
    "gigamate-dgpu-nvml",
    "gigamate-repair",
    "gigamate-dgpu.service",
)

EXEC_CALL_NAMES = frozenset(
    {
        "run",
        "Popen",
        "call",
        "check_call",
        "check_output",
        "system",
        "popen",
        "start",
        "startDetached",
        "execl",
        "execle",
        "execlp",
        "execlpe",
        "execv",
        "execve",
        "execvp",
        "execvpe",
        "spawnl",
        "spawnle",
        "spawnlp",
        "spawnlpe",
        "spawnv",
        "spawnve",
        "spawnvp",
        "spawnvpe",
    }
)

FILE_IO_CALL_NAMES = frozenset({"open", "write_text", "write_bytes"})


def _iter_ui_py_files() -> list[Path]:
    return sorted(UI_ROOT.rglob("*.py"))


def _call_name(node: ast.Call) -> str | None:
    if isinstance(node.func, ast.Name):
        return node.func.id
    if isinstance(node.func, ast.Attribute):
        return node.func.attr
    return None


def _collect_string_literals(node: ast.AST) -> list[str]:
    strings: list[str] = []
    for child in ast.walk(node):
        if isinstance(child, ast.Constant) and isinstance(child.value, str):
            strings.append(child.value)
    return strings


def _resolve_relative_package(py_file: Path, level: int) -> list[str]:
    """Return the package parts (relative to `src/`) reached by `level` dots."""
    rel_parts = py_file.relative_to(REPO_ROOT / "src").parts
    # Module's enclosing package parts: drop filename (unless __init__.py? same dir)
    pkg_parts = list(rel_parts[:-1])
    if level <= 1:
        return pkg_parts
    up = level - 1
    if up >= len(pkg_parts):
        return []
    return pkg_parts[: len(pkg_parts) - up]


class TestUiPurity(unittest.TestCase):
    def test_src_gigamate_top_level_contains_only_ui_entry_files(self) -> None:
        self.assertTrue(SRC_GIGAMATE.is_dir(), f"missing {SRC_GIGAMATE}")
        entries = {
            p.name for p in SRC_GIGAMATE.iterdir() if p.name != "__pycache__"
        }
        self.assertEqual(
            entries,
            {"__init__.py", "__main__.py", "ui"},
            f"unexpected top-level entries in {SRC_GIGAMATE}: {sorted(entries)}",
        )

    def test_data_dir_excludes_deleted_python_helpers_and_dgpu_service(self) -> None:
        self.assertTrue(DATA_DIR.is_dir(), f"missing {DATA_DIR}")
        for filename in DELETED_DATA_FILES:
            self.assertFalse(
                (DATA_DIR / filename).exists(),
                f"deleted legacy file still exists: {DATA_DIR / filename}",
            )

    def test_ui_ast_has_zero_deleted_backend_imports(self) -> None:
        ui_files = _iter_ui_py_files()
        self.assertGreater(len(ui_files), 0, "expected .py files under src/gigamate/ui/")

        violations: list[str] = []
        for py_file in ui_files:
            rel = py_file.relative_to(REPO_ROOT)
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(rel))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        parts = alias.name.split(".")
                        if parts[0] in DELETED_BACKEND_MODULES:
                            violations.append(f"{rel}:{node.lineno}: import {alias.name}")
                        elif len(parts) >= 2 and parts[0] == "gigamate" and parts[1] in DELETED_BACKEND_MODULES:
                            violations.append(f"{rel}:{node.lineno}: import {alias.name}")
                elif isinstance(node, ast.ImportFrom):
                    if node.level == 0:
                        mod = node.module or ""
                        parts = mod.split(".") if mod else []
                        if parts and parts[0] in DELETED_BACKEND_MODULES:
                            violations.append(f"{rel}:{node.lineno}: from {mod} import ...")
                        elif len(parts) >= 2 and parts[0] == "gigamate" and parts[1] in DELETED_BACKEND_MODULES:
                            violations.append(f"{rel}:{node.lineno}: from {mod} import ...")
                        elif parts == ["gigamate"]:
                            for alias in node.names:
                                if alias.name in DELETED_BACKEND_MODULES:
                                    violations.append(
                                        f"{rel}:{node.lineno}: from gigamate import {alias.name}"
                                    )
                    else:
                        base_pkg = _resolve_relative_package(py_file, node.level)
                        if base_pkg == ["gigamate"]:
                            if node.module:
                                top = node.module.split(".")[0]
                                if top in DELETED_BACKEND_MODULES:
                                    violations.append(
                                        f"{rel}:{node.lineno}: relative import of deleted backend '{top}'"
                                    )
                            else:
                                for alias in node.names:
                                    if alias.name in DELETED_BACKEND_MODULES:
                                        violations.append(
                                            f"{rel}:{node.lineno}: relative import of deleted backend '{alias.name}'"
                                        )

        self.assertEqual(
            violations,
            [],
            "UI files must not import deleted backend modules:\n" + "\n".join(violations),
        )

    def test_ui_ast_has_zero_pkexec_invocations_or_direct_sysfs_hidraw_writes(self) -> None:
        ui_files = _iter_ui_py_files()
        self.assertGreater(len(ui_files), 0, "expected .py files under src/gigamate/ui/")

        violations: list[str] = []
        for py_file in ui_files:
            rel = py_file.relative_to(REPO_ROOT)
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(rel))
            for node in ast.walk(tree):
                if not isinstance(node, ast.Call):
                    continue
                name = _call_name(node)
                call_strings = _collect_string_literals(node)

                if name in EXEC_CALL_NAMES:
                    for s in call_strings:
                        if "pkexec" in s:
                            violations.append(
                                f"{rel}:{node.lineno}: forbidden pkexec invocation via {name}()"
                            )

                # Any direct file I/O or Path construction targeting /sys/ or /dev/hidraw
                if name in FILE_IO_CALL_NAMES or name == "Path":
                    for s in call_strings:
                        if "/sys/" in s or s == "/sys" or "/dev/hidraw" in s:
                            violations.append(
                                f"{rel}:{node.lineno}: forbidden direct hardware path {s!r} in {name}()"
                            )

        self.assertEqual(
            violations,
            [],
            "UI files must not invoke pkexec or access /sys/ or /dev/hidraw:\n"
            + "\n".join(violations),
        )

    def test_ipc_client_handles_daemon_offline_gracefully(self) -> None:
        from gigamate.ui import ipc_client

        with tempfile.TemporaryDirectory(prefix="gigamate-offline-test-") as tmpdir:
            with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": tmpdir}):
                # A real daemon may be running on the developer's machine and a
                # previous test may have populated the read cache.
                ipc_client.invalidate_cache()
                self.assertFalse(ipc_client.core_socket_path().exists())
                self.assertFalse(ipc_client.is_daemon_running())

                for res in (
                    ipc_client.rpc("snapshot", timeout=0.5),
                    ipc_client.snapshot(),
                    ipc_client.get_config(),
                    ipc_client.patch_config({"acpi_profile": 1}),
                ):
                    self.assertIsInstance(res, dict)
                    self.assertIs(res.get("ok"), False)
                    self.assertTrue(res.get("error"), f"expected non-empty error in {res!r}")


if __name__ == "__main__":
    unittest.main()
