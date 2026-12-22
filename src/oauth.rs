//! Browser sign-in for Microsoft and Google with PKCE, and the app registrations it needs.

use crate::{
    error::{Error, Result},
    mail::{Account, decode_base64},
    store::Store,
    web::CLIENT,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
const MICROSOFT_SCOPE: &str =
    "https://graph.microsoft.com/Mail.ReadWrite https://graph.microsoft.com/User.Read offline_access";

/// A desktop app registration with Microsoft or Google.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Registration {
    pub client: String,
    pub secret: String,
    pub personal_only: bool,
}

impl Registration {
    fn key(google: bool) -> &'static str {
        if google { "oauth.google" } else { "oauth.microsoft" }
    }

    pub fn microsoft(value: &str, personal_only: bool) -> Result<Self> {
        let id = value.trim().trim_matches(['{', '}']).to_lowercase();
        let groups: Vec<_> = id.split('-').map(str::len).collect();
        let valid = groups == [8, 4, 4, 4, 12]
            && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
            && id.bytes().any(|b| !matches!(b, b'0' | b'-'));
        if !valid {
            return Err(Error::new("Paste the Application (client) ID from the app overview."));
        }
        Ok(Self { client: id, secret: String::new(), personal_only })
    }

    pub fn google(json: &str) -> Result<Self> {
        let app = &serde_json::from_str::<Value>(json).unwrap_or_default()["installed"];
        let field = |key: &str| app[key].as_str().unwrap_or_default().trim().to_string();
        let (client, secret) = (field("client_id"), field("client_secret"));
        let valid = client.strip_suffix(".apps.googleusercontent.com").is_some_and(|id| !id.is_empty())
            && !client.contains(char::is_whitespace)
            && !secret.is_empty();
        if !valid {
            return Err(Error::new(
                "Choose the original JSON download for a Google Desktop app OAuth client.",
            ));
        }
        Ok(Self { client, secret, personal_only: false })
    }

    pub fn save(&self, db: &Store, google: bool) -> Result<()> {
        db.put("settings", Self::key(google), self)?;
        if !google {
            db.put("settings", "ms.audience.set", &true)?;
        }
        Ok(())
    }

    pub fn load(db: &Store, google: bool) -> Option<Self> {
        let accounts = db.accounts();
        let mut connected = accounts.iter().filter(|a| !a.imap && !a.demo && a.google == google);
        if let Some(saved) = db.get::<Self>("settings", Self::key(google)) {
            // Early versions saved the ID before the first sign-in, even if that failed.
            let untested = !google
                && db.get("settings", "ms.audience.set") != Some(true)
                && !connected.any(|a| a.client == saved.client);
            return Some(Self { personal_only: saved.personal_only || untested, ..saved });
        }
        let embedded = if google {
            Self::google(include_str!(concat!(env!("OUT_DIR"), "/google.desktop.json")))
        } else {
            Self::microsoft(include_str!(concat!(env!("OUT_DIR"), "/microsoft.client.txt")), true)
        };
        if let Ok(registration) = embedded {
            return Some(registration);
        }
        // Early versions stored a working registration per account, or only the bare ID.
        if let Some(a) = connected.next() {
            return Some(Self {
                client: a.client.clone(),
                secret: a.secret.clone(),
                personal_only: a.personal_only,
            });
        }
        let legacy = db.get::<String>("settings", "outlook").filter(|_| !google)?;
        Self::microsoft(&legacy, true).ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Token {
    access: String,
    refresh: String,
    /// Unix time in seconds.
    expires: i64,
}

fn authority(account: &Account) -> &'static str {
    if account.personal_only {
        "https://login.microsoftonline.com/consumers"
    } else {
        "https://login.microsoftonline.com/common"
    }
}

/// An access token for a connected account, refreshed when needed.
pub async fn token(account: &Account, db: &Store) -> Result<String> {
    // One refresh at a time: providers may rotate the refresh token.
    static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _gate = GATE.lock().await;
    let saved: Token = db
        .get(&account.key, "oauth")
        .or_else(|| legacy_token(account, db))
        .ok_or_else(|| Error::new("Sign-in is missing. Remove and reconnect this account."))?;
    if saved.expires > chrono::Utc::now().timestamp() + 120 {
        return Ok(saved.access);
    }
    let grant = [("grant_type", "refresh_token"), ("refresh_token", saved.refresh.as_str())];
    let fresh = request_token(account, &grant).await?;
    let fresh =
        Token { refresh: if fresh.refresh.is_empty() { saved.refresh } else { fresh.refresh }, ..fresh };
    db.save_token(&account.key, &fresh, false)?;
    Ok(fresh.access)
}

