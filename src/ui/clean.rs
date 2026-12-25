//! Cleaning up by domain: the overview of the whole inbox, and the rules for future mail.

use super::{
    AppData, CleanData, Command, ComponentHandle, DomainRow, MUTED, NORMAL, RuleRow, RulesData, STRONG,
    Screen, SharedString, Timer, Ui, WARNING,
    format::{days, grouped, older_than, plural},
    model, paragraph, rows,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    rc::Rc,
    time::Duration,
};

/// What `Command::Domains` answers.
#[derive(Deserialize, Default)]
pub struct Overview {
    complete: bool,
    running: bool,
    /// Messages without a usable sender address.
    unknown: u64,
    pub domains: Vec<Domain>,
}

#[derive(Deserialize, Clone)]
pub struct Domain {
    pub domain: String,
    pub count: u64,
    unread: u64,
    pub senders: u64,
    pub caution: Option<String>,
    /// Its most frequent addresses.
    top: Vec<String>,
}

#[derive(Default)]
pub struct Clean {
    overview: Overview,
    chosen: HashSet<String>,
    /// The domains as listed.
    listed: Vec<String>,
    /// Counts changes of account and age, so late results for an earlier choice can be dropped.
    round: u64,
    loading: bool,
    again: bool,
}

/// What to know before trashing everything from these domains.
pub fn cautions(domains: &[Domain]) -> Vec<String> {
    let names = |kind: &str| -> Vec<&str> {
        let found = domains.iter().filter(|d| d.caution.as_deref() == Some(kind));
        found.map(|d| d.domain.as_str()).collect()
    };
    let (shared, own) = (names("shared"), names("own"));
    let mut found = Vec::new();
    if !shared.is_empty() {
        let are = if shared.len() == 1 { "is a mail service" } else { "are mail services" };
        found.push(format!(
            "{} {are} that many people use. This trashes mail from everyone there, including people you know.",
            shared.join(", ")
        ));
    }
    if !own.is_empty() {
        found.push(format!(
            "You use {} yourself. This also trashes mail from others at your own domain.",
            own.join(", ")
        ));
    }
    found
}

fn these(count: usize) -> &'static str {
    if count == 1 { "this domain" } else { "these domains" }
}

impl Ui {
    pub(super) fn bind_clean(self: &Rc<Self>) {
        let data = self.window.global::<CleanData>();
        let ui = self.clone();
        data.on_filter_edited(move || ui.draw_domains());
        let ui = self.clone();
        data.on_scope_edited(move || ui.change_scope());
        let ui = self.clone();
        data.on_toggle(move |i, on| {
            {
                let clean = &mut ui.state.borrow_mut().clean;
                let Some(name) = clean.listed.get(i as usize).cloned() else { return };
                if on {
                    clean.chosen.insert(name)
                } else {
                    clean.chosen.remove(&name)
                };
            }
            ui.draw_domains();
        });
        let ui = self.clone();
        data.on_toggle_all(move |on| {
            for name in ui.choosable() {
                let chosen = &mut ui.state.borrow_mut().clean.chosen;
                if on {
                    chosen.insert(name)
                } else {
                    chosen.remove(&name)
                };
            }
            ui.draw_domains();
        });
        let ui = self.clone();
        data.on_trash(move || ui.trash_domains());
    }

    pub(super) fn enter_clean(self: &Rc<Self>) {
        let data = self.window.global::<CleanData>();
        {
            let mut s = self.state.borrow_mut();
            let round = s.clean.round + 1;
            s.clean = Clean { round, ..Default::default() };
            let mut accounts: Vec<SharedString> = vec!["All accounts".into()];
            accounts.extend(s.settings.accounts.iter().map(|a| a.email.as_str().into()));
            data.set_accounts(model(accounts));
        }
        data.set_account(0);
        data.set_filter("".into());
        data.set_age("".into());
        data.set_age_error("".into());
        data.set_always(false);
        self.draw_domains();
        self.call(Command::Count { on: true }, |ui, _| ui.refresh_domains());
    }

    pub(super) fn leave_clean(self: &Rc<Self>) {
        self.state.borrow_mut().clean.round += 1;
        self.act(Command::Count { on: false });
    }

