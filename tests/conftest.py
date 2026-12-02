"""Shared pytest configuration for the GigaMate test-suite.

The test-suite must never talk to the developer's live ``gigamate-core``
daemon or mutate ``~/.config/gigamate/``. Isolate ``XDG_RUNTIME_DIR`` and
``XDG_CONFIG_HOME`` to per-test temporary directories automatically.
"""

from __future__ import annotations

import os
import shutil
import tempfile
from pathlib import Path

import pytest


@pytest.fixture(scope="session", autouse=True)
def _isolate_session_runtime_and_config():
    """Prevent tests from reaching the live daemon socket or user config."""
    # Keep XDG_RUNTIME_DIR short (< 108-byte Unix socket path limit) and
    # session-scoped so module-level socket paths stay valid across tests.
    runtime_dir = Path(tempfile.mkdtemp(prefix="gm-rt-"))
    config_dir = Path(tempfile.mkdtemp(prefix="gm-cfg-"))
    old_rt = os.environ.get("XDG_RUNTIME_DIR")
    old_cfg = os.environ.get("XDG_CONFIG_HOME")
    os.environ["XDG_RUNTIME_DIR"] = str(runtime_dir)
    os.environ["XDG_CONFIG_HOME"] = str(config_dir)

    try:
        yield
    finally:
        if old_rt is None:
            os.environ.pop("XDG_RUNTIME_DIR", None)
        else:
            os.environ["XDG_RUNTIME_DIR"] = old_rt
        if old_cfg is None:
            os.environ.pop("XDG_CONFIG_HOME", None)
        else:
            os.environ["XDG_CONFIG_HOME"] = old_cfg
        shutil.rmtree(runtime_dir, ignore_errors=True)
        shutil.rmtree(config_dir, ignore_errors=True)


@pytest.fixture(autouse=True)
def _clear_ipc_cache():
    """Ensure IPC client cache is clean between tests."""
    try:
        from gigamate.ui import ipc_client
        ipc_client.invalidate_cache()
    except ImportError:
        ipc_client = None

    yield

    if ipc_client is not None:
        ipc_client.invalidate_cache()
