//! What the app does with a mail account, whichever way it is connected.

use crate::{
    error::{Error, Result},
    imap::{self, ImapMailbox},
    mail::{Account, FileRef, Mail, Preview, Rule},
    oauth, platform,
    store::Store,
    web::WebMailbox,
};
use std::{future::Future, time::Duration};

pub struct SyncHooks<'a> {
    /// Called after cached mail changed.
    pub changed: &'a (dyn Fn() + Sync),
    /// Whether to page through all older mail, for cleanup rules.
    pub scan: &'a (dyn Fn() -> bool + Sync),
}

/// The part of a mailbox that cleanup needs.
pub trait Remote: Send {
    fn check(&mut self, id: &str) -> impl Future<Output = Result<Option<Mail>>> + Send;
    fn trash(&mut self, id: &str) -> impl Future<Output = Result<()>> + Send;
    /// The same for a group of cached messages, in as few requests as the server allows.
    fn check_all(&mut self, mails: &[Mail]) -> impl Future<Output = Result<Vec<Option<Mail>>>> + Send {
        async move {
            let mut live = Vec::new();
            for m in mails {
                live.push(self.check(&m.id).await?);
            }
            Ok(live)
        }
    }
    fn trash_all(&mut self, ids: &[String]) -> impl Future<Output = Result<()>> + Send {
        async move {
            for id in ids {
                self.trash(id).await?;
            }
            Ok(())
        }
    }
}

impl Remote for &WebMailbox {
    async fn check(&mut self, id: &str) -> Result<Option<Mail>> {
        WebMailbox::check(self, id).await
    }
    async fn trash(&mut self, id: &str) -> Result<()> {
        WebMailbox::trash(self, id).await
    }
    async fn check_all(&mut self, mails: &[Mail]) -> Result<Vec<Option<Mail>>> {
        WebMailbox::check_all(self, mails).await
    }
    async fn trash_all(&mut self, ids: &[String]) -> Result<()> {
        WebMailbox::trash_all(self, ids).await
    }
}

pub enum Mailbox {
    Web(WebMailbox),
    Imap(ImapMailbox),
}

macro_rules! forward {
    ($self:ident, $m:ident => $call:expr) => {
        match $self {
            Mailbox::Web($m) => $call,
            Mailbox::Imap($m) => $call,
        }
    };
}

impl Remote for Mailbox {
    async fn check(&mut self, id: &str) -> Result<Option<Mail>> {
        forward!(self, m => m.check(id).await)
    }
    async fn trash(&mut self, id: &str) -> Result<()> {
        forward!(self, m => m.trash(id).await)
    }
    async fn check_all(&mut self, mails: &[Mail]) -> Result<Vec<Option<Mail>>> {
        forward!(self, m => m.check_all(mails).await)
    }
    async fn trash_all(&mut self, ids: &[String]) -> Result<()> {
        forward!(self, m => m.trash_all(ids).await)
    }
}

impl Mailbox {
    pub async fn open(account: &Account, db: &Store) -> Result<Self> {
        if account.imap {
            return Ok(Self::Imap(imap::rent(account).await?));
        }
        let token = oauth::token(account, db).await?;
        Ok(Self::Web(WebMailbox::new(account.clone(), token)))
    }

    /// Call after the last successful operation to keep an IMAP connection for reuse.
    /// Dropping a mailbox instead closes its connection.
    pub fn release(self) {
        if let Self::Imap(m) = self {
            imap::give_back(m);
        }
    }

    pub async fn body(&mut self, id: &str, bundled: bool) -> Result<Preview> {
        match self {
            Self::Web(m) => m.body(id, bundled).await,
            Self::Imap(m) => m.body(id).await,
        }
    }
    pub async fn download(&mut self, id: &str, file: &FileRef) -> Result<Vec<u8>> {
        forward!(self, m => m.download(id, file).await)
    }
    pub async fn mark_read(&mut self, id: &str) -> Result<()> {
        forward!(self, m => m.mark_read(id).await)
    }
}

/// Messages per request to the server during cleanup.
const GROUP: usize = 100;

