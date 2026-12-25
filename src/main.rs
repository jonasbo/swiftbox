//! swiftbox: one window with a list and a reader, and a tray icon while it is minimized.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod domain;
mod error;
mod imap;
mod mail;
mod notify;
mod oauth;
mod platform;
mod reader;
mod remote;
mod store;
mod unsubscribe;
mod update;
mod web;

use app::{App, Key, Output, Placement};
use std::{borrow::Cow, path::PathBuf, sync::Arc, sync::atomic::Ordering::SeqCst};
use tao::{
    dpi::{LogicalSize, PhysicalSize},
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    window::{Theme, Window, WindowBuilder},
};
use wry::{
    NewWindowResponse, PermissionResponse, WebContext, WebView, WebViewBuilder,
    http::{Request, Response},
};

/// Where the page is served from. WebView2 maps custom protocols to a host name.
#[cfg(windows)]
const ORIGIN: &str = "https://swiftbox.localhost/";
#[cfg(not(windows))]
const ORIGIN: &str = "swiftbox://localhost/";

const PAGE_POLICY: &str = "default-src 'none'; script-src 'self' swiftbox:; style-src 'self' swiftbox: 'unsafe-inline'; frame-src 'self' swiftbox:; base-uri 'none'; form-action 'none'";

/// Starts in the notification area. Used when Windows starts the app.
const TRAY_ARGUMENT: &str = "--tray";

enum Message {
    App(Output),
    Show,
    /// A notification was clicked. It names the message unless it covers several.
    #[cfg_attr(not(windows), allow(dead_code))]
    Clicked(Option<Key>),
    #[cfg_attr(not(windows), allow(dead_code))]
    Check,
    #[cfg_attr(not(windows), allow(dead_code))]
    Exit,
}

struct Shell {
    webview: WebView,
    window: Window,
    size: PhysicalSize<u32>,
}

fn data_folder() -> PathBuf {
    if let Some(folder) = std::env::var_os("SWIFTBOX_DATA") {
        return folder.into();
    }
    local_folder().join("swiftbox")
}

fn local_folder() -> PathBuf {
    let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share");
    std::env::var_os("LOCALAPPDATA").map_or_else(home, PathBuf::from)
}