    /// The chosen account, empty for all, and age. Nothing if the age makes no sense.
    fn scope(&self) -> Option<(String, u32)> {
        let data = self.window.global::<CleanData>();
        let account = usize::try_from(data.get_account() - 1).ok();
        let s = self.state.borrow();
        let owner = account.and_then(|i| s.settings.accounts.get(i)).map_or("", |a| &a.key);
        Some((owner.into(), days(&data.get_age()).ok()?))
    }

    /// A changed view must not wait, and must not keep counts of the old one selected.
    fn change_scope(self: &Rc<Self>) {
        let data = self.window.global::<CleanData>();
        let error = days(&data.get_age()).err().unwrap_or_default();
        data.set_age_error(error.into());
        {
            let clean = &mut self.state.borrow_mut().clean;
            clean.chosen.clear();
            clean.round += 1;
            clean.loading = false;
        }
        self.draw_domains();
        self.refresh_domains();
    }

    /// Counts again. One request at a time, and at most one per second while mail is loading.
    pub(super) fn refresh_domains(self: &Rc<Self>) {
        if self.window.global::<AppData>().get_screen() != Screen::Clean {
            return;
        }
        let Some((owner, days)) = self.scope() else { return };
        let round = {
            let clean = &mut self.state.borrow_mut().clean;
            if clean.loading {
                clean.again = true;
                return;
            }
            clean.loading = true;
            clean.round
        };
        self.call(Command::Domains { owner, days }, move |ui, result| {
            if ui.state.borrow().clean.round != round {
                return;
            }
            match result.and_then(|value| Ok(serde_json::from_value(value)?)) {
                Ok(overview) => {
                    ui.state.borrow_mut().clean.overview = overview;
                    ui.draw_domains();
                }
                Err(e) => ui.window.global::<CleanData>().set_progress(e.to_string().into()),
            }
            let ui = ui.clone();
            Timer::single_shot(Duration::from_secs(1), move || {
                let again = {
                    let clean = &mut ui.state.borrow_mut().clean;
                    if clean.round != round {
                        return;
                    }
                    clean.loading = false;
                    std::mem::take(&mut clean.again)
                };
                if again {
                    ui.refresh_domains();
                }
            });
        });
    }

    fn visible_domains(&self) -> Vec<Domain> {
        let term = self.window.global::<CleanData>().get_filter().trim().to_lowercase();
        let s = self.state.borrow();
        let matches = |d: &&Domain| {
            d.domain.to_lowercase().contains(&term) || d.top.iter().any(|a| a.to_lowercase().contains(&term))
        };
        s.clean.overview.domains.iter().filter(matches).cloned().collect()
    }

    /// Domains that need a second thought are only ever chosen one by one.
    fn choosable(&self) -> Vec<String> {
        let visible = self.visible_domains().into_iter();
        visible.filter(|d| d.count > 0 && d.caution.is_none()).map(|d| d.domain).collect()
    }

