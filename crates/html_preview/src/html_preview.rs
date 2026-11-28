//! A preview tab that renders an HTML buffer in the operating system's web
//! view (through `wry`).
//!
//! The web view is a native child view placed over the tab's area; GPUI does
//! not draw it. It therefore covers any GPUI element painted in the same area
//! (menus, popovers, tooltips) and is hidden whenever its tab is not the
//! active one.

use gpui::App;
use workspace::Workspace;

pub mod html_preview_view;
#[cfg(target_os = "macos")]
mod web_view;

pub use zed_actions::preview::html::{OpenPreview, OpenPreviewToTheSide};

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        crate::html_preview_view::HtmlPreviewView::register(workspace, window, cx);
    })
    .detach();
}