/// Moves mail from blocked domains to trash, after checking each message on the server.
/// The rules in `once` are not stored and apply to this run only. Reports every moved group.
pub async fn cleanup(
    db: &Store,
    account: &Account,
    once: &[Rule],
    remote: &mut impl Remote,
    moved: &(dyn Fn(usize) + Sync),
) -> Result<()> {
    let rules = db.rules();
    let lasting = rules.iter().map(|r| (r, true)).chain(once.iter().map(|r| (r, false)));
    for (rule, lasting) in lasting.filter(|(r, _)| r.applies(account)) {
        let live = || db.get::<Rule>("rules", &rule.key()).filter(|r| r.days == rule.days);
        let active = || !lasting || live().is_some();
        for group in db.candidates(account, rule)?.chunks(GROUP) {
            if !active() {
                break;
            }
            let found = remote.check_all(group).await?;
            let mut matches = Vec::new();
            db.atomic(|| {
                for (cached, live) in group.iter().zip(found) {
                    match live {
                        None => db.remove(&account.key, &cached.id)?,
                        Some(m) if !rule.matches(account, &m) => db.save(&m)?,
                        Some(m) => matches.push(m.id),
                    }
                }
                Ok(())
            })?;
            // The rule may have been removed during the check.
            if matches.is_empty() || !active() {
                continue;
            }
            remote.trash_all(&matches).await?;
            db.atomic(|| {
                for id in &matches {
                    db.remove(&account.key, id)?;
                }
                if let Some(live) = live().filter(|_| lasting) {
                    db.put("rules", &live.key(), &Rule { count: live.count + matches.len() as u64, ..live })?;
                }
                Ok(())
            })?;
            moved(matches.len());
        }
    }
    Ok(())
}

/// What one check of an account should do.
pub struct Job<'a> {
    /// Load another page of older mail.
    pub more: bool,
    /// Whether to page through all older mail even without rules.
    pub all: &'a (dyn Fn() -> bool + Sync),
    /// Rules for this run only.
    pub once: &'a [Rule],
    pub changed: &'a (dyn Fn() + Sync),
    pub moved: &'a (dyn Fn(usize) + Sync),
    /// Gets the mail that just arrived.
    pub arrived: &'a (dyn Fn(Vec<Mail>) + Sync),
}

/// Checks one account: new mail and flags, then cleanup. Then reports mail that
/// just arrived to `job.arrived` and the companion.
pub async fn sync(db: &Store, account: &Account, job: &Job<'_>) -> Result<()> {
    let started = chrono::Utc::now().timestamp_millis();
    let mut mailbox = Mailbox::open(account, db).await?;
    let scan = || (job.all)() || job.once.iter().any(|r| r.applies(account)) || db.has_rules(account);
    let hooks = SyncHooks { changed: job.changed, scan: &scan };
    match &mut mailbox {
        Mailbox::Web(m) => m.sync(db, job.more, &hooks).await?,
        Mailbox::Imap(m) => m.sync(db, job.more, &hooks).await?,
    }
    cleanup(db, account, job.once, &mut mailbox, job.moved).await?;
    let warning = match &mailbox {
        Mailbox::Imap(m) => m.warning(),
        Mailbox::Web(_) => None,
    };
    mailbox.release();
    let arrivals = finish(db, account, started)?;
    if !arrivals.is_empty() {
        (job.arrived)(arrivals);
        if db.flag("awesomo") {
            signal().await;
        }
    }
    warning.map_or(Ok(()), |text| Err(Error::new(text)))
}

/// The new unread inbox mail this check found.
/// The first successful check of an account only sets the baseline.
fn finish(db: &Store, account: &Account, started: i64) -> Result<Vec<Mail>> {
    let since = db.get::<i64>(&account.key, "alertSince").unwrap_or(0);
    db.atomic(|| {
        let arrivals =
            if account.demo || since == 0 { Vec::new() } else { db.arrivals(&account.key, since)? };
        db.clear_arrivals(&account.key)?;
        db.put(&account.key, "alertSince", &started)?;
        Ok(arrivals)
    })
}

/// The whole message AWESOM-O gets: no account, sender or subject.
fn signal_payload() -> Vec<u8> {
    // .NET ticks: 100 ns units since year 1.
    let ticks = chrono::Utc::now().timestamp_micros() * 10 + 621_355_968_000_000_000;
    serde_json::json!({"Source": "Mail", "Kind": "Signal", "Activity": "Mail", "Stamp": ticks})
        .to_string()
        .into()
}

