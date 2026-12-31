//! Everything between the interface and the mail accounts. The interface only draws what it
//! is sent and reports what the user did.

use crate::{
    domain,
    error::{Error, Result},
    imap,
    mail::{Account, Mail, Preview, Rule, cutoff, normalize, sender},
    oauth::{self, Registration},
    platform, reader,
    remote::{self, Job, Mailbox, Remote},
    store::Store,
    unsubscribe, update,
    web::WebMailbox,
};
use futures_util::future::join_all;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, Semaphore, oneshot},
    task::AbortHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const PAGE: usize = 100;
/// How long a deletion can be taken back. The server only hears of it afterwards.
const UNDO: Duration = Duration::from_secs(8);
const BADGE_BLUE: u32 = 0x1264C5;
/// Embedded images are limited to this many bytes per message.
const IMAGE_BUDGET: usize = 900_000;
const RISKY: [&str; 15] = [
    ".exe", ".scr", ".com", ".cmd", ".bat", ".ps1", ".msi", ".js", ".vbs", ".hta", ".lnk", ".url", ".reg",
    ".pif", ".wsf",
];

/// What the app asks of the window and tray.
pub enum Output {
    /// A message for the page.
    Page(Value),
    Theme(u8),
    /// The user minimized the window and nothing is pending anymore.
    ToTray,
    Tooltip(String),
    /// New inbox mail to notify the user of.
    Arrived(Vec<Mail>),
    /// Install the downloaded update and start again.
    Restart,
    Exit,
}

/// What the user can do. Tests write these as JSON.
#[derive(Debug)]
#[cfg_attr(test, derive(Deserialize))]
#[cfg_attr(test, serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase"))]
pub enum Command {
    Ready,
    Refresh,
    More,
    Select {
        owner: String,
        id: String,
    },
    Trash {
        owner: String,
        id: String,
    },
    Undo,
    Search {
        text: String,
    },
    ReadAll,
    /// How much mail each domain has.
    Domains {
        owner: String,
        days: u32,
    },
    /// How much mail one address has, and its whole domain.
    Sender {
        address: String,
    },
    /// Loads all older mail while the overview is open, so its counts are complete.
    Count {
        on: bool,
    },
    /// Trashes mail from whole domains or single addresses, once or from now on.
    Clean {
        senders: Vec<String>,
        owner: String,
        days: u32,
        always: bool,
    },
    RemoveRule {
        key: String,
    },
    /// Turns rules for one address into rules for its domain.
    WidenRules {
        keys: Vec<String>,
    },
    Unsubscribe,
    Images,
    FullText,
    SaveFile {
        index: usize,
    },
    Sample,
    AddImap {
        gmail: bool,
        email: String,
        password: String,
    },
    SignIn {
        google: bool,
    },
    CancelSignIn,
    Restart,
    PickGoogle,
    SaveRegistration {
        google: bool,
        client: String,
        personal: bool,
    },
    RemoveAccount {
        key: String,
    },
    Theme {
        value: u8,
    },
    Badge {
        value: u32,
    },
    Tray {
        value: bool,
    },
    Awesomo {
        value: bool,
    },
    Notify {
        value: bool,
    },
    Startup {
        value: bool,
    },
    ListWidth {
        value: f64,
    },
    Dialog {
        open: bool,
    },
    Answer {
        ask: u64,
        ok: bool,
    },
}

pub type Key = (String, String);

/// Mail to trash once. The window stays open until it is done.
struct Purge {
    rule: Rule,
    /// Whether the running check includes it.
    started: bool,
    _busy: Busy,
}

#[derive(Default)]
struct State {
    rows: Vec<Mail>,
    limit: usize,
    /// Only mail matching this text is listed.
    search: String,
    has_more: bool,
    current: Option<Key>,
    /// Counts selections, so late results of an earlier one can be dropped.
    selection: u64,
    displayed: Option<Preview>,
    /// The page the reader shows: its number, HTML and whether images are allowed.
    document: Option<(u64, String, bool)>,
    documents: u64,
    opening: Option<AbortHandle>,
    /// Unread mail being opened. It becomes read once its preview is shown.
    tentative: Option<Key>,
    /// Changes shown to the user but not yet confirmed by the server.
    deleting: HashSet<Key>,
    /// Deletions that can still be taken back, newest last.
    undoable: Vec<Undo>,
    reading: HashSet<Key>,
    marking_all: bool,
    purges: Vec<Purge>,
    /// Messages that one-time cleanup moved during this check.
    moved: usize,
    counting: bool,
    running: HashMap<String, CancellationToken>,
    again: Option<bool>,
    errors: BTreeMap<String, String>,
    preload: Option<AbortHandle>,
    select_first: bool,
    /// Mail from a clicked notification, opened once the page can show it.
    wanted: Option<Key>,
    /// Whether the page is running.
    ready: bool,
    /// The version that waits for a restart.
    update: Option<String>,
    status: String,
    updated: Value,
    signing_in: Option<CancellationToken>,
    picked: Option<Registration>,
    asks: HashMap<u64, oneshot::Sender<bool>>,
    dialog: bool,
    closing: bool,
}

/// A deletion waiting for its time to run out.
struct Undo {
    mail: Mail,
    /// Ends the wait early: true takes the deletion back, false carries it out now.
    decide: oneshot::Sender<bool>,
}

pub struct App {
    pub db: Store,
    output: Box<dyn Fn(Output) + Send + Sync>,
    state: Mutex<State>,
    writes: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Server changes and file downloads that must finish before the window closes.
    pending: AtomicUsize,
    saving: AtomicUsize,
    progress: AtomicBool,
    pub minimized: AtomicBool,
    background: AtomicBool,
    wake: Notify,
    /// The native window, as owner for file dialogs.
    pub window: Mutex<Option<isize>>,
}

/// Counts one unit of work until dropped.
struct Busy(Arc<App>, fn(&App) -> &AtomicUsize);
impl Busy {
    fn new(app: &Arc<App>, counter: fn(&App) -> &AtomicUsize) -> Self {
        counter(app).fetch_add(1, SeqCst);
        Self(app.clone(), counter)
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        (self.1)(&self.0).fetch_sub(1, SeqCst);
    }
}

/// The sample mailbox has no server.
struct Sample<'a>(&'a Store, &'a Account);
impl Remote for Sample<'_> {
    async fn check(&mut self, id: &str) -> Result<Option<Mail>> {
        Ok(self.0.latest(1000)?.into_iter().find(|m| m.owner == self.1.key && m.id == id))
    }
    async fn trash(&mut self, _id: &str) -> Result<()> {
        Ok(())
    }
}

impl App {
    /// Must be called inside the async runtime.
    pub fn new(db: Store, output: impl Fn(Output) + Send + Sync + 'static) -> Arc<Self> {
        for sample in db.accounts().iter().filter(|a| a.demo) {
            let _ = db.disconnect(&sample.key);
        }
        let app = Arc::new(Self {
            db,
            output: Box::new(output),
            state: Mutex::new(State { limit: PAGE, ..Default::default() }),
            writes: Mutex::default(),
            pending: AtomicUsize::new(0),
            saving: AtomicUsize::new(0),
            progress: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
            background: AtomicBool::new(false),
            wake: Notify::new(),
            window: Mutex::new(None),
        });
        let timer = app.clone();
        tokio::spawn(async move {
            loop {
                let minutes = if timer.background.load(SeqCst) { 5 } else { 1 };
                tokio::select! {
                    () = sleep(Duration::from_secs(minutes * 60)) => timer.refresh(false),
                    () = timer.wake.notified() => {}
                }
            }
        });
        app
    }

