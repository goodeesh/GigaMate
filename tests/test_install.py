"""Sanity checks for live install/uninstall and packaging assets.

The legacy ``install.sh`` script has been retired in favour of native packages
and the source tarball. ``uninstall.sh`` is kept for one release to clean up
existing script-based installs.
"""

import subprocess
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
UNINSTALL = REPO_ROOT / "uninstall.sh"


def test_uninstall_bash_syntax():
    res = subprocess.run(["bash", "-n", str(UNINSTALL)], capture_output=True, text=True)
    assert res.returncode == 0, f"{UNINSTALL.name} failed bash -n:\n{res.stderr}"


def test_uninstall_cleans_up_repair_helper_and_polkit():
    text = UNINSTALL.read_text()
    assert "/usr/lib/gigamate/gigamate-repair" in text
    assert "50-gigamate-repair.rules" in text
    assert "org.gigamate.repair.policy" in text


def test_consolidated_polkit_rule():
    repo_root = Path(__file__).resolve().parent.parent
    rule = repo_root / "data" / "50-gigamate.rules"
    assert rule.exists(), "data/50-gigamate.rules must exist"
    text = rule.read_text()
    assert text.startswith("// GigaMate —")
    assert text.count("polkit.addRule(") == 1
    assert 'subject.isInGroup("wheel")' in text
    assert 'subject.isInGroup("sudo")' in text
    for action in (
        "org.gigamate.dgpu.control",
        "org.gigamate.dgpu-gate.control",
        "org.gigamate.repair.driver",
        "org.freedesktop.systemd1.manage-units",
        "nvidia-powerd.service",
    ):
        assert action in text, f"Missing {action} in data/50-gigamate.rules"


def test_systemd_user_preset():
    preset = Path(__file__).resolve().parent.parent / "data" / "90-gigamate.preset"
    assert preset.exists(), "data/90-gigamate.preset must exist"
    lines = [ln.strip() for ln in preset.read_text().splitlines() if ln.strip() and not ln.strip().startswith("#")]
    assert "enable gigamate.service" in lines
    # The unified gigamate-core daemon replaced the separate dGPU watcher unit.
    assert "enable gigamate-dgpu.service" not in lines


def test_smartshift_udev_rule_has_dmi_vendor_guard():
    rule = Path(__file__).resolve().parent.parent / "data" / "99-gigamate-smartshift.rules"
    text = rule.read_text()
    assert text.startswith("# GigaMate")
    assert "dmi/id" in text
    assert 'ATTR{[dmi/id]sys_vendor}=="*[Gg][Ii][Gg][Aa][Bb][Yy][Tt][Ee]*|*[Aa][Oo][Rr][Uu][Ss]*|*[Gg][Ii][Gg][Aa]-[Bb][Yy][Tt][Ee]*"' in text
    assert 'SUBSYSTEM=="pci"' in text
    assert 'ATTRS{vendor}=="0x1002"' in text
    assert 'TEST=="smartshift_bias"' in text
    assert "smartshift_bias" in text


def test_uninstall_help_and_keep_config_flag():
    res = subprocess.run(["bash", str(UNINSTALL), "--help"], capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    assert "--keep-config" in res.stdout
    res_short = subprocess.run(["bash", str(UNINSTALL), "-h"], capture_output=True, text=True)
    assert res_short.returncode == 0, res_short.stderr
    assert "--keep-config" in res_short.stdout
    # Also ensure bash -n passes.
    res_syntax = subprocess.run(["bash", "-n", str(UNINSTALL)], capture_output=True, text=True)
    assert res_syntax.returncode == 0, res_syntax.stderr
