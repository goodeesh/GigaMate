"""Tests for the repair-helper polkit artifacts.

The privileged repair helper is now the Rust `repair-helper` binary; the
standalone Python `data/gigamate-repair` script no longer exists. What remains
testable from Python is the polkit action/policy wiring that authorises it.
"""

from pathlib import Path

DATA_DIR = Path(__file__).resolve().parent.parent / "data"


class TestPolkit:
    def test_policy_is_valid_xml(self):
        import xml.etree.ElementTree as ET

        ET.parse(DATA_DIR / "org.gigamate.repair.policy")

    def test_rule_references_action(self):
        rule = (DATA_DIR / "50-gigamate.rules").read_text()
        assert "org.gigamate.repair.driver" in rule
