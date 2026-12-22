//! The local SQLite cache. Accounts, tokens, rules and previews are encrypted for the
//! signed-in Windows user. Headers are kept in plain text so they can be queried.

use crate::{
    error::Result,
    mail::{Account, Mail, Preview, Rule},
    platform::{protect, unprotect},
};
use parking_lot::ReentrantMutex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Row, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{cell::RefCell, collections::HashMap, path::Path};

pub struct Store {
    inner: ReentrantMutex<Inner>,
}

struct Inner {
    db: Connection,
    /// Actions confirmed while an account is syncing: message ID to "was trashed".
    /// A sync page may have been captured before the action completed, so shield that one
    /// sync only. The next sync must accept changes made by other clients.
    recent: RefCell<HashMap<String, HashMap<String, bool>>>,
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS data (owner TEXT,k TEXT,v BLOB,PRIMARY KEY(owner,k));
    CREATE TABLE IF NOT EXISTS mail (owner TEXT,id TEXT,t INTEGER,addr TEXT,v BLOB,seen INTEGER DEFAULT 0,PRIMARY KEY(owner,id));
    CREATE INDEX IF NOT EXISTS bytime ON mail(t DESC);
    CREATE INDEX IF NOT EXISTS bysender ON mail(owner,addr);
    CREATE TEMP TABLE arrivals(owner TEXT,id TEXT,PRIMARY KEY(owner,id));
    -- Only real inserts are candidates for a signal. A flag change is not a delivery.
    CREATE TEMP TRIGGER new_arrival AFTER INSERT ON main.mail WHEN NEW.seen=0
    BEGIN
        INSERT OR IGNORE INTO arrivals VALUES(NEW.owner,NEW.id);
    END;";

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    protect(&serde_json::to_vec(value)?)
}

fn decode<T: DeserializeOwned>(blob: &[u8]) -> Option<T> {
    serde_json::from_slice(&unprotect(blob).ok()?).ok()
}

