//! Gmail and Purelymail over IMAP: a small client for exactly the commands the app needs.

use crate::{
    error::{Error, Result},
    mail::{Account, FileRef, Mail, Preview, charset, decode_base64, decode_words, sender},
    remote::SyncHooks,
    store::Store,
    unsubscribe,
};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(45);
const MAX_LITERAL: usize = 200 << 20;
const HEADERS: &str = "(UID FLAGS INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)])";

pub fn host(gmail: bool) -> &'static str {
    if gmail { "imap.gmail.com" } else { "imap.purelymail.com" }
}

// Response syntax.

#[derive(Debug, Clone, PartialEq)]
enum Item {
    Nil,
    Atom(String),
    Text(Vec<u8>),
    List(Vec<Item>),
}

impl Item {
    fn list(&self) -> &[Item] {
        if let Self::List(items) = self { items } else { &[] }
    }
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Atom(s) => Some(s.as_bytes()),
            Self::Text(b) => Some(b),
            _ => None,
        }
    }
    fn text(&self) -> String {
        self.bytes().map(lossy).unwrap_or_default()
    }
    fn number(&self) -> Option<u32> {
        self.text().parse().ok()
    }
}

/// Headers should be ASCII or UTF-8. Older mail uses a Windows code page without saying so.
fn lossy(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.into(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(bytes).0.into(),
    }
}

/// Parses a whole response line, with literals still inline as `{size}\r\ndata`.
fn parse(input: &[u8]) -> Option<Vec<Item>> {
    let mut at = 0;
    let items = parse_items(input, &mut at, 0)?;
    (at == input.len()).then_some(items)
}

fn parse_items(b: &[u8], at: &mut usize, depth: usize) -> Option<Vec<Item>> {
    let mut items = Vec::new();
    while let Some(&c) = b.get(*at) {
        match c {
            b' ' => *at += 1,
            b')' if depth > 0 => return Some(items),
            b'(' if depth < 100 => {
                *at += 1;
                items.push(Item::List(parse_items(b, at, depth + 1)?));
                if b.get(*at) != Some(&b')') {
                    return None;
                }
                *at += 1;
            }
            b'"' => {
                *at += 1;
                let mut text = Vec::new();
                loop {
                    match *b.get(*at)? {
                        b'"' => break,
                        b'\\' => {
                            *at += 1;
                            text.push(*b.get(*at)?);
                        }
                        c => text.push(c),
                    }
                    *at += 1;
                }
                *at += 1;
                items.push(Item::Text(text));
            }
            b'{' => {
                let end = *at + b[*at..].iter().position(|&c| c == b'\n')? + 1;
                let size = literal_size(&b[*at..end])?;
                items.push(Item::Text(b.get(end..end.checked_add(size)?)?.into()));
                *at = end + size;
            }
            _ => {
                let start = *at;
                let mut brackets = 0;
                while let Some(&c) = b.get(*at) {
                    match c {
                        b'[' => brackets += 1,
                        b']' => brackets -= 1,
                        b' ' | b'(' | b')' if brackets <= 0 => break,
                        _ => {}
                    }
                    *at += 1;
                }
                if *at == start {
                    return None;
                }
                let atom = lossy(&b[start..*at]);
                items.push(if atom.eq_ignore_ascii_case("NIL") { Item::Nil } else { Item::Atom(atom) });
            }
        }
    }
    (depth == 0).then_some(items)
}

