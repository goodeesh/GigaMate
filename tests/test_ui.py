import os
from unittest.mock import MagicMock, patch

import pytest

# Ensure headless Qt execution in tests
os.environ["QT_QPA_PLATFORM"] = "offscreen"

try:
    from PyQt6.QtWidgets import QApplication
except (ImportError, OSError) as exc:
    pytest.skip(f"PyQt6/libEGL not available in this test environment: {exc}", allow_module_level=True)


@pytest.fixture(scope="session")
def qapp():
    app = QApplication.instance()
    if app is None:
        app = QApplication([])
    return app



def test_main_window_creation(qapp):
    from gigamate.ui.main_window import MainWindow

    win = MainWindow()
    assert win.windowTitle() == "GigaMate Center"
    assert win.stack.count() == 6

    # Check navigation switches pages
    win.btn_battery.click()
    assert win.stack.currentIndex() == 1

    win.btn_rgb.click()
    assert win.stack.currentIndex() == 2

    win.btn_gpu.click()
    assert win.stack.currentIndex() == 3

    win.btn_automation.click()
    assert win.stack.currentIndex() == 4

    win.btn_settings.click()
    assert win.stack.currentIndex() == 5

    win.btn_dashboard.click()
    assert win.stack.currentIndex() == 0


def test_every_page_fits_the_narrowest_window(qapp):
    """No page may need more width than the window can give it.

    The pages sit in scroll areas with the horizontal scrollbar switched off, so
    a page whose minimum width exceeds the viewport is simply *clipped* — that is
    what made the battery (775 px) and settings (823 px) pages look broken on a
    narrow window while the GPU page (351 px) reflowed correctly. Prose must wrap
    and chip/button rows must flow.
    """
    from PyQt6.QtWidgets import QScrollArea

    from gigamate.ui.main_window import MainWindow

    win = MainWindow()
    win.show()
    try:
        # The worst case: the window at its own minimum width.
        win.resize(win.minimumSize())
        qapp.processEvents()
        available = win.stack.width()
        assert available > 0

        for idx, name in enumerate(("dashboard", "battery", "rgb", "gpu", "automation", "settings")):
            win.stack.setCurrentIndex(idx)
            qapp.processEvents()
            area = win.stack.currentWidget()
            assert isinstance(area, QScrollArea)
            page = area.widget()
            need = page.minimumSizeHint().width()
            assert need <= available, (
                f"{name} page needs {need}px but only {available}px is available — "
                f"its prose must wrap and its rows must flow"
            )
    finally:
        win.close()
        win.deleteLater()


def test_flow_container_wraps_and_reports_height(qapp):
    """A flow row must get taller as it gets narrower, not wider."""
    from PyQt6.QtWidgets import QLabel

    from gigamate.ui.flow_layout import FlowContainer

    container = FlowContainer(spacing=8)
    for i in range(4):
        container.addWidget(QLabel(f"chip number {i}"))
    container.resize(600, 40)
    container.show()
    qapp.processEvents()

    wide = container.heightForWidth(600)
    narrow = container.heightForWidth(150)
    assert narrow > wide, f"flow row did not wrap (wide={wide}, narrow={narrow})"
    assert container.minimumSize().width() < 150, \
        "a wrapping row must not carry the sum of its children as a minimum"
    container.deleteLater()


def test_gpu_sliders_do_not_eat_the_scroll_wheel(qapp):
    """Scrolling the page must not retune the GPU clocks."""
    from PyQt6.QtCore import QPoint, QPointF, Qt
    from PyQt6.QtGui import QWheelEvent

    import gigamate.ui.pages.gpu_page as gp

    page = gp.GpuPage()
    page.uv_slider.setValue(120)
    for slider in (page.uv_slider, page.max_slider, page.mem_slider, page.usbc_split_slider, page.usbc_buffer_slider):
        before = slider.value()
        event = QWheelEvent(
            QPointF(10, 10), QPointF(10, 10), QPoint(0, 0), QPoint(0, 120),
            Qt.MouseButton.NoButton, Qt.KeyboardModifier.NoModifier,
            Qt.ScrollPhase.ScrollUpdate, False,
        )
        slider.wheelEvent(event)
        assert slider.value() == before, "wheel over a slider changed its value"
        assert not event.isAccepted(), "wheel event should be passed to the scroll area"
    page.deleteLater()


