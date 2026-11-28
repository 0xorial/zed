use std::path::Path;
#[cfg(target_os = "macos")]
use std::{sync::Arc, time::Duration};

use file_icons::FileIcons;
#[cfg(target_os = "macos")]
use gpui::canvas;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement, Render,
    Styled, Subscription, Task, Window, div,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use project::ProjectPath;
use ui::prelude::*;
use workspace::item::Item;
use workspace::notifications::NotifyResultExt;
use workspace::{Pane, Workspace};

#[cfg(target_os = "macos")]
use crate::web_view::{Document, PreviewWebView};
use crate::{OpenPreview, OpenPreviewToTheSide};

/// How long after the last edit the preview reloads.
#[cfg(target_os = "macos")]
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);

pub struct HtmlPreviewView {
    focus_handle: FocusHandle,
    buffer: Entity<Buffer>,
    #[cfg(target_os = "macos")]
    document: Arc<parking_lot::Mutex<Document>>,
    #[cfg(target_os = "macos")]
    web_view: WebViewState,
    _reload: Task<()>,
    _buffer_subscription: Subscription,
}

#[cfg(target_os = "macos")]
enum WebViewState {
    /// Created on the first paint, when the tab's bounds are known.
    NotCreated,
    Created(PreviewWebView),
    Failed(SharedString),
}

impl HtmlPreviewView {
    pub fn new(buffer: Entity<Buffer>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let buffer_subscription = cx.subscribe_in(
                &buffer,
                window,
                |this: &mut Self, _buffer, event: &BufferEvent, _window, cx| match event {
                    BufferEvent::Edited { .. }
                    | BufferEvent::Saved
                    | BufferEvent::Reloaded
                    | BufferEvent::FileHandleChanged => this.schedule_reload(cx),
                    _ => {}
                },
            );

            #[allow(unused_mut)]
            let mut this = Self {
                focus_handle: cx.focus_handle(),
                #[cfg(target_os = "macos")]
                document: Arc::new(parking_lot::Mutex::new(Document::default())),
                #[cfg(target_os = "macos")]
                web_view: WebViewState::NotCreated,
                buffer,
                _reload: Task::ready(()),
                _buffer_subscription: buffer_subscription,
            };
            #[cfg(target_os = "macos")]
            this.update_document(cx);
            this
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn schedule_reload(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(target_os = "macos")]
    fn schedule_reload(&mut self, cx: &mut Context<Self>) {
        self._reload = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELOAD_DEBOUNCE).await;
            // An error here means the tab was closed while the timer ran.
            this.update(cx, |this, cx| this.reload(cx)).ok();
        });
    }

    /// Copies the buffer's text and location into the document the web view
    /// loads.
    #[cfg(target_os = "macos")]
    fn update_document(&mut self, cx: &App) {
        let buffer = self.buffer.read(cx);
        let (root, url_path) = document_location(buffer, cx);
        let mut document = self.document.lock();
        document.html = buffer.text();
        document.root = root;
        document.url_path = url_path;
    }

    #[cfg(target_os = "macos")]
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.update_document(cx);
        let WebViewState::Created(web_view) = &self.web_view else {
            return;
        };
        let url_path = self.document.lock().url_path.clone();
        if let Err(error) = web_view.show_document(&url_path) {
            log::error!("html preview: reloading the web view: {error}");
            self.web_view =
                WebViewState::Failed(format!("The web view failed to reload: {error}").into());
        }
        cx.notify();
    }

    /// Called while the tab is painted: creates the web view on the first
    /// call and keeps it over the tab's area.
    #[cfg(target_os = "macos")]
    fn place_web_view(
        &mut self,
        bounds: gpui::Bounds<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let WebViewState::NotCreated = &self.web_view {
            let created = PreviewWebView::new(
                self.document.clone(),
                cx.background_executor().clone(),
                window,
            );
            self.web_view = match created {
                Ok(web_view) => WebViewState::Created(web_view),
                Err(error) => {
                    log::error!("html preview: creating the web view: {error}");
                    cx.notify();
                    WebViewState::Failed(
                        format!("The web view could not be created: {error}").into(),
                    )
                }
            };
        }
        if let WebViewState::Created(web_view) = &mut self.web_view
            && let Err(error) = web_view.place(bounds)
        {
            log::error!("html preview: placing the web view at {bounds:?}: {error}");
            self.web_view =
                WebViewState::Failed(format!("The web view could not be shown: {error}").into());
            cx.notify();
        }
    }

    fn hide_web_view(&mut self) {
        #[cfg(target_os = "macos")]
        if let WebViewState::Created(web_view) = &mut self.web_view
            && let Err(error) = web_view.set_visible(false)
        {
            log::error!("html preview: hiding the web view: {error}");
        }
    }

    pub fn is_html_path(path: &Path) -> bool {
        path.extension().is_some_and(|extension| {
            ["html", "htm", "xhtml"]
                .iter()
                .any(|html| extension.eq_ignore_ascii_case(html))
        })
    }

    pub fn is_html_file(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
        buffer
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| Self::is_html_path(Path::new(file.file_name(cx))))
    }

    fn find_existing_preview_item_idx(
        pane: &Pane,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<usize> {
        pane.items_of_type::<HtmlPreviewView>()
            .find(|view| view.read(cx).buffer.entity_id() == buffer.entity_id())
            .and_then(|view| pane.index_for_item(&view))
    }

    fn activate_or_add_preview(
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(buffer) = buffer.read(cx).as_singleton() else {
            return;
        };
        let existing_view_idx = Self::find_existing_preview_item_idx(pane.read(cx), &buffer, cx);
        if let Some(existing_view_idx) = existing_view_idx {
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_view_idx, focus, focus, window, cx);
            });
        } else {
            let view = Self::new(buffer, window, cx);
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view), focus, focus, None, window, cx)
            });
        }
        cx.notify();
    }

    /// Opens the preview of a file that has no editor open, e.g. from the
    /// project panel. A failure to open the file is shown in the workspace.
    pub fn open_for_project_path(
        project_path: ProjectPath,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let open_buffer = workspace
            .project()
            .update(cx, |project, cx| project.open_buffer(project_path, cx));

        cx.spawn_in(window, async move |workspace, cx| {
            let Some(buffer) = open_buffer
                .await
                .notify_workspace_async_err(workspace.clone(), cx)
            else {
                return;
            };

            // An error here means the workspace was closed while the file opened.
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
                    let pane = workspace.active_pane().clone();
                    Self::open_preview_in_pane(buffer, pane, window, cx);
                })
                .ok();
        })
        .detach();
    }

    pub fn open_preview_in_pane(
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        Self::activate_or_add_preview(buffer, pane, true, window, cx);
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        Self::activate_or_add_preview(buffer, target_pane, false, window, cx);
    }

    pub fn register(workspace: &mut Workspace, _window: &mut Window, _cx: &mut Context<Workspace>) {
        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(buffer) = item.act_as::<MultiBuffer>(cx)
                && Self::is_html_file(&buffer, cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(buffer, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(buffer) = workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<MultiBuffer>(cx))
                .filter(|buffer| Self::is_html_file(buffer, cx))
            {
                let origin_pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, buffer, origin_pane, window, cx);
            }
        });
    }
}