/// The size when a line ends in `{size}`, meaning that many raw bytes follow it.
fn literal_size(line: &[u8]) -> Option<usize> {
    let line = std::str::from_utf8(line.trim_ascii_end()).ok().or_else(|| {
        let tail = &line.trim_ascii_end()[line.trim_ascii_end().iter().rposition(|&c| c == b'{')?..];
        std::str::from_utf8(tail).ok()
    })?;
    let digits = line.strip_suffix('}')?.rsplit_once('{')?.1.trim_end_matches('+');
    digits.parse().ok()
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

// Connection.

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

struct Connection {
    stream: BufReader<Box<dyn Stream>>,
    tag: u32,
}

impl Connection {
    /// Reads one response including its literals, without the final line break.
    async fn response(&mut self) -> Result<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            let start = all.len();
            let read = self.stream.read_until(b'\n', &mut all);
            let count = timeout(PATIENCE, read).await.map_err(|_| Error::Timeout)??;
            if count == 0 || !all.ends_with(b"\n") {
                return Err(Error::new("The mail server closed the connection. Refresh and try again."));
            }
            let Some(size) = literal_size(&all[start..]) else {
                while all.last().is_some_and(|c| matches!(c, b'\r' | b'\n')) {
                    all.pop();
                }
                return Ok(all);
            };
            if size > MAX_LITERAL {
                return Err(Error::new("This message is too large to load."));
            }
            let end = all.len() + size;
            while all.len() < end {
                let mut chunk = (&mut self.stream).take((end - all.len()) as u64);
                let read = chunk.read_buf(&mut all);
                if timeout(PATIENCE, read).await.map_err(|_| Error::Timeout)?? == 0 {
                    return Err(Error::new("The mail server closed the connection. Refresh and try again."));
                }
            }
        }
    }

    async fn write(&mut self, line: &str) -> Result<()> {
        let data = format!("{line}\r\n");
        let write = async {
            self.stream.write_all(data.as_bytes()).await?;
            self.stream.flush().await
        };
        Ok(timeout(PATIENCE, write).await.map_err(|_| Error::Timeout)??)
    }

    /// Runs a command and returns its untagged responses and the text of its final `OK`.
    /// `more` is sent when the server asks the client to continue.
    async fn command(&mut self, command: &str, mut more: Option<&str>) -> Result<(Vec<Vec<Item>>, String)> {
        self.tag += 1;
        let tag = format!("A{}", self.tag);
        self.write(&format!("{tag} {command}")).await?;
        let mut untagged = Vec::new();
        loop {
            let raw = self.response().await?;
            if raw.starts_with(b"+") {
                self.write(more.take().unwrap_or_default()).await?;
                continue;
            }
            let line = raw.splitn(3, |&c| c == b' ').collect::<Vec<_>>();
            let [from, status, ..] = line[..] else { continue };
            let status = lossy(status).to_uppercase();
            let detail = || line.get(2).map(|t| lossy(t)).unwrap_or_default();
            if from == tag.as_bytes() {
                return match status.as_str() {
                    "OK" => Ok((untagged, detail())),
                    _ => Err(Error::Message(format!("Mail server: {}", detail()))),
                };
            }
            match status.as_str() {
                "BYE" => return Err(Error::Message(format!("Mail server: {}", detail()))),
                // Free text, except for a leading `[CODE value]`.
                "OK" | "NO" | "BAD" | "PREAUTH" => {
                    let code = detail();
                    let code = code.strip_prefix('[').and_then(|c| c.split(']').next()).unwrap_or("");
                    untagged.push(code.split(' ').map(|w| Item::Atom(w.into())).collect());
                }
                _ => {
                    let rest = raw.get(from.len() + 1..).unwrap_or_default();
                    untagged.push(parse(rest).ok_or_else(|| Error::missing("IMAP response"))?);
                }
            }
        }
    }
}

// Mailbox.

struct Folder {
    /// `I` for the inbox, `J` for junk. Part of every message ID.
    role: &'static str,
    name: String,
}

pub struct ImapMailbox {
    account: Account,
    connection: Connection,
    capabilities: HashSet<String>,
    folders: Vec<Folder>,
    trash: Option<String>,
    /// The open folder, whether it was opened for writing, and its UIDVALIDITY.
    open: Option<(String, bool, u32)>,
    pool: u64,
}

struct Pool {
    id: u64,
    idle: Vec<(ImapMailbox, Instant)>,
}

static POOLS: LazyLock<Mutex<HashMap<String, Pool>>> = LazyLock::new(Mutex::default);

/// Takes an idle connection of this account, or opens a new one.
pub async fn rent(account: &Account) -> Result<ImapMailbox> {
    let (pool, idle) = {
        let mut pools = POOLS.lock();
        let id = pools.values().map(|p| p.id).max().unwrap_or(0) + 1;
        let pool = pools.entry(account.key.clone()).or_insert(Pool { id, idle: vec![] });
        (pool.id, pool.idle.pop())
    };
    if let Some((mut mailbox, since)) = idle {
        let fresh = since.elapsed() < Duration::from_secs(25);
        if fresh || mailbox.connection.command("NOOP", None).await.is_ok() {
            return Ok(mailbox);
        }
    }
    Ok(ImapMailbox { pool, ..connect(account).await? })
}

/// Keeps a healthy connection for reuse, unless its account was forgotten meanwhile.
pub fn give_back(mailbox: ImapMailbox) {
    if let Some(pool) = POOLS.lock().get_mut(&mailbox.account.key)
        && pool.id == mailbox.pool
        && pool.idle.len() < 2
    {
        pool.idle.push((mailbox, Instant::now()));
    }
}

/// Closes the idle connections of one account, or of all.
pub fn forget(key: Option<&str>) {
    POOLS.lock().retain(|k, _| key.is_some_and(|key| key != k));
}

