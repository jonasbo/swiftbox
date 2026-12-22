//! The window, its screens and the tray icon. Draws what the app sends and passes on what the
//! user does. Everything here runs on the main thread.

mod clean;
mod format;
mod forms;

/// What build.rs makes of ui/main.slint.
mod slint_ui {
    slint::include_modules!();
}

use crate::{
    app::{App, Command, Key, Output, Placement},
    error::{Error, Result},
    notify::Notifier,
    platform, update,
    webview::{Area, Reader},
};
use format::{clock, color, initials, long_date, parse_color, plural, readable, short_date, size};
use serde::Deserialize;
use serde_json::Value;
use slint::{CloseRequestResponse, ComponentHandle, Global, Model, ModelRc, SharedString, Timer, VecModel};
use slint_ui::{
    AccountRow, AppData, AskData, CleanData, ConnectData, DomainRow, Form, FormData, MailData, MailRow,
    MainWindow, Paragraph, ReaderData, RuleRow, RulesData, Screen, SettingsData, Tray,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::Path,
    rc::Rc,
    sync::{Arc, atomic::Ordering::SeqCst},
    time::Duration,
};

/// Shades of about the same strength, so white fits on all of them. The first is the default.
const COLORS: [u32; 8] = [0x1264C5, 0x0E7C86, 0x2E7D32, 0xA85A00, 0xC62F35, 0xB0307A, 0x6B4BC8, 0x5D6677];

/// What the app sends.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Update {
    Rows { rows: Vec<Mail>, current: Option<Key>, more: bool, marking: bool },
    Settings(Settings),
    Status { text: String, busy: bool, updated: Value },
    Undo { subject: Option<String> },
    Search { text: String },
    Reader(Message),
    Unsubscribe { offer: bool },
    Ask { ask: u64, title: String, text: String, ok: String },
}

#[derive(Deserialize, Clone)]
struct Mail {
    owner: String,
    id: String,
    name: String,
    address: String,
    subject: String,
    time: Option<i64>,
    spam: bool,
    seen: bool,
    domain: String,
}

impl Mail {
    fn key(&self) -> Key {
        (self.owner.clone(), self.id.clone())
    }
    fn sender(&self) -> &str {
        [self.name.trim(), &self.address].into_iter().find(|s| !s.is_empty()).unwrap_or("Unknown sender")
    }
    fn title(&self) -> &str {
        title(&self.subject)
    }
}