/// Best effort: nothing is queued while the companion is closed.
async fn signal() {
    if let Some(pipe) = platform::companion_pipe() {
        let payload = signal_payload();
        let write = platform::write_pipe(&pipe, &payload);
        let _ = tokio::time::timeout(Duration::from_millis(500), write).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{account, message};
    use std::collections::{BTreeSet, HashMap};

    const FROM: &str = "offers@example.org";

    #[derive(Default)]
    struct Fake<'a> {
        live: HashMap<String, Mail>,
        moved: BTreeSet<String>,
        on_check: Option<&'a (dyn Fn() + Sync)>,
        fail: bool,
    }
    impl Remote for Fake<'_> {
        async fn check(&mut self, id: &str) -> Result<Option<Mail>> {
            if let Some(f) = self.on_check {
                f();
            }
            Ok(self.live.get(id).cloned())
        }
        async fn trash(&mut self, id: &str) -> Result<()> {
            if self.fail {
                return Err(Error::Offline);
            }
            self.moved.insert(id.into());
            Ok(())
        }
    }

    #[tokio::test]
    async fn cleanup_moves_only_verified_matches() {
        let db = Store::memory();
        let a = account("a");
        let rule = Rule::new(FROM, "*");
        db.put("accounts", "a", &a).unwrap();
        db.put("rules", &rule.key(), &rule).unwrap();
        let mut api = Fake::default();
        let add = |api: &mut Fake, id: &str, raw: &str| {
            db.save(&message(id, raw)).unwrap();
            api.live.insert(id.into(), message(id, raw));
        };
        for id in ["1", "2", "4", "5"] {
            add(&mut api, id, FROM);
        }
        add(&mut api, "3", "other@example.org");
        db.save(&Mail { owner: "b".into(), ..message("6", FROM) }).unwrap();
        api.live.remove("5");
        api.live.insert("4".into(), message("4", "changed@example.org"));

        cleanup(&db, &a, &[], &mut api, &|_| {}).await.unwrap();
        assert_eq!(api.moved, ["1", "2"].map(String::from).into());
        let left: Vec<_> = db.latest(10).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(left, ["6", "4", "3"]);
        assert_eq!(db.rules()[0].count, 2);

        add(&mut api, "7", FROM);
        api.fail = true;
        assert!(cleanup(&db, &a, &[], &mut api, &|_| {}).await.is_err());
        let kept = db.candidates(&a, &rule).unwrap();
        assert!(kept.len() == 1 && kept[0].id == "7", "kept for retry");
        api.fail = false;
        cleanup(&db, &a, &[], &mut api, &|_| {}).await.unwrap();
        assert!(api.moved.contains("7"));

        add(&mut api, "8", FROM);
        let remove = || db.drop_key("rules", &rule.key()).unwrap();
        api.on_check = Some(&remove);
        cleanup(&db, &a, &[], &mut api, &|_| {}).await.unwrap();
        assert!(!api.moved.contains("8"), "rule removed during verification");
    }

    #[tokio::test]
    async fn one_time_cleanup_covers_the_domain_and_leaves_no_rule() {
        let db = Store::memory();
        let a = account("a");
        let mut api = Fake::default();
        let old = chrono::Utc::now().timestamp_millis() - 40 * 86_400_000;
        let senders = [FROM, "x@news.example.org", "x@example.com", "x@notexample.org"];
        for (i, from) in (1..=2 * GROUP + 4).zip(senders.iter().cycle()) {
            let recent = i % 8 == 1;
            let time = if recent { old + 39 * 86_400_000 } else { old };
            let m = Mail { id: i.to_string(), time, ..message("1", from) };
            db.save(&m).unwrap();
            api.live.insert(m.id.clone(), m);
        }
        let total = std::sync::atomic::AtomicUsize::new(0);
        let count = |n| {
            total.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
        };
        let aged = Rule { days: 30, ..Rule::new("example.org", "*") };
        cleanup(&db, &a, &[aged], &mut api, &count).await.unwrap();
        // Half of the mail is from the domain, and a quarter of that is recent.
        assert_eq!((api.moved.len(), total.load(std::sync::atomic::Ordering::SeqCst)), (76, 76));
        cleanup(&db, &a, &[Rule::new("example.org", "a")], &mut api, &count).await.unwrap();
        assert_eq!(api.moved.len(), GROUP + 2);
        let left = db.senders("a", None).unwrap();
        assert_eq!(
            left.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
            ["x@example.com", "x@notexample.org"]
        );
        assert!(db.rules().is_empty());
    }

    #[test]
    fn reports_only_new_unread_inbox_mail() {
        let db = Store::memory();
        let a = account("a");
        let seen = |id| Mail { seen: true, ..message(id, FROM) };
        db.save(&message("10", FROM)).unwrap();
        let finish = |started| -> Vec<String> {
            finish(&db, &a, started).unwrap().into_iter().map(|m| m.id).collect()
        };
        assert!(finish(20).is_empty(), "initial import is silent");
        db.save(&seen("10")).unwrap();
        db.save(&message("10", FROM)).unwrap();
        db.save(&message("1", FROM)).unwrap();
        db.save(&Mail { spam: true, ..message("30", FROM) }).unwrap();
        db.save(&seen("31")).unwrap();
        db.save(&message("32", FROM)).unwrap();
        db.remove("a", "32").unwrap();
        assert!(finish(40).is_empty(), "flag change, backfill, spam, read and cleaned");
        db.save(&message("41", FROM)).unwrap();
        db.save(&message("42", FROM)).unwrap();
        assert_eq!(finish(50), ["42", "41"]);
        assert!(finish(51).is_empty(), "reported once");
    }

    #[test]
    fn signal_carries_no_mail_data() {
        let value: serde_json::Value = serde_json::from_slice(&signal_payload()).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 4);
        assert!(value["Stamp"].as_i64().unwrap() > 639_000_000_000_000_000);
    }
}