pub async fn connect(account: &Account) -> Result<ImapMailbox> {
    let host = host(account.google);
    let open = async {
        let tcp = tokio::net::TcpStream::connect((host, 993)).await.map_err(|_| Error::Offline)?;
        let tls = tokio_native_tls::native_tls::TlsConnector::new()
            .map_err(|_| Error::new("Secure connections are unavailable on this computer."))?;
        tokio_native_tls::TlsConnector::from(tls)
            .connect(host, tcp)
            .await
            .map_err(|_| Error::new("Could not open a secure connection to the mail server."))
    };
    let stream = timeout(PATIENCE, open).await.map_err(|_| Error::Timeout)??;
    let mut connection = Connection { stream: BufReader::new(Box::new(stream)), tag: 0 };
    connection.response().await?;
    let capabilities = capabilities(&mut connection).await?;
    let (user, password) = (&account.email, &account.secret);
    let login = if capabilities.contains("AUTH=PLAIN") {
        use base64::{Engine, prelude::BASE64_STANDARD};
        let secret = BASE64_STANDARD.encode(format!("\0{user}\0{password}"));
        connection.command("AUTHENTICATE PLAIN", Some(&secret)).await
    } else if format!("{user}{password}").chars().all(|c| c.is_ascii() && !c.is_control()) {
        connection.command(&format!("LOGIN {} {}", quote(user), quote(password)), None).await
    } else {
        return Err(Error::Login);
    };
    login.map_err(|e| if matches!(e, Error::Message(_)) { Error::Login } else { e })?;
    ImapMailbox::discover(account.clone(), connection).await
}

async fn capabilities(connection: &mut Connection) -> Result<HashSet<String>> {
    let (responses, _) = connection.command("CAPABILITY", None).await?;
    Ok(responses.iter().flatten().map(|i| i.text().to_uppercase()).collect())
}

/// A UID alone is only meaningful in its original folder and UIDVALIDITY epoch.
fn prefix(role: &str, folder: &str, validity: u32) -> String {
    let hex: String = folder.bytes().map(|b| format!("{b:02X}")).collect();
    format!("{role}:{hex}:{validity}:")
}

/// Splits `* n FETCH (…)` into its named items.
fn fetched(response: &[Item]) -> Option<HashMap<String, &Item>> {
    let [_, Item::Atom(kind), Item::List(items)] = response else { return None };
    kind.eq_ignore_ascii_case("FETCH")
        .then(|| items.chunks_exact(2).map(|pair| (pair[0].text().to_uppercase(), &pair[1])).collect())
}

/// Unfolds continued lines and returns every value of one header.
fn header_values(raw: &str, name: &str) -> Vec<String> {
    let unfolded = raw.replace("\r\n", "\n").replace("\n ", " ").replace("\n\t", " ");
    unfolded
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_string())
        .collect()
}

/// The part of a message ID that names its folder and epoch.
fn folder_of(id: &str) -> &str {
    &id[..id.rfind(':').map_or(0, |i| i + 1)]
}

fn by_folder<'a>(ids: impl Iterator<Item = &'a String>) -> BTreeMap<&'a str, Vec<&'a String>> {
    let mut folders = BTreeMap::<_, Vec<_>>::new();
    for id in ids {
        folders.entry(folder_of(id)).or_default().push(id);
    }
    folders
}

