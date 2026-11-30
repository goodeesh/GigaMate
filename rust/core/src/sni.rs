//! StatusNotifierItem tray icon via ksni (KDE Plasma speaks this natively).

use std::sync::Arc;

use ksni::{Handle, ToolTip, Tray, TrayService};

pub struct TrayModel {
    pub icon_name: String,
    pub tooltip: String,
    pub on_activate: Arc<dyn Fn() + Send + Sync>,
}

impl Tray for TrayModel {
    fn id(&self) -> String {
        "gigamate".to_string()
    }

    fn title(&self) -> String {
        "GigaMate".to_string()
    }

    fn icon_name(&self) -> String {
        self.icon_name.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: self.icon_name.clone(),
            title: "GigaMate".to_string(),
            description: self.tooltip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.on_activate)();
    }
}

pub struct TrayHandle {
    handle: Handle<TrayModel>,
}

impl TrayHandle {
    pub fn set(&self, icon_name: &str, tooltip: &str) {
        let (icon_name, tooltip) = (icon_name.to_string(), tooltip.to_string());
        self.handle.update(move |model| {
            model.icon_name = icon_name;
            model.tooltip = tooltip;
        });
    }
}

/// Spawn the SNI service on its own thread. Returns a handle for icon and
/// tooltip updates, or None when the session bus is unavailable.
pub fn start(
    icon_name: &str,
    tooltip: &str,
    on_activate: Arc<dyn Fn() + Send + Sync>,
) -> Option<TrayHandle> {
    let model = TrayModel {
        icon_name: icon_name.to_string(),
        tooltip: tooltip.to_string(),
        on_activate,
    };
    let service = TrayService::new(model);
    let handle = service.handle();
    std::thread::Builder::new()
        .name("gigamate-sni".into())
        .spawn(move || {
            if let Err(err) = service.run() {
                eprintln!("gigamate-core: tray service failed: {err}");
            }
        })
        .ok()?;
    Some(TrayHandle { handle })
}
