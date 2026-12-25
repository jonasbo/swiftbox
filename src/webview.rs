//! The open message. Slint cannot show HTML, so WebView2 draws it in a window of its own, exactly
//! where the interface leaves room for it. It lies on top of everything the interface draws, so it
//! is hidden while something else has to be seen there.

#[cfg(windows)]
pub use win::Reader;

#[cfg(not(windows))]
pub use dev::Reader;

/// Where the message goes, in physical pixels within the window.
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
mod win {
    use super::Area;
    use crate::app::App;
    use std::{borrow::Cow, path::Path, sync::Arc};
    use wry::{
        NewWindowResponse, PermissionResponse, Rect, WebContext, WebView, WebViewBuilder,
        WebViewBuilderExtWindows, WebViewExtWindows,
        dpi::{PhysicalPosition, PhysicalSize},
        http::{Request, Response},
    };

    /// WebView2 maps the custom protocol to a host name.
    const ORIGIN: &str = "https://swiftbox.localhost/";

    pub struct Reader {
        app: Arc<App>,
        context: WebContext,
        view: Option<WebView>,
        dark: bool,
        /// The document it shows, and where. `None` while hidden.
        shown: Option<u64>,
        area: Option<Area>,
    }

    impl Reader {
        pub fn new(app: Arc<App>, folder: &Path) -> Self {
            let context = WebContext::new(Some(folder.join("WebView")));
            Self { app, context, view: None, dark: false, shown: None, area: None }
        }

        /// Starts the browser, which takes a moment, before the first message needs it.
        pub fn prepare(&mut self, window: &slint::Window) -> Result<(), String> {
            if self.view.is_some() {
                return Ok(());
            }
            let (served, links) = (self.app.clone(), self.app.clone());
            // The features wry turns off by default, among them sending addresses to SmartScreen.
            let mut arguments = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection".to_string();
            // Lets tests/windows/drive.py look at the message.
            if let Some(port) = std::env::var("SWIFTBOX_DEBUG_PORT").ok().and_then(|p| p.parse::<u16>().ok())
            {
                arguments += &format!(" --remote-debugging-port={port}");
            }
            let view = WebViewBuilder::new_with_web_context(&mut self.context)
                .with_visible(false)
                .with_focused(false)
                .with_background_color(background(self.dark))
                .with_theme(theme(self.dark))
                .with_custom_protocol("swiftbox".into(), move |_, request| serve(&served, &request))
                .with_https_scheme(true)
                .with_navigation_handler(|url| url.starts_with(ORIGIN))
                .with_new_window_req_handler(move |url, _| {
                    links.open_link(url);
                    NewWindowResponse::Deny
                })
                .with_download_started_handler(|_, _| false)
                .with_permission_handler(|_| PermissionResponse::Deny)
                .with_devtools(cfg!(debug_assertions))
                .with_additional_browser_args(arguments)
                .with_browser_accelerator_keys(false)
                .with_default_context_menus(false)
                .build_as_child(&window.window_handle())
                .map_err(|e| {
                    format!("SwiftBox needs the Microsoft Edge WebView2 Runtime to show messages, and it could not be started.\n\n{e}")
                })?;
            self.view = Some(view);
            Ok(())
        }

        /// Shows a document there, or hides the message.
        pub fn show(&mut self, wanted: Option<(u64, Area)>) {
            let Some(view) = &self.view else { return };
            let Some((document, area)) = wanted else {
                if self.area.take().is_some() {
                    let _ = view.set_visible(false);
                }
                return;
            };
            if self.shown != Some(document) && view.load_url(&format!("{ORIGIN}reader/{document}")).is_ok() {
                self.shown = Some(document);
            }
            if self.area != Some(area) {
                let _ = view.set_bounds(Rect {
                    position: PhysicalPosition::new(area.x, area.y).into(),
                    size: PhysicalSize::new(area.width, area.height).into(),
                });
                if self.area.replace(area).is_none() {
                    let _ = view.set_visible(true);
                }
            }
        }

        pub fn set_dark(&mut self, dark: bool) {
            self.dark = dark;
            if let Some(view) = &self.view {
                let _ = view.set_theme(theme(dark));
                let _ = view.set_background_color(background(dark));
            }
        }

        /// Ends the browser processes.
        pub fn close(&mut self) {
            self.view = None;
            self.shown = None;
            self.area = None;
        }
    }

    /// The card of ui/theme.slint, so nothing else flashes before the message is drawn.
    fn background(dark: bool) -> wry::RGBA {
        if dark { (0x13, 0x18, 0x24, 255) } else { (255, 255, 255, 255) }
    }

    fn theme(dark: bool) -> wry::Theme {
        if dark { wry::Theme::Dark } else { wry::Theme::Light }
    }

    fn serve(app: &App, request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
        let number = request.uri().path().strip_prefix("/reader/").and_then(|n| n.parse().ok());
        let (status, policy, html) = match number.and_then(|n| app.document(n)) {
            Some((html, policy)) => (200, policy, html),
            None => (404, "default-src 'none'".into(), String::new()),
        };
        Response::builder()
            .status(status)
            .header("Content-Type", "text/html; charset=utf-8")
            .header("Content-Security-Policy", policy)
            .header("X-Content-Type-Options", "nosniff")
            .header("Referrer-Policy", "no-referrer")
            .header("Cache-Control", "no-store")
            .body(Cow::Owned(html.into_bytes()))
            .expect("the headers are valid")
    }
}

/// Other systems have no web view. There the interface shows the text itself.
#[cfg(not(windows))]
mod dev {
    use super::Area;
    use crate::app::App;
    use std::{path::Path, sync::Arc};

    pub struct Reader;

    impl Reader {
        pub fn new(_: Arc<App>, _: &Path) -> Self {
            Self
        }
        pub fn prepare(&mut self, _: &slint::Window) -> Result<(), String> {
            Ok(())
        }
        pub fn show(&mut self, _: Option<(u64, Area)>) {}
        pub fn set_dark(&mut self, _: bool) {}
        pub fn close(&mut self) {}
    }
}
