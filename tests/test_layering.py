"""Import layering: UI modules must not talk to hardware modules directly.

Ratchet: ``VIOLATIONS_ALLOWED`` is the frozen list of violations captured on
the day this test landed. The list may only shrink — adding an entry means a
new UI module bypassed the daemon owner (see docs/ARCHITECTURE.md, principle
P4). Remove entries as the IPC-client migration (Stage 4) lands.
"""

from __future__ import annotations

import ast
from pathlib import Path

SRC = Path(__file__).resolve().parents[1] / "src" / "gigamate"

HARDWARE_MODULES = ("protocol", "lamparray", "acpi", "dgpu_gate", "battery")

# Frozen 2026-11-29 from `python -m tests.test_layering` on main @ 5.1.1.
VIOLATIONS_ALLOWED: dict[str, list[str]] = {
    "ui/dgpu_gate_dialog.py": ["battery"],
    "ui/onboarding.py": ["battery", "lamparray"],
    "ui/pages/automation_page.py": ["battery"],
    "ui/pages/battery_page.py": ["battery"],
    "ui/pages/dashboard_page.py": ["acpi", "battery"],
    "ui/pages/gpu_page.py": ["acpi", "battery"],
    "ui/pages/rgb_page.py": ["lamparray", "protocol"],
}


def _hardware_imports(path: Path) -> list[str]:
    """Return the hardware modules imported anywhere in ``path``."""
    tree = ast.parse(path.read_text(encoding="utf-8"))
    found: set[str] = set()
    for node in ast.walk(tree):
        names: list[str] = []
        if isinstance(node, ast.Import):
            names = [alias.name for alias in node.names]
        elif isinstance(node, ast.ImportFrom) and node.module:
            names = [node.module]
        for name in names:
            root = name.split(".")[0]
            if root in HARDWARE_MODULES:
                found.add(root)
    return sorted(found)


def _current_violations() -> dict[str, list[str]]:
    violations: dict[str, list[str]] = {}
    for path in sorted((SRC / "ui").rglob("*.py")):
        hits = _hardware_imports(path)
        if hits:
            violations[str(path.relative_to(SRC))] = hits
    return violations


def test_ui_imports_hardware_only_via_allowlist():
    current = _current_violations()
    for rel, hits in current.items():
        allowed = VIOLATIONS_ALLOWED.get(rel, [])
        assert hits == allowed, (
            f"{rel} imports hardware modules {hits} but the allowlist says {allowed}. "
            "Remove entries as the migration lands; never add one (see "
            "docs/ARCHITECTURE.md P4)."
        )
    for rel in VIOLATIONS_ALLOWED:
        assert rel in current, (
            f"{rel} is in VIOLATIONS_ALLOWED but no longer imports hardware; "
            "remove the stale entry."
        )


if __name__ == "__main__":  # pragma: no cover - dump helper
    import pprint

    pprint.pprint(_current_violations(), sort_dicts=True)