def test_rgb_page_color_highlighting(qapp):
    from gigamate.ui.main_window import MainWindow

    win = MainWindow()
    rgb = win.page_rgb

    # Select Red
    rgb.hex_input.setText("#ff0000")
    assert rgb.hex_input.text().upper() == "#FF0000"

    # Select Blue
    rgb.hex_input.setText("#0000ff")
    assert rgb.hex_input.text().upper() == "#0000FF"


def test_single_instance_ipc(qapp):
    from gigamate.ui.main_window import MainWindow, SingleInstanceServer, IPC_SOCKET_NAME
    from PyQt6.QtNetwork import QLocalSocket

    win = MainWindow()
    server = SingleInstanceServer(win)
    try:
        # Simulate secondary client connecting
        client = QLocalSocket()
        client.connectToServer(IPC_SOCKET_NAME)
        assert client.waitForConnected(1000)
        client.write(b"ACTIVATE\n")
        client.waitForBytesWritten(500)
        client.disconnectFromServer()
    finally:
        server.server.close()


def test_battery_page(qapp):
    from gigamate.ui.pages.battery_page import BatteryPage

    page = BatteryPage()
    assert page.limit_slider.value() in range(40, 101)

    # Move slider to 60%
    page._set_slider_value(60)
    assert page.limit_slider.value() == 60
    assert "Limit: 60%" in page.slider_label.text()

    # Move slider to 80%
    page._set_slider_value(80)
    assert page.limit_slider.value() == 80
    assert "Limit: 80%" in page.slider_label.text()


def test_single_instance_quit_ipc(qapp):
    from gigamate.ui.main_window import MainWindow, SingleInstanceServer
    from unittest.mock import patch, MagicMock

    win = MainWindow()
    server = SingleInstanceServer(win)
    try:
        with patch("gigamate.ui.main_window.QApplication.quit") as mock_quit:
            mock_client = MagicMock()
            mock_client.readAll.return_value = b"QUIT\n"
            server._on_ready_read(mock_client)
            assert mock_quit.called
            assert mock_client.disconnectFromServer.called
    finally:
        server.server.close()


def test_ensure_tray_running():
    from gigamate.ui.main_window import ensure_tray_running
    from unittest.mock import patch, MagicMock

    # 1. When already active (the IPC probe must not short-circuit the check)
    mock_run = MagicMock()
    mock_run.return_value = MagicMock(returncode=0, stdout="active\n")
    with patch("gigamate.ui.main_window.ipc_client.is_daemon_running", return_value=False), \
         patch("gigamate.ui.main_window.subprocess.run", mock_run):
        ensure_tray_running()
        assert mock_run.call_count == 1
        assert "is-active" in mock_run.call_args[0][0]

    # 2. When inactive, attempts start
    def fake_run(cmd, **kwargs):
        if "is-active" in cmd:
            if fake_run.called_start:
                return MagicMock(returncode=0, stdout="active\n")
            return MagicMock(returncode=3, stdout="inactive\n")
        if "start" in cmd:
            fake_run.called_start = True
            return MagicMock(returncode=0, stdout="")
        return MagicMock(returncode=1)

    fake_run.called_start = False
    with patch("gigamate.ui.main_window.ipc_client.is_daemon_running", return_value=False), \
         patch("gigamate.ui.main_window.subprocess.run", side_effect=fake_run):
        ensure_tray_running()
        assert fake_run.called_start is True


def test_settings_page_has_repair_driver_button(qapp):
    from gigamate.ui.pages.settings_page import SettingsPage

    page = SettingsPage()
    assert page.btn_repair_driver is not None
    assert page.btn_restart_service is not None


def test_run_gui_refuses_root(qapp):
    from unittest.mock import patch
    from gigamate.ui import main_window

    with patch.object(main_window.os, "geteuid", return_value=0):
        with pytest.raises(SystemExit):
            main_window.run_gui()