/// Finds the refresh token in the caches the original app's sign-in libraries wrote.
fn legacy_token(account: &Account, db: &Store) -> Option<Token> {
    let refresh = if account.google {
        let cache: Value = db.get(&account.key, "google")?;
        ["RefreshToken", "refresh_token"].iter().find_map(|k| cache[k].as_str())?.to_string()
    } else {
        let encoded: String = db.get(&account.key, "msal")?;
        let cache: Value = serde_json::from_slice(&decode_base64(encoded.as_bytes())).ok()?;
        let mut tokens = cache["RefreshToken"].as_object()?.values();
        tokens.find_map(|t| t["secret"].as_str())?.to_string()
    };
    Some(Token { refresh, ..Default::default() })
}

async fn request_token(account: &Account, grant: &[(&str, &str)]) -> Result<Token> {
    let url = if account.google {
        "https://oauth2.googleapis.com/token".to_string()
    } else {
        format!("{}/oauth2/v2.0/token", authority(account))
    };
    let extra =
        if account.google { ("client_secret", account.secret.as_str()) } else { ("scope", MICROSOFT_SCOPE) };
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", &account.client)
        .extend_pairs(grant)
        .append_pair(extra.0, extra.1)
        .finish();
    let response = CLIENT
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await?;
    let status = response.status();
    let answer: Value = serde_json::from_slice(&response.bytes().await?).unwrap_or_default();
    read_token(status.as_u16(), &answer)
}

fn read_token(status: u16, answer: &Value) -> Result<Token> {
    if let Some(code) = answer["error"].as_str() {
        return Err(match code {
            "invalid_grant" | "interaction_required" => {
                Error::new("Sign-in expired. Remove and reconnect this account.")
            }
            _ => Error::new(answer["error_description"].as_str().unwrap_or(code)),
        });
    }
    if status >= 400 {
        return Err(Error::Http(status));
    }
    let lifetime = answer["expires_in"].as_i64().unwrap_or(0);
    Ok(Token {
        access: answer["access_token"].as_str().ok_or_else(|| Error::missing("access token"))?.into(),
        refresh: answer["refresh_token"].as_str().unwrap_or_default().into(),
        expires: chrono::Utc::now().timestamp() + lifetime,
    })
}

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::new("No secure random numbers available."))?;
    Ok(BASE64_URL_SAFE_NO_PAD.encode(bytes))
}

pub fn new_key() -> Result<String> {
    random()
}

/// Signs in with the system browser and stages the token. Returns the access token.
pub async fn sign_in(account: &Account, db: &Store) -> Result<String> {
    let v4 = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = v4.local_addr()?.port();
    // Browsers may resolve localhost to either address.
    let v6 = TcpListener::bind(("::1", port)).await.ok();
    // Microsoft accepts any port on a registered http://localhost.
    let redirect =
        if account.google { format!("http://127.0.0.1:{port}") } else { format!("http://localhost:{port}") };
    let (state, verifier) = (random()?, random()?);
    open_browser(&sign_in_url(account, &redirect, &state, &verifier))?;
    let code = loop {
        let stream = tokio::select! {
            accepted = v4.accept() => accepted,
            accepted = async { v6.as_ref().unwrap().accept().await }, if v6.is_some() => accepted,
        }?
        .0;
        // Ignore stray connections. Only the browser with our state can finish the sign-in.
        let answer = tokio::time::timeout(Duration::from_secs(10), receive(stream, &state)).await;
        if let Ok(Some(result)) = answer {
            break result?;
        }
    };
    let grant = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("code_verifier", verifier.as_str()),
    ];
    let token = request_token(account, &grant).await?;
    if token.refresh.is_empty() {
        return Err(Error::new("The provider did not allow SwiftBox to stay signed in."));
    }
    db.save_token(&account.key, &token, true)?;
    Ok(token.access)
}

fn sign_in_url(account: &Account, redirect: &str, state: &str, verifier: &str) -> String {
    let base = if account.google {
        "https://accounts.google.com/o/oauth2/v2/auth".to_string()
    } else {
        format!("{}/oauth2/v2.0/authorize", authority(account))
    };
    let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("client_id", &account.client)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect)
        .append_pair("state", state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    if account.google {
        // Without a new consent Google leaves out the refresh token.
        query.append_pair("scope", GOOGLE_SCOPE);
        query.append_pair("access_type", "offline").append_pair("prompt", "select_account consent");
    } else {
        query.append_pair("scope", MICROSOFT_SCOPE).append_pair("prompt", "select_account");
    }
    format!("{base}?{}", query.finish())
}

/// Reads the browser's redirect. `None` means the request was not ours.
async fn receive(stream: TcpStream, state: &str) -> Option<Result<String>> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.ok()?;
    let result = read_redirect(&line, state);
    // Read the remaining headers, so closing does not reset the connection.
    let mut header = String::new();
    while stream.read_line(&mut header).await.is_ok_and(|n| n > 2) {
        header.clear();
    }
    let (status, text) = match &result {
        Some(Ok(_)) => ("200 OK", "Signed in. You can close this tab and return to SwiftBox."),
        Some(Err(_)) => ("200 OK", "Sign-in was not completed. Return to SwiftBox to try again."),
        None => ("404 Not Found", "Not found."),
    };
    let page = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(page.as_bytes()).await;
    let _ = stream.shutdown().await;
    result
}