    /// Must be called inside the async runtime, like everything that starts work.
    pub async fn run(self: Arc<Self>, command: Command) -> Result<Value> {
        match command {
            Command::Ready => {
                {
                    let mut s = self.state.lock();
                    s.ready = true;
                    s.counting = false;
                }
                self.push_settings();
                self.load_rows();
                self.refresh(false);
            }
            Command::Restart => self.restart().await?,
            Command::Refresh => self.refresh(false),
            Command::More => {
                self.state.lock().limit += PAGE;
                self.load_rows();
                self.refresh(true);
            }
            Command::Select { owner, id } => self.select(Some((owner, id))),
            Command::Trash { owner, id } => self.trash((owner, id)).await,
            Command::Undo => {
                let mut s = self.state.lock();
                if let Some(undo) = s.undoable.pop() {
                    let _ = undo.decide.send(true);
                    self.push_undo(&s);
                }
            }
            Command::Search { text } => {
                self.state.lock().search = text;
                self.load_rows();
            }
            Command::ReadAll => self.read_all().await,
            Command::Domains { owner, days } => return self.domains(&owner, days),
            Command::Sender { address } => return self.sender(&address),
            Command::Count { on } => {
                self.state.lock().counting = on;
                if on {
                    self.refresh(false);
                }
            }
            Command::Clean { senders, owner, days, always } => self.clean(&senders, &owner, days, always)?,
            Command::WidenRules { keys } => self.widen_rules(&keys)?,
            Command::Unsubscribe => return self.unsubscribe().await.map(Value::Bool),
            Command::RemoveRule { key } => {
                self.db.drop_key("rules", &key)?;
                self.push_settings();
                self.load_rows();
            }
            Command::Images => self.load_images().await?,
            Command::FullText => self.load_full_text().await?,
            Command::SaveFile { index } => self.save_file(index).await?,
            Command::Sample => self.add_sample()?,
            Command::AddImap { gmail, email, password } => {
                return self.add_imap(gmail, &email, &password).await.map(Value::Bool);
            }
            Command::SignIn { google } => return self.sign_in(google).await,
            Command::CancelSignIn => {
                if let Some(token) = &self.state.lock().signing_in {
                    token.cancel();
                }
            }
            Command::PickGoogle => return self.pick_google().await,
            Command::SaveRegistration { google, client, personal } => {
                let registration = if google {
                    let picked = self.state.lock().picked.take();
                    picked.ok_or_else(|| Error::new("Choose the downloaded JSON first."))?
                } else {
                    Registration::microsoft(&client, personal)?
                };
                registration.save(&self.db, google)?;
                self.push_settings();
            }
            Command::RemoveAccount { key } => {
                self.stop_account(&key).await;
                self.db.disconnect(&key)?;
                self.push_settings();
                self.load_rows();
                self.refresh(false);
            }
            Command::Theme { value } => {
                self.db.put("settings", "theme", &value.min(2))?;
                self.push_settings();
                (self.output)(Output::Theme(value.min(2)));
            }
            Command::Badge { value } => {
                self.db.put("settings", "badgeColor", &(value & 0xFF_FFFF))?;
                self.push_settings();
            }
            Command::Tray { value } => {
                self.db.put("settings", "tray", &value)?;
                self.push_settings();
            }
            Command::Awesomo { value } => {
                self.db.put("settings", "awesomo", &value)?;
                self.push_settings();
            }
            Command::Notify { value } => {
                self.db.put("settings", "notify", &value)?;
                self.push_settings();
            }
            Command::Startup { value } => {
                let done = platform::set_startup(value);
                self.push_settings();
                done?;
            }
            Command::ListWidth { value } => {
                self.db.put("settings", "listWidth", &value.clamp(240.0, 4000.0))?;
            }
            Command::Dialog { open } => self.state.lock().dialog = open,
            Command::Answer { ask, ok } => {
                if let Some(answer) = self.state.lock().asks.remove(&ask) {
                    let _ = answer.send(ok);
                }
            }
        }
        Ok(Value::Null)
    }

    // Talking to the page.

    fn page(&self, message: Value) {
        (self.output)(Output::Page(message));
    }

    pub fn theme(&self) -> u8 {
        self.db.get("settings", "theme").unwrap_or(0)
    }

    /// Asks a yes-or-no question on the page and waits for the answer.
    async fn ask(&self, title: &str, text: impl Into<String>, ok: &str) -> bool {
        let (send, receive) = oneshot::channel();
        let id = {
            let mut s = self.state.lock();
            let id = s.asks.keys().max().unwrap_or(&0) + 1;
            s.asks.insert(id, send);
            id
        };
        self.page(json!({"type": "ask", "ask": id, "title": title, "text": text.into(), "ok": ok}));
        receive.await.unwrap_or(false)
    }

    fn push_status(&self, s: &State) {
        self.page(json!({
            "type": "status", "text": s.status, "busy": !s.running.is_empty(), "updated": s.updated,
        }));
    }

    fn status(&self, text: impl Into<String>) {
        let mut s = self.state.lock();
        s.status = text.into();
        self.push_status(&s);
    }

    /// Offers to take back the newest deletion, or nothing.
    fn push_undo(&self, s: &State) {
        self.page(json!({"type": "undo", "subject": s.undoable.last().map(|u| &u.mail.subject)}));
    }

    fn push_settings(&self) {
        let accounts = self.db.accounts();
        let mut rules = self.db.rules();
        rules.sort_by_cached_key(|r| r.address.to_lowercase());
        let microsoft = Registration::load(&self.db, false);
        let s = self.state.lock();
        self.page(json!({
            "type": "settings",
            "theme": self.theme(),
            "badge": self.db.get::<Option<u32>>("settings", "badgeColor").flatten().unwrap_or(BADGE_BLUE),
            "tray": self.db.flag("tray"),
            "awesomo": self.db.flag("awesomo"),
            "notify": self.db.flag("notify"),
            "startup": platform::startup(),
            "version": update::version(),
            "update": s.update,
            "listWidth": self.db.get::<f64>("settings", "listWidth").filter(|w| *w > 0.0).unwrap_or(360.0),
            "microsoft": microsoft.map(|r| json!({"client": r.client, "personal": r.personal_only})),
            "accounts": accounts.iter().map(|a| json!({
                "key": a.key, "email": a.email, "demo": a.demo, "error": s.errors.get(&a.key),
                "kind": match a {
                    a if a.demo => "Sample",
                    a if a.imap => imap::host(a.google),
                    a if a.google => "Gmail",
                    _ => "Outlook",
                },
            })).collect::<Vec<_>>(),
            "rules": rules.iter().map(|r| json!({
                "key": r.key(), "address": r.address, "count": r.count, "days": r.days,
                "exact": r.is_exact(), "domain": domain::of(&r.address),
                "caution": caution(&accounts, domain::of(&r.address)),
                "account": if r.scope == "*" { "All accounts" } else {
                    accounts.iter().find(|a| a.key == r.scope).map_or("Disconnected account", |a| &a.email)
                },
            })).collect::<Vec<_>>(),
        }));
    }

    // The message list.

    /// Reloads the list from the cache. The state stays locked throughout, so an action
    /// cannot complete between reading a row and showing it.
    fn load_rows(self: &Arc<Self>) {
        let mut s = self.state.lock();
        let loaded = match self.db.search(&s.search, s.limit + 1) {
            Ok(rows) => rows,
            Err(e) => {
                s.status = e.to_string();
                return self.push_status(&s);
            }
        };
        let accounts: HashMap<String, Account> =
            self.db.accounts().into_iter().map(|a| (a.key.clone(), a)).collect();
        let mut rules = self.db.rules();
        rules.extend(s.purges.iter().map(|p| p.rule.clone()));
        // Hide mail that cleanup is about to move, unless its account cannot be reached.
        let hidden =
            |m: &Mail, a: &Account| !s.errors.contains_key(&a.key) && rules.iter().any(|r| r.matches(a, m));
        let more_online = accounts.values().any(|a| self.more_online(a));
        let has_more = loaded.len() > s.limit || more_online;
        let rows = loaded
            .into_iter()
            .take(s.limit)
            .filter(|m| accounts.get(&m.owner).is_some_and(|a| !hidden(m, a)))
            .filter(|m| !s.deleting.contains(&m.key()))
            .map(|m| Mail { seen: m.seen || s.reading.contains(&m.key()), ..m })
            .collect::<Vec<_>>();
        // Cleanup moves this mail anyway, so taking its deletion back would promise too much.
        let settled: HashSet<Key> = s
            .undoable
            .iter()
            .filter(|u| accounts.get(&u.mail.owner).is_some_and(|a| hidden(&u.mail, a)))
            .map(|u| u.mail.key())
            .collect();
        s.has_more = has_more;
        s.rows = rows;
        if !settled.is_empty() {
            self.finish_deletions(&mut s, |m| settled.contains(&m.key()));
        }
        if s.current.as_ref().is_some_and(|key| !s.rows.iter().any(|m| m.key() == *key)) {
            self.leave(&mut s);
        }
        let first = std::mem::take(&mut s.select_first).then(|| s.rows.first().map(Mail::key)).flatten();
        let wanted = if s.ready { s.wanted.take() } else { None };
        let wanted = wanted.filter(|key| s.rows.iter().any(|m| m.key() == *key));
        self.push_rows(&s);
        drop(s);
        if let Some(key) = wanted.or(first) {
            self.select(Some(key));
        }
    }

    /// Opens a message from a notification, once the page runs. Ignores mail that is gone.
    pub fn open_mail(self: &Arc<Self>, key: Key) {
        let mut s = self.state.lock();
        s.wanted = Some(key);
        let ready = s.ready;
        // A search could leave the message out of the list.
        if !std::mem::take(&mut s.search).is_empty() {
            self.page(json!({"type": "search", "text": ""}));
        }
        drop(s);
        if ready {
            self.load_rows();
        }
    }

    /// Whether the server has older mail that was never listed.
    fn more_online(&self, a: &Account) -> bool {
        let unlisted = |k| self.db.get::<String>(&a.key, k).as_deref() != Some("");
        if a.imap {
            self.db.get(&a.key, "imap.more") == Some(true)
        } else {
            a.google && !a.demo && (unlisted("INBOX") || unlisted("SPAM"))
        }
    }

    fn push_rows(&self, s: &State) {
        let rows: Vec<Value> = s
            .rows
            .iter()
            .map(|m| {
                json!({
                    "owner": m.owner, "id": m.id, "name": m.name, "address": m.address, "subject": m.subject,
                    "time": (m.time != crate::mail::UNKNOWN_TIME).then_some(m.time),
                    "spam": m.spam, "seen": m.seen, "domain": domain::of(&m.address),
                })
            })
            .collect();
        self.page(json!({
            "type": "rows", "rows": rows, "current": s.current, "more": s.has_more, "marking": s.marking_all,
        }));
    }

    fn set_seen(s: &mut State, key: &Key, seen: bool) {
        if let Some(m) = s.rows.iter_mut().find(|m| m.owner == key.0 && m.id == key.1) {
            m.seen = seen;
        }
    }

