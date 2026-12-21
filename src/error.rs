use std::fmt;

/// Every failure the app can show. `Display` is the text the user reads.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The mail server answered with this HTTP status.
    Http(u16),
    /// The request never got an answer.
    Offline,
    Timeout,
    Cancelled,
    /// The server refused the user name or password.
    Login,
    Message(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }
    pub fn missing(field: &str) -> Self {
        Self::Message(format!("Mail server returned incomplete data ({field}). Refresh and try again."))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Http(status) => write!(f, "The mail server answered with error {status}."),
            Self::Offline => write!(f, "Could not connect. Check your internet connection."),
            Self::Timeout => write!(f, "Request timed out. Try refreshing."),
            Self::Cancelled => write!(f, "Cancelled."),
            Self::Login => write!(f, "The mail server rejected the login."),
            Self::Message(text) => f.write_str(text.lines().next().unwrap_or_default()),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Message(format!("Local cache error: {e}"))
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::missing("response")
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::Message(e.to_string()),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() { Self::Timeout } else { Self::Offline }
    }
}
