//! swiftbox: one window with a list and a reader, and a tray icon while it is minimized.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod domain;
mod error;
mod imap;
mod mail;
mod notify;
mod oauth;
mod platform;
mod reader;
mod remote;
mod store;
mod ui;
mod unsubscribe;
mod update;
mod web;
mod webview;

use app::App;
use std::path::PathBuf;

/// Starts in the notification area. Used when Windows starts the app.
const TRAY_ARGUMENT: &str = "--tray";

fn data_folder() -> PathBuf {
    if let Some(folder) = std::env::var_os("SWIFTBOX_DATA") {
        return folder.into();
    }
    local_folder().join("swiftbox")
}

fn local_folder() -> PathBuf {
    let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share");
    std::env::var_os("LOCALAPPDATA").map_or_else(home, PathBuf::from)
}

fn main() {
    let updated = update::begin();
    let start_in_tray = std::env::args().any(|a| a == TRAY_ARGUMENT);
    if !platform::single_instance(start_in_tray, || ui::post(|ui| ui.open(None))) {
        return;
    }
    // Only now is it certain that no other copy is running. A failed update is not tried again at once.
    if !updated && update::apply(start_in_tray) {
        return;
    }
    let folder = data_folder();
    let opened = std::fs::create_dir_all(&folder)
        .map_err(Into::into)
        .and_then(|()| store::Store::open(&folder.join("mail.db")));
    let db = match opened {
        Ok(db) => db,
        Err(e) => return fail(&format!("The local mailbox could not be opened.\n\n{e}")),
    };
    let greeting = match db.import(&local_folder().join("Letterbox").join("mail.db")) {
        Ok(true) => Some(
            "Your accounts, rules and settings from Inbox were copied to SwiftBox. The original stays as it was. Close it, so both apps don’t clean up the same mail.".to_string(),
        ),
        Ok(false) => None,
        Err(e) => Some(format!("Your accounts from Inbox could not be copied. SwiftBox will try again at the next start.\n\n{e}")),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("threads can be started");
    let _runtime = runtime.enter();
    let ui = ui::Ui::new(&folder, greeting, || {
        let app = App::new(db, |output| ui::post(move |ui| ui.output(output)));
        let updates = app.clone();
        update::watch(move |version| updates.update_ready(version));
        app
    });
    if let Err(e) = ui.and_then(|ui| ui.run(start_in_tray)) {
        fail(&format!("The window could not be opened.\n\n{e}"));
    }
}

fn fail(text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("SwiftBox")
        .set_description(text)
        .show();
}