impl Store {
    pub fn open(file: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(file, OpenFlags::default() | OpenFlags::SQLITE_OPEN_URI)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        Self::with(db)
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        Self::with(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn with(db: Connection) -> Result<Self> {
        db.execute_batch(SCHEMA)?;
        Ok(Self { inner: ReentrantMutex::new(Inner { db, recent: RefCell::default() }) })
    }

    pub fn run(&self, sql: &str, args: impl Params) -> Result<()> {
        self.inner.lock().db.prepare_cached(sql)?.execute(args)?;
        Ok(())
    }

    fn query<T>(
        &self,
        sql: &str,
        args: impl Params,
        read: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let inner = self.inner.lock();
        let mut statement = inner.db.prepare_cached(sql)?;
        let rows = statement.query_map(args, read)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Runs the changes in one transaction. Nested calls join the outer one.
    pub fn atomic<T>(&self, changes: impl FnOnce() -> Result<T>) -> Result<T> {
        let inner = self.inner.lock();
        if !inner.db.is_autocommit() {
            return changes();
        }
        let tx = inner.db.unchecked_transaction()?;
        let value = changes()?;
        tx.commit()?;
        Ok(value)
    }

    // Encrypted key-value records.

    pub fn put<T: Serialize + ?Sized>(&self, owner: &str, key: &str, value: &T) -> Result<()> {
        self.run("INSERT OR REPLACE INTO data VALUES(?,?,?)", params![owner, key, encode(value)?])
    }

    pub fn get<T: DeserializeOwned>(&self, owner: &str, key: &str) -> Option<T> {
        let blob: Vec<u8> = self
            .inner
            .lock()
            .db
            .query_row("SELECT v FROM data WHERE owner=? AND k=?", [owner, key], |r| r.get(0))
            .optional()
            .ok()??;
        decode(&blob)
    }

    pub fn all<T: DeserializeOwned>(&self, owner: &str) -> Vec<T> {
        self.query("SELECT v FROM data WHERE owner=? ORDER BY rowid", [owner], |r| r.get(0))
            .unwrap_or_default()
            .iter()
            .filter_map(|blob: &Vec<u8>| decode(blob))
            .collect()
    }

    pub fn drop_key(&self, owner: &str, key: &str) -> Result<()> {
        self.run("DELETE FROM data WHERE owner=? AND k=?", [owner, key])
    }

    /// A setting that is on until the user turns it off.
    pub fn flag(&self, key: &str) -> bool {
        self.get::<Option<bool>>("settings", key).flatten() != Some(false)
    }

    pub fn accounts(&self) -> Vec<Account> {
        self.all("accounts")
    }

    pub fn account(&self, key: &str) -> Option<Account> {
        self.get("accounts", key)
    }

    pub fn rules(&self) -> Vec<Rule> {
        self.all("rules")
    }

    /// Stores a sign-in token. A background refresh that finishes after the account was
    /// removed must not recreate its credentials, so that write requires the account.
    pub fn save_token<T: Serialize>(&self, owner: &str, value: &T, signing_in: bool) -> Result<()> {
        self.run(
            "INSERT OR REPLACE INTO data(owner,k,v) SELECT ?1,'oauth',?2
             WHERE ?3 OR EXISTS(SELECT 1 FROM data WHERE owner='accounts' AND k=?1)",
            params![owner, encode(value)?, signing_in],
        )
    }

    // Mail.

    pub fn begin_sync(&self, owner: &str) {
        self.inner.lock().recent.borrow_mut().insert(owner.into(), HashMap::new());
    }

    pub fn end_sync(&self, owner: &str) {
        self.inner.lock().recent.borrow_mut().remove(owner);
    }

    /// Records an action the server has confirmed: moved to trash, or marked as read.
    pub fn confirm(&self, owner: &str, id: &str, trash: bool) -> Result<()> {
        let inner = self.inner.lock();
        if trash {
            self.atomic(|| self.remove(owner, id))?;
        } else {
            self.run("UPDATE mail SET seen=1 WHERE owner=? AND id=?", [owner, id])?;
        }
        if let Some(actions) = inner.recent.borrow_mut().get_mut(owner) {
            *actions.entry(id.into()).or_default() |= trash;
        }
        Ok(())
    }

    fn recent(&self, owner: &str, id: &str) -> Option<bool> {
        self.inner.lock().recent.borrow().get(owner)?.get(id).copied()
    }

    pub fn sync_seen(&self, owner: &str, id: &str, seen: bool) -> Result<()> {
        let _guard = self.inner.lock();
        if self.recent(owner, id).is_some() {
            return Ok(());
        }
        self.run("UPDATE mail SET seen=? WHERE owner=? AND id=?", params![seen, owner, id])
    }

    pub fn save(&self, m: &Mail) -> Result<()> {
        let _guard = self.inner.lock();
        let recent = self.recent(&m.owner, &m.id);
        if recent == Some(true) {
            return Ok(());
        }
        self.run(
            "INSERT INTO mail(owner,id,t,addr,v,seen) VALUES(?,?,?,?,?,?)
             ON CONFLICT(owner,id) DO UPDATE SET t=excluded.t,addr=excluded.addr,v=excluded.v,seen=excluded.seen",
            params![m.owner, m.id, m.time, m.address, serde_json::to_vec(m)?, m.seen || recent.is_some()],
        )
    }

    pub fn remove(&self, owner: &str, id: &str) -> Result<()> {
        self.run("DELETE FROM mail WHERE owner=? AND id=?", [owner, id])?;
        self.run("DELETE FROM data WHERE owner=?1 AND k IN ('body/'||?2,'preview/'||?2)", [owner, id])
    }

    pub fn latest(&self, limit: usize) -> Result<Vec<Mail>> {
        let rows =
            self.query("SELECT v,seen FROM mail ORDER BY t DESC,id,owner LIMIT ?", [limit as i64], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get(1)?))
            })?;
        Ok(rows
            .into_iter()
            .filter_map(|(v, seen)| Some(Mail { seen, ..serde_json::from_slice(&v).ok()? }))
            .collect())
    }

