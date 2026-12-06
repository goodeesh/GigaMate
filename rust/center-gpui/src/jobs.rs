//! Shared background-job runner: run blocking core calls off the UI thread,
//! then apply the outcome to the root view. Mirrors the Qt `QThread` +
//! `finished_*` signal pattern used across Center pages.

use gpui::Context;

use crate::CenterApp;

/// Run `work` on GPUI's background executor, then `apply` on the entity.
/// Callers set their busy flag synchronously in the click handler first.
pub fn run_background(
    cx: &mut Context<CenterApp>,
    work: impl FnOnce() -> String + Send + 'static,
    apply: impl FnOnce(&mut CenterApp, &mut Context<CenterApp>, String) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let out = cx.background_executor().spawn(async move { work() }).await;
        this.update(cx, |this, cx| {
            apply(this, cx, out);
            cx.notify();
        })
        .ok();
    })
    .detach();
}