fn title(subject: &str) -> &str {
    Some(subject.trim()).filter(|s| !s.is_empty()).unwrap_or("(No subject)")
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Settings {
    theme: u8,
    badge: u32,
    tray: bool,
    awesomo: bool,
    notify: bool,
    startup: bool,
    version: String,
    update: Option<String>,
    list_width: f32,
    microsoft: Option<Microsoft>,
    accounts: Vec<Account>,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
struct Microsoft {
    client: String,
    personal: bool,
}

#[derive(Deserialize)]
struct Account {
    key: String,
    email: String,
    demo: bool,
    error: Option<String>,
    kind: String,
}

#[derive(Deserialize)]
struct Rule {
    key: String,
    address: String,
    count: u64,
    days: u32,
    exact: bool,
    domain: String,
    caution: Option<String>,
    account: String,
}

#[derive(Deserialize)]
struct Message {
    error: Option<String>,
    document: Option<u64>,
    #[serde(default)]
    images: bool,
    #[serde(default)]
    partial: bool,
    /// Missing when only the images were added.
    files: Option<Vec<File>>,
}

#[derive(Deserialize)]
struct File {
    name: String,
    size: i64,
}

type Answer = Box<dyn FnOnce(&Rc<Ui>, bool)>;

/// A question or notice that waits for its turn.
struct Ask {
    title: String,
    text: Vec<Paragraph>,
    /// Empty for a notice.
    ok: String,
    answer: Answer,
}

fn paragraph(text: impl Into<SharedString>, tone: i32) -> Paragraph {
    Paragraph { text: text.into(), tone }
}
const NORMAL: i32 = 0;
const STRONG: i32 = 1;
const MUTED: i32 = 2;
const WARNING: i32 = 3;

#[derive(Default)]
struct State {
    mail: Vec<Mail>,
    current: Option<Key>,
    /// The document of the open message, once it is there.
    document: Option<u64>,
    settings: Settings,
    /// The first one is on the screen.
    asks: VecDeque<Ask>,
    clean: clean::Clean,
    /// Keys of the rules as listed.
    rules: Vec<String>,
    searching: bool,
    /// Shown together with the first mail.
    greeting: Option<String>,
    /// The size of the window while it is not maximized.
    size: Option<slint::PhysicalSize>,
}

pub struct Ui {
    window: MainWindow,
    app: Arc<App>,
    state: RefCell<State>,
    reader: RefCell<Reader>,
    notifier: RefCell<Notifier>,
    /// Only there while the window is not.
    tray: RefCell<Option<Tray>>,
    tooltip: RefCell<String>,
    visible: Cell<bool>,
    /// The window appears with the next mail. Without this, mail that arrives in the tray would open it.
    opening: Cell<bool>,
    /// Counts sign-ins and forms, so a late result of a cancelled one can be told apart.
    form: Cell<u64>,
    /// The account of the message that "Always trash domain" was opened for.
    form_owner: RefCell<Option<String>>,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

/// Does something with the interface from any thread, once the main thread has time.
pub fn post(work: impl FnOnce(&Rc<Ui>) + Send + 'static) {
    // Fails only before the start and after the end.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = UI.with_borrow(Clone::clone) {
            work(&ui);
        }
    });
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

/// Changes only the rows that differ, so scrolling and hovering stay undisturbed.
fn update_model<T: Clone + PartialEq + 'static>(rows: &ModelRc<T>, new: Vec<T>) -> Option<ModelRc<T>> {
    let Some(old) = rows.as_any().downcast_ref::<VecModel<T>>() else { return Some(model(new)) };
    let same_end = |n: usize| old.row_data(old.row_count() - 1 - n) == new.get(new.len() - 1 - n).cloned();
    let shorter = old.row_count().min(new.len());
    let start = (0..shorter).take_while(|&i| old.row_data(i).as_ref() == new.get(i)).count();
    let end = (0..shorter - start).take_while(|&n| same_end(n)).count();
    let (old_end, new_end) = (old.row_count() - end, new.len() - end);
    let replaced = (old_end - start).min(new_end - start);
    let (mut removed, mut at) = (old_end - start - replaced, start);
    for row in new.into_iter().take(new_end).skip(start) {
        if at < start + replaced {
            old.set_row_data(at, row);
        } else {
            old.insert(at, row);
        }
        at += 1;
    }
    while removed > 0 {
        old.remove(at);
        removed -= 1;
    }
    None
}

macro_rules! rows {
    ($global:expr, $get:ident, $set:ident, $rows:expr) => {{
        let global = $global;
        if let Some(fresh) = crate::ui::update_model(&global.$get(), $rows) {
            global.$set(fresh);
        }
    }};
}
use rows;

impl Ui {
    /// `start` makes the app, which needs somewhere to send its output.
    pub fn new(
        folder: &Path,
        greeting: Option<String>,
        start: impl FnOnce() -> Arc<App>,
    ) -> std::result::Result<Rc<Self>, slint::PlatformError> {
        let window = MainWindow::new()?;
        let app = start();
        let notifier = Notifier::new(folder, |key| post(move |ui| ui.open(key)));
        let ui = Rc::new(Self {
            window,
            state: RefCell::new(State { greeting, ..Default::default() }),
            reader: RefCell::new(Reader::new(app.clone(), folder)),
            notifier: RefCell::new(notifier),
            tray: RefCell::default(),
            tooltip: RefCell::new("SwiftBox".into()),
            visible: Cell::new(false),
            opening: Cell::new(false),
            form: Cell::new(0),
            form_owner: RefCell::default(),
            app,
        });
        ui.window.invoke_set_theme(ui.app.theme().into());
        ui.window.global::<SettingsData>().set_colors(model(COLORS.map(color).to_vec()));
        ui.restore_size();
        ui.bind();
        ui.bind_clean();
        ui.bind_rules();
        ui.bind_forms();
        UI.set(Some(ui.clone()));
        Ok(ui)
    }

