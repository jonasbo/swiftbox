//! The mail model. Field names on disk match the original app, so its cache can be imported.

use crate::domain;
use base64::Engine;
use serde::{Deserialize, Serialize};

/// Marks mail without any usable timestamp.
pub const UNKNOWN_TIME: i64 = -62_135_596_800_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Account {
    pub key: String,
    pub email: String,
    pub google: bool,
    pub client: String,
    pub secret: String,
    pub demo: bool,
    pub personal_only: bool,
    pub imap: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Rule {
    /// The sender's domain. Rules of older versions hold one full address instead.
    pub address: String,
    /// An account key, or `*` for every account except the sample.
    pub scope: String,
    pub count: u64,
    /// Only mail older than this many days. Zero means all mail.
    pub days: u32,
}

impl Rule {
    pub fn new(address: &str, scope: &str) -> Self {
        Self { address: address.into(), scope: scope.into(), ..Default::default() }
    }
    pub fn key(&self) -> String {
        format!("{}|{}", self.scope, self.address)
    }
    pub fn applies(&self, a: &Account) -> bool {
        self.scope == a.key || self.scope == "*" && !a.demo
    }
    /// Whether the rule is about this sender.
    pub fn covers(&self, address: &str) -> bool {
        if self.is_exact() {
            return address == self.address;
        }
        !self.address.is_empty() && address.ends_with(&self.address) && domain::of(address) == self.address
    }
    pub fn is_exact(&self) -> bool {
        self.address.contains('@')
    }
    /// The newest time that is old enough for this rule.
    pub fn cutoff(&self) -> Option<i64> {
        cutoff(self.days)
    }
    pub fn matches(&self, a: &Account, m: &Mail) -> bool {
        self.applies(a)
            && a.key == m.owner
            && self.covers(&m.address)
            // Undated mail may be new, so only rules without an age match it.
            && self.cutoff().is_none_or(|t| m.time > UNKNOWN_TIME && m.time <= t)
    }
    /// Whether this rule makes `other` pointless.
    pub fn replaces(&self, other: &Rule) -> bool {
        (self.scope == other.scope || self.scope == "*")
            && self.days <= other.days
            && (self.address == other.address || self.covers(&other.address))
    }
}

/// The newest time that is more than `days` old, or `None` without an age limit.
pub fn cutoff(days: u32) -> Option<i64> {
    (days > 0).then(|| chrono::Utc::now().timestamp_millis() - i64::from(days) * 86_400_000)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Mail {
    pub owner: String,
    pub id: String,
    pub name: String,
    pub address: String,
    pub subject: String,
    pub time: i64,
    pub spam: bool,
    /// Stored in its own column.
    #[serde(skip)]
    pub seen: bool,
}

impl Mail {
    pub fn key(&self) -> (String, String) {
        (self.owner.clone(), self.id.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub size: i64,
    pub encoding: String,
    /// `Some("")` marks an inline Outlook file whose content ID is only known after download.
    pub cid: Option<String>,
    #[serde(rename = "Type")]
    pub mime: Option<String>,
}

impl FileRef {
    /// A file name without directories, control characters or direction overrides.
    pub fn display_name(&self) -> String {
        let leaf = self.name.rsplit(['/', '\\']).next().unwrap_or_default();
        let clean: String =
            leaf.chars().filter(|&c| !c.is_control() && !is_format(c) && !"<>:\"|?*".contains(c)).collect();
        match clean.trim().trim_end_matches('.') {
            "" => "attachment.bin".into(),
            name => name.into(),
        }
    }
    pub fn extension(&self) -> String {
        let name = self.display_name();
        name.rfind('.').map(|i| name[i..].to_lowercase()).unwrap_or_default()
    }
}

/// Unicode category Cf: invisible characters that can disguise a file name.
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x890..=0x891 | 0x8E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB
        | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0001 | 0xE0020..=0xE007F)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Preview {
    pub text: String,
    pub html: bool,
    pub files: Vec<FileRef>,
    /// Only a snippet: the full text comes bundled with other files.
    pub partial: bool,
    pub unsubscribe: Option<Unsubscribe>,
    /// Previews cached by older versions never looked for a way to unsubscribe.
    pub list_checked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Unsubscribe {
    pub url: String,
    /// The sender accepts a single request, without a web page.
    pub one_click: bool,
}

/// Parses a From header that names exactly one mailbox into (display name, address).
/// Anything malformed or ambiguous yields empty strings, so no rule can match it.
pub fn sender(raw: &str) -> (String, String) {
    parse_sender(raw).unwrap_or_default()
}

fn parse_sender(raw: &str) -> Option<(String, String)> {
    if raw.contains(['\r', '\n', '\0']) {
        return None;
    }
    let mut name = String::new();
    let mut address: Option<String> = None;
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '(' => {
                let mut depth = 1;
                while depth > 0 {
                    match chars.next()? {
                        '\\' => {
                            chars.next()?;
                        }
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                }
            }
            '"' if address.is_none() => {
                quoted = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => name.push(guard(chars.next()?)),
                        c => name.push(guard(c)),
                    }
                }
            }
            '<' if address.is_none() => {
                let mut inner = String::new();
                loop {
                    match chars.next()? {
                        '>' => break,
                        c => inner.push(c),
                    }
                }
                address = Some(inner.trim().into());
            }
            c if c.is_whitespace() => {
                if address.is_none() {
                    name.push(' ');
                }
            }
            _ if address.is_some() => return None,
            '<' | '>' | ',' | ';' | ':' | ')' | '\\' | '[' | ']' => return None,
            c => name.push(c),
        }
    }
    let (name, address) = match address {
        Some(address) if !name.contains('@') => (unguard(&decode_words(name.trim())), address),
        Some(_) => return None,
        None if quoted => return None,
        None => (String::new(), name.trim().to_string()),
    };
    Some((name, normalize(&address)?))
}

// Private-use stand-in for an `@` inside a quoted display name.
fn guard(c: char) -> char {
    if c == '@' { '\u{F8FF}' } else { c }
}
fn unguard(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").replace('\u{F8FF}', "@")
}

/// Domains are case-insensitive. The local part is kept exactly as sent.
fn normalize(address: &str) -> Option<String> {
    let (local, domain) = address.split_once('@')?;
    let dotted = |s: &str| {
        s.split('.').all(|atom| {
            !atom.is_empty()
                && !atom
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || "()<>[]:;@\\,\"\u{F8FF}".contains(c))
        })
    };
    (dotted(local) && dotted(domain)).then(|| format!("{local}@{}", domain.to_lowercase()))
}

