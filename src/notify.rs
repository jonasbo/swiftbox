//! Windows notifications for new mail.

use crate::{app::Key, mail::Mail};

/// More new messages than this share one notification.
const SINGLE: usize = 3;

struct Note {
    /// The message to open on a click, if it is about one.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    mail: Option<Key>,
    title: String,
    text: String,
}

fn notes(mail: &[Mail]) -> Vec<Note> {
    if mail.len() <= SINGLE {
        // Oldest first, so the newest ends up on top.
        return mail
            .iter()
            .rev()
            .map(|m| Note { mail: Some(m.key()), title: name(m), text: subject(m) })
            .collect();
    }
    let mut names: Vec<String> = Vec::new();
    for name in mail.iter().map(name) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let text = clean(&names.join(", "));
    vec![Note { mail: None, title: format!("{} new messages", mail.len()), text }]
}

fn name(m: &Mail) -> String {
    [&m.name, &m.address]
        .map(|s| clean(s))
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("Unknown sender".into())
}

fn subject(m: &Mail) -> String {
    Some(clean(&m.subject)).filter(|s| !s.is_empty()).unwrap_or("(No subject)".into())
}

/// One line of limited length. Control characters are not allowed in the notification's XML.
fn clean(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}') { ' ' } else { c })
        .take(200)
        .collect();
    line.trim().into()
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn xml(note: &Note) -> String {
    let [title, text] = [&note.title, &note.text].map(|s| html_escape::encode_text(s));
    format!(
        "<toast><visual><binding template='ToastGeneric'><text>{title}</text><text>{text}</text></binding></visual></toast>"
    )
}

#[cfg(windows)]
pub use win::Notifier;

#[cfg(windows)]
mod win {
    use super::{Key, Mail, Note, notes, xml};
    use crate::platform::set_registry;
    use std::{collections::VecDeque, path::Path, sync::Arc};
    use windows::{
        Data::Xml::Dom::XmlDocument,
        Foundation::TypedEventHandler,
        UI::Notifications::{ToastNotification, ToastNotificationManager},
        core::{HSTRING, Result},
    };

    /// Names the app to Windows. An app without an installer registers this itself.
    const ID: &str = "jonasbo.swiftbox";
    /// Windows keeps only this many notifications per app.
    const KEPT: usize = 20;

    pub struct Notifier {
        click: Arc<dyn Fn(Option<Key>) + Send + Sync>,
        /// Clicks only arrive while the notification object exists.
        shown: VecDeque<ToastNotification>,
    }

    impl Notifier {
        pub fn new(folder: &Path, click: impl Fn(Option<Key>) + Send + Sync + 'static) -> Self {
            let key = format!(r"Software\Classes\AppUserModelId\{ID}");
            let icon = folder.join("notification.png");
            let _ = set_registry(&key, "DisplayName", "SwiftBox");
            if std::fs::write(&icon, include_bytes!("../assets/notification.png")).is_ok() {
                let _ = set_registry(&key, "IconUri", &icon.to_string_lossy());
            }
            Self { click: Arc::new(click), shown: VecDeque::new() }
        }

        /// Best effort: the mail is in the list either way.
        pub fn show(&mut self, mail: &[Mail]) {
            for note in notes(mail) {
                if let Ok(toast) = self.send(note) {
                    self.shown.push_back(toast);
                }
            }
            while self.shown.len() > KEPT {
                self.shown.pop_front();
            }
        }

        fn send(&self, note: Note) -> Result<ToastNotification> {
            let document = XmlDocument::new()?;
            document.LoadXml(&HSTRING::from(xml(&note)))?;
            let toast = ToastNotification::CreateToastNotification(&document)?;
            let click = self.click.clone();
            toast.Activated(&TypedEventHandler::new(move |_, _| {
                click(note.mail.clone());
                Ok(())
            }))?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(ID))?.Show(&toast)?;
            Ok(toast)
        }

        pub fn clear(&mut self) {
            self.shown.clear();
            if let Ok(history) = ToastNotificationManager::History() {
                let _ = history.ClearWithId(&HSTRING::from(ID));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::store::tests::message;

        #[test]
        fn windows_accepts_and_clears_notifications() {
            let folder = std::env::temp_dir();
            let mut notifier = Notifier::new(&folder, |_| {});
            let mail = Mail { name: "Mira & <Chen>".into(), ..message("1", "mira@example.org") };
            let toast = notifier.send(notes(&[mail]).remove(0)).unwrap();
            let history = ToastNotificationManager::History().unwrap();
            let count = || history.GetHistoryWithId(&HSTRING::from(ID)).unwrap().Size().unwrap();
            let until = |wanted| {
                (0..50).any(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    count() == wanted
                })
            };
            assert!(until(1), "shown");
            drop(toast);
            notifier.clear();
            assert!(until(0), "cleared");
        }
    }
}

/// Other systems show nothing.
#[cfg(not(windows))]
pub struct Notifier;

#[cfg(not(windows))]
impl Notifier {
    pub fn new(_: &std::path::Path, _: impl Fn(Option<Key>) + Send + Sync + 'static) -> Self {
        Self
    }
    pub fn show(&mut self, mail: &[Mail]) {
        let _ = notes(mail);
    }
    pub fn clear(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::message;

    #[test]
    fn few_messages_get_their_own_notification() {
        let named = Mail { name: "Mira Chen".into(), subject: "A <b>\n& c".into(), ..message("3", "") };
        let bare = Mail { subject: " ".into(), ..message("1", "shop@example.org") };
        let notes = notes(&[named, bare]);
        assert_eq!(notes[0].title, "shop@example.org");
        assert_eq!(notes[0].text, "(No subject)");
        assert_eq!(notes[1].mail, Some(("a".into(), "3".into())));
        let xml = xml(&notes[1]);
        assert!(xml.contains("<text>Mira Chen</text><text>A &lt;b&gt; &amp; c</text>"), "{xml}");
    }

    #[test]
    fn many_messages_share_one() {
        let mail: Vec<_> =
            (1..=5).map(|i| message(&i.to_string(), ["a@example.org", "b@example.org"][i % 2])).collect();
        let notes = notes(&mail);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "5 new messages");
        assert_eq!(notes[0].text, "b@example.org, a@example.org");
        assert!(notes[0].mail.is_none());
    }
}