    pub fn run(self: &Rc<Self>, hidden: bool) -> std::result::Result<(), slint::PlatformError> {
        if hidden && self.show_tray().is_ok() {
            self.app.set_background(true);
            self.app.refresh(false);
        } else {
            self.open(None);
        }
        slint::run_event_loop_until_quit()?;
        // Without the app, clicking them would do nothing.
        self.notifier.borrow_mut().clear();
        self.reader.borrow_mut().close();
        self.tray.take();
        Ok(())
    }

    fn global<'a, T: Global<'a, MainWindow>>(&'a self) -> T {
        self.window.global::<T>()
    }

    // Talking to the app.

    /// Runs a command, and `done` with its result.
    fn call(self: &Rc<Self>, command: Command, done: impl FnOnce(&Rc<Self>, Result<Value>) + 'static) {
        let work = tokio::spawn(self.app.clone().run(command));
        let ui = self.clone();
        let _ = slint::spawn_local(async move {
            let result = work.await.unwrap_or(Err(Error::Cancelled));
            done(&ui, result);
        });
    }

    /// Runs a command whose failure deserves a notice.
    fn act(self: &Rc<Self>, command: Command) {
        self.call(command, |ui, result| {
            if let Err(e) = result {
                ui.notice("Something went wrong", &e.to_string());
            }
        });
    }

    pub fn output(self: &Rc<Self>, output: Output) {
        match output {
            Output::Page(message) => match serde_json::from_value(message) {
                Ok(update) => self.update(update),
                Err(e) => debug_assert!(false, "unknown message: {e}"),
            },
            Output::Theme(theme) => self.window.invoke_set_theme(theme.into()),
            Output::Tooltip(text) => {
                if let Some(tray) = &*self.tray.borrow() {
                    tray.set_hint(text.as_str().into());
                }
                self.tooltip.replace(text);
            }
            Output::Arrived(mail) => self.notifier.borrow_mut().show(&mail),
            Output::ToTray => self.to_tray(),
            Output::Restart => match update::install() {
                Ok(()) => self.quit(),
                Err(e) => self.notice("SwiftBox", &e),
            },
            Output::Exit => self.quit(),
        }
    }

    fn update(self: &Rc<Self>, update: Update) {
        match update {
            Update::Rows { rows, current, more, marking } => {
                {
                    let mut s = self.state.borrow_mut();
                    s.mail = rows;
                    if s.current != current {
                        s.current = current;
                        s.document = None;
                        let reader = self.global::<ReaderData>();
                        reader.set_note("Opening message…".into());
                        reader.set_plain("".into());
                        reader.set_images(false);
                        reader.set_partial(false);
                        reader.set_can_unsubscribe(false);
                        reader.set_files(ModelRc::default());
                    }
                }
                let data = self.global::<MailData>();
                data.set_more(more);
                data.set_marking(marking);
                self.draw_mail();
                self.refresh_domains();
                self.appear();
            }
            Update::Settings(settings) => {
                self.state.borrow_mut().settings = settings;
                self.draw_settings();
                self.draw_mail();
                self.draw_rules();
                let greeting = self.state.borrow_mut().greeting.take();
                if let Some(text) = greeting {
                    self.notice("SwiftBox", &text);
                }
            }
            Update::Status { text, busy, updated } => {
                let data = self.global::<AppData>();
                data.set_status(text.into());
                data.set_busy(busy);
                data.set_updated(match updated {
                    Value::Number(time) => format!("Updated {}", clock(time.as_i64().unwrap_or(0))).into(),
                    Value::String(text) => text.into(),
                    _ => SharedString::default(),
                });
                self.refresh_domains();
            }
            Update::Undo { subject } => {
                let text = subject.map_or(String::new(), |s| format!("Deleted “{}”", title(&s)));
                self.global::<MailData>().set_undo_text(text.into());
            }
            Update::Search { text } => {
                self.global::<MailData>().set_search(text.as_str().into());
                self.global::<MailData>().set_searching(!text.trim().is_empty());
            }
            Update::Reader(message) => self.show_message(message),
            Update::Unsubscribe { offer } => {
                let reader = self.global::<ReaderData>();
                reader.set_can_unsubscribe(offer);
                reader.set_unsubscribing(false);
                reader.set_unsubscribed(false);
            }
            Update::Ask { ask, title, text, ok } => {
                self.ask(&title, vec![paragraph(text, NORMAL)], &ok, move |ui, ok| {
                    ui.act(Command::Answer { ask, ok });
                });
            }
        }
    }

