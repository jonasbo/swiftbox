//! Outlook through Microsoft Graph and Gmail through its REST API.

use crate::{
    error::{Error, Result},
    mail::{Account, FileRef, Mail, Preview, UNKNOWN_TIME, charset, decode_base64, sender},
    remote::SyncHooks,
    store::Store,
    unsubscribe,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use parking_lot::Mutex;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashSet},
    sync::LazyLock,
    time::Duration,
};
use tokio::sync::OnceCell;

const GRAPH: &str = "https://graph.microsoft.com/v1.0/me/";
const GMAIL: &str = "https://gmail.googleapis.com/gmail/v1/users/me/";
const FIELDS: &str =
    "id,subject,from,receivedDateTime,sentDateTime,createdDateTime,parentFolderId,isDraft,isRead";

/// Outlook allows four requests at once for each mailbox.
const PARALLEL: usize = 4;

pub static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .expect("the system TLS library is available")
});

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

fn escape(text: &str) -> String {
    utf8_percent_encode(text, UNRESERVED).to_string()
}

#[cfg(test)]
pub type Fake = std::sync::Arc<dyn Fn(&str, &str, &str) -> (u16, Vec<u8>) + Send + Sync>;

pub struct WebMailbox {
    account: Account,
    token: String,
    /// IDs of the Outlook inbox and junk folders.
    folders: OnceCell<(String, String)>,
    /// Where the last Gmail sync ended, and the IDs that changed since.
    history: Mutex<Option<(String, HashSet<String>)>>,
    #[cfg(test)]
    pub fake: Option<Fake>,
}

fn required<'a>(node: &'a Value, key: &str) -> Result<&'a Value> {
    node.get(key).filter(|v| !v.is_null()).ok_or_else(|| Error::missing(key))
}
fn text<'a>(node: &'a Value, key: &str) -> &'a str {
    node[key].as_str().unwrap_or_default()
}
fn id(node: &Value) -> Result<String> {
    Ok(required(node, "id")?.as_str().ok_or_else(|| Error::missing("id"))?.into())
}
fn items(node: &Value) -> &[Value] {
    node.as_array().map(Vec::as_slice).unwrap_or_default()
}
/// Google sends 64-bit numbers as strings.
fn number(node: &Value) -> Option<i64> {
    node.as_i64().or_else(|| node.as_str()?.parse().ok())
}
fn timestamp(node: &Value) -> Option<i64> {
    let date = chrono::DateTime::parse_from_rfc3339(node.as_str()?).ok()?;
    Some(date.timestamp_millis()).filter(|&t| t > UNKNOWN_TIME)
}
fn data(node: &Value) -> Result<Vec<u8>> {
    let encoded = required(node, "data")?.as_str().ok_or_else(|| Error::missing("data"))?;
    Ok(decode_base64(encoded.as_bytes()))
}
fn message(id: &str) -> String {
    format!("messages/{}", escape(id))
}

impl WebMailbox {
    pub fn new(account: Account, token: String) -> Self {
        Self {
            account,
            token,
            folders: OnceCell::new(),
            history: Mutex::default(),
            #[cfg(test)]
            fake: None,
        }
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Result<Vec<u8>> {
        // Graph returns absolute paging links. Never send its token anywhere else.
        let url = if !self.account.google && path.starts_with(GRAPH) {
            path.to_string()
        } else {
            format!("{}{path}", if self.account.google { GMAIL } else { GRAPH })
        };
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let (status, bytes) = fake(method.as_str(), &url, &body);
            return if status < 300 { Ok(bytes) } else { Err(Error::Http(status)) };
        }
        let mut attempt = 0;
        loop {
            let mut request = CLIENT.request(method.clone(), &url).bearer_auth(&self.token);
            if !self.account.google {
                request = request.header("Prefer", "odata.maxpagesize=100");
            }
            if let Some(body) = &body {
                request = request.header("Content-Type", "application/json").body(body.to_string());
            }
            let response = request.send().await?;
            let status = response.status().as_u16();
            // A write may have succeeded despite a server error, so only reads are repeated.
            // Too many requests (429) means that nothing was done.
            if attempt < 3 && (status == 429 || status >= 500 && body.is_none()) {
                let wait = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .unwrap_or(1 << attempt)
                    .min(120);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                attempt += 1;
                continue;
            }
            if !response.status().is_success() {
                return Err(Error::Http(status));
            }
            return Ok(response.bytes().await?.to_vec());
        }
    }