fn set(uids: &[u32]) -> String {
    uids.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

impl ImapMailbox {
    async fn discover(account: Account, mut connection: Connection) -> Result<Self> {
        let capabilities = capabilities(&mut connection).await?;
        let extended = ["LIST-EXTENDED", "SPECIAL-USE"].iter().all(|c| capabilities.contains(*c));
        let list = if extended { "LIST \"\" \"*\" RETURN (SPECIAL-USE)" } else { "LIST \"\" \"*\"" };
        let (responses, _) = connection.command(list, None).await?;
        let available: Vec<(Vec<String>, String)> = responses
            .iter()
            .filter(|r| r.len() >= 4 && r[0].text().eq_ignore_ascii_case("LIST"))
            .map(|r| (r[1].list().iter().map(|f| f.text().to_lowercase()).collect(), r[3].text()))
            .filter(|(flags, _): &(Vec<String>, _)| {
                !flags.iter().any(|f| f == "\\noselect" || f == "\\nonexistent")
            })
            .collect();
        let special = |flag: &str, names: &[&str]| {
            let by_flag = available.iter().find(|(flags, _)| flags.iter().any(|f| f == flag));
            let by_name =
                || available.iter().find(|(_, name)| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
            by_flag.or_else(by_name).map(|(_, name)| name.clone())
        };
        let is_inbox = |name: &String| name.eq_ignore_ascii_case("INBOX");
        let junk = special(
            "\\junk",
            &[
                "Spam",
                "Junk",
                "Junk E-mail",
                "[Gmail]/Spam",
                "[Google Mail]/Spam",
                "INBOX.Spam",
                "INBOX.Junk",
            ],
        );
        let trash = special(
            "\\trash",
            &["Trash", "Deleted Items", "[Gmail]/Trash", "[Gmail]/Bin", "[Google Mail]/Trash", "INBOX.Trash"],
        );
        let mut folders = vec![Folder { role: "I", name: "INBOX".into() }];
        if let Some(name) = junk.filter(|j| !is_inbox(j) && Some(j) != trash.as_ref()) {
            folders.push(Folder { role: "J", name });
        }
        Ok(Self {
            account,
            connection,
            capabilities,
            folders,
            trash: trash.filter(|t| !is_inbox(t)),
            open: None,
            pool: 0,
        })
    }

    pub fn warning(&self) -> Option<&'static str> {
        if self.folders.len() < 2 {
            Some("Spam folder unavailable. Check IMAP folder visibility.")
        } else if self.trash.is_none() || !self.capabilities.contains("MOVE") {
            Some("Safe trash moves unavailable. Check Trash visibility and IMAP MOVE support.")
        } else {
            None
        }
    }

    async fn select(&mut self, name: &str, write: bool) -> Result<u32> {
        self.open = None;
        let verb = if write { "SELECT" } else { "EXAMINE" };
        let (responses, done) = self.connection.command(&format!("{verb} {}", quote(name)), None).await?;
        if write && done.to_uppercase().starts_with("[READ-ONLY]") {
            return Err(Error::new("Mailbox is read-only."));
        }
        let validity = responses
            .iter()
            .find(|r| r[0].text().eq_ignore_ascii_case("UIDVALIDITY"))
            .and_then(|r| r.get(1)?.number())
            .ok_or_else(|| Error::missing("UIDVALIDITY"))?;
        self.open = Some((name.into(), write, validity));
        Ok(validity)
    }

    /// Opens the folder a message ID belongs to and returns its UID.
    async fn resolve(&mut self, id: &str, write: bool) -> Result<u32> {
        let moved = || Error::new("The mail folder changed. Refresh first.");
        let (role, rest) = id.split_once(':').ok_or_else(moved)?;
        let uid: u32 = rest.rsplit(':').next().and_then(|n| n.parse().ok()).ok_or_else(moved)?;
        let name = self.folders.iter().find(|f| f.role == role).ok_or_else(moved)?.name.clone();
        let validity = match &self.open {
            Some((open, writable, validity)) if *open == name && (*writable || !write) => *validity,
            _ => self.select(&name, write).await?,
        };
        if uid == 0 || id != format!("{}{uid}", prefix(role, &name, validity)) {
            return Err(Error::new("Message IDs changed. Refresh first."));
        }
        Ok(uid)
    }

    async fn search(&mut self, query: &str) -> Result<Vec<u32>> {
        let (responses, _) = self.connection.command(&format!("UID SEARCH {query}"), None).await?;
        Ok(responses
            .iter()
            .filter(|r| r.first().is_some_and(|i| i.text().eq_ignore_ascii_case("SEARCH")))
            .flat_map(|r| r[1..].iter().filter_map(Item::number))
            .collect())
    }

    async fn headers(&mut self, uids: &[u32], prefix: &str) -> Result<Vec<Mail>> {
        let (responses, _) =
            self.connection.command(&format!("UID FETCH {} {HEADERS}", set(uids)), None).await?;
        Ok(responses
            .iter()
            .filter_map(|r| self.summary(&fetched(r)?, prefix))
            .filter(|(uid, _)| uids.contains(uid))
            .map(|(_, mail)| mail)
            .collect())
    }

    fn summary(&self, items: &HashMap<String, &Item>, prefix: &str) -> Option<(u32, Mail)> {
        let uid = items.get("UID")?.number()?;
        let flags: Vec<_> = items.get("FLAGS")?.list().iter().map(|f| f.text().to_lowercase()).collect();
        let has = |flag: &str| flags.iter().any(|f| f == flag);
        if has("\\draft") || has("\\deleted") {
            return None;
        }
        let date = items.get("INTERNALDATE")?.text();
        let time = chrono::DateTime::parse_from_str(date.trim(), "%d-%b-%Y %H:%M:%S %z").ok()?;
        let raw = items.iter().find(|(key, _)| key.starts_with("BODY[HEADER"))?.1.text();
        let values = |name: &str| header_values(&raw, name);
        // A repeated From header is ambiguous, so treat it as absent.
        let (name, address) = match &values("From")[..] {
            [from] => sender(from),
            _ => Default::default(),
        };
        let mail = Mail {
            owner: self.account.key.clone(),
            id: format!("{prefix}{uid}"),
            name,
            address,
            subject: values("Subject").first().map(|s| decode_words(s)).unwrap_or_default(),
            time: time.timestamp_millis(),
            spam: prefix.starts_with("J:"),
            seen: has("\\seen"),
        };
        Some((uid, mail))
    }

    pub async fn check(&mut self, id: &str) -> Result<Option<Mail>> {
        let uid = self.resolve(id, false).await?;
        Ok(self.headers(&[uid], folder_of(id)).await?.pop())
    }

    /// Like `check`, for a group of cached messages.
    pub async fn check_all(&mut self, mails: &[Mail]) -> Result<Vec<Option<Mail>>> {
        let mut live = HashMap::new();
        for (folder, ids) in by_folder(mails.iter().map(|m| &m.id)) {
            let uids = self.resolve_all(&ids, false).await?;
            live.extend(self.headers(&uids, folder).await?.into_iter().map(|m| (m.id.clone(), m)));
        }
        Ok(mails.iter().map(|m| live.remove(&m.id)).collect())
    }

    /// Resolves IDs of one folder, which then stays open.
    async fn resolve_all(&mut self, ids: &[&String], write: bool) -> Result<Vec<u32>> {
        let mut uids = Vec::new();
        for id in ids {
            uids.push(self.resolve(id, write).await?);
        }
        Ok(uids)
    }

    async fn fetch_item(&mut self, uid: u32, what: &str, key: &str) -> Result<Item> {
        let (responses, _) = self.connection.command(&format!("UID FETCH {uid} (UID {what})"), None).await?;
        responses
            .iter()
            .filter_map(|r| fetched(r))
            .filter(|items| items.get("UID").and_then(|u| u.number()) == Some(uid))
            .find_map(|items| items.iter().find(|(k, _)| k.starts_with(key)).map(|(_, v)| (*v).clone()))
            .filter(|item| *item != Item::Nil)
            .ok_or_else(|| Error::new("Message unavailable. Refresh and try again."))
    }

    /// Reads the text without marking the message as read, and lists its files.
    pub async fn body(&mut self, id: &str) -> Result<Preview> {
        let uid = self.resolve(id, false).await?;
        let structure = self.fetch_item(uid, "BODYSTRUCTURE", "BODYSTRUCTURE").await?;
        let fields = unsubscribe::HEADERS.join(" ").to_uppercase();
        let what = format!("BODY.PEEK[HEADER.FIELDS ({fields})]");
        // Only a convenience, so the message opens without it too.
        let raw = self.fetch_item(uid, &what, "BODY[HEADER").await.map(|i| i.text()).unwrap_or_default();
        let [addresses, post] =
            unsubscribe::HEADERS.map(|name| header_values(&raw, name).into_iter().next().unwrap_or_default());
        let unsubscribe = unsubscribe::parse(&addresses, &post);
        let mut parts = Vec::new();
        describe(&structure, "", &mut parts);
        let files = parts.iter().filter(|p| p.is_file || !p.is_text()).map(|p| p.file.clone()).collect();
        let text = ["text/html", "text/plain"]
            .iter()
            .find_map(|kind| parts.iter().find(|p| !p.is_file && p.file.mime.as_deref() == Some(*kind)));
        let Some(part) = text else {
            return Ok(Preview {
                text: "No readable text in this message.".into(),
                files,
                unsubscribe,
                list_checked: true,
                ..Default::default()
            });
        };
        let bytes = self.download(id, &part.file).await?;
        Ok(Preview {
            text: charset(part.charset.as_deref()).decode(&bytes).0.into(),
            html: part.file.mime.as_deref() == Some("text/html"),
            files,
            partial: false,
            unsubscribe,
            list_checked: true,
        })
    }

    pub async fn download(&mut self, id: &str, file: &FileRef) -> Result<Vec<u8>> {
        // The part number may come from the cache. It must not smuggle in other commands.
        if file.id != "TEXT" && !file.id.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(Error::missing("part"));
        }
        let uid = self.resolve(id, false).await?;
        let raw = self.fetch_item(uid, &format!("BODY.PEEK[{}]", file.id), "BODY[").await?;
        let raw = raw.bytes().unwrap_or_default();
        Ok(match file.encoding.to_lowercase().as_str() {
            "base64" => decode_base64(raw),
            "quoted-printable" => quoted_printable::decode(raw, quoted_printable::ParseMode::Robust)
                .unwrap_or_else(|_| raw.into()),
            "x-uuencode" => uudecode(raw),
            _ => raw.into(),
        })
    }

    pub async fn mark_read(&mut self, id: &str) -> Result<()> {
        let uid = self.resolve(id, true).await?;
        self.connection.command(&format!("UID STORE {uid} +FLAGS.SILENT (\\Seen)"), None).await?;
        Ok(())
    }

    pub async fn trash(&mut self, id: &str) -> Result<()> {
        self.trash_all(&[id.into()]).await
    }

    /// Never falls back to deleting: without MOVE and a trash folder this fails.
    pub async fn trash_all(&mut self, ids: &[String]) -> Result<()> {
        let Some(trash) = self.trash.clone().filter(|_| self.capabilities.contains("MOVE")) else {
            return Err(Error::new("IMAP MOVE and a visible Trash folder are required."));
        };
        for ids in by_folder(ids.iter()).values() {
            let uids = self.resolve_all(ids, true).await?;
            self.connection.command(&format!("UID MOVE {} {}", set(&uids), quote(&trash)), None).await?;
        }
        Ok(())
    }

    pub async fn sync(&mut self, db: &Store, more: bool, hooks: &SyncHooks<'_>) -> Result<()> {
        let owner = self.account.key.clone();
        let mut remaining = false;
        for i in 0..self.folders.len() {
            let Folder { role, name } = &self.folders[i];
            let (role, name) = (*role, name.clone());
            let validity = self.select(&name, false).await?;
            let prefix = prefix(role, &name, validity);
            let mut live = self.search("UNDELETED UNDRAFT").await?;
            let unread: HashSet<u32> = self.search("UNSEEN").await?.into_iter().collect();
            let ids: HashMap<String, u32> = live.iter().map(|uid| (format!("{prefix}{uid}"), *uid)).collect();
            let mut cached = HashSet::new();
            db.atomic(|| {
                for (id, seen) in db.known(&owner, &format!("{role}:"))? {
                    match ids.get(&id) {
                        None => db.remove(&owner, &id)?,
                        Some(uid) => {
                            cached.insert(*uid);
                            if seen == unread.contains(uid) {
                                db.sync_seen(&owner, &id, !seen)?;
                            }
                        }
                    }
                }
                Ok(())
            })?;
            let newest = cached.iter().max().copied().unwrap_or(0);
            let mut left = if cached.is_empty() || more { 100 } else { 0 };
            live.retain(|uid| !cached.contains(uid));
            live.sort_unstable_by(|a, b| b.cmp(a));
            for chunk in live.chunks(100) {
                // Always load new arrivals. Load older mail on request or for cleanup rules.
                if left <= 0 && chunk[0] <= newest && !(hooks.scan)() {
                    remaining = true;
                    break;
                }
                let mails = self.headers(chunk, &prefix).await?;
                db.atomic(|| mails.iter().try_for_each(|mail| db.save(mail)))?;
                left -= chunk.len() as i32;
                (hooks.changed)();
            }
        }
        db.put(&owner, "imap.more", &remaining)
    }
}

