//! The `wry` web view of a preview tab, and the URL scheme it loads the
//! previewed document through.
//!
//! The document is not loaded from disk: the web view asks for
//! `zed-html-preview://localhost/<path of the file below its folder>` and gets
//! the buffer's current text, so unsaved edits show. Every other path of the
//! scheme is read from the document's folder, so the page's relative links to
//! stylesheets, scripts and images work.

use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use gpui::{BackgroundExecutor, Bounds, Pixels, Window};
use http::{Response, StatusCode, header};
use parking_lot::Mutex;
use wry::{
    Rect, WebView, WebViewBuilder,
    dpi::{LogicalPosition, LogicalSize},
};

pub const SCHEME: &str = "zed-html-preview";

/// What the web view is shown. Shared with the scheme handler, which answers
/// the web view's requests on a background thread.
#[derive(Default)]
pub struct Document {
    pub html: String,
    /// Folder the document's relative URLs are read from. `None` when the
    /// buffer has no file on this machine (untitled, or a remote project).
    pub root: Option<PathBuf>,
    /// The document's path below `root` as a URL path, starting with `/`.
    pub url_path: String,
}

pub fn document_url(url_path: &str) -> String {
    let encoded = url_path
        .split('/')
        .map(|segment| {
            percent_encoding::utf8_percent_encode(segment, percent_encoding::NON_ALPHANUMERIC)
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("/");
    format!("{SCHEME}://localhost{encoded}")
}

pub struct PreviewWebView {
    web_view: WebView,
    visible: bool,
    bounds: Option<Bounds<Pixels>>,
}

impl PreviewWebView {
    pub fn new(
        document: Arc<Mutex<Document>>,
        executor: BackgroundExecutor,
        window: &Window,
    ) -> wry::Result<Self> {
        let url = document_url(&document.lock().url_path);
        let web_view = WebViewBuilder::new()
            .with_asynchronous_custom_protocol(SCHEME.to_string(), move |_, request, responder| {
                let document = document.clone();
                let path = request.uri().path().to_string();
                executor
                    .spawn(async move { responder.respond(respond(&document, &path)) })
                    .detach();
            })
            .with_url(url)
            .with_visible(false)
            .build_as_child(window)?;
        Ok(Self {
            web_view,
            visible: false,
            bounds: None,
        })
    }

    /// Puts the web view over `bounds` (window coordinates) and shows it.
    pub fn place(&mut self, bounds: Bounds<Pixels>) -> wry::Result<()> {
        if self.bounds != Some(bounds) {
            self.web_view.set_bounds(Rect {
                position: LogicalPosition::new(
                    f64::from(bounds.origin.x),
                    f64::from(bounds.origin.y),
                )
                .into(),
                size: LogicalSize::new(f64::from(bounds.size.width), f64::from(bounds.size.height))
                    .into(),
            })?;
            self.bounds = Some(bounds);
        }
        self.set_visible(true)
    }

    pub fn set_visible(&mut self, visible: bool) -> wry::Result<()> {
        if self.visible != visible {
            self.web_view.set_visible(visible)?;
            self.visible = visible;
        }
        Ok(())
    }

    /// Shows the document at `url_path` again after it changed. A reload
    /// keeps the scroll position, so it is used while the web view is still
    /// on the document; if the page navigated elsewhere (a clicked link) or
    /// the document's URL changed, the document is loaded afresh.
    pub fn show_document(&self, url_path: &str) -> wry::Result<()> {
        let url = document_url(url_path);
        if self.web_view.url()? == url {
            self.web_view.reload()
        } else {
            self.web_view.load_url(&url)
        }
    }
}

fn respond(document: &Mutex<Document>, raw_path: &str) -> Response<Cow<'static, [u8]>> {
    let path = match percent_encoding::percent_decode_str(raw_path).decode_utf8() {
        Ok(path) => path.into_owned(),
        Err(error) => {
            log::warn!("html preview: request path {raw_path:?} is not UTF-8: {error}");
            return status(StatusCode::BAD_REQUEST);
        }
    };

    let root = {
        let document = document.lock();
        if path == document.url_path {
            return body(
                "text/html; charset=utf-8",
                document.html.clone().into_bytes(),
            );
        }
        document.root.clone()
    };
    let Some(root) = root else {
        log::warn!(
            "html preview: {path:?} not served: the previewed buffer has no folder on this machine"
        );
        return status(StatusCode::NOT_FOUND);
    };

    let mut file = root.clone();
    for component in Path::new(path.trim_start_matches('/')).components() {
        match component {
            Component::Normal(name) => file.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                log::warn!("html preview: {path:?} not served: it leaves {root:?}");
                return status(StatusCode::FORBIDDEN);
            }
        }
    }
    // A symlink below the folder may point outside it; compare resolved paths.
    let resolved = match (file.canonicalize(), root.canonicalize()) {
        (Ok(file), Ok(root)) if file.starts_with(&root) => file,
        (Ok(file), Ok(root)) => {
            log::warn!("html preview: {file:?} not served: it is outside {root:?}");
            return status(StatusCode::FORBIDDEN);
        }
        (Err(error), _) => {
            log::warn!("html preview: {file:?} not served: {error}");
            return status(StatusCode::NOT_FOUND);
        }
        (_, Err(error)) => {
            log::warn!("html preview: {file:?} not served: folder {root:?}: {error}");
            return status(StatusCode::NOT_FOUND);
        }
    };
    match std::fs::read(&resolved) {
        Ok(bytes) => body(content_type(&resolved), bytes),
        Err(error) => {
            log::warn!("html preview: reading {resolved:?}: {error}");
            status(StatusCode::NOT_FOUND)
        }
    }
}

fn body(content_type: &str, bytes: Vec<u8>) -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Owned(bytes));
    let headers = response.headers_mut();
    if let Ok(value) = header::HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    // The document changes with every edit; nothing may be reused.
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn status(status: StatusCode) -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Borrowed(&[][..]));
    *response.status_mut() = status;
    response
}

fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("html" | "htm" | "xhtml") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("xml") => "application/xml",
        Some("txt") => "text/plain; charset=utf-8",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(root: &Path) -> Mutex<Document> {
        Mutex::new(Document {
            html: "<p>buffer text</p>".into(),
            root: Some(root.to_path_buf()),
            url_path: "/pages/index.html".into(),
        })
    }

    #[test]
    fn serves_buffer_text_for_the_document_and_files_only_below_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        std::fs::create_dir_all(root.join("pages")).unwrap();
        std::fs::write(root.join("pages/index.html"), "on disk").unwrap();
        std::fs::write(root.join("style.css"), "body{}").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), root.join("link.txt")).unwrap();
        let document = document(&root);

        // The document comes from the buffer, not from the file on disk.
        let response = respond(&document, "/pages/index.html");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body().as_ref(), b"<p>buffer text</p>");

        let response = respond(&document, "/style.css");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/css; charset=utf-8"
        );

        assert_eq!(
            respond(&document, "/missing.css").status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            respond(&document, "/../secret.txt").status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            respond(&document, "/%2e%2e/secret.txt").status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            respond(&document, "/link.txt").status(),
            StatusCode::FORBIDDEN
        );
    }
}