/// The folder the document's relative URLs are read from and the document's
/// URL path below it. A file in a project folder gets the project folder, so
/// `../` links to its siblings' folders work; a file opened on its own gets
/// its parent folder.
#[cfg(target_os = "macos")]
fn document_location(buffer: &Buffer, cx: &App) -> (Option<std::path::PathBuf>, String) {
    const UNSAVED: &str = "/index.html";
    let Some(file) = project::File::from_dyn(buffer.file()) else {
        return (None, UNSAVED.into());
    };
    let Some(abs_path) = language::File::as_local(file).map(|file| file.abs_path(cx)) else {
        return (None, UNSAVED.into());
    };
    let worktree = file.worktree.read(cx);
    let root = if worktree.is_single_file() {
        abs_path.parent().map(Path::to_path_buf)
    } else {
        Some(worktree.abs_path().to_path_buf())
    };
    let relative = root
        .as_ref()
        .and_then(|root| abs_path.strip_prefix(root).ok())
        .and_then(|relative| relative.to_str());
    match (root.clone(), relative) {
        (Some(root), Some(relative)) => (Some(root), format!("/{relative}")),
        _ => {
            log::warn!(
                "html preview: {abs_path:?} has no usable path below {root:?}; \
                 its relative links will not load"
            );
            (None, UNSAVED.into())
        }
    }
}

impl Render for HtmlPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let container = div()
            .id("HtmlPreview")
            .key_context("HtmlPreview")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background);

        #[cfg(not(target_os = "macos"))]
        return container.child(
            div()
                .p_4()
                .child("HTML preview is built for macOS only in this version of Zed."),
        );

        #[cfg(target_os = "macos")]
        match &self.web_view {
            WebViewState::Failed(message) => container.child(
                h_flex()
                    .p_4()
                    .gap_2()
                    .child(Icon::new(IconName::Warning))
                    .child(message.clone()),
            ),
            WebViewState::NotCreated | WebViewState::Created(_) => {
                let view = cx.entity();
                container.child(
                    canvas(
                        move |bounds, window, cx| {
                            view.update(cx, |view, cx| view.place_web_view(bounds, window, cx));
                        },
                        |_, _, _, _| {},
                    )
                    .size_full(),
                )
            }
        }
    }
}

impl Focusable for HtmlPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for HtmlPreviewView {}

impl Item for HtmlPreviewView {
    type Event = ();

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        self.buffer
            .read(cx)
            .file()
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Eye)))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .read(cx)
            .file()
            .map(|file| format!("Preview {}", file.file_name(cx)).into())
            .unwrap_or_else(|| "HTML Preview".into())
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("html preview: open")
    }

    // The web view is not drawn by GPUI, so it stays on screen until it is
    // hidden: these are the moments its tab stops being the one shown.
    fn deactivated(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.hide_web_view();
    }

    fn workspace_deactivated(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.hide_web_view();
    }

    fn to_item_events(_event: &Self::Event, _f: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}