struct Part {
    file: FileRef,
    is_file: bool,
    charset: Option<String>,
}

impl Part {
    fn is_text(&self) -> bool {
        self.file.mime.as_deref().is_some_and(|m| m.starts_with("text/"))
    }
}

/// Flattens a BODYSTRUCTURE into its leaf parts.
fn describe(node: &Item, path: &str, out: &mut Vec<Part>) {
    let items = node.list();
    if let Some(Item::List(_)) = items.first() {
        for (i, child) in items.iter().take_while(|i| matches!(i, Item::List(_))).enumerate() {
            let number = if path.is_empty() { format!("{}", i + 1) } else { format!("{path}.{}", i + 1) };
            describe(child, &number, out);
        }
        return;
    }
    let at = |i: usize| items.get(i).unwrap_or(&Item::Nil);
    let mime = format!("{}/{}", at(0).text(), at(1).text()).to_lowercase();
    let disposition = match mime.as_str() {
        "message/rfc822" => at(11),
        m if m.starts_with("text/") => at(9),
        _ => at(8),
    }
    .list();
    let name = disposition
        .get(1)
        .and_then(|p| parameter(p.list(), "filename"))
        .or_else(|| parameter(at(2).list(), "name"))
        .filter(|n| !n.is_empty());
    let attached = disposition.first().is_some_and(|d| d.text().eq_ignore_ascii_case("attachment"));
    out.push(Part {
        is_file: attached || name.is_some(),
        charset: parameter(at(2).list(), "charset"),
        file: FileRef {
            id: if path.is_empty() { "TEXT".into() } else { path.into() },
            name: name.unwrap_or_else(|| "attachment".into()),
            size: at(6).number().unwrap_or(0).into(),
            encoding: at(5).text(),
            cid: at(3).bytes().map(|c| lossy(c).trim_matches(['<', '>']).into()),
            mime: Some(mime),
        },
    });
}