    /// The latest mail whose sender or subject contains every word of `text`.
    /// SQLite ignores case only for ASCII letters, so the comparison happens here.
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<Mail>> {
        let text = text.to_lowercase();
        let words: Vec<_> = text.split_whitespace().collect();
        if words.is_empty() {
            return self.latest(limit);
        }
        let inner = self.inner.lock();
        let mut statement = inner.db.prepare_cached("SELECT v,seen FROM mail ORDER BY t DESC,id,owner")?;
        let mut rows = statement.query([])?;
        let mut found = Vec::new();
        while found.len() < limit
            && let Some(row) = rows.next()?
        {
            let Ok(mail) = serde_json::from_slice::<Mail>(row.get_ref(0)?.as_blob().unwrap_or_default())
            else {
                continue;
            };
            let fields = format!("{}\n{}\n{}", mail.name, mail.address, mail.subject).to_lowercase();
            if words.iter().all(|word| fields.contains(word)) {
                found.push(Mail { seen: row.get(1)?, ..mail });
            }
        }
        Ok(found)
    }

    /// IDs and read flags of one account's cached mail whose ID starts with `prefix`.
    pub fn known(&self, owner: &str, prefix: &str) -> Result<Vec<(String, bool)>> {
        self.query(
            "SELECT id,seen FROM mail WHERE owner=?1 AND substr(id,1,length(?2))=?2",
            [owner, prefix],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn clear_folder(&self, owner: &str, spam: bool) -> Result<()> {
        self.run(
            "DELETE FROM mail WHERE owner=? AND json_extract(CAST(v AS TEXT),'$.Spam')=?",
            params![owner, spam],
        )
    }

    /// Never stores a body for mail or accounts that were removed meanwhile.
    pub fn cache_body(&self, m: &Mail, preview: &Preview) -> Result<()> {
        self.run(
            "INSERT OR REPLACE INTO data(owner,k,v) SELECT ?1,'preview/'||?2,?3
             WHERE EXISTS(SELECT 1 FROM mail WHERE owner=?1 AND id=?2)
             AND EXISTS(SELECT 1 FROM data WHERE owner='accounts' AND k=?1)",
            params![m.owner, m.id, encode(preview)?],
        )
    }

    pub fn needs_preview(&self, m: &Mail) -> bool {
        self.query(
            "SELECT 1 FROM mail WHERE owner=?1 AND id=?2 AND seen=0
             AND NOT EXISTS(SELECT 1 FROM data WHERE owner=?1 AND k='preview/'||?2)",
            [&m.owner, &m.id],
            |_| Ok(()),
        )
        .is_ok_and(|rows| !rows.is_empty())
    }

    pub fn has_rules(&self, a: &Account) -> bool {
        self.query(
            "SELECT 1 FROM data WHERE owner='rules'
             AND (substr(k,1,length(?1))=?1 OR (?2 AND substr(k,1,2)='*|')) LIMIT 1",
            params![format!("{}|", a.key), !a.demo],
            |_| Ok(()),
        )
        .is_ok_and(|rows| !rows.is_empty())
    }

    /// Cached mail that a rule matches, newest first.
    pub fn candidates(&self, a: &Account, rule: &Rule) -> Result<Vec<Mail>> {
        let mut found = Vec::new();
        for (address, ..) in self.senders(&a.key, None)?.iter().filter(|s| rule.covers(&s.0)) {
            let rows =
                self.query("SELECT v,seen FROM mail WHERE owner=? AND addr=?", [&a.key, address], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get(1)?))
                })?;
            found.extend(
                rows.into_iter()
                    .filter_map(|(v, seen)| Some(Mail { seen, ..serde_json::from_slice(&v).ok()? }))
                    .filter(|m| rule.matches(a, m)),
            );
        }
        found.sort_by(|a, b| (b.time, &a.id).cmp(&(a.time, &b.id)));
        Ok(found)
    }

    /// Every sender in one account's cached mail with its messages and unread messages,
    /// counting only dated mail up to `cutoff` if there is one.
    pub fn senders(&self, owner: &str, cutoff: Option<i64>) -> Result<Vec<(String, u64, u64)>> {
        self.query(
            "SELECT addr,count(*),sum(seen=0) FROM mail
             WHERE owner=?1 AND (?2 IS NULL OR t<=?2 AND t>?3) GROUP BY addr",
            params![owner, cutoff, crate::mail::UNKNOWN_TIME],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)),
        )
    }

    /// New unread inbox mail since the last check, dated `since` or later, newest first.
    pub fn arrivals(&self, owner: &str, since: i64) -> Result<Vec<Mail>> {
        let rows = self.query(
            "SELECT m.v FROM arrivals a JOIN mail m ON m.owner=a.owner AND m.id=a.id
             WHERE a.owner=? AND m.t>=? AND m.seen=0
             AND json_extract(CAST(m.v AS TEXT),'$.Spam')=0 ORDER BY m.t DESC",
            params![owner, since],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        Ok(rows.iter().filter_map(|v| serde_json::from_slice(v).ok()).collect())
    }

    pub fn clear_arrivals(&self, owner: &str) -> Result<()> {
        self.run("DELETE FROM arrivals WHERE owner=?", [owner])
    }

    fn erase(&self, key: &str) -> Result<()> {
        self.drop_key("accounts", key)?;
        self.run("DELETE FROM data WHERE owner=?", [key])?;
        self.run("DELETE FROM mail WHERE owner=?", [key])
    }

    pub fn disconnect(&self, key: &str) -> Result<()> {
        self.atomic(|| {
            self.erase(key)?;
            for rule in self.rules().iter().filter(|r| r.scope == key) {
                self.drop_key("rules", &rule.key())?;
            }
            Ok(())
        })
    }

    /// Adds an account. A replaced connection hands over its rules but not its key, so late
    /// operations of the old session cannot attach credentials or bodies to the new one.
    pub fn connect(&self, account: &Account, previous: Option<&Account>) -> Result<()> {
        self.atomic(|| {
            if let Some(old) = previous {
                for rule in self.rules().into_iter().filter(|r| r.scope == old.key) {
                    let moved = Rule { scope: account.key.clone(), ..rule.clone() };
                    self.drop_key("rules", &rule.key())?;
                    self.put("rules", &moved.key(), &moved)?;
                }
                self.erase(&old.key)?;
            }
            self.put("accounts", &account.key, account)?;
            for demo in self.accounts().iter().filter(|a| a.demo) {
                self.disconnect(&demo.key)?;
            }
            Ok(())
        })
    }

    /// Copies accounts, rules, settings and cached mail from the original app, once.
    /// The old database is only ever read. Returns whether accounts were imported.
    pub fn import(&self, legacy: &Path) -> Result<bool> {
        let done = || self.put("settings", "imported", &true);
        if self.get("settings", "imported") == Some(true) {
            return Ok(false);
        }
        if !self.accounts().is_empty() || !legacy.exists() {
            done()?;
            return Ok(false);
        }
        let mut url = url::Url::from_file_path(legacy)
            .map_err(|()| crate::error::Error::new("The old mailbox path is not valid."))?;
        url.set_query(Some("mode=ro"));
        let inner = self.inner.lock();
        inner.db.busy_timeout(std::time::Duration::from_secs(5))?;
        self.run("ATTACH ? AS old", [url.as_str()])?;
        let copied = self.atomic(|| {
            inner.db.execute_batch(
                "INSERT OR IGNORE INTO data(owner,k,v) SELECT owner,k,v FROM old.data;
                 INSERT OR IGNORE INTO main.mail(owner,id,t,addr,v,seen)
                 SELECT owner,id,t,addr,v,seen FROM old.mail;
                 DELETE FROM arrivals;",
            )?;
            for demo in self.accounts().iter().filter(|a| a.demo) {
                self.disconnect(&demo.key)?;
            }
            done()
        });
        inner.db.execute_batch("DETACH old")?;
        copied?;
        Ok(!self.accounts().is_empty())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::mail::sender;

    pub fn message(id: &str, raw: &str) -> Mail {
        Mail {
            owner: "a".into(),
            id: id.into(),
            address: sender(raw).1,
            subject: "Test".into(),
            time: id.parse().unwrap(),
            spam: id == "2",
            ..Default::default()
        }
    }

    pub fn account(key: &str) -> Account {
        Account { key: key.into(), email: "me@example.com".into(), ..Default::default() }
    }

    fn preview(text: &str) -> Preview {
        Preview { text: text.into(), ..Default::default() }
    }

    const FROM: &str = "offers@example.org";

    #[test]
    fn late_token_refresh_cannot_revive_a_removed_account() {
        let db = Store::memory();
        db.save_token("test", &"start", true).unwrap();
        assert_eq!(db.get::<String>("test", "oauth").unwrap(), "start");
        db.put("accounts", "test", &account("test")).unwrap();
        db.save_token("test", &"refresh", false).unwrap();
        assert_eq!(db.get::<String>("test", "oauth").unwrap(), "refresh");
        db.disconnect("test").unwrap();
        db.save_token("test", &"late", false).unwrap();
        assert!(db.get::<String>("test", "oauth").is_none());
    }

    #[test]
    fn previews_only_for_live_unread_mail() {
        let db = Store::memory();
        db.put("accounts", "a", &account("a")).unwrap();
        let (one, two) = (message("1", FROM), message("2", FROM));
        db.save(&one).unwrap();
        db.save(&two).unwrap();
        assert!(db.needs_preview(&one));
        db.confirm("a", "2", false).unwrap();
        assert!(!db.needs_preview(&two));
        db.cache_body(&one, &preview("abc")).unwrap();
        assert!(!db.needs_preview(&one));
        assert_eq!(db.get::<Preview>("a", "preview/1").unwrap().text, "abc");
        db.cache_body(&message("9", FROM), &preview("d")).unwrap();
        assert!(db.get::<Preview>("a", "preview/9").is_none());
        db.remove("a", "1").unwrap();
        assert!(db.get::<Preview>("a", "preview/1").is_none());
    }

    #[test]
    fn search_matches_every_word_in_sender_or_subject() {
        let db = Store::memory();
        let add = |id: &str, name: &str, subject: &str| {
            let (name, subject) = (name.into(), subject.into());
            db.save(&Mail { name, subject, ..message(id, FROM) }).unwrap();
        };
        add("1", "Zoë Example", "ÉTÉ plans");
        add("2", "Shop", "Summer plans");
        add("3", "Shop", "100% off");
        db.confirm("a", "2", false).unwrap();
        let ids = |text, limit| -> Vec<String> {
            db.search(text, limit).unwrap().into_iter().map(|m| m.id).collect()
        };
        assert_eq!(ids("PLANS", 9), ["2", "1"]);
        assert_eq!(ids("plans", 1), ["2"]);
        assert_eq!(ids(" zoë  été ", 9), ["1"]);
        assert_eq!(ids("%", 9), ["3"], "no wildcards");
        assert_eq!(ids(FROM, 9), ["3", "2", "1"]);
        assert!(ids("shop zoë", 9).is_empty());
        assert_eq!(ids(" ", 9).len(), 3);
        assert!(db.search("summer", 9).unwrap()[0].seen);
    }

    #[test]
    fn rule_lookup_and_disconnect_stay_isolated() {
        let db = Store::memory();
        let (a, b) = (account("a"), account("b"));
        let rule = Rule::new(FROM, "*");
        db.put("accounts", "a", &a).unwrap();
        db.put("rules", &rule.key(), &rule).unwrap();
        assert!(db.has_rules(&a) && db.has_rules(&b));
        assert!(!db.has_rules(&Account { demo: true, ..account("demo") }));
        db.save(&message("1", FROM)).unwrap();
        db.save(&Mail { owner: "b".into(), ..message("6", FROM) }).unwrap();
        db.disconnect("a").unwrap();
        let left = db.latest(20).unwrap();
        assert!(left.len() == 1 && left[0].owner == "b");
    }

    #[test]
    fn overlapping_sync_cannot_undo_confirmed_actions() {
        let db = Store::memory();
        let row = message("3", FROM);
        let seen = || db.latest(10).unwrap()[0].seen;
        db.save(&row).unwrap();
        db.begin_sync("a");
        db.confirm("a", "3", false).unwrap();
        db.save(&row).unwrap();
        db.sync_seen("a", "3", false).unwrap();
        assert!(seen());
        db.end_sync("a");
        db.sync_seen("a", "3", false).unwrap();
        assert!(!seen());
        db.begin_sync("a");
        db.confirm("a", "3", true).unwrap();
        db.confirm("a", "3", false).unwrap();
        db.save(&row).unwrap();
        db.save(&Mail { owner: "b".into(), ..row }).unwrap();
        let left = db.latest(10).unwrap();
        assert!(left.len() == 1 && left[0].owner == "b");
    }

    #[test]
    fn replaced_connection_keeps_rules_under_a_new_key() {
        let db = Store::memory();
        let (old, new) = (account("old"), account("new"));
        db.put("accounts", "demo", &Account { demo: true, ..account("demo") }).unwrap();
        db.connect(&old, None).unwrap();
        assert_eq!(db.accounts(), std::slice::from_ref(&old));
        let rule = Rule { count: 4, ..Rule::new(FROM, "old") };
        db.put("rules", &rule.key(), &rule).unwrap();
        db.save(&Mail { owner: "old".into(), ..message("1", FROM) }).unwrap();
        db.connect(&new, Some(&old)).unwrap();
        assert_eq!(db.accounts(), [new]);
        assert_eq!(db.rules(), [Rule { scope: "new".into(), ..rule }]);
        assert!(db.latest(10).unwrap().is_empty());
    }

    #[test]
    fn failed_transaction_rolls_back() {
        let db = Store::memory();
        let result: Result<()> = db.atomic(|| {
            db.save(&message("1", FROM))?;
            Err(crate::error::Error::Timeout)
        });
        assert!(result.is_err() && db.latest(1).unwrap().is_empty());
    }

    #[test]
    fn imports_the_original_cache_once_without_changing_it() {
        let dir = std::env::temp_dir().join(format!("swiftbox-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail #1.db");
        let old = Connection::open(&file).unwrap();
        old.pragma_update(None, "journal_mode", "WAL").unwrap();
        old.execute_batch(&SCHEMA[..SCHEMA.find("CREATE TEMP").unwrap()]).unwrap();
        // The exact shape System.Text.Json wrote.
        let account = br#"{"Key":"k","Email":"me@example.com","Google":true,"Client":"","Secret":"s","Demo":false,"PersonalOnly":false,"Imap":true}"#;
        let rule = br#"{"Key":"*|offers@example.org","Address":"offers@example.org","Scope":"*","Count":3}"#;
        for (owner, key, json) in [("accounts", "k", &account[..]), ("rules", "*|offers@example.org", rule)] {
            old.execute("INSERT INTO data VALUES(?,?,?)", params![owner, key, protect(json).unwrap()])
                .unwrap();
        }
        let mail = br#"{"Date":"Undated","Label":"Shop","Title":"Hi","AccountName":"","Owner":"k","Id":"I:49:1:9","Name":"Shop","Address":"offers@example.org","Subject":"Hi","Time":5,"Spam":true}"#;
        old.execute("INSERT INTO mail VALUES('k','I:49:1:9',5,'offers@example.org',?,1)", [&mail[..]])
            .unwrap();

        let db = Store::memory();
        assert!(db.import(&file).unwrap());
        let a = &db.accounts()[0];
        assert!(a.imap && a.google && a.secret == "s");
        assert_eq!(db.rules()[0].count, 3);
        let m = &db.latest(5).unwrap()[0];
        assert!(m.seen && m.spam && m.subject == "Hi" && m.time == 5);
        db.disconnect("k").unwrap();
        assert!(!db.import(&file).unwrap() && db.accounts().is_empty());
        let count: i64 = old.query_row("SELECT count(*) FROM data", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
        drop(old);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