    // Checking for mail.

    pub fn refresh(self: &Arc<Self>, more: bool) {
        let accounts = self.db.accounts();
        let mut s = self.state.lock();
        if !s.running.is_empty() {
            s.again = Some(more || s.again == Some(true));
            return;
        }
        if accounts.is_empty() {
            s.purges.clear();
            s.status = "No accounts connected".into();
            s.updated = Value::Null;
            return self.push_status(&s);
        }
        s.errors.clear();
        s.running = accounts.iter().map(|a| (a.key.clone(), CancellationToken::new())).collect();
        s.moved = 0;
        for purge in &mut s.purges {
            purge.started = true;
        }
        let once: Vec<Rule> = s.purges.iter().map(|p| p.rule.clone()).collect();
        s.status = if !once.is_empty() {
            "Moving mail to trash…".into()
        } else if accounts.iter().any(|a| self.db.has_rules(a)) {
            "Checking mail and scanning for blocked senders…".into()
        } else {
            "Checking mail…".into()
        };
        self.push_status(&s);
        drop(s);
        (self.output)(Output::Tooltip("SwiftBox · Checking mail…".into()));
        let app = self.clone();
        tokio::spawn(async move {
            join_all(accounts.iter().map(|a| app.sync_account(a, more, &once))).await;
            app.synced(&accounts);
        });
    }

    async fn sync_account(self: &Arc<Self>, account: &Account, more: bool, once: &[Rule]) {
        let Some(cancel) = self.state.lock().running.get(&account.key).cloned() else { return };
        self.db.begin_sync(&account.key);
        let changed = || {
            // Show progress at most four times a second.
            if !self.progress.swap(true, SeqCst) {
                let app = self.clone();
                tokio::spawn(async move {
                    sleep(Duration::from_millis(250)).await;
                    app.progress.store(false, SeqCst);
                    app.load_rows();
                });
            }
        };
        let arrived = |mail| {
            if self.db.flag("notify") {
                (self.output)(Output::Arrived(mail));
            }
        };
        let moved = |count| {
            if !once.is_empty() {
                let mut s = self.state.lock();
                s.moved += count;
                s.status = format!("Moving mail to trash… {} so far", s.moved);
                self.push_status(&s);
            }
            changed();
        };
        let all = || self.state.lock().counting;
        let work = async {
            if account.demo {
                remote::cleanup(&self.db, account, once, &mut Sample(&self.db, account), &moved).await
            } else {
                let job = Job { more, all: &all, once, changed: &changed, moved: &moved, arrived: &arrived };
                remote::sync(&self.db, account, &job).await
            }
        };
        let result = tokio::select! {
            result = work => result,
            () = cancel.cancelled() => Ok(()),
        };
        self.db.end_sync(&account.key);
        let mut s = self.state.lock();
        s.running.remove(&account.key);
        if let Err(e) = result {
            s.errors.insert(account.key.clone(), format!("{} · {e}", account.email));
        }
    }

    fn synced(self: &Arc<Self>, accounts: &[Account]) {
        let mut s = self.state.lock();
        let now = chrono::Local::now();
        let healthy =
            accounts.iter().filter(|a| !a.demo && !s.errors.contains_key(&a.key)).cloned().collect();
        let complete = s.errors.is_empty();
        s.updated = if complete { json!(now.timestamp_millis()) } else { "Sync incomplete".into() };
        s.status = if !complete {
            s.errors.values().cloned().collect::<Vec<_>>().join(" • ")
        } else if accounts.iter().all(|a| a.demo) {
            "Sample mailbox  ·  Resets when you close SwiftBox".into()
        } else {
            "Up to date".into()
        };
        let purges = s.purges.len();
        s.purges.retain(|p| !p.started);
        if s.purges.len() < purges {
            let moved = match s.moved {
                1 => "Moved 1 message to trash".into(),
                n => format!("Moved {n} messages to trash"),
            };
            s.status = if complete { moved } else { format!("{moved} • {}", s.status) };
        }
        self.push_status(&s);
        let again = s.again.take();
        drop(s);
        (self.output)(Output::Tooltip(if complete {
            format!("SwiftBox · Checked at {}", now.format("%H:%M"))
        } else {
            "SwiftBox · Check incomplete. Open SwiftBox for details.".into()
        }));
        self.push_settings();
        self.load_rows();
        if let Some(more) = again {
            self.refresh(more);
        } else if !self.background.load(SeqCst) {
            self.preload(healthy);
        }
    }

    /// Stops all work on an account and waits until its sync has ended.
    async fn stop_account(&self, key: &str) {
        self.stop_preload();
        self.finish_deletions(&mut self.state.lock(), |m| m.owner == key);
        while self.state.lock().deleting.iter().any(|(owner, _)| owner == key) {
            sleep(Duration::from_millis(50)).await;
        }
        if let Some(cancel) = self.state.lock().running.get(key) {
            cancel.cancel();
        }
        while self.state.lock().running.contains_key(key) {
            sleep(Duration::from_millis(50)).await;
        }
        imap::forget(Some(key));
    }