pub fn charset(label: Option<&str>) -> &'static encoding_rs::Encoding {
    label.and_then(|l| encoding_rs::Encoding::for_label(l.trim().as_bytes())).unwrap_or(encoding_rs::UTF_8)
}

/// Decodes RFC 2047 encoded words such as `=?utf-8?B?…?=`.
pub fn decode_words(text: &str) -> String {
    let mut out = String::new();
    let mut pending: Option<(String, Vec<u8>)> = None;
    let mut rest = text;
    fn flush(out: &mut String, pending: &mut Option<(String, Vec<u8>)>) {
        if let Some((label, bytes)) = pending.take() {
            out.push_str(&charset(Some(&label)).decode(&bytes).0);
        }
    }
    while let Some(start) = rest.find("=?") {
        let Some((label, bytes, end)) = encoded_word(&rest[start..]) else {
            flush(&mut out, &mut pending);
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            continue;
        };
        let gap = &rest[..start];
        // Whitespace between two encoded words is not part of the text.
        if pending.is_none() || !gap.trim().is_empty() {
            flush(&mut out, &mut pending);
            out.push_str(gap);
        }
        match &mut pending {
            // A character may be split across words, so join the bytes before decoding.
            Some((last, joined)) if last.eq_ignore_ascii_case(&label) => joined.extend(bytes),
            _ => {
                flush(&mut out, &mut pending);
                pending = Some((label, bytes));
            }
        }
        rest = &rest[start + end..];
    }
    flush(&mut out, &mut pending);
    out.push_str(rest);
    out
}

fn encoded_word(s: &str) -> Option<(String, Vec<u8>, usize)> {
    let mut parts = s[2..].splitn(3, '?');
    let (label, kind, tail) = (parts.next()?, parts.next()?, parts.next()?);
    let body = &tail[..tail.find("?=")?];
    let end = 2 + label.len() + 1 + kind.len() + 1 + body.len() + 2;
    let label = label.split('*').next()?;
    if label.is_empty() || label.contains(char::is_whitespace) {
        return None;
    }
    let bytes = match kind {
        "B" | "b" => decode_base64(body.as_bytes()),
        "Q" | "q" => {
            let raw = body.replace('_', " ").into_bytes();
            let mut bytes = Vec::new();
            let mut i = 0;
            while i < raw.len() {
                let hex = (raw[i] == b'=')
                    .then(|| raw.get(i + 1..i + 3))
                    .flatten()
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                bytes.push(hex.unwrap_or(raw[i]));
                i += if hex.is_some() { 3 } else { 1 };
            }
            bytes
        }
        _ => return None,
    };
    Some((label.into(), bytes, end))
}