def test_aero_instrument_visual_widgets_and_dynamic_accent(qapp):
    """MainWindow navigates all 6 pages, syncs automation, switches dynamic accent, and grabs offscreen."""
    from gigamate.ui.main_window import MainWindow

    win = MainWindow()
    win.show()
    qapp.processEvents()

    for key in ("automation", "settings", "gpu", "battery", "keyboard", "overview"):
        win.navigate_to(key)
        qapp.processEvents()

    with patch.object(win.page_automation, "reload_from_config") as mock_reload:
        win.sync_all_from_config()
        mock_reload.assert_called_once()

    win._on_profile_accent_changed(0)
    win._on_profile_accent_changed(2)
    qapp.processEvents()

    try:
        for idx in range(6):
            win.stack.setCurrentIndex(idx)
            qapp.processEvents()
            pix = win.stack.currentWidget().grab()
            assert not pix.isNull()

        win.resize(2560, 1360)
        qapp.processEvents()
        for page in (
            win.page_dashboard,
            win.page_battery,
            win.page_rgb,
            win.page_gpu,
            win.page_automation,
            win.page_settings,
        ):
            idx = {
                win.page_dashboard: 0,
                win.page_battery: 1,
                win.page_rgb: 2,
                win.page_gpu: 3,
                win.page_automation: 4,
                win.page_settings: 5,
            }[page]
            win.stack.setCurrentIndex(idx)
            qapp.processEvents()
            assert page.width() <= 1140
            assert page.x() > 0

        # Deep-link navigation scrolls to and highlights the exact target setting
        win.resize(1020, 700)
        qapp.processEvents()
        assert any(tx.text() == "Automation" for _b, _ic, tx, _nm in win._nav_items)
        assert win.page_rgb.profile_link_pill._target_page == "automation:profile_rgb"
        assert win.page_rgb.idle_link_pill._target_page == "automation:idle_sleep"
        assert win.page_gpu.auto_gate_link_pill._target_page == "automation:dgpu_gate"
        assert win.page_gpu.boot_apply_link_pill._target_page == "automation:boot_apply"
        assert win.page_battery.cal_link_pill._target_page == "automation:calibration"

        assert win.page_dashboard.kb_brightness_slider._ignore_wheel is True
        win.navigate_to("automation:idle_sleep")
        qapp.processEvents()
        assert win.stack.currentIndex() == 4
        assert win._last_highlighted_widget is win.page_automation.idle_card
        assert win._scroll_by_idx[4].verticalScrollBar().value() > 0
    finally:
        win.close()
        win.deleteLater()


def test_theme_dark_light_tokens_and_system_detection(qapp):
    """THEME proxy, tone_colors, accent_tokens, and stylesheet switch dynamically."""
    from PyQt6.QtCore import Qt
    from gigamate.ui import styles, theme

    try:
        theme.set_active_scheme("dark")
        assert theme.get_active_scheme() == "dark"
        assert theme.is_light_theme() is False
        assert theme.THEME.surface == theme.DARK_TOKENS.surface
        dark_qss = styles.build_stylesheet()
        assert theme.DARK_TOKENS.surface in dark_qss
        assert theme.tone_colors("success")[0] == theme.DARK_TOKENS.success

        theme.set_active_scheme("light")
        assert theme.get_active_scheme() == "light"
        assert theme.is_light_theme() is True
        assert theme.THEME.surface == theme.LIGHT_TOKENS.surface
        light_qss = styles.build_stylesheet()
        assert theme.LIGHT_TOKENS.surface in light_qss
        assert theme.tone_colors("success")[0] == theme.LIGHT_TOKENS.success
        assert theme.accent_tokens("#14B8A6")["on_accent"] == "#FFFFFF"

        # resolve_color_scheme respects explicit overrides and system detection
        assert theme.resolve_color_scheme("dark") == "dark"
        assert theme.resolve_color_scheme("light") == "light"
        fake_hints = MagicMock()
        fake_hints.colorScheme.return_value = Qt.ColorScheme.Light
        fake_app = MagicMock()
        fake_app.styleHints.return_value = fake_hints
        assert theme.resolve_color_scheme("system", app=fake_app) == "light"
        fake_hints.colorScheme.return_value = Qt.ColorScheme.Dark
        assert theme.resolve_color_scheme("system", app=fake_app) == "dark"
    finally:
        theme.set_active_scheme("dark")