fn main() {
    let updated = update::begin();
    let events = EventLoopBuilder::<Message>::with_user_event().build();
    let proxy = events.create_proxy();
    let show = proxy.clone();
    let start_in_tray = std::env::args().any(|a| a == TRAY_ARGUMENT);
    if !platform::single_instance(start_in_tray, move || drop(show.send_event(Message::Show))) {
        return;
    }
    // Only now is it certain that no other copy is running. A failed update is not tried again at once.
    if !updated && update::apply(start_in_tray) {
        return;
    }
    let folder = data_folder();
    let opened = std::fs::create_dir_all(&folder)
        .map_err(Into::into)
        .and_then(|()| store::Store::open(&folder.join("mail.db")));
    let db = match opened {
        Ok(db) => db,
        Err(e) => return fail(&format!("The local mailbox could not be opened.\n\n{e}")),
    };
    let mut greeting = match db.import(&local_folder().join("Letterbox").join("mail.db")) {
        Ok(true) => Some(
            "Your accounts, rules and settings from Inbox were copied to SwiftBox. The original stays as it was. Close it, so both apps don’t clean up the same mail.".to_string(),
        ),
        Ok(false) => None,
        Err(e) => Some(format!("Your accounts from Inbox could not be copied. SwiftBox will try again at the next start.\n\n{e}")),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("threads can be started");
    let _runtime = runtime.enter();
    let output = proxy.clone();
    let app = App::new(db, move |o| drop(output.send_event(Message::App(o))));

    let updates = app.clone();
    update::watch(move |version| updates.update_ready(version));

    let mut context = WebContext::new(Some(folder.join("WebView")));
    let mut shell: Option<Shell> = None;
    let mut tray = tray::Tray::new(&proxy);
    let clicks = proxy.clone();
    let mut notifier =
        notify::Notifier::new(&folder, move |key| drop(clicks.send_event(Message::Clicked(key))));

    events.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) if start_in_tray && tray.show().is_ok() => {
                app.set_background(true);
                app.refresh(false);
            }
            Event::NewEvents(StartCause::Init) => match open(target, &app, &mut context) {
                Ok(opened) => shell = Some(opened),
                Err(e) => {
                    fail(&e);
                    *flow = ControlFlow::Exit;
                }
            },
            Event::WindowEvent { event, .. } => {
                let Some(shell) = &mut shell else { return };
                match event {
                    WindowEvent::CloseRequested if app.may_close() => {
                        shell.save(&app);
                        *flow = ControlFlow::Exit;
                    }
                    WindowEvent::Resized(size) => {
                        if shell.window.is_minimized() {
                            app.window_minimized();
                            return;
                        }
                        app.minimized.store(false, SeqCst);
                        if !shell.window.is_maximized() && size.width > 0 {
                            shell.size = size;
                        }
                    }
                    WindowEvent::Focused(true) if !shell.window.is_minimized() => {
                        app.minimized.store(false, SeqCst);
                        let _ = shell.webview.focus();
                    }
                    _ => {}
                }
            }
            Event::UserEvent(message @ (Message::Show | Message::Clicked(_))) => {
                if let Message::Clicked(Some(key)) = message {
                    app.open_mail(key);
                }
                if let Some(shell) = &shell {
                    shell.window.set_minimized(false);
                    shell.window.set_focus();
                    return;
                }
                match open(target, &app, &mut context) {
                    Ok(opened) => {
                        opened.window.set_focus();
                        shell = Some(opened);
                        tray.hide();
                        app.set_background(false);
                    }
                    Err(e) => fail(&e),
                }
            }
            Event::UserEvent(Message::Check) => app.refresh(false),
            Event::UserEvent(Message::Exit) => *flow = ControlFlow::Exit,
            Event::UserEvent(Message::App(output)) => match output {
                Output::Page(message) => {
                    let Some(shell) = &shell else { return };
                    let _ = shell.webview.evaluate_script(&format!("swiftbox({message})"));
                    if message["type"] == "settings"
                        && let Some(text) = greeting.take()
                    {
                        app.notice(&text);
                    }
                }
                Output::Reveal =>
                {
                    #[cfg(windows)]
                    if let Some(window) = *app.window.lock() {
                        platform::cloak(window, false);
                    }
                }
                Output::Theme(theme) => {
                    if let Some(shell) = &shell {
                        set_theme(shell, theme);
                    }
                }
                Output::Tooltip(text) => tray.tooltip(text),
                Output::Arrived(mail) => notifier.show(&mail),
                Output::ToTray => {
                    let Some(open) = shell.take_if(|s| s.window.is_minimized()) else { return };
                    match tray.show() {
                        Ok(()) => {
                            open.save(&app);
                            *app.window.lock() = None;
                            // Closes the window and ends the browser processes behind it.
                            drop(open);
                            app.set_background(true);
                        }
                        Err(e) => {
                            open.window.set_minimized(false);
                            shell = Some(open);
                            app.notice(&format!("Background mode is unavailable. {e}"));
                        }
                    }
                }
                Output::Restart => match update::install() {
                    Ok(()) => {
                        if let Some(shell) = &shell {
                            shell.save(&app);
                        }
                        *flow = ControlFlow::Exit;
                    }
                    Err(e) => app.notice(&e),
                },
                Output::Exit => {
                    if let Some(shell) = &shell {
                        shell.save(&app);
                    }
                    *flow = ControlFlow::Exit;
                }
            },
            // Without the app, clicking them would do nothing.
            Event::LoopDestroyed => notifier.clear(),
            _ => {}
        }
    });
}

fn fail(text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("SwiftBox")
        .set_description(text)
        .show();
}

impl Shell {
    fn save(&self, app: &App) {
        let placement = Placement {
            width: self.size.width,
            height: self.size.height,
            maximized: self.window.is_maximized(),
        };
        let _ = app.db.put("settings", "placement", &placement);
    }
}