    // Mail.

    fn draw_mail(&self) {
        let s = self.state.borrow();
        let now = chrono::Local::now();
        let account = |owner: &str| {
            let found = s.settings.accounts.iter().find(|a| a.key == owner);
            found.map_or(SharedString::default(), |a| a.email.as_str().into())
        };
        let rows: Vec<MailRow> = s
            .mail
            .iter()
            .map(|m| MailRow {
                name: m.sender().into(),
                initials: initials(m.sender()).into(),
                subject: m.title().into(),
                date: short_date(m.time, now).into(),
                account: account(&m.owner),
                unread: !m.seen,
                spam: m.spam,
            })
            .collect();
        let current = s.mail.iter().position(|m| s.current.as_ref() == Some(&m.key()));
        let data = self.global::<MailData>();
        data.set_unread(rows.iter().filter(|r| r.unread).count() as i32);
        let connected = !s.settings.accounts.is_empty();
        if data.get_has_accounts() != connected {
            data.set_has_accounts(connected);
            self.window.invoke_focus_page();
        }
        rows!(&data, get_rows, set_rows, rows);
        data.set_current(current.map_or(-1, |i| i as i32));

        let reader = self.global::<ReaderData>();
        reader.set_open(current.is_some());
        if let Some(m) = current.map(|i| &s.mail[i]) {
            reader.set_subject(m.title().into());
            reader.set_name(m.sender().into());
            reader.set_initials(initials(m.sender()).into());
            reader.set_address(if m.address == m.sender() { "" } else { &m.address }.into());
            reader.set_details(format!("To {}  ·  {}", account(&m.owner), long_date(m.time)).into());
            reader.set_spam(m.spam);
            reader.set_can_block(!m.domain.is_empty());
        }
        drop(s);
        self.place_reader();
    }

    fn show_message(self: &Rc<Self>, message: Message) {
        let reader = self.global::<ReaderData>();
        if let Some(error) = message.error {
            return reader.set_note(error.into());
        }
        reader.set_note("".into());
        self.state.borrow_mut().document = message.document;
        #[cfg(not(windows))]
        if let Some((html, _)) = message.document.and_then(|d| self.app.document(d)) {
            reader.set_plain(crate::reader::plain(&html).into());
        }
        // After "Load images" only the document changes.
        reader.set_images(message.images && message.files.is_some());
        if let Some(files) = message.files {
            reader.set_partial(message.partial);
            let names = files.iter().map(|f| format!("{}  ·  {}", f.name, size(f.size)).into());
            reader.set_files(model(names.collect()));
        }
        self.place_reader();
    }

    /// Puts the message where the interface leaves room for it, if nothing covers that.
    fn place_reader(&self) {
        let view = self.global::<ReaderData>();
        let clear = self.visible.get()
            && view.get_open()
            && !self.global::<slint_ui::Ui>().get_modal()
            && self.global::<AppData>().get_screen() == Screen::Mail;
        let scale = self.window.window().scale_factor();
        let (left, top) = ((view.get_x() * scale).round(), (view.get_y() * scale).round());
        // The last pixels belong to the rounded corners of the card.
        let right = ((view.get_x() + view.get_width()) * scale).round();
        let bottom = ((view.get_y() + view.get_height() - 8.0) * scale).round();
        let area = Area {
            x: left as i32,
            y: top as i32,
            width: (right - left).max(0.0) as u32,
            height: (bottom - top).max(0.0) as u32,
        };
        let document = self.state.borrow().document;
        let wanted = document.filter(|_| clear && area.width > 0 && area.height > 0);
        // Starting the browser lets other events through, which may end up here again.
        let Ok(mut reader) = self.reader.try_borrow_mut() else { return };
        if wanted.is_some()
            && let Err(e) = reader.prepare(self.window.window())
        {
            view.set_note(e.into());
            return;
        }
        reader.show(wanted.map(|d| (d, area)));
    }