    /// Caches previews of recent unread mail. Leaves the read flag on the server alone.
    /// Failures are ignored here: opening the message retries and shows the error.
    fn preload(self: &Arc<Self>, accounts: Vec<Account>) {
        let mut s = self.state.lock();
        if s.preload.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let app = self.clone();
        let task = tokio::spawn(async move {
            let Ok(mut recent) = app.db.latest(PAGE) else { return };
            recent.retain(|m| !m.seen);
            let rules = app.db.rules();
            let slots = Semaphore::new(2);
            join_all(accounts.iter().map(|a| async {
                let _slot = slots.acquire().await;
                let mut mailbox: Option<Mailbox> = None;
                for m in recent.iter().filter(|m| m.owner == a.key) {
                    if !app.db.needs_preview(m) || rules.iter().any(|r| r.matches(a, m)) {
                        continue;
                    }
                    if mailbox.is_none() {
                        mailbox = Some(Mailbox::open(a, &app.db).await?);
                    }
                    match mailbox.as_mut().unwrap().body(&m.id, false).await {
                        Ok(preview) if app.db.needs_preview(m) => app.db.cache_body(m, &preview)?,
                        Ok(_) | Err(Error::Http(404)) => {}
                        Err(e) => return Err(e),
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                if let Some(mailbox) = mailbox {
                    mailbox.release();
                }
                Ok(())
            }))
            .await;
        });
        s.preload = Some(task.abort_handle());
    }

    fn stop_preload(&self) {
        if let Some(task) = self.state.lock().preload.take() {
            task.abort();
        }
    }

    // Reading.

    fn select(self: &Arc<Self>, key: Option<Key>) {
        let mut s = self.state.lock();
        self.leave(&mut s);
        let mail = key.and_then(|key| s.rows.iter().find(|m| m.key() == key).cloned());
        let account = mail.as_ref().and_then(|m| self.db.account(&m.owner));
        if let (Some(m), Some(a)) = (mail, account) {
            let key = m.key();
            s.current = Some(key.clone());
            if !m.seen && s.reading.insert(key.clone()) {
                Self::set_seen(&mut s, &key, true);
                s.tentative = Some(key);
            }
            let (app, version) = (self.clone(), s.selection);
            s.opening = Some(tokio::spawn(async move { app.open(a, m, version).await }).abort_handle());
        }
        self.push_rows(&s);
    }

    /// Closes the reader. Mail whose preview never appeared stays unread.
    fn leave(&self, s: &mut State) {
        s.selection += 1;
        if let Some(task) = s.opening.take() {
            task.abort();
        }
        self.keep_unread(s);
        s.current = None;
        s.displayed = None;
        s.document = None;
    }

    fn keep_unread(&self, s: &mut State) {
        if let Some(key) = s.tentative.take() {
            s.reading.remove(&key);
            Self::set_seen(s, &key, false);
        }
    }

    async fn open(self: Arc<Self>, account: Account, mail: Mail, version: u64) {
        let result = self.read_preview(&account, &mail, false).await;
        let html = result.as_ref().map(|p| reader::render(p, None)).unwrap_or_default();
        let outdated = result.as_ref().is_ok_and(|p| !p.list_checked) && !account.demo && !mail.spam;
        let shown = {
            let mut s = self.state.lock();
            if s.selection != version {
                return;
            }
            match result {
                Ok(preview) => {
                    self.show(&mut s, preview, html);
                    if let Some(key) = s.tentative.take() {
                        let busy = Busy::new(&self, |a| &a.pending);
                        let app = self.clone();
                        let spam = mail.spam;
                        tokio::spawn(async move { app.mark(vec![(key, spam)], busy).await });
                    }
                    true
                }
                Err(e) => {
                    self.keep_unread(&mut s);
                    self.push_rows(&s);
                    self.page(json!({"type": "reader", "error": e.to_string()}));
                    false
                }
            }
        };
        // Previews cached by older versions lack the unsubscribe address. The message is
        // already shown, so a failure needs no attention.
        if shown
            && outdated
            && let Ok(preview) = self.download_preview(&account, &mail, false).await
        {
            let mut s = self.state.lock();
            if s.selection == version
                && let Some(displayed) = &mut s.displayed
            {
                displayed.unsubscribe = preview.unsubscribe;
                self.push_unsubscribe(&s);
            }
        }
    }

    async fn read_preview(&self, account: &Account, mail: &Mail, bundled: bool) -> Result<Preview> {
        if account.demo {
            let text = self.db.get(&account.key, &format!("sample/{}", mail.id)).unwrap_or_default();
            return Ok(Preview { text, ..Default::default() });
        }
        let cached = self.db.get(&account.key, &format!("preview/{}", mail.id));
        if let Some(preview) = cached.filter(|_| !bundled) {
            return Ok(preview);
        }
        self.download_preview(account, mail, bundled).await
    }

    async fn download_preview(&self, account: &Account, mail: &Mail, bundled: bool) -> Result<Preview> {
        let mut mailbox = Mailbox::open(account, &self.db).await?;
        let preview = mailbox.body(&mail.id, bundled).await?;
        mailbox.release();
        self.db.cache_body(mail, &preview)?;
        Ok(preview)
    }

    fn show(&self, s: &mut State, preview: Preview, html: String) {
        self.show_document(s, html, false);
        self.page(json!({
            "type": "reader",
            "document": s.documents,
            "images": reader::has_images(&preview),
            "partial": preview.partial,
            "files": preview.files.iter()
                .map(|f| json!({"name": f.display_name(), "size": f.size})).collect::<Vec<_>>(),
        }));
        s.displayed = Some(preview);
        self.push_unsubscribe(s);
    }

    /// How to leave the open message's mailing list. Answering spam only confirms the address.
    fn list_address(s: &State) -> Option<crate::mail::Unsubscribe> {
        let key = s.current.as_ref()?;
        s.rows.iter().find(|m| m.key() == *key).filter(|m| !m.spam)?;
        s.displayed.as_ref()?.unsubscribe.clone()
    }

    fn push_unsubscribe(&self, s: &State) {
        self.page(json!({"type": "unsubscribe", "offer": Self::list_address(s).is_some()}));
    }

    /// Returns whether the sender confirmed it.
    async fn unsubscribe(self: &Arc<Self>) -> Result<bool> {
        let Some(list) = Self::list_address(&self.state.lock()) else { return Ok(false) };
        let host = unsubscribe::host(&list.url);
        let mut reason = "This sender uses a web page to unsubscribe.".to_string();
        if list.one_click {
            let text = format!(
                "Ask {host} to take you off this mailing list? The sender learns that your address is in use. Mail you already have stays where it is."
            );
            if !self.ask("Unsubscribe?", text, "Unsubscribe").await {
                return Ok(false);
            }
            let _busy = Busy::new(self, |a| &a.pending);
            self.status("Unsubscribing…");
            match unsubscribe::send(&list.url).await {
                Ok(()) => {
                    self.status(format!("Unsubscribed through {host}"));
                    return Ok(true);
                }
                Err(e) => {
                    self.status("Couldn’t unsubscribe automatically");
                    reason = format!("The sender didn’t confirm it. {e}");
                }
            }
        }
        let text = format!("{reason} Open the page in your browser?\n\n{}", list.url);
        if self.ask("Open unsubscribe page?", text, "Open").await {
            oauth::open_browser(&list.url)?;
        }
        Ok(false)
    }

    fn show_document(&self, s: &mut State, html: String, images: bool) {
        s.documents += 1;
        s.document = Some((s.documents, html, images));
    }

    /// The page the reader frame asked for, with its content security policy.
    pub fn document(&self, number: u64) -> Option<(String, String)> {
        let s = self.state.lock();
        let (_, html, images) = s.document.as_ref().filter(|d| d.0 == number)?;
        Some((html.clone(), reader::policy(*images)))
    }

    /// The open message with its account, preview and selection number.
    fn opened(&self) -> Option<(Account, Mail, Preview, u64)> {
        let s = self.state.lock();
        let key = s.current.as_ref()?;
        let mail = s.rows.iter().find(|m| m.key() == *key)?.clone();
        Some((self.db.account(&mail.owner)?, mail, s.displayed.clone()?, s.selection))
    }

    async fn load_full_text(self: &Arc<Self>) -> Result<()> {
        let Some((account, mail, _, version)) = self.opened() else { return Ok(()) };
        let text = "Gmail groups the text with inline files. This downloads those files too, without opening or saving them separately.";
        if !self.ask("Load full text?", text, "Load").await {
            return Ok(());
        }
        let preview = self.read_preview(&account, &mail, true).await?;
        let html = reader::render(&preview, None);
        let mut s = self.state.lock();
        if s.selection == version {
            self.show(&mut s, preview, html);
        }
        Ok(())
    }

    async fn load_images(self: &Arc<Self>) -> Result<()> {
        let Some((account, mail, preview, version)) = self.opened() else { return Ok(()) };
        let gmail = account.google && !account.imap;
        let bundled = |f: &crate::mail::FileRef| {
            f.id.starts_with("inline:") && reader::uses_cid(&preview, f.cid.as_deref().unwrap_or(""))
        };
        if gmail && preview.files.iter().any(bundled) {
            let text = "Gmail groups these images with other inline files. Loading images may also transfer those files.";
            if !self.ask("Load bundled images?", text, "Load images").await {
                return Ok(());
            }
        }
        let mut inline = HashMap::new();
        let mut budget = IMAGE_BUDGET;
        let mut mailbox = None;
        for file in &preview.files {
            let (Some(cid), Some(mime)) = (&file.cid, &file.mime) else { continue };
            let supported = ["image/png", "image/jpeg", "image/gif", "image/webp"].contains(&mime.as_str());
            // Outlook reveals the content ID only with the file itself.
            let unknown = cid.is_empty() && !account.google && !account.imap;
            if !supported || file.size > budget as i64 || !(unknown || reader::uses_cid(&preview, cid)) {
                continue;
            }
            if mailbox.is_none() {
                mailbox = Some(Mailbox::open(&account, &self.db).await?);
            }
            let (cid, bytes) = match mailbox.as_mut().unwrap() {
                Mailbox::Web(web) if unknown => WebMailbox::outlook_image(web, &mail.id, file).await?,
                mailbox => (cid.clone(), mailbox.download(&mail.id, file).await?),
            };
            if cid.is_empty() || bytes.len() > budget {
                continue;
            }
            budget -= bytes.len();
            use base64::{Engine, prelude::BASE64_STANDARD};
            inline
                .insert(cid.to_lowercase(), format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes)));
        }
        if let Some(mailbox) = mailbox {
            mailbox.release();
        }
        let html = reader::render(&preview, Some(&inline));
        let mut s = self.state.lock();
        if s.selection == version {
            self.show_document(&mut s, html, true);
            self.page(json!({"type": "reader", "document": s.documents}));
        }
        Ok(())
    }

    fn file_dialog(&self) -> rfd::AsyncFileDialog {
        let dialog = rfd::AsyncFileDialog::new();
        #[cfg(windows)]
        if let Some(owner) = self.window.lock().and_then(platform::Owner::new) {
            return dialog.set_parent(&owner);
        }
        dialog
    }