    async fn get(&self, path: &str) -> Result<Value> {
        Ok(serde_json::from_slice(&self.send(Method::GET, path, None).await?)?)
    }

    pub async fn email(&self) -> Result<String> {
        let path = if self.account.google { "profile" } else { "?$select=mail,userPrincipalName" };
        let x = self.get(path).await?;
        ["emailAddress", "mail", "userPrincipalName"]
            .iter()
            .find_map(|key| x[key].as_str())
            .map(Into::into)
            .ok_or_else(|| Error::missing("account address"))
    }

    pub async fn trash(&self, id: &str) -> Result<()> {
        let (action, body) = if self.account.google {
            ("trash", json!({}))
        } else {
            ("move", json!({"destinationId": "deleteditems"}))
        };
        self.send(Method::POST, &format!("{}/{action}", message(id)), Some(body)).await?;
        Ok(())
    }

    /// Like `check`, for a group of cached messages.
    pub async fn check_all(&self, mails: &[Mail]) -> Result<Vec<Option<Mail>>> {
        let changed = if self.account.google { self.changed_since_sync().await? } else { None };
        stream::iter(mails.to_vec())
            .map(|m| {
                // Nothing happened to this message since the sync that saved it.
                let same = changed.as_ref().is_some_and(|ids| !ids.contains(&m.id));
                async move { if same { Ok(Some(m)) } else { self.check(&m.id).await } }
            })
            .buffered(PARALLEL)
            .try_collect()
            .await
    }

    pub async fn trash_all(&self, ids: &[String]) -> Result<()> {
        if self.account.google {
            let body = json!({"ids": ids, "addLabelIds": ["TRASH"]});
            self.send(Method::POST, "messages/batchModify", Some(body)).await?;
            return Ok(());
        }
        stream::iter(ids.to_vec())
            .map(|id| async move {
                match self.trash(&id).await {
                    // Moved or deleted elsewhere since the check.
                    Err(Error::Http(404)) => Ok(()),
                    result => result,
                }
            })
            .buffer_unordered(PARALLEL)
            .try_collect()
            .await
    }

    pub async fn mark_read(&self, id: &str) -> Result<()> {
        if self.account.google {
            let body = json!({"removeLabelIds": ["UNREAD"]});
            self.send(Method::POST, &format!("{}/modify", message(id)), Some(body)).await?;
        } else {
            self.send(Method::PATCH, &message(id), Some(json!({"isRead": true}))).await?;
        }
        Ok(())
    }

    /// The message as it is on the server now, or `None` once it left inbox and spam.
    pub async fn check(&self, id: &str) -> Result<Option<Mail>> {
        let result =
            if self.account.google { self.check_gmail(id).await } else { self.check_outlook(id).await };
        if result == Err(Error::Http(404)) { Ok(None) } else { result }
    }

    pub async fn body(&self, id: &str, bundled: bool) -> Result<Preview> {
        if self.account.google { self.gmail_body(id, bundled).await } else { self.outlook_body(id).await }
    }

    pub async fn download(&self, id: &str, file: &FileRef) -> Result<Vec<u8>> {
        if let (true, Some(part)) = (self.account.google, file.id.strip_prefix("inline:")) {
            let depth = file.encoding.parse().map_err(|_| Error::missing("part"))?;
            return self.gmail_part(id, part, depth).await?.ok_or_else(|| Error::missing("part"));
        }
        let path = format!("{}/attachments/{}", message(id), escape(&file.id));
        if self.account.google {
            data(&self.get(&path).await?)
        } else {
            self.send(Method::GET, &format!("{path}/$value"), None).await
        }
    }

    pub async fn sync(&self, db: &Store, more: bool, hooks: &SyncHooks<'_>) -> Result<()> {
        let owner = &self.account.key;
        // Caches from versions with local-only read flags need one fresh baseline.
        if db.get(owner, "serverReads") != Some(true) {
            db.atomic(|| {
                for key in ["delta/inbox", "delta/junkemail", "history", "INBOX", "SPAM"] {
                    db.drop_key(owner, key)?;
                }
                db.put(owner, "serverReads", &true)
            })?;
        }
        if self.account.google {
            self.sync_gmail(db, more, hooks).await
        } else {
            tokio::try_join!(self.sync_folder(db, "inbox", hooks), self.sync_folder(db, "junkemail", hooks))?;
            Ok(())
        }
    }