fn open(
    target: &EventLoopWindowTarget<Message>,
    app: &Arc<App>,
    context: &mut WebContext,
) -> Result<Shell, String> {
    let saved = app.db.get::<Placement>("settings", "placement");
    let saved = saved.unwrap_or(Placement { width: 1180, height: 800, maximized: false });
    let mut size = PhysicalSize::new(saved.width.max(640), saved.height.max(440));
    if let Some(monitor) = target.primary_monitor() {
        let screen = monitor.size();
        size = PhysicalSize::new(size.width.min(screen.width), size.height.min(screen.height));
    }
    let theme = match app.theme() {
        1 => Some(Theme::Light),
        2 => Some(Theme::Dark),
        _ => None,
    };
    let builder = WindowBuilder::new()
        .with_title("SwiftBox")
        .with_theme(theme)
        .with_inner_size(size)
        .with_min_inner_size(LogicalSize::new(640, 440))
        .with_maximized(saved.maximized)
        // On Windows it first gets cloaked, see below.
        .with_visible(cfg!(not(windows)));
    #[cfg(windows)]
    let builder = {
        use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
        let icon = |edge| tao::window::Icon::from_resource(1, Some(PhysicalSize::new(edge, edge))).ok();
        builder.with_window_icon(icon(32)).with_taskbar_icon(icon(256))
    };
    let window = builder.build(target).map_err(|e| e.to_string())?;

    let served = app.clone();
    let (commands, links) = (app.clone(), app.clone());
    let background = if window.theme() == Theme::Dark { (32, 32, 32, 255) } else { (243, 243, 243, 255) };
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_background_color(background)
        .with_custom_protocol("swiftbox".into(), move |_, request| serve(&served, &request))
        .with_url(ORIGIN)
        .with_ipc_handler(move |request: Request<String>| {
            // Messages cannot run scripts, but only the page itself may send commands anyway.
            let from = request.uri().to_string();
            if !from.starts_with(ORIGIN) || from.contains("/reader/") {
                return;
            }
            if let Ok(command) = serde_json::from_str(request.body()) {
                commands.handle(command);
            }
        })
        .with_navigation_handler(|url| url.starts_with(ORIGIN))
        .with_new_window_req_handler(move |url, _| {
            links.open_link(url);
            NewWindowResponse::Deny
        })
        .with_download_started_handler(|_, _| false)
        .with_permission_handler(|_| PermissionResponse::Deny)
        .with_devtools(cfg!(debug_assertions));
    #[cfg(windows)]
    let webview = {
        use tao::platform::windows::WindowExtWindows;
        use wry::WebViewBuilderExtWindows;
        let handle = window.hwnd() as isize;
        *app.window.lock() = Some(handle);
        // Stay off the screen until the page has drawn the mailbox. Otherwise an empty window
        // flashes first. A hidden window would not work: its page does not draw at all.
        platform::cloak(handle, true);
        window.set_visible(true);
        // Never leave the user without a window, even if the page gets stuck.
        let stuck = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            stuck.reveal();
        });
        // The features wry turns off by default, among them sending addresses to SmartScreen.
        let mut arguments = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection".to_string();
        // Lets tests/windows/drive.py operate the page.
        if let Some(port) = std::env::var("SWIFTBOX_DEBUG_PORT").ok().and_then(|p| p.parse::<u16>().ok()) {
            arguments += &format!(" --remote-debugging-port={port}");
        }
        builder
            .with_additional_browser_args(arguments)
            .with_https_scheme(true)
            .with_browser_accelerator_keys(false)
            .with_default_context_menus(false)
            .build(&window)
    };
    #[cfg(not(windows))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().expect("the window has a container"))
    };
    let webview = webview.map_err(|e| {
        format!("SwiftBox needs the Microsoft Edge WebView2 Runtime, which could not be started.\n\n{e}")
    })?;
    let _ = webview.focus();
    let shell = Shell { webview, window, size };
    set_theme(&shell, app.theme());
    Ok(shell)
}

fn set_theme(shell: &Shell, theme: u8) {
    shell.window.set_theme(match theme {
        1 => Some(Theme::Light),
        2 => Some(Theme::Dark),
        _ => None,
    });
    #[cfg(windows)]
    {
        use wry::WebViewExtWindows;
        let _ = shell.webview.set_theme(match theme {
            1 => wry::Theme::Light,
            2 => wry::Theme::Dark,
            _ => wry::Theme::Auto,
        });
    }
}