    /// The key of a listed message.
    fn key(&self, index: i32) -> Option<Key> {
        self.state.borrow().mail.get(usize::try_from(index).ok()?).map(Mail::key)
    }

    fn select(self: &Rc<Self>, index: i32) {
        let Some((owner, id)) = self.key(index) else { return };
        let data = self.global::<MailData>();
        if data.get_current() != index {
            data.set_current(index);
            self.act(Command::Select { owner, id });
        }
        data.set_show_current(data.get_show_current() + 1);
    }

    fn trash(self: &Rc<Self>, index: i32) {
        if let Some((owner, id)) = self.key(index) {
            self.act(Command::Trash { owner, id });
        }
    }

    /// Searches for what the box says. While one search runs, only the latest text waits.
    fn search(self: &Rc<Self>) {
        let text = self.global::<MailData>().get_search();
        self.global::<MailData>().set_searching(!text.trim().is_empty());
        if std::mem::replace(&mut self.state.borrow_mut().searching, true) {
            return;
        }
        self.call(Command::Search { text: text.to_string() }, move |ui, _| {
            ui.state.borrow_mut().searching = false;
            if ui.global::<MailData>().get_search() != text {
                ui.search();
            }
        });
    }

    fn read_all(self: &Rc<Self>) {
        let mut scope: Vec<(String, u64)> = Vec::new();
        {
            let s = self.state.borrow();
            for m in s.mail.iter().filter(|m| !m.seen) {
                let account = s.settings.accounts.iter().find(|a| a.key == m.owner);
                let email = account.map_or("", |a| &a.email);
                match scope.iter_mut().find(|(name, _)| name == email) {
                    Some((_, count)) => *count += 1,
                    None => scope.push((email.into(), 1)),
                }
            }
        }
        let total: u64 = scope.iter().map(|(_, count)| count).sum();
        let lines: Vec<_> = scope.iter().map(|(name, count)| format!("{name} · {count} unread")).collect();
        let text = format!(
            "Mark {} in this list, including spam, as read on the server? This affects your other devices. Older messages outside this list will stay unchanged.",
            plural(total, "message")
        );
        let text = vec![paragraph(text, NORMAL), paragraph(lines.join("\n"), MUTED)];
        self.confirm("Mark messages as read?", text, "Mark as read", |ui| ui.act(Command::ReadAll));
    }

    fn unsubscribe(self: &Rc<Self>) {
        let from = self.state.borrow().current.clone();
        self.global::<ReaderData>().set_unsubscribing(true);
        self.call(Command::Unsubscribe, move |ui, result| {
            if ui.state.borrow().current == from {
                let reader = ui.global::<ReaderData>();
                reader.set_unsubscribing(false);
                reader.set_unsubscribed(result == Ok(Value::Bool(true)));
            }
            if let Err(e) = result {
                ui.notice("Unable to unsubscribe", &e.to_string());
            }
        });
    }