    /// Saves one page together with the cursor that follows it.
    fn commit(&self, db: &Store, rows: &[(String, Option<Mail>)], key: &str, cursor: &str) -> Result<()> {
        db.atomic(|| {
            for (id, mail) in rows {
                match mail {
                    Some(mail) => db.save(mail)?,
                    None => db.remove(&self.account.key, id)?,
                }
            }
            db.put(&self.account.key, key, cursor)
        })
    }

    // Outlook.

    async fn folders(&self) -> Result<&(String, String)> {
        self.folders
            .get_or_try_init(|| async {
                Ok((
                    id(&self.get("mailFolders/inbox?$select=id").await?)?,
                    id(&self.get("mailFolders/junkemail?$select=id").await?)?,
                ))
            })
            .await
    }

    async fn check_outlook(&self, id: &str) -> Result<Option<Mail>> {
        self.folders().await?;
        self.outlook(&self.get(&format!("{}?$select={FIELDS}", message(id))).await?).await
    }

    async fn outlook(&self, x: &Value) -> Result<Option<Mail>> {
        let (inbox, junk) = self.folders().await?;
        let parent = text(x, "parentFolderId");
        if parent != inbox && parent != junk || x["isDraft"] == true {
            return Ok(None);
        }
        let from = &x["from"]["emailAddress"];
        Ok(Some(Mail {
            owner: self.account.key.clone(),
            id: id(x)?,
            name: text(from, "name").into(),
            address: sender(text(from, "address")).1,
            subject: text(x, "subject").into(),
            time: ["receivedDateTime", "sentDateTime", "createdDateTime"]
                .iter()
                .find_map(|key| timestamp(&x[key]))
                .unwrap_or(UNKNOWN_TIME),
            spam: parent == junk,
            seen: x["isRead"] == true,
        }))
    }

    async fn sync_folder(&self, db: &Store, folder: &str, hooks: &SyncHooks<'_>) -> Result<()> {
        self.folders().await?;
        let key = format!("delta/{folder}");
        let start =
            format!("mailFolders/{folder}/messages/delta?$select={FIELDS}&$orderby=receivedDateTime%20desc");
        let mut url: Option<String> = db.get(&self.account.key, &key);
        loop {
            let page = match self.get(url.as_deref().unwrap_or(&start)).await {
                Err(Error::Http(404 | 410)) if url.is_some() => {
                    // The cursor expired. Rebuild this folder from the beginning.
                    db.atomic(|| {
                        db.drop_key(&self.account.key, &key)?;
                        db.clear_folder(&self.account.key, folder == "junkemail")
                    })?;
                    self.get(&start).await?
                }
                page => page?,
            };
            let mut rows = Vec::new();
            for item in items(required(&page, "value")?) {
                let id = id(item)?;
                // Partial changes can omit even the timestamp or folder.
                // Resolve them before committing the cursor.
                let partial = item.get("@removed").is_some()
                    || item["parentFolderId"].is_null()
                    || timestamp(&item["receivedDateTime"]).is_none();
                let mail = if partial { self.check(&id).await? } else { self.outlook(item).await? };
                rows.push((id, mail));
            }
            url = page["@odata.nextLink"].as_str().map(Into::into);
            let cursor = match &url {
                Some(next) => next,
                None => required(&page, "@odata.deltaLink")?.as_str().unwrap_or_default(),
            };
            self.commit(db, &rows, &key, cursor)?;
            if !rows.is_empty() {
                (hooks.changed)();
            }
            if url.is_none() {
                return Ok(());
            }
        }
    }

    async fn outlook_body(&self, id_: &str) -> Result<Preview> {
        let msg = self
            .get(&format!(
                "{}?$select=body,internetMessageHeaders&$expand=attachments($select=id,name,size,isInline,contentType)",
                message(id_)
            ))
            .await?;
        let body = required(&msg, "body")?;
        let mut files = Vec::new();
        let mut list = &msg["attachments"];
        let mut next = msg["attachments@odata.nextLink"].as_str();
        let mut page;
        loop {
            for part in items(list) {
                files.push(FileRef {
                    id: id(part)?,
                    name: part["name"].as_str().unwrap_or("attachment").into(),
                    size: part["size"].as_i64().unwrap_or(0),
                    cid: (part["isInline"] == true).then(String::new),
                    mime: part["contentType"].as_str().map(Into::into),
                    ..Default::default()
                });
            }
            let Some(link) = next else { break };
            page = self.get(link).await?;
            list = &page["value"];
            next = page["@odata.nextLink"].as_str();
        }
        Ok(Preview {
            text: text(body, "content").into(),
            html: text(body, "contentType").eq_ignore_ascii_case("html"),
            files,
            partial: false,
            unsubscribe: list_headers(&msg["internetMessageHeaders"]),
            list_checked: true,
        })
    }