/// Accepts line breaks, either alphabet and missing padding.
pub fn decode_base64(data: &[u8]) -> Vec<u8> {
    use base64::{alphabet, engine};
    const ENGINE: engine::GeneralPurpose = engine::GeneralPurpose::new(
        &alphabet::STANDARD,
        engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(engine::DecodePaddingMode::RequireNone),
    );
    let mut clean: Vec<u8> = data
        .iter()
        .filter_map(|&b| match b {
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            b if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' => Some(b),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    ENGINE.decode(clean).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: &str = "offers@example.org";

    #[test]
    fn senders_match_exactly_or_not_at_all() {
        assert_eq!(sender("Shop <offers@EXAMPLE.ORG>"), ("Shop".into(), FROM.into()));
        assert_eq!(sender("offers@example.org (Shop)").1, FROM);
        for other in [
            "offers+1@example.org",
            "Offers@example.org",
            "offers@example.org.invalid",
            "offers@news.example.org",
            "deals@example.org",
            "off.ers@example.org",
            "offers@example.org, b@y.org",
            "offers@example.org\r\nFrom: a@b.com",
            "offers@example.org <other@example.org>",
            "other@example.org <offers@example.org>",
            "Shop <offers@example.org> <b@y.org>",
            "Shop <offers@example.org> trailing",
            "team: offers@example.org;",
            "\"offers\"@example.org",
            "\"offers@example.org\"",
            "offers@example.org@y.org",
            "of fers@example.org",
            "<offers@example.org",
            "",
        ] {
            assert_ne!(sender(other).1, FROM, "{other:?}");
        }
    }

    #[test]
    fn display_names_are_decoded_after_the_address_is_parsed() {
        assert_eq!(sender("\"Bell, Rowan\" <r@example.org>").0, "Bell, Rowan");
        assert_eq!(sender("\"a@b.com\" <r@example.org>"), ("a@b.com".into(), "r@example.org".into()));
        assert_eq!(sender("=?utf-8?Q?Ren=C3=A9_Bell?= <r@example.org>").0, "René Bell");
        // Encoded separators cannot introduce a second mailbox.
        assert_eq!(sender("=?utf-8?Q?a=40b.com=2C?= <r@example.org>").1, "r@example.org");
        assert_eq!(decode_words("=?utf-8?B?4oI=?= =?utf-8?B?rA==?= 5 =?x"), "€ 5 =?x");
        assert_eq!(decode_words("=?iso-8859-1?q?caf=E9?="), "café");
    }

    #[test]
    fn rules_respect_scope_and_sample() {
        let a = Account { key: "a".into(), ..Default::default() };
        let b = Account { key: "b".into(), google: true, ..a.clone() };
        let all = Rule::new(FROM, "*");
        assert!(!Rule::new(FROM, "a").applies(&b) && all.applies(&b));
        assert!(!all.applies(&Account { demo: true, ..a }));
    }

    #[test]
    fn rules_cover_a_whole_domain_but_no_lookalikes() {
        let rule = Rule::new("example.org", "*");
        for sender in [FROM, "Deals+1@example.org", "x@news.example.org"] {
            assert!(rule.covers(sender), "{sender}");
        }
        for sender in ["x@notexample.org", "x@example.org.invalid", "x@example.com", "example.org", ""] {
            assert!(!rule.covers(sender), "{sender}");
        }
        assert!(!Rule::new("", "*").covers("") && !Rule::new("", "*").covers(FROM));
        // Rules of older versions stay as narrow as they were.
        let exact = Rule::new(FROM, "*");
        assert!(exact.covers(FROM) && !exact.covers("deals@example.org"));
        assert!(rule.replaces(&exact) && !exact.replaces(&rule));
        assert!(
            rule.replaces(&Rule::new("example.org", "a")) && !Rule::new("example.org", "a").replaces(&rule)
        );
        assert!(!Rule { days: 30, ..rule }.replaces(&exact));
    }

    #[test]
    fn rules_can_wait_until_mail_is_old() {
        let a = Account { key: "a".into(), ..Default::default() };
        let rule = Rule { days: 30, ..Rule::new("example.org", "*") };
        let aged = |days: i64| Mail {
            owner: "a".into(),
            address: FROM.into(),
            time: chrono::Utc::now().timestamp_millis() - days * 86_400_000,
            ..Default::default()
        };
        assert!(rule.matches(&a, &aged(31)) && !rule.matches(&a, &aged(29)));
        assert!(!rule.matches(&a, &Mail { time: UNKNOWN_TIME, ..aged(0) }), "undated");
        assert!(Rule { days: 0, ..rule }.matches(&a, &aged(0)));
    }

    #[test]
    fn attachment_labels_strip_direction_overrides_and_paths() {
        let name = |s: &str| FileRef { name: s.into(), ..Default::default() }.display_name();
        assert_eq!(name("../invoice\u{202e}fdp.exe"), "invoicefdp.exe");
        assert_eq!(name("C:\\x\\a?.txt. "), "a.txt");
        assert_eq!(name("..."), "attachment.bin");
    }
}
