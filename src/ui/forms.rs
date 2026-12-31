//! The dialogs with something to fill in: connecting accounts and trashing a sender.

use super::{
    Command, ComponentHandle, ConnectData, Form, FormData, ModelRc, NORMAL, SettingsData, SharedString,
    Timer, Ui,
    clean::{Sender, cautions},
    format::{days, plural},
    model, paragraph,
};
use crate::{error::Result, oauth};
use serde_json::Value;
use std::{rc::Rc, time::Duration};

impl Ui {
    fn form_data(&self) -> FormData<'_> {
        self.window.global::<FormData>()
    }

    pub(super) fn bind_forms(self: &Rc<Self>) {
        let connect = self.window.global::<ConnectData>();
        let ui = self.clone();
        connect.on_connect(move |provider| match provider {
            0 => ui.sign_in(false),
            1 => ui.open_imap(true),
            2 => ui.open_imap(false),
            _ => ui.sign_in(true),
        });
        let ui = self.clone();
        connect.on_setup(move |google| ui.open_setup(google, false));

        let form = self.form_data();
        let ui = self.clone();
        form.on_submit(move || ui.submit());
        let ui = self.clone();
        form.on_cancel(move || ui.cancel_form());
        let ui = self.clone();
        form.on_pick(move || {
            ui.call(Command::PickGoogle, |ui, result| {
                let text = match result {
                    Ok(Value::String(name)) => format!("Desktop client ready  ·  {name}"),
                    Ok(_) => return,
                    Err(e) => e.to_string(),
                };
                ui.form_data().set_picked(text.into());
            });
        });
        let ui = self.clone();
        form.on_browse(move |url| {
            if let Err(e) = oauth::open_browser(&url) {
                ui.form_data().set_error(e.to_string().into());
            }
        });

        let ui = self.clone();
        self.window.global::<SettingsData>().on_remove_account(move |i| ui.remove_account(i));
    }

    /// Opens a form, with its fields already filled in.
    fn open_form(&self, form: Form) {
        self.form.set(self.form.get() + 1);
        let data = self.form_data();
        data.set_busy(false);
        data.set_error("".into());
        data.set_progress("".into());
        data.set_open(form);
        self.draw_modal();
    }

    fn close_form(&self) {
        self.form.set(self.form.get() + 1);
        let data = self.form_data();
        data.set_password("".into());
        data.set_open(Form::None);
        self.draw_modal();
    }

    fn cancel_form(self: &Rc<Self>) {
        if matches!(self.form_data().get_open(), Form::Imap | Form::Browser) {
            self.act(Command::CancelSignIn);
        }
        self.close_form();
    }

    fn submit(self: &Rc<Self>) {
        let data = self.form_data();
        if data.get_busy() {
            return;
        }
        let command = match data.get_open() {
            Form::Imap => {
                data.set_progress("Checking your mailbox…".into());
                let (email, password) = (data.get_email().into(), data.get_password().into());
                Command::AddImap { gmail: data.get_gmail(), email, password }
            }
            Form::Microsoft => Command::SaveRegistration {
                google: false,
                client: data.get_client().into(),
                personal: data.get_personal(),
            },
            Form::Google => {
                Command::SaveRegistration { google: true, client: String::new(), personal: false }
            }
            Form::Block => match days(&data.get_age()) {
                Ok(days) => {
                    let everywhere = data.get_everywhere() && !data.get_demo();
                    let owner = if everywhere { None } else { self.current_owner() };
                    // The message may be gone by now. Without an owner it would mean every account.
                    if owner.is_none() && !everywhere {
                        return self.close_form();
                    }
                    let sender = if data.get_whole_domain() { data.get_domain() } else { data.get_address() };
                    Command::Clean {
                        senders: vec![sender.into()],
                        owner: owner.unwrap_or_default(),
                        days,
                        always: true,
                    }
                }
                Err(e) => return data.set_error(e.into()),
            },
            Form::Browser | Form::None => return,
        };
        data.set_busy(true);
        data.set_error("".into());
        let form = self.form.get();
        self.call(command, move |ui, result| ui.submitted(form, result));
    }

    fn submitted(self: &Rc<Self>, form: u64, result: Result<Value>) {
        // Cancelled in the meantime.
        if self.form.get() != form {
            return;
        }
        let data = self.form_data();
        data.set_busy(false);
        data.set_progress("".into());
        match result {
            // The user kept the existing connection.
            Ok(Value::Bool(false)) => {}
            Ok(_) => {
                let (google, then_sign_in) = (data.get_open() == Form::Google, data.get_then_sign_in());
                let setup = matches!(data.get_open(), Form::Google | Form::Microsoft);
                self.close_form();
                if setup && then_sign_in {
                    self.sign_in(google);
                }
            }
            Err(e) => data.set_error(e.to_string().into()),
        }
    }

    // Trashing a sender.

    fn current_owner(&self) -> Option<String> {
        self.form_owner.borrow().clone()
    }

    pub(super) fn open_block(self: &Rc<Self>) {
        let Some((owner, address, domain)) = ({
            let s = self.state.borrow();
            let open = s.mail.iter().find(|m| s.current.as_ref() == Some(&m.key()));
            open.filter(|m| !m.domain.is_empty())
                .map(|m| (m.owner.clone(), m.address.clone(), m.domain.clone()))
        }) else {
            return;
        };
        self.call(Command::Sender { address: address.clone() }, move |ui, result| {
            let found: Sender = match result.and_then(|value| Ok(serde_json::from_value(value)?)) {
                Ok(found) => found,
                Err(e) => return ui.notice("Something went wrong", &e.to_string()),
            };
            let data = ui.form_data();
            if data.get_open() != Form::None {
                return;
            }
            let own = {
                let s = ui.state.borrow();
                let Some(account) = s.settings.accounts.iter().find(|a| a.key == owner) else { return };
                let all: Vec<_> =
                    s.settings.accounts.iter().filter(|a| !a.demo).map(|a| a.email.as_str()).collect();
                data.set_demo(account.demo);
                data.set_everywhere(!account.demo);
                data.set_account(account.email.as_str().into());
                data.set_accounts(all.join("\n").into());
                s.settings.accounts.iter().any(|a| a.email.eq_ignore_ascii_case(&address))
            };
            let known: Vec<_> = found.domain.into_iter().collect();
            let loaded = known.first().filter(|d| d.count > 0).map_or(String::new(), |d| {
                format!("Loaded now: {} from {}", plural(d.count, "message"), plural(d.senders, "address"))
            });
            data.set_domain_loaded(loaded.into());
            data.set_address_loaded(match found.count {
                0 => "".into(),
                n => format!("Loaded now: {}", plural(n, "message")).into(),
            });
            // Unrelated people share these domains, so one address is the safer start.
            data.set_whole_domain(known.iter().all(|d| d.caution.as_deref() != Some("shared")));
            data.set_domain(domain.into());
            data.set_address(address.into());
            data.set_own_address(own);
            data.set_cautions(match cautions(&known) {
                none if none.is_empty() => ModelRc::default(),
                some => model(some.into_iter().map(SharedString::from).collect()),
            });
            data.set_age("".into());
            ui.form_owner.replace(Some(owner));
            ui.open_form(Form::Block);
        });
    }

    // Accounts.

    fn has_global_rule(&self) -> bool {
        self.state.borrow().settings.rules.iter().any(|r| r.key.starts_with("*|"))
    }

    fn open_imap(&self, gmail: bool) {
        let data = self.form_data();
        data.set_gmail(gmail);
        data.set_email("".into());
        data.set_password("".into());
        data.set_has_global_rule(self.has_global_rule());
        self.open_form(Form::Imap);
    }

    fn open_setup(&self, google: bool, then_sign_in: bool) {
        let data = self.form_data();
        data.set_then_sign_in(then_sign_in);
        data.set_picked("".into());
        {
            let s = self.state.borrow();
            let known = s.settings.microsoft.as_ref();
            data.set_personal(known.is_none_or(|m| m.personal));
            data.set_client(known.map_or("", |m| &m.client).into());
        }
        self.open_form(if google { Form::Google } else { Form::Microsoft });
    }

    fn sign_in(self: &Rc<Self>, google: bool) {
        if !self.has_global_rule() {
            return self.start_sign_in(google);
        }
        let text = "All-account rules will move matching existing and future messages in the new account to trash. Review them under Auto trash before connecting if needed.";
        self.confirm("Apply existing cleanup rules?", vec![paragraph(text, NORMAL)], "Continue", move |ui| {
            ui.start_sign_in(google);
        });
    }

    fn start_sign_in(self: &Rc<Self>, google: bool) {
        self.form.set(self.form.get() + 1);
        let start = self.form.get();
        // A provider without registration answers at once, before a waiting dialog would make sense.
        let ui = self.clone();
        Timer::single_shot(Duration::from_millis(150), move || {
            if ui.form.get() == start {
                ui.open_form(Form::Browser);
            }
        });
        self.call(Command::SignIn { google }, move |ui, result| {
            if ui.form.get() == start || ui.form_data().get_open() == Form::Browser {
                ui.close_form();
            }
            match result {
                Ok(Value::String(_)) => ui.open_setup(google, true),
                Ok(_) => {}
                Err(e) => ui.notice(
                    "Sign-in didn’t finish",
                    &format!("{e}\n\nYou can change the registration in Settings, under OAuth app setup."),
                ),
            }
        });
    }

    fn remove_account(self: &Rc<Self>, index: i32) {
        let Some((key, email)) = ({
            let s = self.state.borrow();
            s.settings.accounts.get(index as usize).map(|a| (a.key.clone(), a.email.clone()))
        }) else {
            return;
        };
        let text =
            format!("Remove {email} and its cache from this device? Server mail will stay where it is.");
        self.confirm("Remove account?", vec![paragraph(text, NORMAL)], "Remove", |ui| {
            ui.act(Command::RemoveAccount { key });
        });
    }
}