    fn draw_domains(&self) {
        let (found, choosable) = (self.visible_domains(), self.choosable());
        let data = self.window.global::<CleanData>();
        let mut s = self.state.borrow_mut();
        let clean = &mut s.clean;
        clean.listed = found.iter().map(|d| d.domain.clone()).collect();
        let rows = found.iter().map(|d| {
            let more = d.senders.saturating_sub(d.top.len() as u64);
            let others = if more > 0 { format!(" and {} more", grouped(more)) } else { String::new() };
            let unread =
                if d.unread > 0 { format!("  ·  {} unread", grouped(d.unread)) } else { String::new() };
            DomainRow {
                name: d.domain.as_str().into(),
                senders: format!("{}{others}", d.top.join(", ")).into(),
                count: match d.count {
                    0 => "Moving to trash…".into(),
                    count => format!("{}{unread}", plural(count, "message")).into(),
                },
                caution: match d.caution.as_deref() {
                    Some("shared") => "Shared by many people",
                    Some(_) => "Your domain",
                    None => "",
                }
                .into(),
                chosen: d.count > 0 && clean.chosen.contains(&d.domain),
                enabled: d.count > 0,
            }
        });
        let rows = rows.collect();
        rows!(&data, get_rows, set_rows, rows);

        let overview = &clean.overview;
        let total = overview.domains.iter().map(|d| d.count).sum();
        let domains = overview.domains.len() as u64;
        data.set_summary(format!("{}  ·  {}", plural(total, "message"), plural(domains, "domain")).into());
        let empty = match overview {
            o if !o.domains.is_empty() => "No matching domains",
            o if o.running => "Counting your mail…",
            _ => "Nothing to clean up here",
        };
        data.set_empty_text(empty.into());
        let mut progress = Vec::new();
        if overview.running {
            progress.push("Still loading mail from the server. Counts may grow.".to_string());
        } else if !overview.complete && domains > 0 {
            progress.push(
                "Not all mail could be loaded, so counts may be too low. See the status at the top for details."
                    .into(),
            );
        }
        if overview.unknown > 0 {
            progress.push(format!(
                "{} without a clear sender can’t be grouped.",
                plural(overview.unknown, "message")
            ));
        }
        data.set_progress(progress.join(" ").into());

        let chosen = overview.domains.iter().filter(|d| clean.chosen.contains(&d.domain));
        let count: u64 = chosen.map(|d| d.count).sum();
        data.set_can_trash(count > 0);
        let action =
            if count > 0 { format!("Trash {}", plural(count, "message")) } else { "Trash selected".into() };
        data.set_action(action.into());
        data.set_can_choose_all(!choosable.is_empty());
        data.set_all(!choosable.is_empty() && choosable.iter().all(|name| clean.chosen.contains(name)));
    }

    fn trash_domains(self: &Rc<Self>) {
        let data = self.window.global::<CleanData>();
        let Some((owner, days)) = self.scope() else { return };
        let always = data.get_always();
        let (domains, complete, place): (Vec<Domain>, bool, String) = {
            let s = self.state.borrow();
            let chosen = |d: &&Domain| d.count > 0 && s.clean.chosen.contains(&d.domain);
            let account = s.settings.accounts.iter().find(|a| a.key == owner);
            (
                s.clean.overview.domains.iter().filter(chosen).cloned().collect(),
                s.clean.overview.complete,
                account.map_or("all connected accounts".into(), |a| a.email.clone()),
            )
        };
        if domains.is_empty() {
            return;
        }
        let count = domains.iter().map(|d| d.count).sum();
        let title = format!("Trash {}{}?", if complete { "" } else { "at least " }, plural(count, "message"));
        let age = older_than(days);
        let which = these(domains.len());
        let mut text = vec![paragraph(
            format!(
                "Move all mail {age}{}from {which} to trash, in Inbox and Spam of {place}. This happens on the server, so it affects your other devices.",
                if days > 0 { " " } else { "" }
            ),
            NORMAL,
        )];
        text.extend(cautions(&domains).into_iter().map(|caution| paragraph(caution, WARNING)));
        if always {
            let once = if days > 0 { format!(", once it is {age}") } else { String::new() };
            text.push(paragraph(format!("Future mail from {which} goes to trash too{once}."), STRONG));
        }
        let names: Vec<_> =
            domains.iter().map(|d| format!("{}  ·  {}", d.domain, plural(d.count, "message"))).collect();
        text.push(paragraph(names.join("\n"), NORMAL));
        text.push(paragraph(
            "You can restore messages from the trash in your mail service until it empties them.",
            MUTED,
        ));
        self.confirm(&title, text, "Move to trash", move |ui| {
            let domains = domains.into_iter().map(|d| d.domain).collect();
            ui.act(Command::Clean { domains, owner, days, always });
            ui.state.borrow_mut().clean.chosen.clear();
            ui.window.global::<CleanData>().set_always(false);
            ui.draw_domains();
            ui.refresh_domains();
        });
    }

    // Rules.