fn serve(app: &App, request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let path = request.uri().path();
    let fixed = |kind: &str, text: &'static str| {
        (200, format!("text/{kind}; charset=utf-8"), PAGE_POLICY.to_string(), Cow::Borrowed(text.as_bytes()))
    };
    let (status, kind, policy, body) = match path {
        "/" => fixed("html", include_str!("../ui/index.html")),
        "/app.css" => fixed("css", include_str!("../ui/app.css")),
        "/app.js" => fixed("javascript", include_str!("../ui/app.js")),
        _ => {
            let number = path.strip_prefix("/reader/").and_then(|n| n.parse().ok());
            match number.and_then(|n| app.document(n)) {
                Some((html, policy)) => {
                    (200, "text/html; charset=utf-8".into(), policy, Cow::Owned(html.into_bytes()))
                }
                None => (404, "text/plain".into(), PAGE_POLICY.into(), Cow::Borrowed(&b""[..])),
            }
        }
    };
    Response::builder()
        .status(status)
        .header("Content-Type", kind)
        .header("Content-Security-Policy", policy)
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .header("Cache-Control", "no-store")
        .body(body)
        .expect("the headers are valid")
}

#[cfg(windows)]
mod tray {
    use super::{Arc, EventLoopProxy, Message};
    use tray_icon::{
        Icon, TrayIcon, TrayIconAttributes, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };

    pub struct Tray {
        /// Kept and only hidden while the window is open. Windows takes an icon with another number
        /// for a new one and forgets that the user pinned it, and tray-icon counts up with each icon.
        icon: Option<TrayIcon>,
        text: String,
    }

    impl Tray {
        pub fn new(proxy: &EventLoopProxy<Message>) -> Self {
            let events = proxy.clone();
            TrayIconEvent::set_event_handler(Some(move |event| {
                if let TrayIconEvent::DoubleClick { .. } = event {
                    let _ = events.send_event(Message::Show);
                }
            }));
            let events = proxy.clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                let _ = events.send_event(match event.id.as_ref() {
                    "open" => Message::Show,
                    "check" => Message::Check,
                    _ => Message::Exit,
                });
            })));
            Self { icon: None, text: "SwiftBox".into() }
        }

        pub fn show(&mut self) -> Result<(), String> {
            if let Some(icon) = &self.icon {
                return icon.set_visible(true).map_err(|e| e.to_string());
            }
            let build = || -> Result<TrayIcon, Box<dyn std::error::Error>> {
                let menu = Menu::with_items(&[
                    &MenuItem::with_id("open", "Open SwiftBox", true, None),
                    &MenuItem::with_id("check", "Check now", true, None),
                    &PredefinedMenuItem::separator(),
                    &MenuItem::with_id("exit", "Exit SwiftBox", true, None),
                ])?;
                // Without an id of its own the icon would take number 2 instead of 1.
                Ok(TrayIcon::with_id(
                    "swiftbox",
                    TrayIconAttributes {
                        icon: Some(Icon::from_resource(1, Some((32, 32)))?),
                        tooltip: Some(self.text.clone()),
                        menu: Some(Box::new(menu)),
                        menu_on_left_click: false,
                        ..Default::default()
                    },
                )?)
            };
            self.icon = Some(build().map_err(|e| e.to_string())?);
            Ok(())
        }

        pub fn hide(&mut self) {
            if let Some(icon) = &self.icon {
                let _ = icon.set_visible(false);
            }
        }

        pub fn tooltip(&mut self, text: String) {
            if let Some(icon) = &self.icon {
                let _ = icon.set_tooltip(Some(&text));
            }
            self.text = text;
        }
    }
}

/// Other systems keep the window.
#[cfg(not(windows))]
mod tray {
    use super::{EventLoopProxy, Message};

    pub struct Tray;
    impl Tray {
        pub fn new(_: &EventLoopProxy<Message>) -> Self {
            Self
        }
        pub fn show(&mut self) -> Result<(), String> {
            Err("It needs Windows.".into())
        }
        pub fn hide(&mut self) {}
        pub fn tooltip(&mut self, _: String) {}
    }
}