    async fn save_file(self: &Arc<Self>, index: usize) -> Result<()> {
        let Some((account, mail, preview, _)) = self.opened() else { return Ok(()) };
        let Some(file) = preview.files.get(index) else { return Ok(()) };
        let _busy = Busy::new(self, |a| &a.saving);
        if account.google && !account.imap && file.id.starts_with("inline:") {
            let text =
                "Gmail may transfer other inline files with this one. Only the selected file will be saved.";
            if !self.ask("Download inline file?", text, "Continue").await {
                return Ok(());
            }
        }
        let extension = file.extension();
        if RISKY.contains(&extension.as_str()) {
            let text = format!(
                "This {extension} file could run commands when opened. Only save it if you expected it and verified its source."
            );
            if !self.ask("Save potentially unsafe file?", text, "Save anyway").await {
                return Ok(());
            }
        }
        let plain = extension
            .get(1..)
            .filter(|e| (1..=10).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()));
        let dialog = self
            .file_dialog()
            .add_filter("Attachment", &[plain.unwrap_or("bin")])
            .add_filter("All files", &["*"])
            .set_file_name(file.display_name());
        let Some(target) = dialog.save_file().await else { return Ok(()) };
        let mut mailbox = Mailbox::open(&account, &self.db).await?;
        let bytes = mailbox.download(&mail.id, file).await?;
        mailbox.release();
        std::fs::write(target.path(), bytes)?;
        self.status(format!("Saved {}", target.file_name()));
        Ok(())
    }

    /// Asks before a link in a message leaves the app.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn open_link(self: &Arc<Self>, url: String) {
        let app = self.clone();
        tokio::spawn(async move {
            if !url.to_lowercase().starts_with("https://") {
                app.ask("Link not opened", format!("Only secure web links can be opened.\n\n{url}"), "")
                    .await;
            } else if app.ask("Open in browser?", url.clone(), "Open").await
                && let Err(e) = oauth::open_browser(&url)
            {
                app.status(e.to_string());
            }
        });
    }

    // Changes on the server.

    /// At most two foreground changes run per account at once.
    async fn change(
        &self,
        owner: &str,
    ) -> Result<(tokio::sync::OwnedSemaphorePermit, Account, Option<Mailbox>)> {
        let gate = self.writes.lock().entry(owner.into()).or_insert_with(|| Semaphore::new(2).into()).clone();
        let permit = gate.acquire_owned().await.map_err(|_| Error::Cancelled)?;
        let account = self.db.account(owner).ok_or_else(|| Error::new("Account disconnected."))?;
        let mailbox = match account.demo {
            true => None,
            false => Some(Mailbox::open(&account, &self.db).await?),
        };
        Ok((permit, account, mailbox))
    }

    async fn trash(self: &Arc<Self>, key: Key) {
        let _busy = Busy::new(self, |a| &a.pending);
        let (mail, decision) = {
            let mut s = self.state.lock();
            let Some(at) = s.rows.iter().position(|m| m.key() == key) else { return };
            if !s.deleting.insert(key.clone()) {
                return;
            }
            if s.current.as_ref() == Some(&key) {
                self.leave(&mut s);
            }
            let mail = s.rows.remove(at);
            self.push_rows(&s);
            let (decide, decision) = oneshot::channel();
            if !s.closing {
                s.undoable.push(Undo { mail: mail.clone(), decide });
                self.push_undo(&s);
            }
            (mail, decision)
        };
        if self.taken_back(&key, decision).await {
            self.state.lock().deleting.remove(&key);
            self.status("Message restored");
            return self.load_rows();
        }
        self.status("Moving to trash…");
        let result = self.trash_on_server(&mail).await;
        self.state.lock().deleting.remove(&key);
        self.status(match result {
            Ok(true) => "Moved to trash".into(),
            Ok(false) => "Message no longer in the inbox".into(),
            Err(e) => format!("Couldn’t confirm the move. {e}"),
        });
        self.load_rows();
    }

    /// Waits until a deletion is taken back or final.
    async fn taken_back(&self, key: &Key, mut decision: oneshot::Receiver<bool>) -> bool {
        if let Ok(decided) = timeout(UNDO, &mut decision).await {
            return decided.unwrap_or(false);
        }
        {
            let mut s = self.state.lock();
            if let Some(at) = s.undoable.iter().position(|u| u.mail.key() == *key) {
                s.undoable.remove(at);
                self.push_undo(&s);
                return false;
            }
        }
        // The decision was made just as the time ran out.
        decision.await.unwrap_or(false)
    }

    /// Carries out the chosen waiting deletions without further delay.
    fn finish_deletions(&self, s: &mut State, chosen: impl Fn(&Mail) -> bool) {
        for undo in s.undoable.extract_if(.., |u| chosen(&u.mail)) {
            let _ = undo.decide.send(false);
        }
        self.push_undo(s);
    }

    async fn trash_on_server(&self, mail: &Mail) -> Result<bool> {
        let (_permit, _, mailbox) = self.change(&mail.owner).await?;
        let mut moved = true;
        if let Some(mut mailbox) = mailbox {
            match mailbox.check(&mail.id).await? {
                Some(live) if live.address != mail.address => {
                    return Err(Error::new("Message changed. Refresh first."));
                }
                Some(_) => mailbox.trash(&mail.id).await?,
                None => moved = false,
            }
            mailbox.release();
        }
        self.db.confirm(&mail.owner, &mail.id, true)?;
        Ok(moved)
    }

    /// Marks messages as read on the server. They must already be in `reading`.
    async fn mark(self: &Arc<Self>, mut mails: Vec<(Key, bool)>, _busy: Busy) {
        // Group by account, inbox before spam.
        mails.sort_by(|a, b| (&a.0.0, a.1).cmp(&(&b.0.0, b.1)));
        let mut failure = None;
        for group in mails.chunk_by(|a, b| a.0.0 == b.0.0) {
            let work = async {
                let (_permit, _, mut mailbox) = self.change(&group[0].0.0).await?;
                for ((owner, id), _) in group {
                    if let Some(mailbox) = &mut mailbox {
                        mailbox.mark_read(id).await?;
                    }
                    self.db.confirm(owner, id, false)?;
                }
                if let Some(mailbox) = mailbox {
                    mailbox.release();
                }
                Ok::<_, Error>(())
            };
            if let Err(e) = work.await {
                failure = Some(e);
            }
        }
        let deleted = {
            let mut s = self.state.lock();
            for (key, _) in &mails {
                s.reading.remove(key);
            }
            mails.iter().all(|(key, _)| s.deleting.contains(key))
        };
        if let Some(e) = failure {
            if !deleted {
                self.status(format!("Couldn’t confirm read status. {e}"));
            }
            self.load_rows();
        }
    }

    /// The page has already asked for confirmation.
    async fn read_all(self: &Arc<Self>) {
        let busy = Busy::new(self, |a| &a.pending);
        let batch = {
            let mut s = self.state.lock();
            if std::mem::replace(&mut s.marking_all, true) {
                return;
            }
            let unread: Vec<_> = s.rows.iter().filter(|m| !m.seen).map(|m| (m.key(), m.spam)).collect();
            let batch: Vec<_> = unread.into_iter().filter(|(key, _)| s.reading.insert(key.clone())).collect();
            for (key, _) in &batch {
                Self::set_seen(&mut s, key, true);
            }
            self.push_rows(&s);
            batch
        };
        self.mark(batch, busy).await;
        let mut s = self.state.lock();
        s.marking_all = false;
        self.push_rows(&s);
    }

    // Cleaning up by domain.

    /// The domains in the cached mail of one account, or of all with an empty `owner`.
    /// Counts only what `clean` would move: mail older than `days`, that no cleanup is moving.
    fn domains(&self, owner: &str, days: u32) -> Result<Value> {
        #[derive(Default)]
        struct Entry {
            count: u64,
            unread: u64,
            moving: u64,
            senders: Vec<(u64, String)>,
        }
        let accounts = self.db.accounts();
        let (purges, failed, running) = {
            let s = self.state.lock();
            let purges: Vec<Rule> = s.purges.iter().map(|p| p.rule.clone()).collect();
            (purges, s.errors.clone(), !s.running.is_empty())
        };
        let mut rules = self.db.rules();
        rules.extend(purges);
        let mut found: HashMap<String, Entry> = HashMap::new();
        let (mut unknown, mut complete) = (0, !running);
        for a in accounts.iter().filter(|a| owner.is_empty() || a.key == owner) {
            complete &= !failed.contains_key(&a.key) && !self.more_online(a);
            let active = |r: &&Rule| r.applies(a) && r.days <= days && !failed.contains_key(&a.key);
            let rules: Vec<&Rule> = rules.iter().filter(active).collect();
            for (address, count, unread) in self.db.senders(&a.key, cutoff(days))? {
                if address.is_empty() {
                    unknown += count;
                    continue;
                }
                let entry = found.entry(domain::of(&address).into()).or_default();
                if rules.iter().any(|r| r.covers(&address)) {
                    entry.moving += count;
                    continue;
                }
                entry.count += count;
                entry.unread += unread;
                match entry.senders.iter_mut().find(|s| s.1 == address) {
                    Some(sender) => sender.0 += count,
                    None => entry.senders.push((count, address)),
                }
            }
        }
        let mut found: Vec<_> = found.into_iter().collect();
        found.sort_by(|a, b| (b.1.count, &a.0).cmp(&(a.1.count, &b.0)));
        Ok(json!({
            "complete": complete, "running": running, "unknown": unknown,
            "domains": found.into_iter().map(|(name, mut e)| {
                e.senders.sort_by(|a, b| b.cmp(a));
                json!({
                    "domain": name, "count": e.count, "unread": e.unread, "moving": e.moving,
                    "senders": e.senders.len(), "caution": caution(&accounts, &name),
                    "top": e.senders.into_iter().take(3).map(|s| s.1).collect::<Vec<_>>(),
                })
            }).collect::<Vec<_>>(),
        }))
    }

    /// What trashing an address, or its whole domain, would move in all accounts.
    fn sender(&self, address: &str) -> Result<Value> {
        let mut count = 0;
        for a in self.db.accounts() {
            count +=
                self.db.senders(&a.key, None)?.iter().filter(|s| s.0 == address).map(|s| s.1).sum::<u64>();
        }
        let mut all = self.domains("", 0)?;
        let found = all["domains"].as_array_mut().and_then(|domains| {
            domains.iter_mut().find(|d| d["domain"] == domain::of(address)).map(Value::take)
        });
        Ok(json!({"count": count, "domain": found}))
    }

    /// Trashes all mail from these domains or full addresses, in one account or in all with an empty `owner`.
    /// The page has already asked for confirmation.
    fn clean(self: &Arc<Self>, senders: &[String], owner: &str, days: u32, always: bool) -> Result<()> {
        let accounts = self.db.accounts();
        let scope = match owner {
            // The sample is always the only account, and rules for all accounts skip it.
            "" => accounts.iter().find(|a| a.demo).map_or("*", |a| &a.key),
            key => &accounts.iter().find(|a| a.key == key).ok_or(Error::new("Account disconnected."))?.key,
        };
        let mut rules = Vec::new();
        for name in senders {
            let valid = if name.contains('@') {
                normalize(name).as_ref() == Some(name)
            } else {
                !name.is_empty() && domain::of(&format!("@{name}")) == name
            };
            if !valid {
                return Err(Error::new(format!("{name} is not a sender address or domain.")));
            }
            rules.push(Rule { days, ..Rule::new(name, scope) });
        }
        if always {
            self.db.atomic(|| rules.iter().try_for_each(|rule| self.add_rule(rule)))?;
        } else {
            let purges = rules.into_iter().map(|rule| Purge {
                rule,
                started: false,
                _busy: Busy::new(self, |a| &a.pending),
            });
            self.state.lock().purges.extend(purges);
        }
        self.push_settings();
        self.load_rows();
        self.refresh(false);
        Ok(())
    }

    /// Stores a rule in place of every rule that it makes pointless.
    fn add_rule(&self, rule: &Rule) -> Result<()> {
        let mut count = 0;
        for old in self.db.rules() {
            if old.key() == rule.key() || rule.replaces(&old) {
                count += old.count;
                self.db.drop_key("rules", &old.key())?;
            }
        }
        self.db.put("rules", &rule.key(), &Rule { count, ..rule.clone() })
    }

    fn widen_rules(self: &Arc<Self>, keys: &[String]) -> Result<()> {
        self.db.atomic(|| {
            for key in keys {
                // An earlier one may already have replaced this rule.
                if let Some(rule) = self.db.get::<Rule>("rules", key).filter(Rule::is_exact) {
                    let address = domain::of(&rule.address).to_string();
                    self.add_rule(&Rule { address, ..rule })?;
                }
            }
            Ok(())
        })?;
        self.push_settings();
        self.load_rows();
        self.refresh(false);
        Ok(())
    }

    // Accounts.

    fn begin_sign_in(&self) -> Result<CancellationToken> {
        if !platform::SECURE {
            return Err(Error::new(
                "Accounts can only be connected on Windows, which protects their credentials.",
            ));
        }
        let mut s = self.state.lock();
        if s.signing_in.is_some() {
            return Err(Error::new("Another sign-in is still in progress."));
        }
        Ok(s.signing_in.insert(CancellationToken::new()).clone())
    }

    fn connected(self: &Arc<Self>) {
        self.push_settings();
        self.load_rows();
        self.refresh(false);
    }

    /// Returns false if the user decided not to replace an existing connection.
    async fn add_imap(self: &Arc<Self>, gmail: bool, email: &str, password: &str) -> Result<bool> {
        let cancel = self.begin_sign_in()?;
        let result = tokio::select! {
            result = self.connect_imap(gmail, email.trim(), password) => result,
            () = cancel.cancelled() => Err(Error::Cancelled),
        };
        self.state.lock().signing_in = None;
        if result == Ok(true) {
            self.connected();
        }
        result
    }

    async fn connect_imap(&self, gmail: bool, email: &str, password: &str) -> Result<bool> {
        let secret = if gmail { password.replace(' ', "") } else { password.into() };
        if !sender(email).1.eq_ignore_ascii_case(email) || email.is_empty() || secret.is_empty() {
            return Err(Error::new("Enter the full email address and password."));
        }
        if gmail && secret.chars().count() != 16 {
            return Err(Error::new("Use the 16-character Google app password."));
        }
        let accounts = self.db.accounts();
        let previous = accounts.iter().find(|a| !a.demo && a.email.eq_ignore_ascii_case(email));
        // A Gmail address may move from OAuth to IMAP, and any password may be replaced.
        if previous.is_some_and(|a| a.google != gmail || !a.google && !a.imap) {
            return Err(Error::new("This address is already connected through another provider."));
        }
        let account = Account {
            key: oauth::new_key()?,
            email: email.into(),
            google: gmail,
            secret,
            imap: true,
            ..Default::default()
        };
        imap::connect(&account).await.map_err(|e| match e {
            Error::Login if gmail => {
                Error::new("Gmail rejected the login. Check the email and app password.")
            }
            Error::Login => {
                Error::new("Purelymail rejected the login. Check your full address and password.")
            }
            e => e,
        })?;
        if let Some(old) = previous {
            let text = format!(
                "Reconnect {} using IMAP? SwiftBox will rebuild this account’s cache and keep its cleanup rules. Messages on the server stay in place.",
                old.email
            );
            if !self.ask("Replace existing connection?", text, "Reconnect").await {
                return Ok(false);
            }
            self.stop_account(&old.key).await;
        }
        self.db.connect(&account, previous)?;
        Ok(true)
    }

    /// Answers "setup" if the provider needs an app registration first.
    async fn sign_in(self: &Arc<Self>, google: bool) -> Result<Value> {
        let Some(registration) = Registration::load(&self.db, google) else { return Ok("setup".into()) };
        let cancel = self.begin_sign_in()?;
        let key = oauth::new_key();
        let result = tokio::select! {
            result = async { self.connect_oauth(google, registration, key.clone()?).await } => result,
            () = cancel.cancelled() => Err(Error::Cancelled),
            () = sleep(Duration::from_secs(600)) => Err(Error::Timeout),
        };
        self.state.lock().signing_in = None;
        match result {
            Ok(()) => {
                self.connected();
                Ok(Value::Null)
            }
            Err(e) => {
                if let Ok(key) = key {
                    self.db.drop_key(&key, "oauth")?;
                }
                // The user cancelled, so there is nothing to report.
                if e == Error::Cancelled { Ok(Value::Null) } else { Err(e) }
            }
        }
    }

    async fn connect_oauth(&self, google: bool, registration: Registration, key: String) -> Result<()> {
        let account = Account {
            key,
            google,
            client: registration.client.clone(),
            secret: registration.secret.clone(),
            personal_only: registration.personal_only,
            ..Default::default()
        };
        let token = oauth::sign_in(&account, &self.db).await?;
        let email = WebMailbox::new(account.clone(), token).email().await?;
        if self.db.accounts().iter().any(|a| a.google == google && a.email.eq_ignore_ascii_case(&email)) {
            return Err(Error::new("This account is already connected."));
        }
        registration.save(&self.db, google)?;
        self.db.connect(&Account { email, ..account }, None)
    }

    async fn pick_google(&self) -> Result<Value> {
        let dialog = self.file_dialog().add_filter("JSON", &["json"]);
        let Some(file) = dialog.pick_file().await else { return Ok(Value::Null) };
        self.state.lock().picked = None;
        if std::fs::metadata(file.path())?.len() > 65536 {
            return Err(Error::new("Choose the desktop OAuth client JSON."));
        }
        let text = String::from_utf8_lossy(&std::fs::read(file.path())?).into_owned();
        self.state.lock().picked = Some(Registration::google(text.trim_start_matches('\u{feff}'))?);
        Ok(file.file_name().into())
    }

    fn add_sample(self: &Arc<Self>) -> Result<()> {
        let account =
            Account { key: "demo".into(), email: "you@example.com".into(), demo: true, ..Default::default() };
        self.db.put("accounts", &account.key, &account)?;
        let now = chrono::Utc::now().timestamp_millis();
        for (i, (name, from, subject, body)) in SAMPLE.iter().enumerate() {
            self.db.save(&Mail {
                owner: account.key.clone(),
                id: i.to_string(),
                name: (*name).into(),
                address: (*from).into(),
                subject: (*subject).into(),
                time: now - i as i64 * 37 * 60_000,
                spam: i == 2,
                seen: false,
            })?;
            self.db.put(&account.key, &format!("sample/{i}"), body)?;
        }
        self.state.lock().select_first = true;
        self.connected();
        Ok(())
    }

    // The window.

    /// Whether the window may close now. Otherwise it closes once pending changes are done,
    /// or when the user closes it again.
    pub fn may_close(self: &Arc<Self>) -> bool {
        let mut s = self.state.lock();
        if self.pending.load(SeqCst) == 0 || std::mem::replace(&mut s.closing, true) {
            return true;
        }
        s.status = "Finishing mailbox changes… Close again to exit immediately.".into();
        self.finish_deletions(&mut s, |_| true);
        self.push_status(&s);
        let app = self.clone();
        tokio::spawn(async move {
            while app.pending.load(SeqCst) > 0 {
                sleep(Duration::from_millis(50)).await;
            }
            (app.output)(Output::Exit);
        });
        false
    }

    /// A new version was downloaded and waits for a restart.
    pub fn update_ready(&self, version: String) {
        self.state.lock().update = Some(version);
        self.push_settings();
    }

    /// Restarts into the downloaded update once pending changes are done.
    async fn restart(self: &Arc<Self>) -> Result<()> {
        if self.saving.load(SeqCst) > 0 {
            return Err(Error::new("An attachment is still being saved. Try again in a moment."));
        }
        self.finish_deletions(&mut self.state.lock(), |_| true);
        while self.pending.load(SeqCst) > 0 {
            sleep(Duration::from_millis(50)).await;
        }
        (self.output)(Output::Restart);
        Ok(())
    }

    /// Moves to the tray once nothing needs the window anymore.
    pub fn window_minimized(self: &Arc<Self>) {
        if self.minimized.swap(true, SeqCst) || !self.db.flag("tray") {
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(300)).await;
                if !app.minimized.load(SeqCst) {
                    return;
                }
                let s = app.state.lock();
                let busy = s.dialog || s.signing_in.is_some() || s.closing || !s.asks.is_empty();
                if !busy && app.pending.load(SeqCst) == 0 && app.saving.load(SeqCst) == 0 {
                    break;
                }
            }
            if app.db.flag("tray") {
                (app.output)(Output::ToTray);
            }
        });
    }

    /// Switches between the one-minute and five-minute schedule.
    pub fn set_background(self: &Arc<Self>, background: bool) {
        self.background.store(background, SeqCst);
        self.wake.notify_one();
        if background {
            self.minimized.store(false, SeqCst);
            self.stop_preload();
            let mut s = self.state.lock();
            self.leave(&mut s);
            s.ready = false;
            s.rows.clear();
            s.limit = PAGE;
            s.search.clear();
            drop(s);
            (self.output)(Output::Tooltip("SwiftBox · Checking every 5 minutes".into()));
        }
    }
}

