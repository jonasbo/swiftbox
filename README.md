# swiftbox

A simple and lightweight mailbox for Windows. It shows the inbox and spam of your Outlook, Gmail and Purelymail accounts in one list, and can move mail from unwanted domains to trash. It reads mail only: there is no compose, reply or send.

One exe, written in Rust with a [Slint](https://slint.dev) interface. Only the open message is shown by the WebView2 Runtime, which comes with Windows 11 and current Windows 10. This is the Rust port of the C# app Inbox (Letterbox).

## Get it

Download the `Setup.exe` from the [latest release](https://github.com/jonasbo/swiftbox/releases/latest) and run it. It installs swiftbox for your Windows user and needs no administrator. The installer is not signed, so Windows may warn about an unknown publisher: choose **More info → Run anyway**. Then choose **Try sample mailbox** to look around first. The sample resets when you close the app.

swiftbox looks for a new version when it starts and every four hours, and downloads it in the background. Choose **Restart to update** at the top of the window, or it is installed the next time swiftbox starts. Uninstall it in Windows Settings. That keeps your accounts and cached mail in `%LOCALAPPDATA%\swiftbox`. Delete that folder to remove them too.

If you used a copied `swiftbox.exe` before, exit it first. The installed app takes over its data. Turn on **Start with Windows** again. An exe that you copied or [built yourself](#build-and-test) never updates itself.

### Coming from Inbox

The first start copies your accounts, cleanup rules, settings and cached mail from `%LOCALAPPDATA%\Letterbox`. The original is only read and keeps working. Close it once swiftbox runs, so both apps don't clean up the same mail.

## Connect mail

Choose a provider on the welcome screen or in **Settings**.

### Gmail or Purelymail via IMAP

- **Gmail via IMAP** needs 2-Step Verification and a [Google app password](https://myaccount.google.com/apppasswords). If Google [doesn't offer app passwords](https://support.google.com/accounts/answer/185833), use Google OAuth.
- **Purelymail via IMAP** needs the full mailbox address and an app or mailbox password. See [Purelymail's server settings](https://support.purelymail.com/support/solutions/articles/159000430778-server-settings-imap-smtp-and-pop3).
- Both use port 993 with TLS. The login is checked before the account is saved. Connecting the same address again replaces its password, or moves a Gmail account from OAuth to IMAP. That rebuilds the account's cache and keeps its cleanup rules.
- Make Spam and Trash visible in IMAP. If a folder is missing, Settings shows a warning. Moving mail requires IMAP MOVE and a recognized Trash folder. swiftbox never falls back to permanent deletion.

### Outlook

Signing in with Microsoft needs an app registration, once:

1. Open [Microsoft Entra app registrations](https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade) and create one. For Outlook.com, Hotmail and Live, choose personal Microsoft accounts only.
2. Under Authentication, add the **Mobile and desktop applications** platform with the redirect URI `http://localhost`.
3. Under API permissions, add the Microsoft Graph **delegated** permissions `Mail.ReadWrite` and `User.Read`. No Mail.Send permission or client secret is needed.
4. Choose **Sign in with Microsoft** and paste the application (client) ID. If the registration supports both organizational and personal accounts, uncheck **Personal Microsoft accounts only**.

### Gmail via OAuth (optional)

1. Create or select a [Google Cloud project](https://console.cloud.google.com/) and enable the Gmail API.
2. Configure Google Auth Platform. For personal use choose External, add your address under test users and request `https://www.googleapis.com/auth/gmail.modify`. This scope includes sending, which swiftbox does not do.
3. [Create a Desktop app client](https://developers.google.com/workspace/guides/create-credentials#desktop-app) and download its JSON file.
4. Choose **Sign in with Google (OAuth)** and select that file. In testing mode the consent expires. Then remove and reconnect the account.

Registrations are saved for your Windows user and reused. Replace them under **Settings → OAuth app setup**.

## Use

- **F5** refreshes, the arrow keys move through the list and **Delete** moves a message to its account's trash. For eight seconds, **Undo** or **Ctrl+Z** takes it back. After that, restore it on the provider's website.
- **Search** (**Ctrl+F**) finds downloaded mail whose sender or subject contains every word you type. **Load older mail** searches further back.
- Reading and deleting show at once and are confirmed by the server afterwards. If the server refuses, the message returns to its earlier state. Closing carries out pending changes first, including deletions you could still undo. Closing again exits immediately.
- After a check, unread messages among the latest 100 are cached so they open quickly. This leaves them unread on the server.
- **Clean up** counts all inbox and spam mail on the server by sender domain. Select domains to move all their mail to trash at once, optionally only mail older than a number of days. The first count of a large mailbox takes a while. **Also trash future mail from these domains** adds a rule for each selected domain.
- **Always trash** asks whether to use the sender's whole domain, with its subdomains, or only that exact address. It starts on the domain, except at shared mail services such as gmail.com. It applies to existing and future inbox and spam messages, in all accounts or only the current one, optionally once they are older than a number of days. A From address can be forged. Manage the rules under **Auto trash**, and remove a rule there before restoring its mail.
- swiftbox warns before it trashes a domain that many people share, such as gmail.com, or your own domain.
- A rule for one address can later cover its whole domain with **Use whole domain** there.
- **Unsubscribe** appears for mailing lists that offer it, but not in spam. After you confirm, swiftbox sends the sender's server a single request without cookies, or opens the sender's page in your browser if the list needs one. The sender learns that your address is in use. Lists that only accept an email have no button.
- **Images** stay blocked until you choose **Load images** for the open message. Remote images can tell the sender that you opened it. Embedded images are limited to about 900 KB combined.
- **Links** show their full address and ask before opening your browser. Only https links open.
- **Attachments** are listed above the message. Click one to save it. Files that could run commands ask first. That is not a malware scan.

### In the background

Minimizing moves swiftbox to the notification area. The window closes, its browser processes end, and mail is checked every five minutes instead of every minute. Click the icon or start swiftbox.exe again to reopen. Right-click for **Check now** and **Exit SwiftBox**. Closing the window exits the app. Turn this off in Settings to minimize normally.

**Settings → Start with Windows** opens swiftbox in the notification area when you sign in. It is off at first. Turn it on again after moving the exe.

When a check finds new unread inbox mail, Windows shows a notification with the sender and subject. Click it to open the message. More than three new messages in an account share one notification. Spam and mail that a cleanup rule removes stay silent. Notifications disappear when you exit swiftbox. Turn them off in Settings, for example if others can see your screen.

After such a check, swiftbox also sends AWESOM-O 3000 a local signal with only a timestamp. Turn this off in Settings too.

## Privacy

- Data lives in `%LOCALAPPDATA%\swiftbox`. Credentials, rules and cached previews are encrypted for your Windows user. Senders and subjects are stored in plain text.
- Message HTML is sanitized and shown in a web view without scripts, in an origin of its own, that can load nothing but the images you allow.
- Update checks go to GitHub. They carry the installed version and a random number that Velopack creates for the installation, but nothing about you or your mail.
- Removing an account deletes its local data. Revoke the provider's consent separately.

## Build and test

Needs Windows x64 and a current stable Rust with the MSVC build tools.

```powershell
cargo test
cargo build --release
pip install playwright pillow pywinauto
python tests/windows/drive.py target/release/swiftbox.exe screenshots
```

The unit tests use in-memory databases and scripted mail servers. `drive.py` operates the real app with made-up mail in a temporary folder. It uses the mouse and keyboard, so leave them alone while it runs. Close a running swiftbox first. Set `SWIFTBOX_DATA` to use another data folder.

`python tests/windows/install.py screenshots` installs, updates and uninstalls the release build. It needs [vpk](https://docs.velopack.io) and a computer where swiftbox was never used, so it normally runs in CI.

### Release

Raise `version` in `Cargo.toml` and merge it to `main`. When the tests pass, CI publishes that build as a GitHub release, and installed copies update to it. Without a new version nothing is published. To host updates elsewhere, change `FEED` in `src/update.rs` and the upload in `.github/workflows/ci.yml`. Installed copies only learn a new address from an update at the old one.

To build in OAuth registrations, put the Microsoft application ID in `microsoft.client.txt` and Google's desktop client JSON in `google.desktop.json` beside `Cargo.toml`. Git ignores both. They can be extracted from the exe, so use only desktop app registrations.

| File | Purpose |
|---|---|
| `src/main.rs` | Startup |
| `src/ui.rs`, `src/ui/` | Window, screens, dialogs and tray |
| `src/webview.rs` | WebView2 for the open message |
| `src/app.rs` | App state and every action |
| `src/remote.rs` | Sync, cleanup and the AWESOM-O signal |
| `src/web.rs`, `src/imap.rs` | Microsoft Graph and Gmail, IMAP |
| `src/oauth.rs` | Browser sign-in and app registrations |
| `src/notify.rs` | Windows notifications |
| `src/domain.rs` | Sender domains and shared mail services |
| `src/unsubscribe.rs` | Leaving mailing lists |
| `src/store.rs` | SQLite cache and the import |
| `src/reader.rs` | Message sanitizing |
| `src/platform.rs` | Windows encryption, startup, single instance, window events and named pipe |
| `src/update.rs`, `pack.ps1` | Updates and the installer |
| `ui/` | The interface in Slint. `theme.slint` holds the colors and icons |

On Linux the app starts for development, with the sample mailbox only. It shows messages as plain text there.

The interface is made with [Slint](https://slint.dev), under its royalty-free license.