    fn bind(self: &Rc<Self>) {
        let app = self.global::<AppData>();
        let ui = self.clone();
        app.on_show(move |screen| ui.show(screen));
        let ui = self.clone();
        app.on_refresh(move || ui.act(Command::Refresh));

        let mail = self.global::<MailData>();
        let ui = self.clone();
        mail.on_select(move |i| ui.select(i));
        let ui = self.clone();
        mail.on_trash(move |i| ui.trash(i));
        let ui = self.clone();
        mail.on_undo(move || ui.act(Command::Undo));
        let ui = self.clone();
        mail.on_search_edited(move || ui.search());
        let ui = self.clone();
        mail.on_load_more(move || ui.act(Command::More));
        let ui = self.clone();
        mail.on_read_all(move || ui.read_all());
        let ui = self.clone();
        mail.on_sample(move || ui.act(Command::Sample));
        let ui = self.clone();
        mail.on_resized(move || {
            let value = ui.global::<MailData>().get_list_width().into();
            ui.act(Command::ListWidth { value });
        });

        let reader = self.global::<ReaderData>();
        let ui = self.clone();
        reader.on_moved(move || ui.place_reader());
        let ui = self.clone();
        reader.on_trash(move || ui.trash(ui.global::<MailData>().get_current()));
        let ui = self.clone();
        reader.on_block(move || ui.open_block());
        let ui = self.clone();
        reader.on_unsubscribe(move || ui.unsubscribe());
        let ui = self.clone();
        reader.on_load_images(move || {
            ui.global::<ReaderData>().set_loading_images(true);
            ui.call(Command::Images, |ui, result| {
                ui.global::<ReaderData>().set_loading_images(false);
                if let Err(e) = result {
                    ui.notice("Unable to load images", &e.to_string());
                }
            });
        });
        let ui = self.clone();
        reader.on_load_text(move || {
            ui.global::<ReaderData>().set_loading_text(true);
            ui.call(Command::FullText, |ui, result| {
                ui.global::<ReaderData>().set_loading_text(false);
                if let Err(e) = result {
                    ui.notice("Unable to load message", &e.to_string());
                }
            });
        });
        let ui = self.clone();
        reader.on_save_file(move |i| {
            ui.call(Command::SaveFile { index: i as usize }, |ui, result| {
                if let Err(e) = result {
                    ui.notice("Unable to save attachment", &e.to_string());
                }
            });
        });

        let settings = self.global::<SettingsData>();
        let ui = self.clone();
        settings.on_choose_theme(move |i| ui.act(Command::Theme { value: i as u8 }));
        let ui = self.clone();
        settings.on_choose_color(move |i| {
            ui.global::<SettingsData>().set_color_error("".into());
            ui.act(Command::Badge { value: COLORS[i as usize] });
        });
        let ui = self.clone();
        settings.on_color_edited(move || {
            let settings = ui.global::<SettingsData>();
            let value = parse_color(&settings.get_color());
            let error = if value.is_some() { "" } else { "Enter six digits or letters, such as #1264c5." };
            settings.set_color_error(error.into());
            if let Some(value) = value {
                ui.act(Command::Badge { value });
            }
        });
        let ui = self.clone();
        settings.on_set_startup(move |value| ui.act(Command::Startup { value }));
        let ui = self.clone();
        settings.on_set_tray(move |value| ui.act(Command::Tray { value }));
        let ui = self.clone();
        settings.on_set_notify(move |value| ui.act(Command::Notify { value }));
        let ui = self.clone();
        settings.on_set_awesomo(move |value| ui.act(Command::Awesomo { value }));
        let ui = self.clone();
        settings.on_restart(move || ui.act(Command::Restart));

        let ui = self.clone();
        self.global::<AskData>().on_answer(move |ok| ui.answer(ok));
        let ui = self.clone();
        self.window.on_theme_changed(move || ui.reader.borrow_mut().set_dark(ui.window.get_dark()));
        let ui = self.clone();
        self.window.window().on_close_requested(move || {
            if ui.app.may_close() {
                ui.quit();
            }
            CloseRequestResponse::KeepWindowShown
        });
    }

    fn draw_settings(&self) {
        let s = &self.state.borrow().settings;
        let data = self.global::<SettingsData>();
        data.set_theme(s.theme.into());
        data.set_startup(s.startup);
        data.set_tray(s.tray);
        data.set_notify(s.notify);
        data.set_awesomo(s.awesomo);
        data.set_version(s.version.as_str().into());
        data.set_update(s.update.as_deref().unwrap_or_default().into());
        data.set_color_index(COLORS.iter().position(|c| *c == s.badge).map_or(-1, |i| i as i32));
        // Leave a color alone that is still being typed.
        if data.get_color_error().is_empty() && parse_color(&data.get_color()) != Some(s.badge) {
            data.set_color(format!("#{:06x}", s.badge).into());
        }
        let accounts = s.accounts.iter().map(|a| AccountRow {
            email: a.email.as_str().into(),
            initials: initials(&a.email).into(),
            kind: a.kind.as_str().into(),
            error: a.error.as_deref().unwrap_or_default().into(),
        });
        rows!(&data, get_accounts, set_accounts, accounts.collect());
        let mail = self.global::<MailData>();
        mail.set_unread_light(readable(s.badge, false));
        mail.set_unread_dark(readable(s.badge, true));
        mail.set_list_width(s.list_width);
    }