    pub(super) fn bind_rules(self: &Rc<Self>) {
        let data = self.window.global::<RulesData>();
        let ui = self.clone();
        data.on_filter_edited(move || ui.draw_rules());
        let ui = self.clone();
        data.on_remove(move |i| {
            let key = ui.state.borrow().rules.get(i as usize).cloned();
            if let Some(key) = key {
                ui.act(Command::RemoveRule { key });
            }
        });
        let ui = self.clone();
        data.on_widen(move || ui.widen_rules());
    }

    pub(super) fn draw_rules(&self) {
        let data = self.window.global::<RulesData>();
        let term = data.get_filter().trim().to_lowercase();
        let mut s = self.state.borrow_mut();
        let rules = &s.settings.rules;
        let found: Vec<_> = rules
            .iter()
            .filter(|r| r.address.to_lowercase().contains(&term) || r.account.to_lowercase().contains(&term))
            .collect();
        let rows = found.iter().map(|r| {
            let age = older_than(r.days);
            let exact = if r.exact { "This address only" } else { "" };
            let details: Vec<&str> =
                [&r.account, exact, &age].into_iter().filter(|s| !s.is_empty()).collect();
            RuleRow {
                address: r.address.as_str().into(),
                details: details.join("  ·  ").into(),
                count: format!("{} removed", grouped(r.count)).into(),
            }
        });
        rows!(&data, get_rows, set_rows, rows.collect());
        let summary = match term.is_empty() {
            true => plural(rules.len() as u64, "rule"),
            false => format!("{} of {}", found.len(), rules.len()),
        };
        data.set_summary(summary.into());
        let empty = match rules.is_empty() {
            true => "Open a message and choose “Always trash domain” to add your first rule.",
            false => "No matching rules",
        };
        data.set_empty_text(empty.into());
        let older = rules.iter().filter(|r| r.exact && r.caution.is_none()).count() as u64;
        let older = match older {
            0 => String::new(),
            1 => "1 older rule matches one exact address instead of a domain.".into(),
            n => format!("{n} older rules match one exact address instead of a domain."),
        };
        data.set_older(older.into());
        let keys = found.iter().map(|r| r.key.clone()).collect();
        s.rules = keys;
    }

    /// Rules of older versions name one address. Shows what a whole domain adds before switching.
    fn widen_rules(self: &Rc<Self>) {
        self.call(Command::Domains { owner: String::new(), days: 0 }, |ui, result| {
            let found: Overview = match result.and_then(|value| Ok(serde_json::from_value(value)?)) {
                Ok(found) => found,
                Err(e) => return ui.notice("Something went wrong", &e.to_string()),
            };
            let counts: BTreeMap<_, _> = found.domains.iter().map(|d| (d.domain.as_str(), d.count)).collect();
            let (keys, names) = {
                let s = ui.state.borrow();
                let rules = || s.settings.rules.iter().filter(|r| r.exact && r.caution.is_none());
                let names: BTreeSet<_> = rules().map(|r| r.domain.clone()).collect();
                (rules().map(|r| r.key.clone()).collect::<Vec<_>>(), names)
            };
            let line = |name: &String| {
                let count = counts.get(name.as_str()).copied().unwrap_or(0);
                format!("{name}  ·  {} loaded now", plural(count, "more message"))
            };
            let text = vec![
                paragraph("These rules will trash existing and future mail from every address at these domains. Rules for shared mail services such as gmail.com keep their exact address.", NORMAL),
                paragraph(names.iter().map(line).collect::<Vec<_>>().join("\n"), NORMAL),
            ];
            ui.confirm("Switch to whole domains?", text, "Switch", |ui| ui.act(Command::WidenRules { keys }));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_domains_come_with_a_reason() {
        let domain = |name: &str, caution: Option<&str>| Domain {
            domain: name.into(),
            count: 1,
            unread: 0,
            senders: 1,
            caution: caution.map(Into::into),
            top: Vec::new(),
        };
        assert!(cautions(&[domain("example.org", None)]).is_empty());
        let found = cautions(&[
            domain("one.example", Some("shared")),
            domain("two.example", Some("shared")),
            domain("me.example", Some("own")),
        ]);
        assert!(found[0].starts_with("one.example, two.example are mail services"));
        assert!(found[1].starts_with("You use me.example yourself."));
    }
}