    /// Outlook only reveals an inline image's content ID together with its bytes.
    pub async fn outlook_image(&self, id: &str, file: &FileRef) -> Result<(String, Vec<u8>)> {
        let part = self.get(&format!("{}/attachments/{}", message(id), escape(&file.id))).await?;
        let bytes = decode_base64(text(&part, "contentBytes").as_bytes());
        Ok((text(&part, "contentId").trim_matches(['<', '>']).into(), bytes))
    }

    // Gmail.

    async fn check_gmail(&self, id: &str) -> Result<Option<Mail>> {
        let x = self
            .get(&format!("{}?format=metadata&metadataHeaders=From&metadataHeaders=Subject", message(id)))
            .await?;
        let labels: HashSet<&str> = items(&x["labelIds"]).iter().filter_map(Value::as_str).collect();
        let any = |names: &[&str]| names.iter().any(|n| labels.contains(n));
        if !any(&["INBOX", "SPAM"]) || any(&["SENT", "DRAFT", "TRASH"]) {
            return Ok(None);
        }
        // A repeated header is ambiguous, so treat it as absent.
        let header = |key: &str| {
            let mut values =
                items(&x["payload"]["headers"]).iter().filter(|h| text(h, "name").eq_ignore_ascii_case(key));
            match (values.next(), values.next()) {
                (Some(h), None) => text(h, "value"),
                _ => "",
            }
        };
        let (name, address) = sender(header("From"));
        Ok(Some(Mail {
            owner: self.account.key.clone(),
            id: id.into(),
            name,
            address,
            subject: header("Subject").into(),
            time: number(&x["internalDate"]).ok_or_else(|| Error::missing("internalDate"))?,
            spam: labels.contains("SPAM"),
            seen: !labels.contains("UNREAD"),
        }))
    }

    async fn fetch(
        &self,
        db: &Store,
        ids: BTreeSet<String>,
        key: &str,
        cursor: &str,
        hooks: &SyncHooks<'_>,
    ) -> Result<()> {
        let rows: Vec<_> = stream::iter(ids)
            .map(|id| async move { Ok::<_, Error>((id.clone(), self.check(&id).await?)) })
            .buffer_unordered(5)
            .try_collect()
            .await?;
        self.commit(db, &rows, key, cursor)?;
        if !rows.is_empty() {
            (hooks.changed)();
        }
        Ok(())
    }

    async fn sync_gmail(&self, db: &Store, more: bool, hooks: &SyncHooks<'_>) -> Result<()> {
        let owner = &self.account.key;
        let known = match db.get::<String>(owner, "history") {
            None => false,
            Some(history) => match self.gmail_history(db, &history, hooks).await {
                Err(Error::Http(404)) => {
                    // The history expired. Rebuild the cache from the beginning.
                    db.atomic(|| {
                        for key in ["history", "INBOX", "SPAM"] {
                            db.drop_key(owner, key)?;
                        }
                        db.run("DELETE FROM mail WHERE owner=?", [owner])?;
                        db.run("DELETE FROM data WHERE owner=? AND k LIKE 'body/%'", [owner])
                    })?;
                    false
                }
                result => result.map(|()| true)?,
            },
        };
        if !known {
            let profile = self.get("profile").await?;
            db.put(owner, "history", text(&profile, "historyId"))?;
        }
        *self.history.lock() = db.get(owner, "history").map(|start| (start, HashSet::new()));
        tokio::try_join!(
            self.sync_label(db, "INBOX", more, hooks),
            self.sync_label(db, "SPAM", more, hooks)
        )?;
        Ok(())
    }

    /// IDs of messages that changed after the last sync, or `None` if that is unknown.
    async fn changed_since_sync(&self) -> Result<Option<HashSet<String>>> {
        let Some((mut start, mut changed)) = self.history.lock().clone() else { return Ok(None) };
        let from = start.clone();
        let mut next = String::new();
        loop {
            let page = match self.get(&format!("history?startHistoryId={from}{next}")).await {
                Err(Error::Http(404)) => return Ok(None),
                page => page?,
            };
            for h in items(&page["history"]) {
                for m in items(&h["messages"]) {
                    changed.insert(id(m)?);
                }
            }
            match page["nextPageToken"].as_str() {
                Some(token) => next = format!("&pageToken={}", escape(token)),
                None => {
                    start = required(&page, "historyId")?.as_str().unwrap_or(&start).into();
                    break;
                }
            }
        }
        *self.history.lock() = Some((start, changed.clone()));
        Ok(Some(changed))
    }