    // Questions and notices.

    fn ask(
        self: &Rc<Self>,
        title: &str,
        text: Vec<Paragraph>,
        ok: &str,
        answer: impl FnOnce(&Rc<Self>, bool) + 'static,
    ) {
        let ask = Ask { title: title.into(), text, ok: ok.into(), answer: Box::new(answer) };
        self.state.borrow_mut().asks.push_back(ask);
        self.draw_ask();
    }

    fn confirm(
        self: &Rc<Self>,
        title: &str,
        text: Vec<Paragraph>,
        ok: &str,
        accepted: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        self.ask(title, text, ok, |ui, ok| {
            if ok {
                accepted(ui);
            }
        });
    }

    fn notice(self: &Rc<Self>, title: &str, text: &str) {
        self.ask(title, vec![paragraph(text, NORMAL)], "", |_, _| {});
    }

    fn draw_ask(&self) {
        {
            let s = self.state.borrow();
            let data = self.global::<AskData>();
            if let Some(ask) = s.asks.front()
                && !data.get_open()
            {
                data.set_title(ask.title.as_str().into());
                data.set_text(model(ask.text.clone()));
                data.set_ok(ask.ok.as_str().into());
                data.set_open(true);
            }
        }
        self.draw_modal();
    }

    fn answer(self: &Rc<Self>, ok: bool) {
        let ask = self.state.borrow_mut().asks.pop_front();
        self.global::<AskData>().set_open(false);
        if let Some(ask) = ask {
            (ask.answer)(self, ok && !ask.ok.is_empty());
        }
        self.draw_ask();
        // The next one gets a fresh dialog, and the page its focus back.
        let ui = self.clone();
        Timer::single_shot(Duration::ZERO, move || ui.draw_ask());
    }

    /// Disables everything behind a dialog and hides the message, which would cover it.
    fn draw_modal(&self) {
        let open = self.global::<AskData>().get_open() || self.global::<FormData>().get_open() != Form::None;
        let ui = self.global::<slint_ui::Ui>();
        if ui.get_modal() != open {
            ui.set_modal(open);
            tokio::spawn(self.app.clone().run(Command::Dialog { open }));
            if !open {
                self.window.invoke_focus_page();
            }
        }
        self.place_reader();
    }

    // The window.

    fn show(self: &Rc<Self>, screen: Screen) {
        let data = self.global::<AppData>();
        let before = data.get_screen();
        data.set_screen(screen);
        if before == Screen::Clean && screen != Screen::Clean {
            self.leave_clean();
        } else if before != Screen::Clean && screen == Screen::Clean {
            self.enter_clean();
        }
        self.window.invoke_focus_page();
        self.place_reader();
    }

    /// Opens the window, or brings it to the front, and opens this message.
    pub fn open(self: &Rc<Self>, mail: Option<Key>) {
        if let Some(key) = mail {
            self.show(Screen::Mail);
            self.app.open_mail(key);
        }
        if self.visible.get() {
            return platform::bring_to_front(self.window.window());
        }
        self.opening.set(true);
        self.act(Command::Ready);
        // The window appears with the first mail in it. Never leave the user without one.
        let ui = self.clone();
        Timer::single_shot(Duration::from_secs(2), move || ui.appear());
    }

    fn appear(self: &Rc<Self>) {
        if !self.opening.replace(false) || self.visible.replace(true) {
            return;
        }
        if let Err(e) = self.window.show() {
            crate::fail(&format!("The window could not be opened.\n\n{e}"));
            return self.quit();
        }
        if self.tray.take().is_some() {
            self.app.set_background(false);
        }
        self.attach();
    }