fn read_redirect(line: &str, state: &str) -> Option<Result<String>> {
    let path = line.strip_prefix("GET ")?.split(' ').next()?;
    let query = path.split_once('?')?.1;
    let fields: HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    if fields.get("state")? != state {
        return None;
    }
    Some(match (fields.get("code"), fields.get("error")) {
        (Some(code), None) => Ok(code.clone()),
        (_, Some(error)) if error != "access_denied" => {
            Err(Error::new(fields.get("error_description").unwrap_or(error)))
        }
        _ => Err(Error::new("Sign-in was cancelled in the browser.")),
    })
}

/// Opens a web page in the default browser. Anything but HTTPS is refused.
pub fn open_browser(url: &str) -> Result<()> {
    let url = url::Url::parse(url).ok().filter(|u| u.scheme() == "https");
    let url = url.ok_or_else(|| Error::new("Only secure web links can be opened."))?;
    open::that_detached(url.as_str()).map_err(|_| Error::new("Could not open your browser."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    #[test]
    fn registrations_are_validated_saved_and_reused() {
        let db = Store::memory();
        assert_eq!((Registration::load(&db, false), Registration::load(&db, true)), (None, None));
        db.put("settings", "oauth.microsoft", &json!({"Client": ID, "Secret": ""})).unwrap();
        let upgraded = Registration::load(&db, false).unwrap();
        assert!(upgraded.personal_only && upgraded.client == ID, "previously failed sign-in");
        let ms = Registration::microsoft(&format!(" {} ", ID.to_uppercase()), false).unwrap();
        ms.save(&db, false).unwrap();
        assert_eq!(Registration::load(&db, false), Some(ms.clone()));
        let json =
            r#"{"installed":{"client_id":"test-001.apps.googleusercontent.com","client_secret":"fixture"}}"#;
        let google = Registration::google(json).unwrap();
        google.save(&db, true).unwrap();
        assert_eq!((Registration::load(&db, true), Registration::load(&db, false)), (Some(google), Some(ms)));
        for bad in
            ["invalid", "{}", r#"{"web":{}}"#, r#"{"installed":{"client_id":"invalid","client_secret":"x"}}"#]
        {
            assert!(Registration::google(bad).is_err());
        }
        for bad in ["not an ID", "00000000-0000-0000-0000-000000000000", ""] {
            assert!(Registration::microsoft(bad, true).is_err());
        }
    }

    #[test]
    fn imap_credentials_are_never_reused_for_oauth() {
        let db = Store::memory();
        let account = Account { key: "i".into(), secret: "fixture".into(), imap: true, ..Default::default() };
        db.put("accounts", "i", &account).unwrap();
        assert_eq!(Registration::load(&db, false), None);
    }

    #[test]
    fn sign_in_urls() {
        let mut a = Account { client: ID.into(), personal_only: true, ..Default::default() };
        let url = sign_in_url(&a, "http://localhost:5", "s", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert!(url.starts_with("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?"));
        // The example from RFC 7636.
        assert!(url.contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A5"));
        a.personal_only = false;
        assert!(sign_in_url(&a, "", "", "").starts_with("https://login.microsoftonline.com/common/"));
    }

    #[test]
    fn only_our_redirect_is_accepted() {
        let read = |path: &str| read_redirect(&format!("GET {path} HTTP/1.1\r\n"), "s1");
        assert_eq!(read("/?code=a%2Fb&state=s1"), Some(Ok("a/b".into())));
        assert_eq!(read("/?code=a&state=other"), None);
        assert_eq!(read("/favicon.ico"), None);
        assert!(matches!(read("/?error=access_denied&state=s1"), Some(Err(_))));
    }

    #[test]
    fn token_answers() {
        let ok = read_token(200, &json!({"access_token": "a", "expires_in": 3600})).unwrap();
        assert!(ok.access == "a" && ok.refresh.is_empty() && ok.expires > chrono::Utc::now().timestamp());
        let expired = read_token(400, &json!({"error": "invalid_grant"})).unwrap_err();
        assert!(expired.to_string().contains("reconnect"));
        assert_eq!(read_token(502, &Value::Null), Err(Error::Http(502)));
    }

    #[test]
    fn tokens_of_the_original_app_are_found() {
        let db = Store::memory();
        let cache =
            json!({"RefreshToken": {"x-login.windows.net-refreshtoken": {"secret": "ms"}}}).to_string();
        db.put("m", "msal", &base64::prelude::BASE64_STANDARD.encode(cache)).unwrap();
        db.put("g", "google", &json!({"AccessToken": "x", "RefreshToken": "goog"})).unwrap();
        let find = |key: &str| {
            let account = Account { key: key.into(), google: key == "g", ..Default::default() };
            legacy_token(&account, &db).unwrap().refresh
        };
        assert_eq!((find("m"), find("g")), ("ms".into(), "goog".into()));
    }
}