/// Why trashing a whole domain deserves a warning: unrelated people share it, or it is the
/// user's own.
fn caution(accounts: &[Account], name: &str) -> Option<&'static str> {
    if domain::is_shared(name) {
        Some("shared")
    } else {
        accounts.iter().any(|a| domain::of(&a.email) == name).then_some("own")
    }
}

/// The saved window size. Same shape as in the original app.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Placement {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

const SAMPLE: [(&str, &str, &str, &str); 6] = [
    (
        "Mira Chen",
        "mira@example.com",
        "Saturday by the water",
        "The boathouse opens at nine. I booked two kayaks for 10:30. Meet by the green gate?",
    ),
    (
        "Field Notes",
        "hello@example.net",
        "The coastal edition",
        "Our December issue follows a walking route along the coast, from the old lighthouse to the salt marshes.",
    ),
    (
        "Outlet Offers",
        "deals@outlet.example",
        "Last chance for 25% off",
        "Try Always trash with the whole domain to clear both messages from this shop.",
    ),
    (
        "Rowan Bell",
        "rowan@example.edu",
        "A few ideas for the studio",
        "I’d like to move the worktable closer to the window. We should have enough space for a second chair.",
    ),
    (
        "Outlet Offers",
        "weekend@news.outlet.example",
        "Weekend prices are here",
        "This is an older message from the same domain, but another address.",
    ),
    (
        "City Library",
        "loans@library.example",
        "Your reservation is ready",
        "Your book is available for pickup at the main desk until Friday.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    struct Page {
        app: Arc<App>,
        output: UnboundedReceiver<Output>,
    }

    impl Page {
        fn new() -> Self {
            let (send, output) = unbounded_channel();
            Self { app: App::new(Store::memory(), move |o| drop(send.send(o))), output }
        }
        async fn send(&self, command: Value) {
            tokio::spawn(self.app.clone().run(serde_json::from_value(command).unwrap()));
        }
        /// Waits for a page message that the test accepts.
        async fn until(&mut self, accept: impl Fn(&Value) -> bool) -> Value {
            let wait = async {
                loop {
                    if let Output::Page(message) = self.output.recv().await.unwrap()
                        && accept(&message)
                    {
                        return message;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(20), wait).await.expect("page message")
        }
        async fn sample(&mut self) -> Value {
            self.send(json!({"cmd": "sample"})).await;
            self.until(|m| m["document"].is_u64()).await
        }
    }

    fn unread(message: &Value) -> usize {
        message["rows"].as_array().map_or(0, |r| r.iter().filter(|m| m["seen"] == false).count())
    }

    #[tokio::test]
    async fn opening_a_message_shows_it_and_marks_it_read() {
        let mut page = Page::new();
        let shown = page.sample().await;
        let (html, policy) = page.app.document(shown["document"].as_u64().unwrap()).unwrap();
        assert!(html.contains("two kayaks") && policy.starts_with("sandbox allow-popups;"));
        assert!(page.app.document(999).is_none());
        while page.app.pending.load(SeqCst) > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        let seen: Vec<_> = page.app.db.latest(9).unwrap().iter().map(|m| m.seen).collect();
        assert_eq!(seen, [true, false, false, false, false, false]);
    }

    #[tokio::test]
    async fn update_restarts_after_pending_changes() {
        let mut page = Page::new();
        page.sample().await;
        page.app.update_ready("9.0.0".into());
        page.until(|m| m["update"] == "9.0.0").await;
        let key = page.app.state.lock().rows[0].key();
        page.send(json!({"cmd": "trash", "owner": key.0, "id": key.1})).await;
        page.until(|m| m["type"] == "undo" && m["subject"].is_string()).await;
        page.send(json!({"cmd": "restart"})).await;
        while !matches!(page.output.recv().await.unwrap(), Output::Restart) {}
        assert_eq!(page.app.pending.load(SeqCst), 0);
        assert!(page.app.db.search("", 100).unwrap().iter().all(|m| m.key() != key));
    }

    #[tokio::test]
    async fn clicked_notification_opens_its_message_once_the_page_runs() {
        let mut page = Page::new();
        page.sample().await;
        let key = page.app.state.lock().rows[2].key();
        page.app.set_background(true);
        page.app.open_mail(key.clone());
        page.app.load_rows();
        assert!(page.app.state.lock().current.is_none(), "nothing is read without a window");
        page.send(json!({"cmd": "ready"})).await;
        page.until(|m| m["document"].is_u64()).await;
        assert_eq!(page.app.state.lock().current, Some(key));
        page.app.open_mail(("gone".into(), "1".into()));
        assert!(page.app.state.lock().wanted.is_none());
    }

    #[tokio::test]
    async fn clicked_notification_opens_its_message_despite_a_search() {
        let mut page = Page::new();
        page.sample().await;
        page.send(json!({"cmd": "ready"})).await;
        let key = page.app.state.lock().rows[2].key();
        page.send(json!({"cmd": "search", "text": "Rowan"})).await;
        page.until(|m| m["rows"].as_array().is_some_and(|r| r.len() == 1 && r[0]["name"] == "Rowan Bell"))
            .await;
        page.app.open_mail(key.clone());
        page.until(|m| m["type"] == "search" && m["text"] == "").await;
        page.until(|m| m["type"] == "rows" && m["rows"].as_array().unwrap().len() == 6).await;
        assert_eq!(page.app.state.lock().current, Some(key));
    }

    #[tokio::test]
    async fn cleanup_ends_the_undo_offer_for_mail_it_moves() {
        let mut page = Page::new();
        page.sample().await;
        let (offer, other) = {
            let s = page.app.state.lock();
            (s.rows[2].clone(), s.rows[0].clone())
        };
        for m in [&offer, &other] {
            page.send(json!({"cmd": "trash", "owner": m.owner, "id": m.id})).await;
            page.until(|p| p["type"] == "undo" && p["subject"] == *m.subject).await;
        }
        let domain = domain::of(&offer.address);
        page.send(json!({"cmd": "clean", "senders": [domain], "owner": "", "days": 0, "always": false}))
            .await;
        page.until(|p| p["text"].as_str().is_some_and(|t| t.starts_with("Moved "))).await;
        {
            let s = page.app.state.lock();
            let left: Vec<_> = s.undoable.iter().map(|u| u.mail.key()).collect();
            assert_eq!(left, [other.key()], "unrelated deletions can still be taken back");
        }
        page.send(json!({"cmd": "undo"})).await;
        page.until(|p| p["text"] == "Message restored").await;
        page.until(|p| p["type"] == "rows").await;
        let s = page.app.state.lock();
        assert!(s.rows.iter().any(|m| m.key() == other.key()));
        assert!(s.rows.iter().all(|m| domain::of(&m.address) != domain));
    }

    #[tokio::test(start_paused = true)]
    async fn trash_updates_the_list_at_once() {
        let mut page = Page::new();
        page.sample().await;
        page.send(json!({"cmd": "trash", "owner": "demo", "id": "0"})).await;
        let rows = page.until(|m| m["type"] == "rows" && m["rows"].as_array().unwrap().len() == 5).await;
        assert!(rows["current"].is_null());
        page.until(|m| m["type"] == "undo" && m["subject"] == "Saturday by the water").await;
        assert_eq!(page.app.db.latest(9).unwrap().len(), 6, "nothing is final yet");
        page.until(|m| m["type"] == "undo" && m["subject"].is_null()).await;
        page.until(|m| m["text"] == "Moved to trash").await;
        assert_eq!(page.app.db.latest(9).unwrap().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn undo_restores_the_newest_deletion_first() {
        let mut page = Page::new();
        page.sample().await;
        for id in ["1", "3"] {
            page.send(json!({"cmd": "trash", "owner": "demo", "id": id})).await;
            page.until(|m| m["type"] == "undo").await;
        }
        page.send(json!({"cmd": "undo"})).await;
        page.until(|m| m["type"] == "undo" && m["subject"] == "The coastal edition").await;
        let rows = page.until(|m| m["type"] == "rows").await;
        let ids: Vec<_> = rows["rows"].as_array().unwrap().iter().map(|m| m["id"].clone()).collect();
        assert_eq!(ids, ["0", "2", "3", "4", "5"]);
        page.until(|m| m["text"] == "Moved to trash").await;
        let left: Vec<_> = page.app.db.latest(9).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(left, ["0", "2", "3", "4", "5"]);
        // Too late now.
        page.app.clone().run(Command::Undo).await.unwrap();
        assert_eq!(page.app.db.latest(9).unwrap().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_or_removing_an_account_finishes_deletions_at_once() {
        let mut page = Page::new();
        page.sample().await;
        let started = tokio::time::Instant::now();
        page.send(json!({"cmd": "trash", "owner": "demo", "id": "1"})).await;
        page.until(|m| m["type"] == "undo").await;
        page.app.stop_account("demo").await;
        assert_eq!(page.app.db.latest(9).unwrap().len(), 5);
        page.send(json!({"cmd": "trash", "owner": "demo", "id": "3"})).await;
        page.until(|m| m["subject"] == "A few ideas for the studio").await;
        assert!(!page.app.may_close());
        page.until(|m| m["text"] == "Moved to trash").await;
        assert_eq!(page.app.db.latest(9).unwrap().len(), 4);
        assert!(started.elapsed() < UNDO);
    }

    #[tokio::test]
    async fn search_narrows_the_list() {
        let mut page = Page::new();
        page.sample().await;
        page.send(json!({"cmd": "search", "text": "outlet WEEKEND"})).await;
        let rows = page.until(|m| m["type"] == "rows" && m["rows"].as_array().unwrap().len() < 6).await;
        assert_eq!(rows["rows"][0]["subject"], "Weekend prices are here");
        assert!(rows["rows"].as_array().unwrap().len() == 1 && rows["current"].is_null());
        page.send(json!({"cmd": "search", "text": " "})).await;
        page.until(|m| m["type"] == "rows" && m["rows"].as_array().unwrap().len() == 6).await;
    }

    #[tokio::test]
    async fn rule_hides_and_removes_every_match() {
        let mut page = Page::new();
        page.sample().await;
        page.send(json!({"cmd": "select", "owner": "demo", "id": "4"})).await;
        page.until(|m| m["document"].is_u64()).await;
        page.send(
            json!({"cmd": "clean", "senders": ["outlet.example"], "owner": "", "days": 0, "always": true}),
        )
        .await;
        page.until(|m| m["type"] == "rows" && m["rows"].as_array().unwrap().len() == 4).await;
        let settings = page.until(|m| m["rules"][0]["count"] == 2).await;
        assert_eq!(settings["rules"][0]["account"], "you@example.com");
        assert_eq!(page.app.db.latest(9).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn rule_for_one_address_keeps_the_rest_of_its_domain() {
        let mut page = Page::new();
        page.sample().await;
        let found = page.app.sender("deals@outlet.example").unwrap();
        assert_eq!((&found["count"], &found["domain"]["count"]), (&json!(1), &json!(2)));
        page.send(
            json!({"cmd": "clean", "senders": ["deals@outlet.example"], "owner": "", "days": 0, "always": true}),
        )
        .await;
        let settings = page.until(|m| m["rules"][0]["count"] == 1).await;
        assert_eq!(settings["rules"][0]["address"], "deals@outlet.example");
        assert_eq!(settings["rules"][0]["exact"], true);
        let left = page.app.db.latest(9).unwrap();
        assert_eq!(left.len(), 5);
        assert!(left.iter().any(|m| m.address == "weekend@news.outlet.example"));
    }

    #[tokio::test]
    async fn domains_are_counted_and_trashed_once() {
        let mut page = Page::new();
        page.sample().await;
        let db = &page.app.db;
        let old = chrono::Utc::now().timestamp_millis() - 100 * 86_400_000;
        for i in 10..250 {
            let mail = Mail {
                owner: "demo".into(),
                id: i.to_string(),
                address: format!("n{}@mail.outlet.example", i % 5),
                time: old,
                ..Default::default()
            };
            db.save(&mail).unwrap();
        }
        while page.app.pending.load(SeqCst) > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        let all = page.app.domains("", 0).unwrap();
        let first = &all["domains"][0];
        assert_eq!((&first["domain"], &first["count"]), (&json!("outlet.example"), &json!(242)));
        assert_eq!((&first["senders"], &first["moving"]), (&json!(7), &json!(0)));
        assert_eq!(all["domains"][1]["caution"], "own", "the sample account is at example.com");
        let aged = page.app.domains("demo", 30).unwrap();
        assert_eq!(aged["domains"].as_array().unwrap().len(), 1);
        assert_eq!(aged["domains"][0]["count"], 240);

        let clean = |days: u32| json!({"cmd": "clean", "senders": ["outlet.example"], "owner": "", "days": days, "always": false});
        page.send(clean(30)).await;
        page.until(|m| m["text"] == "Moved 240 messages to trash").await;
        assert_eq!(page.app.db.latest(999).unwrap().len(), 6);
        page.send(clean(0)).await;
        page.until(|m| m["text"] == "Moved 2 messages to trash").await;
        assert_eq!(page.app.db.latest(999).unwrap().len(), 4);
        assert!(page.app.db.rules().is_empty() && page.app.state.lock().purges.is_empty());
        assert_eq!(page.app.pending.load(SeqCst), 0);
        for bad in ["", "example", "@example.org", "a b@example.org", "a@Example.org", "news.example.org"] {
            let result = page.app.clean(&[bad.into()], "", 0, false);
            assert_eq!(result.is_err(), bad != "example", "{bad}");
        }
    }

    #[tokio::test]
    async fn failed_cleanup_brings_the_mail_back() {
        let mut page = Page::new();
        let account = Account { key: "o".into(), email: "o@example.org".into(), ..Default::default() };
        page.app.db.put("accounts", "o", &account).unwrap();
        let mail = Mail {
            owner: "o".into(),
            id: "1".into(),
            address: "x@shop.example".into(),
            ..Default::default()
        };
        page.app.db.save(&mail).unwrap();
        page.app.clean(&["shop.example".into()], "", 0, false).unwrap();
        page.until(|m| m["rows"].as_array().is_some_and(Vec::is_empty)).await;
        page.until(|m| m["text"].as_str().is_some_and(|t| t.starts_with("Moved 0 messages to trash • o@")))
            .await;
        page.until(|m| m["rows"].as_array().is_some_and(|r| r.len() == 1)).await;
        assert_eq!(page.app.domains("", 0).unwrap()["complete"], false);
    }

    #[tokio::test]
    async fn exact_rules_become_domain_rules_only_on_request() {
        let page = Page::new();
        let db = &page.app.db;
        let old = |address: &str, count| Rule { count, ..Rule::new(address, "*") };
        for rule in [old("a@shop.example", 2), old("b@news.shop.example", 3), old("c@gmail.com", 1)] {
            db.put("rules", &rule.key(), &rule).unwrap();
        }
        page.app.widen_rules(&["*|a@shop.example".into(), "*|b@news.shop.example".into()]).unwrap();
        assert_eq!(db.rules(), [old("c@gmail.com", 1), old("shop.example", 5)]);
        // A new age limit replaces the old one and keeps the count.
        page.app.clean(&["shop.example".into()], "", 90, true).unwrap();
        assert_eq!(db.rules()[1], Rule { days: 90, ..old("shop.example", 5) });
    }

    #[tokio::test]
    async fn mark_all_as_read() {
        let mut page = Page::new();
        page.sample().await;
        page.send(json!({"cmd": "readAll"})).await;
        let rows = page.until(|m| m["type"] == "rows" && m["marking"] == false && unread(m) == 0).await;
        assert_eq!(rows["rows"].as_array().unwrap().len(), 6);
        assert!(page.app.db.latest(9).unwrap().iter().all(|m| m.seen));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_changes_are_rolled_back() {
        let mut page = Page::new();
        let db = &page.app.db;
        // An Outlook account without a sign-in: every server call fails.
        let account = Account { key: "o".into(), email: "o@example.org".into(), ..Default::default() };
        db.put("accounts", "o", &account).unwrap();
        let mail = Mail { owner: "o".into(), id: "1".into(), time: 1, ..Default::default() };
        db.save(&mail).unwrap();
        db.cache_body(&mail, &Preview { text: "cached".into(), ..Default::default() }).unwrap();
        page.app.load_rows();
        page.send(json!({"cmd": "select", "owner": "o", "id": "1"})).await;
        page.until(|m| m["document"].is_u64()).await;
        page.until(|m| m["text"].as_str().is_some_and(|t| t.starts_with("Couldn’t confirm read"))).await;
        page.until(|m| unread(m) == 1).await;
        page.send(json!({"cmd": "trash", "owner": "o", "id": "1"})).await;
        page.until(|m| m["rows"].as_array().is_some_and(Vec::is_empty)).await;
        page.until(|m| m["text"].as_str().is_some_and(|t| t.starts_with("Couldn’t confirm the move"))).await;
        page.until(|m| m["rows"].as_array().is_some_and(|r| r.len() == 1)).await;
    }

    #[tokio::test]
    async fn message_that_never_opened_stays_unread() {
        let mut page = Page::new();
        let account = Account { key: "o".into(), ..Default::default() };
        page.app.db.put("accounts", "o", &account).unwrap();
        page.app.db.save(&Mail { owner: "o".into(), id: "1".into(), ..Default::default() }).unwrap();
        page.app.load_rows();
        page.send(json!({"cmd": "select", "owner": "o", "id": "1"})).await;
        page.until(|m| m["type"] == "rows" && unread(m) == 0).await;
        page.until(|m| m["type"] == "reader" && m["error"].is_string()).await;
        assert!(!page.app.state.lock().rows[0].seen && page.app.state.lock().reading.is_empty());
    }

    #[tokio::test]
    async fn questions_wait_for_an_answer() {
        let mut page = Page::new();
        page.app.open_link("http://example.org".into());
        let ask = page.until(|m| m["type"] == "ask").await;
        assert_eq!(ask["title"], "Link not opened");
        let app = page.app.clone();
        let task = tokio::spawn(async move { app.ask("A?", "b", "Yes").await });
        let ask = page.until(|m| m["title"] == "A?").await;
        page.send(json!({"cmd": "answer", "ask": ask["ask"], "ok": true})).await;
        assert!(task.await.unwrap());
    }
}