    async fn gmail_history(&self, db: &Store, history: &str, hooks: &SyncHooks<'_>) -> Result<()> {
        let mut next = String::new();
        loop {
            let page = self.get(&format!("history?startHistoryId={history}{next}")).await?;
            let ids = items(&page["history"])
                .iter()
                .flat_map(|h| items(&h["messages"]))
                .map(id)
                .collect::<Result<_>>()?;
            let token = page["nextPageToken"].as_str();
            // Only the last page advances the cursor, so an interrupted run starts over.
            let cursor = match token {
                Some(_) => history,
                None => required(&page, "historyId")?.as_str().unwrap_or(history),
            };
            self.fetch(db, ids, "history", cursor, hooks).await?;
            match token {
                Some(token) => next = format!("&pageToken={}", escape(token)),
                None => return Ok(()),
            }
        }
    }

    async fn sync_label(&self, db: &Store, label: &str, more: bool, hooks: &SyncHooks<'_>) -> Result<()> {
        // `None` means never listed. An empty token means everything has been listed.
        let mut token: Option<String> = db.get(&self.account.key, label);
        if token.as_deref() == Some("") || token.is_some() && !more && !(hooks.scan)() {
            return Ok(());
        }
        let path = format!("messages?includeSpamTrash=true&maxResults=50&labelIds={label}");
        loop {
            let page = match &token {
                None => self.get(&path).await?,
                Some(t) => match self.get(&format!("{path}&pageToken={}", escape(t))).await {
                    Err(Error::Http(400)) => {
                        db.drop_key(&self.account.key, label)?;
                        self.get(&path).await?
                    }
                    page => page?,
                },
            };
            let next = text(&page, "nextPageToken").to_string();
            let ids = items(&page["messages"]).iter().map(id).collect::<Result<_>>()?;
            self.fetch(db, ids, label, &next, hooks).await?;
            if next.is_empty() || !(hooks.scan)() {
                return Ok(());
            }
            token = Some(next);
        }
    }

    /// Gmail's field filters apply to every sibling at one depth of the message tree.
    async fn gmail_part(&self, id: &str, part: &str, depth: usize) -> Result<Option<Vec<u8>>> {
        let mask = (0..depth).fold("partId,body/data".into(), |m, _| format!("parts({m})"));
        let fields = escape(&format!("payload({mask})"));
        let page = self.get(&format!("{}?format=full&fields={fields}", message(id))).await?;
        let found = walk(required(&page, "payload")?)
            .into_iter()
            .find(|(p, level)| *level == depth && text(p, "partId") == part);
        found.filter(|(p, _)| !p["body"]["data"].is_null()).map(|(p, _)| data(&p["body"])).transpose()
    }

    async fn gmail_body(&self, id: &str, bundled: bool) -> Result<Preview> {
        // Inspect the tree without data before requesting only the text level.
        const PART: &str = "partId,mimeType,filename,headers,body(size,attachmentId)";
        let tree = (0..12).fold(PART.to_string(), |t, _| format!("{PART},parts({t})"));
        let fields = escape(&format!("snippet,payload({tree})"));
        let msg = self.get(&format!("{}?format=full&fields={fields}", message(id))).await?;
        let parts = walk(required(&msg, "payload")?);
        let unsubscribe = list_headers(&msg["payload"]["headers"]);
        let files = parts
            .iter()
            .filter(|(p, _)| {
                !is_text(p) && p["parts"].is_null() && !text(p, "mimeType").starts_with("multipart/")
            })
            .map(|(p, level)| FileRef {
                id: match p["body"]["attachmentId"].as_str() {
                    Some(id) => id.into(),
                    None => format!("inline:{}", text(p, "partId")),
                },
                name: Some(text(p, "filename")).filter(|n| !n.is_empty()).unwrap_or("attachment").into(),
                size: p["body"]["size"].as_i64().unwrap_or(0),
                encoding: level.to_string(),
                cid: Some(part_header(p, "Content-ID").trim_matches(['<', '>']).into()),
                mime: p["mimeType"].as_str().map(Into::into),
            })
            .collect();
        let mut texts: Vec<_> = parts.iter().filter(|(p, _)| is_text(p)).collect();
        texts.sort_by_key(|(p, _)| p["mimeType"] != "text/html");
        for &&(p, depth) in &texts {
            let bytes = if let Some(attachment) = p["body"]["attachmentId"].as_str() {
                let path = format!("{}/attachments/{}", message(id), escape(attachment));
                data(&self.get(&path).await?)?
            } else {
                let has_neighbors = parts.iter().any(|(other, level)| {
                    *level == depth
                        && !is_text(other)
                        && other["body"]["attachmentId"].is_null()
                        && other["parts"].is_null()
                });
                if has_neighbors && !bundled {
                    continue;
                }
                match self.gmail_part(id, text(p, "partId"), depth).await? {
                    Some(bytes) => bytes,
                    None => continue,
                }
            };
            let content_type = part_header(p, "Content-Type").to_lowercase();
            let label = content_type.split_once("charset=").map(|(_, rest)| {
                rest.trim_start_matches(['"', '\'']).split(['"', '\'', ';', ' ']).next().unwrap_or("")
            });
            return Ok(Preview {
                text: charset(label).decode(&bytes).0.into(),
                html: p["mimeType"] == "text/html",
                files,
                partial: false,
                unsubscribe,
                list_checked: true,
            });
        }
        Ok(Preview {
            text: html_escape::decode_html_entities(msg["snippet"].as_str().unwrap_or("No readable text."))
                .into(),
            html: false,
            files,
            partial: !bundled && !texts.is_empty(),
            unsubscribe,
            list_checked: true,
        })
    }
}