    /// Follows the native window, which exists once the event loop has made it.
    fn attach(self: &Rc<Self>) {
        let ui = self.clone();
        let watching = platform::watch(self.window.window(), |event| post(move |ui| ui.native(event)));
        let Some(handle) = watching else {
            return Timer::single_shot(Duration::from_millis(5), move || ui.attach());
        };
        *self.app.window.lock() = Some(handle);
        platform::bring_to_front(self.window.window());
        self.window.invoke_focus_page();
        self.reader.borrow_mut().set_dark(self.window.get_dark());
        // Once the window is drawn, get the browser ready for the first message.
        Timer::single_shot(Duration::from_millis(300), move || {
            let connected = !ui.state.borrow().settings.accounts.is_empty();
            if connected
                && ui.visible.get()
                && let Ok(mut reader) = ui.reader.try_borrow_mut()
            {
                // Opening a message tries again and shows the error.
                let _ = reader.prepare(ui.window.window());
            }
            ui.place_reader();
        });
    }

    fn native(self: &Rc<Self>, event: platform::WindowEvent) {
        match event {
            platform::WindowEvent::Minimized => self.app.window_minimized(),
            platform::WindowEvent::Resized { width, height, maximized } => {
                self.app.minimized.store(false, SeqCst);
                if !maximized && self.visible.get() {
                    self.state.borrow_mut().size = Some(slint::PhysicalSize::new(width, height));
                }
                self.place_reader();
            }
        }
    }

    fn show_tray(self: &Rc<Self>) -> std::result::Result<(), String> {
        if !platform::TRAY {
            return Err("It needs Windows.".into());
        }
        let tray = Tray::new().map_err(|e| e.to_string())?;
        tray.set_hint(self.tooltip.borrow().as_str().into());
        // Not at once, because opening the window removes the icon that calls this.
        tray.on_open(|| post(|ui| ui.open(None)));
        tray.on_check(|| post(|ui| ui.app.refresh(false)));
        tray.on_quit(|| post(|ui| ui.quit()));
        self.tray.replace(Some(tray));
        Ok(())
    }

    fn to_tray(self: &Rc<Self>) {
        let window = self.window.window();
        if !self.visible.get() || !window.is_minimized() {
            return;
        }
        if let Err(e) = self.show_tray() {
            window.set_minimized(false);
            return self.notice("SwiftBox", &format!("Background mode is unavailable. {e}"));
        }
        self.save_size();
        self.show(Screen::Mail);
        self.visible.set(false);
        *self.app.window.lock() = None;
        self.reader.borrow_mut().close();
        // Only fails without a window.
        let _ = self.window.hide();
        self.window.window().set_minimized(false);
        self.app.set_background(true);
        let mail = self.global::<MailData>();
        mail.set_search("".into());
        mail.set_searching(false);
    }

    fn restore_size(&self) {
        let window = self.window.window();
        let (most_width, most_height) = platform::screen_size().unwrap_or((u32::MAX, u32::MAX));
        let Some(saved) = self.app.db.get::<Placement>("settings", "placement") else {
            // The usual size of ui/main.slint, with room for the title bar and the taskbar.
            let scale = platform::screen_scale();
            if (most_width as f32) < 1200.0 * scale || (most_height as f32) < 890.0 * scale {
                window.set_maximized(true);
            }
            return;
        };
        let size = slint::PhysicalSize::new(
            saved.width.clamp(800, most_width.max(800)),
            saved.height.clamp(480, most_height.max(480)),
        );
        window.set_size(size);
        window.set_maximized(saved.maximized);
        self.state.borrow_mut().size = Some(size);
    }

    fn save_size(&self) {
        if let Some(size) = self.state.borrow().size {
            let maximized = self.window.window().is_maximized();
            let placement = Placement { width: size.width, height: size.height, maximized };
            let _ = self.app.db.put("settings", "placement", &placement);
        }
    }

    fn quit(&self) {
        if self.visible.get() {
            self.save_size();
        }
        let _ = slint::quit_event_loop();
    }
}