/// Finds a MIME parameter, including RFC 2231 names such as `filename*0*`.
fn parameter(list: &[Item], name: &str) -> Option<String> {
    let pairs: Vec<(String, String)> =
        list.chunks_exact(2).map(|p| (p[0].text().to_lowercase(), p[1].text())).collect();
    let get = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let mut encoded = false;
    let mut value = String::new();
    if let Some(v) = get(&format!("{name}*")) {
        encoded = true;
        value = v.into();
    } else {
        for i in 0.. {
            if let Some(v) = get(&format!("{name}*{i}*")) {
                encoded = true;
                value += v;
            } else if let Some(v) = get(&format!("{name}*{i}")) {
                // Protect a literal percent sign from the decoding below.
                value += &v.replace('%', "%25");
            } else {
                break;
            }
        }
    }
    if value.is_empty() {
        return get(name).map(decode_words);
    }
    let (label, text) = match value.splitn(3, '\'').collect::<Vec<_>>()[..] {
        [label, _, text] if encoded => (Some(label), text),
        _ => (None, value.as_str()),
    };
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(text).collect();
    Some(charset(label).decode(&bytes).0.into())
}

fn uudecode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in data.split(|&c| c == b'\n').map(<[u8]>::trim_ascii_end) {
        let Some((&first, body)) = line.split_first() else { continue };
        if line.starts_with(b"begin ") || line == b"end" {
            continue;
        }
        let six = |c: Option<&u8>| (c.map_or(0, |c| c.wrapping_sub(32)) & 63) as u32;
        let size = six(Some(&first)) as usize;
        let start = out.len();
        for group in body.chunks(4) {
            let n = (0..4).fold(0, |n, i| n << 6 | six(group.get(i)));
            out.extend_from_slice(&n.to_be_bytes()[1..]);
        }
        out.truncate(start + size);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::Unsubscribe;
    use std::sync::Arc;

    #[derive(Default)]
    struct State {
        spam: bool,
        removed: bool,
        seen: bool,
    }

    /// Answers like a small IMAP server with message 9 in both inbox and spam.
    fn respond(state: &mut State, line: &str) -> String {
        let (tag, op) = line.split_once(' ').unwrap();
        let op = op.to_uppercase();
        let mut out = String::new();
        let mut reply = |s: &str| {
            out += s;
            out += "\r\n";
        };
        let mut done = "completed".to_string();
        if op == "CAPABILITY" {
            reply("* CAPABILITY IMAP4rev1 MOVE UIDPLUS SPECIAL-USE");
        } else if op.starts_with("LIST ") {
            reply("* LIST (\\HasNoChildren) \"/\" INBOX");
            reply("* LIST (\\Junk) \"/\" Spam");
            reply("* LIST (\\Noselect) \"/\" \"Old (trash\"");
            reply("* LIST (\\Trash) \"/\" {5}\r\nTrash");
        } else if op.starts_with("SELECT ") || op.starts_with("EXAMINE ") {
            state.spam = op.contains("SPAM");
            reply("* FLAGS (\\Seen \\Deleted)");
            reply("* 1 EXISTS");
            reply("* OK [UIDVALIDITY 123] epoch \"(");
            done = format!("[{}] open", if op.starts_with("SELECT") { "READ-WRITE" } else { "READ-ONLY" });
        } else if op.starts_with("UID SEARCH ") {
            let none = state.spam && state.removed || op.contains("UNSEEN") && (state.spam || state.seen);
            reply(if none { "* SEARCH" } else { "* SEARCH 9" });
        } else if op.starts_with("UID FETCH 9") {
            if op.contains("BODYSTRUCTURE") {
                reply(
                    "* 1 FETCH (UID 9 BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 1)(\"APPLICATION\" \"PDF\" NIL NIL NIL \"BASE64\" 4 NIL (\"ATTACHMENT\" (\"FILENAME\" \"file.pdf\"))) \"MIXED\"))",
                );
            } else if op.contains("BODY.PEEK[HEADER.FIELDS (LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST)]") {
                let data = "List-Unsubscribe: <mailto:u@example.org>,\r\n <https://example.org/u>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
                reply(&format!(
                    "* 1 FETCH (UID 9 BODY[HEADER.FIELDS (LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST)] {{{}}}\r\n{data})",
                    data.len()
                ));
            } else if op.contains("BODY.PEEK[1]") {
                reply("* 1 FETCH (UID 9 BODY[1] {5}\r\nHello)");
            } else if op.contains("BODY.PEEK[2]") {
                reply("* 1 FETCH (UID 9 BODY[2] {4}\r\nYWJj)");
            } else {
                assert!(op.contains("BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)]"));
                let data = "From: Shop\r\n <offers@example.org>\r\nSubject: Hello (\r\n\r\n";
                let flags = if state.spam || state.seen { "\\Seen" } else { "" };
                reply(&format!(
                    "* 1 FETCH (UID 9 FLAGS ({flags}) INTERNALDATE \"19-Dec-2026 12:00:00 +0000\" BODY[HEADER.FIELDS (FROM SUBJECT)] {{{}}}\r\n{data})",
                    data.len()
                ));
            }
        } else if op.starts_with("UID STORE 9 +FLAGS.SILENT") && op.contains("\\SEEN") {
            state.seen = true;
        } else if op == "UID MOVE 9 \"TRASH\"" && state.spam {
            state.removed = true;
            reply("* 1 EXPUNGE");
        } else {
            panic!("Unexpected IMAP command {op}");
        }
        reply(&format!("{tag} OK {done}"));
        out
    }

    async fn fixture() -> (ImapMailbox, Arc<Mutex<State>>) {
        let (client, server) = tokio::io::duplex(4096);
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        tokio::spawn(async move {
            let mut server = BufReader::new(server);
            let mut line = String::new();
            while server.read_line(&mut line).await.unwrap_or(0) > 0 {
                let reply = respond(&mut shared.lock(), line.trim_end());
                line.clear();
                server.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let account = Account { key: "imap".into(), imap: true, ..Default::default() };
        let connection = Connection { stream: BufReader::new(Box::new(client)), tag: 0 };
        (ImapMailbox::discover(account, connection).await.unwrap(), state)
    }

    #[tokio::test]
    async fn reads_marks_and_moves() {
        let db = Store::memory();
        let (mut api, state) = fixture().await;
        let hooks = SyncHooks { changed: &|| {}, scan: &|| false };
        assert_eq!((api.warning(), api.trash.as_deref()), (None, Some("Trash")));
        api.sync(&db, false, &hooks).await.unwrap();
        let find = |spam| db.latest(10).unwrap().into_iter().find(|m| m.spam == spam).unwrap();
        let (inbox, spam) = (find(false), find(true));
        assert!(!inbox.seen && spam.seen && inbox.id != spam.id);
        assert_eq!((inbox.address.as_str(), inbox.name.as_str()), ("offers@example.org", "Shop"));
        assert_eq!(inbox.id, "I:494E424F58:123:9");

        let preview = api.body(&inbox.id).await.unwrap();
        assert!(preview.text == "Hello" && !state.lock().seen);
        assert!(preview.files.len() == 1 && preview.files[0].name == "file.pdf");
        assert_eq!(
            preview.unsubscribe.unwrap(),
            Unsubscribe { url: "https://example.org/u".into(), one_click: true }
        );
        assert_eq!(api.download(&inbox.id, &preview.files[0]).await.unwrap(), b"abc");

        api.mark_read(&inbox.id).await.unwrap();
        api.sync(&db, false, &hooks).await.unwrap();
        assert!(db.latest(10).unwrap().iter().all(|m| m.seen));
        state.lock().seen = false;

        assert!(api.trash(&spam.id.replace(":123:", ":122:")).await.is_err());
        assert!(!state.lock().removed, "stale UIDVALIDITY");
        assert_eq!(api.check(&spam.id).await.unwrap().unwrap().address, spam.address);
        let gone = Mail { id: spam.id.replace(":9", ":8"), ..spam.clone() };
        let live = api.check_all(&[spam.clone(), gone, inbox.clone()]).await.unwrap();
        let ids: Vec<_> = live.iter().map(|m| m.as_ref().map(|m| &m.id)).collect();
        assert_eq!(ids, [Some(&spam.id), None, Some(&inbox.id)]);
        api.trash(&spam.id).await.unwrap();
        api.sync(&db, false, &hooks).await.unwrap();
        let left = db.latest(10).unwrap();
        assert!(state.lock().removed && left.len() == 1 && !left[0].seen && !left[0].spam);
    }

    #[test]
    fn response_syntax() {
        let items = parse(b"1 FETCH (A \"q\\\"\" {3}\r\n)( NIL BODY[X (Y Z)] ())").unwrap();
        let text = |s: &[u8]| Item::Text(s.into());
        let atom = |s: &str| Item::Atom(s.into());
        assert_eq!(
            items[2].list(),
            [atom("A"), text(b"q\""), text(b")( "), Item::Nil, atom("BODY[X (Y Z)]"), Item::List(vec![]),]
        );
        for bad in
            ["(", ")", "\"x", "{9}\r\nx", "(()", "{99999999999999999999}\r\n", "{18446744073709551615}\r\nx"]
        {
            assert_eq!(parse(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn body_structures() {
        let parts = |s: &str| {
            let mut out = Vec::new();
            describe(&parse(s.as_bytes()).unwrap()[0], "", &mut out);
            out
        };
        let single = parts(
            "(\"text\" \"html\" (\"charset\" \"iso-8859-1\") NIL NIL \"quoted-printable\" 10 1 NIL NIL NIL)",
        );
        assert!(
            single[0].file.id == "TEXT"
                && !single[0].is_file
                && single[0].charset.as_deref() == Some("iso-8859-1")
        );
        let nested = parts(
            "(((\"text\" \"plain\" NIL NIL NIL \"7bit\" 1 1)(\"text\" \"html\" NIL NIL NIL \"7bit\" 1 1) \"alternative\")(\"image\" \"png\" (\"name\" \"=?utf-8?Q?caf=C3=A9.png?=\") \"<c@x>\" NIL \"base64\" 7) \"mixed\")",
        );
        let ids: Vec<_> = nested.iter().map(|p| p.file.id.as_str()).collect();
        assert_eq!(ids, ["1.1", "1.2", "2"]);
        assert_eq!((nested[2].file.name.as_str(), nested[2].file.cid.as_deref()), ("café.png", Some("c@x")));
        let long = parts(
            "(\"application\" \"pdf\" NIL NIL NIL \"base64\" 7 NIL (\"attachment\" (\"filename*0*\" \"utf-8''%E2%82%AC\" \"filename*1\" \" 5%.pdf\")))",
        );
        assert_eq!(long[0].file.name, "€ 5%.pdf");
    }

    #[test]
    fn uuencoded_text() {
        assert_eq!(uudecode(b"begin 644 a\r\n#0V%T\r\n`\r\nend\r\n"), b"Cat");
    }
}