fn walk(root: &Value) -> Vec<(&Value, usize)> {
    fn visit<'a>(node: &'a Value, depth: usize, out: &mut Vec<(&'a Value, usize)>) {
        out.push((node, depth));
        for part in items(&node["parts"]) {
            visit(part, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    visit(root, 0, &mut out);
    out
}

fn part_header<'a>(part: &'a Value, key: &str) -> &'a str {
    header(&part["headers"], key)
}

fn list_headers(headers: &Value) -> Option<crate::mail::Unsubscribe> {
    let [addresses, post] = unsubscribe::HEADERS.map(|key| header(headers, key));
    unsubscribe::parse(addresses, post)
}

fn header<'a>(headers: &'a Value, key: &str) -> &'a str {
    items(headers)
        .iter()
        .find(|h| text(h, "name").eq_ignore_ascii_case(key))
        .map(|h| text(h, "value"))
        .unwrap_or_default()
}

fn is_text(part: &Value) -> bool {
    matches!(text(part, "mimeType"), "text/html" | "text/plain")
        && text(part, "filename").is_empty()
        && !part_header(part, "Content-Disposition").to_lowercase().starts_with("attachment")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mail::Rule, remote::cleanup};
    use std::sync::Arc;

    #[derive(Default)]
    struct Log {
        writes: Vec<String>,
        downloads: usize,
    }

    fn graph(id: &str) -> Value {
        json!({"id": id, "parentFolderId": id, "isRead": id == "j",
            "receivedDateTime": "2026-01-02T03:04:05Z",
            "from": {"emailAddress": {"address": "block@example.org"}}})
    }

    fn respond(log: &Mutex<Log>, method: &str, url: &str, body: &str) -> (u16, Vec<u8>) {
        let has = |s: &str| url.contains(s);
        let last = url.split('?').next().unwrap().rsplit('/').next().unwrap();
        let value = if method != "GET" {
            log.lock().writes.push(format!("{url} {body}"));
            json!({})
        } else if has("/attachments/") {
            log.lock().downloads += 1;
            if has("/$value") {
                return (200, b"abc".into());
            }
            json!({"data": "YWJj"})
        } else if has("/messages/graph?") {
            assert!(
                has("$select=body,internetMessageHeaders&")
                    && has("attachments($select=id,name,size,isInline,contentType)")
            );
            json!({"body": {"contentType": "html", "content": "<b>Hello</b>"},
                "internetMessageHeaders": [{"name": "List-Unsubscribe", "value": "<https://example.org/u>"}],
                "attachments": [{"id": "A", "name": "a.pdf", "size": 3}]})
        } else if has("/messages/gtext?") || has("/messages/bundled?") {
            let bundled = has("/bundled?");
            let fields = percent_encoding::percent_decode_str(url).decode_utf8().unwrap();
            if fields.contains("body/data") {
                assert!(!bundled, "inline files requested without consent");
                json!({"payload": {"parts": [{"partId": "0", "body": {"data": "SGVsbG8"}}]}})
            } else {
                assert!(fields.contains("body(size,attachmentId)"));
                let attachment = if bundled { Value::Null } else { json!("A") };
                json!({"snippet": "preview &amp; more", "payload": {"mimeType": "multipart/mixed",
                    "headers": [{"name": "List-Unsubscribe", "value": "<mailto:u@example.org>, <https://example.org/u>"},
                        {"name": "List-Unsubscribe-Post", "value": "List-Unsubscribe=One-Click"}],
                    "parts": [
                    {"partId": "0", "mimeType": "text/plain", "body": {"size": 5}},
                    {"partId": "1", "mimeType": "application/pdf", "filename": "a.pdf",
                        "body": {"size": 3, "attachmentId": attachment}}]}})
            }
        } else if has("/messages/incomplete?") {
            json!({"labelIds": ["INBOX"], "parentFolderId": "i", "id": "incomplete"})
        } else if has("/messages/sent?") {
            json!({"id": "sent", "parentFolderId": "i", "receivedDateTime": "invalid",
                "sentDateTime": "2026-01-02T03:04:05Z"})
        } else if has("/messages/created?") {
            json!({"id": "created", "parentFolderId": "i", "createdDateTime": "2026-01-02T03:04:05Z"})
        } else if url.ends_with("/profile") {
            json!({"historyId": "1"})
        } else if has("/history?") {
            json!({"historyId": "2", "history": [{"messages": [{"id": "late"}]}]})
        } else if has("labelIds=") {
            assert!(has("includeSpamTrash=true"));
            if has("pageToken=") {
                json!({"messages": [{"id": "older"}]})
            } else if has("SPAM") {
                json!({"messages": [{"id": "junk"}, {"id": "deleted"}]})
            } else {
                json!({"messages": [{"id": "first"}], "nextPageToken": "two"})
            }
        } else if has("format=metadata") {
            let labels = match last {
                "first" => json!(["INBOX", "UNREAD"]),
                "deleted" => json!(["TRASH"]),
                "junk" => json!(["SPAM"]),
                "gone" => return (404, vec![]),
                _ => json!(["INBOX"]),
            };
            json!({"labelIds": labels, "internalDate": "100",
                "payload": {"headers": [{"name": "From", "value": "Test <block@example.org>"}]}})
        } else if has("/mailFolders/") {
            let id = if has("junkemail") { "j" } else { "i" };
            if has("/delta?expired") {
                return (410, vec![]);
            } else if has("/delta?") {
                let item = if id == "i" {
                    json!({"id": id, "parentFolderId": id, "isRead": false})
                } else {
                    graph(id)
                };
                json!({"@odata.deltaLink": format!("{GRAPH}mailFolders/{id}/messages/delta?next"), "value": [item]})
            } else {
                json!({"id": id})
            }
        } else if has("/messages/") {
            graph(last)
        } else {
            panic!("{url}")
        };
        (200, value.to_string().into())
    }

    fn fixture() -> (WebMailbox, WebMailbox, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let open = |key: &str| {
            let account = Account { key: key.into(), google: key == "g", ..Default::default() };
            let log = log.clone();
            WebMailbox {
                fake: Some(Arc::new(move |m, u, b| respond(&log, m, u, b))),
                ..WebMailbox::new(account, "fake".into())
            }
        };
        (open("g"), open("o"), log)
    }

    #[tokio::test]
    async fn bodies_and_downloads() {
        let (g, o, log) = fixture();
        let html = o.body("graph", false).await.unwrap();
        assert!(html.html && html.files[0].size == 3 && html.text == "<b>Hello</b>");
        let plain = g.body("gtext", false).await.unwrap();
        assert!(plain.text == "Hello" && plain.files.len() == 1 && plain.files[0].name == "a.pdf");
        let bundle = g.body("bundled", false).await.unwrap();
        assert!(bundle.partial && bundle.text == "preview & more" && log.lock().downloads == 0);
        assert_eq!(o.download("graph", &html.files[0]).await.unwrap(), b"abc");
        assert_eq!(g.download("gtext", &plain.files[0]).await.unwrap(), b"abc");
        assert_eq!(log.lock().downloads, 2);
        let list = |p: &Preview| p.unsubscribe.as_ref().map(|u| (u.url.clone(), u.one_click)).unwrap();
        assert_eq!(list(&html), ("https://example.org/u".into(), false));
        assert_eq!(list(&plain), ("https://example.org/u".into(), true));
        assert_eq!(g.body("incomplete", false).await, Err(Error::missing("payload")));
    }

    #[tokio::test]
    async fn incomplete_metadata() {
        let (g, o, _) = fixture();
        assert_eq!(g.check("incomplete").await, Err(Error::missing("internalDate")));
        assert_eq!(g.check("gone").await, Ok(None));
        assert_eq!(o.check("incomplete").await.unwrap().unwrap().time, UNKNOWN_TIME);
        let expected = timestamp(&json!("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(o.check("sent").await.unwrap().unwrap().time, expected);
        assert_eq!(o.check("created").await.unwrap().unwrap().time, expected);
    }

    #[tokio::test]
    async fn sync_read_state_and_trash() {
        let db = Store::memory();
        let (g, o, log) = fixture();
        let count = || db.latest(10).unwrap().len();
        let hooks = |scan: bool| SyncHooks { changed: &|| {}, scan: if scan { &|| true } else { &|| false } };
        g.sync(&db, false, &hooks(false)).await.unwrap();
        assert_eq!(count(), 2, "inbox and spam without trash");
        g.sync(&db, false, &hooks(true)).await.unwrap();
        assert_eq!(count(), 4, "history and older pages");
        o.sync(&db, false, &hooks(false)).await.unwrap();
        let all = db.latest(10).unwrap();
        assert!(all.len() == 6 && all.iter().filter(|m| m.spam).count() == 2);
        // The partial update was completed before the cursor advanced.
        let restored = all.iter().find(|m| m.id == "i").unwrap();
        assert!(restored.address == "block@example.org" && restored.time > 100);
        assert!(db.get::<String>("o", "delta/inbox").unwrap().ends_with("?next"));
        let unread: Vec<_> = all.iter().filter(|m| !m.seen).map(|m| m.id.as_str()).collect();
        assert_eq!(unread, ["i", "first"]);

        db.confirm("g", "first", false).unwrap();
        db.save(&g.check("first").await.unwrap().unwrap()).unwrap();
        assert!(db.latest(10).unwrap().iter().any(|m| m.id == "first" && !m.seen), "server wins");
        g.mark_read("first").await.unwrap();
        o.mark_read("i").await.unwrap();
        {
            let mut log = log.lock();
            assert!(log.writes[0].ends_with("/modify {\"removeLabelIds\":[\"UNREAD\"]}"));
            assert!(log.writes[1].ends_with("/i {\"isRead\":true}"));
            log.writes.clear();
        }

        let rule = Rule::new("example.org", "*");
        db.put("rules", &rule.key(), &rule).unwrap();
        for mailbox in [&g, &o] {
            let account = mailbox.account.clone();
            cleanup(&db, &account, &[], &mut &*mailbox, &|_| {}).await.unwrap();
        }
        let writes = &log.lock().writes;
        let batch: Vec<_> = writes.iter().filter(|w| w.contains("/messages/batchModify ")).collect();
        assert!(batch.len() == 1 && batch[0].contains("\"addLabelIds\":[\"TRASH\"]"));
        assert!(["first", "older", "junk", "late"].iter().all(|id| batch[0].contains(id)));
        assert_eq!(writes.iter().filter(|w| w.contains("/move ") && w.contains("deleteditems")).count(), 2);
        assert_eq!((count(), db.rules()[0].count), (0, 6));
    }

    #[tokio::test]
    async fn gmail_group_checks_ask_only_about_changed_messages() {
        let (g, ..) = fixture();
        let cached = |id: &str| Mail { id: id.into(), subject: "cached".into(), ..Default::default() };
        let mails = [cached("deleted"), cached("late")];
        // Without a sync in between, nothing is known about the cached state.
        assert_eq!(g.check_all(&mails).await.unwrap()[0], None);
        g.sync(&Store::memory(), false, &SyncHooks { changed: &|| {}, scan: &|| false }).await.unwrap();
        let live = g.check_all(&mails).await.unwrap();
        assert_eq!(live[0].as_ref().unwrap().subject, "cached");
        assert_eq!(live[1].as_ref().unwrap().subject, "", "changed, so read again");
    }

    #[tokio::test]
    async fn expired_outlook_cursor_rebuilds_the_folder() {
        let db = Store::memory();
        let (_, o, _) = fixture();
        let hooks = SyncHooks { changed: &|| {}, scan: &|| false };
        db.put("o", "serverReads", &true).unwrap();
        db.put("o", "delta/inbox", &format!("{GRAPH}mailFolders/i/messages/delta?expired")).unwrap();
        for (id, spam) in [("stale", false), ("kept", true)] {
            db.save(&Mail { owner: "o".into(), id: id.into(), spam, ..Default::default() }).unwrap();
        }
        o.sync(&db, false, &hooks).await.unwrap();
        let ids: HashSet<_> = db.latest(10).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["kept", "i", "j"].map(String::from).into());
    }
}
