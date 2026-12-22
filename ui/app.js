"use strict";
// The interface. It draws what the app sends and reports what the user does.
// Text from messages only ever enters the page as text, never as HTML.

const $ = id => document.getElementById(id);

/** Creates an element. Strings become text. */
function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key.startsWith("aria-")) node.setAttribute(key, value);
    else node[key] = value;
  }
  node.append(...children.filter(child => child != null));
  return node;
}

function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const use = document.createElementNS(ns, "use");
  use.setAttribute("href", "#" + name);
  const svg = document.createElementNS(ns, "svg");
  svg.append(use);
  return svg;
}

const spamBadge = () =>
  el("span", { className: "badge spam", title: "In the account’s spam or junk folder" }, icon("warning"), "Spam");

// Talking to the app.

const waiting = new Map();
let requests = 0;

/** Sends a command. Resolves with its result or rejects with a readable error. */
function call(cmd, args = {}) {
  const id = ++requests;
  return new Promise((resolve, reject) => {
    waiting.set(id, { resolve, reject });
    window.ipc.postMessage(JSON.stringify({ call: id, cmd, ...args }));
  });
}

/** Sends a command whose failure deserves a dialog. */
const act = (cmd, args) => call(cmd, args).catch(error => notice("Something went wrong", error.message));

const handlers = {
  reply({ call, value, error }) {
    const request = waiting.get(call);
    waiting.delete(call);
    if (error == null) request?.resolve(value);
    else request?.reject(new Error(error));
  },
  rows(message) {
    mail = message;
    renderList();
    refreshDomains();
  },
  settings(message) {
    settings = message;
    applySettings();
  },
  status({ text, busy, updated }) {
    $("status").textContent = $("status").title = text;
    $("busy").hidden = !busy;
    $("older").disabled = busy;
    $("updated").textContent =
      typeof updated === "number" ? "Updated " + time.format(updated) : updated ?? "";
    refreshDomains();
  },
  undo({ subject }) {
    $("undo").hidden = subject == null;
    if (subject != null) $("undoText").textContent = `Deleted “${titleOf({ subject })}”`;
  },
  search({ text }) {
    $("search").value = text;
  },
  reader: renderReader,
  unsubscribe({ offer }) {
    $("unsubscribe").hidden = !offer;
    $("unsubscribe").disabled = false;
    $("unsubscribe").textContent = "Unsubscribe";
  },
  async ask({ ask, title, text, ok }) {
    call("answer", { ask, ok: await confirm(title, text, ok) });
  },
  notice: ({ title, text }) => notice(title, text),
};

window.swiftbox = message => handlers[message.type](message);

// The message list.

let mail = { rows: [], current: null, more: false, marking: false };
let settings = { accounts: [], rules: [] };
const nodes = new Map();

const time = new Intl.DateTimeFormat([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
const day = new Intl.DateTimeFormat([], { day: "2-digit", month: "short", year: "2-digit" });
const full = new Intl.DateTimeFormat([], { dateStyle: "full", timeStyle: "short" });

const keyOf = m => m.owner + "\n" + m.id;
const labelOf = m => m.name.trim() || m.address || "Unknown sender";
const titleOf = m => m.subject.trim() || "(No subject)";
const accountOf = m => settings.accounts.find(a => a.key === m.owner)?.email ?? "";
const current = () => mail.rows.find(m => mail.current && m.owner === mail.current[0] && m.id === mail.current[1]);

function dateOf(m) {
  if (m.time == null) return "Undated";
  const date = new Date(m.time);
  return date.toDateString() === new Date().toDateString() ? time.format(date) : day.format(date);
}

function rowNode(m) {
  const remove = el("button", { className: "icon", title: "Move to trash", tabIndex: -1, "aria-label": "Move to trash" }, icon("trash"));
  remove.onclick = event => { event.stopPropagation(); trash(m); };
  const node = el("div", { className: "row" + (m.seen ? "" : " unread"), id: "row" + ++requests },
    el("span", { className: "name" }, labelOf(m)),
    el("span", { className: "date small dim" }, dateOf(m)),
    el("span", { className: "title" }, titleOf(m)),
    el("div", { className: "meta" },
      el("span", { className: "account small dim" }, accountOf(m)),
      m.spam ? spamBadge() : null),
    remove);
  node.setAttribute("role", "option");
  if (!m.seen) node.setAttribute("aria-description", "Unread");
  node.onclick = () => select(m);
  return node;
}

function renderList() {
  const list = $("list");
  const wanted = new Set(mail.rows.map(keyOf));
  for (const [key, entry] of nodes) if (!wanted.has(key)) { entry.node.remove(); nodes.delete(key); }
  // Only touch rows that changed, so scrolling and hovering stay undisturbed.
  let at = list.firstChild;
  for (const m of mail.rows) {
    const key = keyOf(m);
    const signature = JSON.stringify([m, accountOf(m), dateOf(m)]);
    let entry = nodes.get(key);
    if (entry?.signature !== signature) {
      const node = rowNode(m);
      if (entry) {
        if (at === entry.node) at = node;
        entry.node.replaceWith(node);
      }
      entry = { node, signature };
      nodes.set(key, entry);
    }
    if (entry.node === at) at = at.nextSibling;
    else list.insertBefore(entry.node, at);
  }
  markCurrent();

  const unread = mail.rows.filter(m => !m.seen).length;
  $("unread").textContent = unread + " unread";
  $("unread").hidden = !unread;
  $("readAll").disabled = !unread || mail.marking;
  $("older").hidden = !mail.more;
  renderPane();
}

function markCurrent() {
  const m = current();
  for (const [key, { node }] of nodes) {
    const chosen = !!m && key === keyOf(m);
    node.classList.toggle("current", chosen);
    node.setAttribute("aria-selected", chosen);
    if (chosen) $("list").setAttribute("aria-activedescendant", node.id);
  }
}

function select(m) {
  if (mail.current && keyOf(m) === mail.current.join("\n")) return;
  mail.current = [m.owner, m.id];
  markCurrent();
  nodes.get(keyOf(m))?.node.scrollIntoView({ block: "nearest" });
  act("select", { owner: m.owner, id: m.id });
}

function trash(m) {
  act("trash", { owner: m.owner, id: m.id });
}

$("list").onkeydown = event => {
  const at = mail.rows.indexOf(current());
  const page = Math.max(1, Math.floor($("list").clientHeight / 90));
  const target = { ArrowDown: at + 1, ArrowUp: at - 1, PageDown: at + page, PageUp: at - page, Home: 0, End: Infinity }[event.key];
  if (target != null && mail.rows.length) {
    event.preventDefault();
    select(mail.rows[Math.max(0, Math.min(mail.rows.length - 1, target))]);
  } else if (event.key === "Delete" && at >= 0) {
    trash(mail.rows[at]);
  }
};

function undo() {
  if ($("undo").hidden) return;
  $("list").focus();
  act("undo");
}

let searching = false;

/** Searches for what the box says. While one search runs, only the latest text waits. */
async function search() {
  $("list").scrollTop = 0;
  if (searching) return;
  searching = true;
  for (let sent = null; sent !== $("search").value;) {
    sent = $("search").value;
    await act("search", { text: sent });
  }
  searching = false;
}

$("search").oninput = search;
$("search").onkeydown = event => {
  if (event.key === "Escape") {
    event.preventDefault();
    $("search").value = "";
    search();
    $("list").focus();
  } else if (event.key === "ArrowDown" || event.key === "Enter") {
    event.preventDefault();
    $("list").focus();
    if (!current() && mail.rows.length) select(mail.rows[0]);
  }
};

// The reader.

let shown = "";
let files = [];

function renderPane() {
  const m = current();
  $("pane").hidden = !m;
  $("welcome").hidden = !!m;
  const key = m ? keyOf(m) : "";
  if (key !== shown) {
    shown = key;
    for (const id of ["images", "fullText", "files", "frame", "unsubscribe"]) $(id).hidden = true;
    $("frame").removeAttribute("src");
    $("loading").textContent = "Opening message…";
    if ($("fileMenu").matches(":popover-open")) $("fileMenu").hidePopover();
  }
  if (m) {
    $("subject").textContent = titleOf(m);
    $("from").textContent = labelOf(m) + (m.address && m.address !== labelOf(m) ? `  <${m.address}>` : "");
    const date = m.time == null ? "Date unavailable" : full.format(m.time);
    $("details").replaceChildren(...(m.spam ? [spamBadge()] : []), `${accountOf(m)}   ·   ${date}`);
    $("block").disabled = !m.domain;
    return;
  }
  const none = !settings.accounts.length;
  const missing = !none && !mail.rows.length && $("search").value.trim();
  $("connect").hidden = !none;
  $("intro").textContent = none ? "Your mail in one place" : mail.rows.length ? "Select a message" : missing ? "No matches" : "No messages yet";
  $("hint").textContent = none ? "Connect Outlook, Gmail or Purelymail to read your inbox and spam together."
    : mail.rows.length ? "Choose a message from the list to read it here." : missing ? mail.more ? "Load older mail to search further back." : "No sender or subject contains these words."
    : "New messages will appear here.";
}

function renderReader(message) {
  if (message.error) {
    $("loading").textContent = message.error;
    return;
  }
  $("loading").textContent = "";
  $("frame").src = "/reader/" + message.document;
  $("frame").hidden = false;
  // After "Load images" only the document changes.
  if (!message.files) {
    $("images").hidden = true;
    return;
  }
  files = message.files;
  $("images").hidden = !message.images;
  $("fullText").hidden = !message.partial;
  $("files").hidden = !files.length;
  $("fileMenu").replaceChildren(...files.map((file, index) => {
    const item = el("button", {}, `${file.name}  ·  ${sizeOf(file.size)}`);
    item.onclick = () => {
      $("fileMenu").hidePopover();
      call("saveFile", { index }).catch(error => notice("Unable to save attachment", error.message));
    };
    return item;
  }));
}

function sizeOf(bytes) {
  return bytes >= 1048576 ? (bytes / 1048576).toFixed(1) + " MB" : Math.ceil(bytes / 1024) + " KB";
}

async function whileDisabled(button, title, cmd) {
  button.disabled = true;
  try { await call(cmd); }
  catch (error) { notice(title, error.message); }
  finally { button.disabled = false; }
}

// Dialogs.

function track() {
  call("dialog", { open: !!document.querySelector("dialog") });
}

/**
 * Shows a dialog and resolves with whether it was accepted. `submit` may reject to keep the
 * dialog open with an error.
 */
function dialog({ title, aside, content, ok, cancel = ok ? "Cancel" : "Close", submit, wide }) {
  return new Promise(resolve => {
    const error = el("div", { className: "error", role: "alert" });
    const close = el("button", { type: "button" }, cancel);
    const accept = ok ? el("button", { className: "primary" }, ok) : null;
    const form = el("form", { method: "dialog" },
      el("h2", {}, title, aside),
      el("div", { className: "content" }, ...content, error),
      el("div", { className: "buttons" }, accept, close));
    const box = el("dialog", { className: wide ? "wide" : "" }, form);
    let accepted = false;
    close.onclick = () => box.close();
    form.onsubmit = async event => {
      event.preventDefault();
      if (!ok || accept.disabled) return;
      try {
        accept.disabled = true;
        error.textContent = "";
        await submit?.(text => { error.textContent = text; });
        accepted = true;
        box.close();
      } catch (e) {
        error.textContent = e.message;
        accept.disabled = false;
      }
    };
    box.onclose = () => {
      box.remove();
      track();
      resolve(accepted);
    };
    document.body.append(box);
    box.showModal();
    track();
  });
}

const paragraph = (text, className = "") => el("div", { className }, text);
const confirm = (title, text, ok) => dialog({ title, ok: ok || undefined, content: [paragraph(text, "selectable")] });
const notice = (title, text) => confirm(title, text);

function linkButton(text, url) {
  const button = el("button", { className: "link", type: "button" }, text);
  button.onclick = () => window.open(url);
  return button;
}

function checkbox(text, checked) {
  const input = el("input", { type: "checkbox", checked });
  return { input, node: el("label", { className: "check" }, input, text) };
}

function button(text, run) {
  const node = el("button", { type: "button" }, text);
  node.onclick = run;
  return node;
}

const plural = (count, one, many = one + "s") => `${count.toLocaleString()} ${count === 1 ? one : many}`;
const olderThan = days => days ? `older than ${plural(days, "day")}` : "";

/** An optional age in days. Empty means any age. */
function ageField(text) {
  const input = el("input", { type: "number", min: 1, max: 36500, step: 1, placeholder: "Any" });
  return {
    input,
    node: el("label", { className: "age" }, text, input, "days"),
    days: () => input.value ? Math.trunc(+input.value) : 0,
    valid: () => input.reportValidity(),
  };
}

/** What to know before trashing everything from these domains. */
function cautions(domains) {
  const shared = domains.filter(d => d.caution === "shared").map(d => d.domain);
  const own = domains.filter(d => d.caution === "own").map(d => d.domain);
  return [
    shared.length ? paragraph(`${shared.join(", ")} ${shared.length === 1 ? "is a mail service" : "are mail services"} that many people use. This trashes mail from everyone there, including people you know.`, "warning") : null,
    own.length ? paragraph(`You use ${own.join(", ")} yourself. This also trashes mail from others at your own domain.`, "warning") : null,
  ];
}

$("block").onclick = async () => {
  const m = current();
  const account = m && settings.accounts.find(a => a.key === m.owner);
  if (!account || !m.domain) return;
  let found;
  try { found = await call("domains", { owner: "", days: 0 }); }
  catch (error) { return notice("Something went wrong", error.message); }
  const domain = found.domains.find(d => d.domain === m.domain) ?? { domain: m.domain, count: 0, senders: 0 };
  const all = checkbox("All connected accounts, including future accounts", !account.demo);
  const names = settings.accounts.filter(a => !a.demo).map(a => a.email).join("\n");
  const age = ageField("Only mail older than");
  dialog({
    title: "Always trash this domain?",
    ok: "Always trash",
    content: [
      paragraph(domain.domain, "strong selectable"),
      paragraph("Move existing and future messages from every address at this domain and its subdomains, in Inbox and Spam, to trash. A sender address can be forged."),
      domain.count ? paragraph(`Loaded now: ${plural(domain.count, "message")} from ${plural(domain.senders, "address", "addresses")}`, "dim") : null,
      ...cautions([domain]),
      age.node,
      account.demo ? paragraph("Sample mailbox only") : all.node,
      account.demo ? null : paragraph(names, "dim"),
      paragraph("Current account · " + account.email),
    ].filter(Boolean),
    submit: () => call("clean", {
      domains: [domain.domain], owner: all.input.checked && !account.demo ? "" : account.key, days: age.days(), always: true,
    }),
  });
};

$("unsubscribe").onclick = async () => {
  const from = shown;
  $("unsubscribe").disabled = true;
  try {
    if (await call("unsubscribe") && from === shown) {
      $("unsubscribe").textContent = "Unsubscribed";
      return;
    }
  } catch (error) {
    notice("Unable to unsubscribe", error.message);
  }
  if (from === shown) $("unsubscribe").disabled = false;
};

$("readAll").onclick = async () => {
  $("menu").hidePopover();
  const unread = mail.rows.filter(m => !m.seen);
  const counts = new Map();
  for (const m of unread) counts.set(accountOf(m), (counts.get(accountOf(m)) ?? 0) + 1);
  const scope = [...counts].map(([account, count]) => `${account} · ${count} unread`).join("\n");
  if (await confirm("Mark loaded messages as read?",
    `Mark ${unread.length} loaded messages, including spam, as read on the server? This affects your other devices. Older messages outside this list will stay unchanged.\n\n${scope}`,
    "Mark as read")) act("readAll");
};

// Cleaning up the inbox.

let refreshDomains = () => {};

function openInbox() {
  $("menu").hidePopover();
  const summary = el("span", { className: "dim" });
  const filter = el("input", { type: "search", placeholder: "Find a domain or address", "aria-label": "Find a domain or address" });
  const account = el("select", { "aria-label": "Account" }, el("option", { value: "" }, "All accounts"),
    ...settings.accounts.map(a => el("option", { value: a.key }, a.email)));
  const age = ageField("Older than");
  const everything = checkbox("Select all", false);
  everything.node.title = "Leaves out your own domain and mail services that many people share";
  const always = checkbox("Also trash future mail from these domains", false);
  const progress = el("div", { className: "small dim", role: "status" });
  const list = el("div", { className: "entries" });
  const chosen = new Set();
  const lines = new Map();
  let state = { domains: [], unknown: 0 };
  let loading = false;
  let again = false;

  const visible = () => {
    const term = filter.value.trim().toLowerCase();
    return state.domains.filter(d => !term || (d.domain + "\n" + d.top.join("\n")).toLowerCase().includes(term));
  };
  const selected = () => state.domains.filter(d => d.count && chosen.has(d.domain));
  // Domains that need a second thought are only ever selected one by one.
  const selectable = () => visible().filter(d => d.count && !d.caution);

  function line(d) {
    const box = checkbox("", false);
    box.input.setAttribute("aria-label", d.domain);
    box.input.onchange = () => {
      if (box.input.checked) chosen.add(d.domain); else chosen.delete(d.domain);
      renderChoice();
    };
    const senders = el("div", { className: "small dim" });
    const count = el("span", { className: "dim" });
    const badge = d.caution ? el("span", { className: "badge spam" }, d.caution === "shared" ? "Shared by many people" : "Your domain") : null;
    const node = el("label", { className: "entry" },
      box.input, el("div", {}, el("div", { className: "strong" }, d.domain, " ", badge), senders), count);
    return { node, input: box.input, senders, count };
  }

  function render() {
    const found = visible();
    let at = list.firstChild;
    const wanted = new Set(found.map(d => d.domain));
    for (const [name, { node }] of lines) if (!wanted.has(name)) {
      if (node === at) at = at.nextSibling;
      node.remove();
    }
    list.querySelector("p")?.remove();
    if (at?.tagName === "P") at = null;
    for (const d of found) {
      let entry = lines.get(d.domain);
      if (!entry) lines.set(d.domain, entry = line(d));
      const more = d.senders - d.top.length;
      entry.senders.textContent = d.top.join(", ") + (more > 0 ? ` and ${more} more` : "");
      entry.count.textContent = d.count ? plural(d.count, "message") + (d.unread ? ` · ${d.unread.toLocaleString()} unread` : "") : "Moving to trash…";
      entry.input.disabled = !d.count;
      if (entry.node === at) at = at.nextSibling;
      else list.insertBefore(entry.node, at);
    }
    const total = state.domains.reduce((sum, d) => sum + d.count, 0);
    summary.textContent = `${plural(total, "message")} · ${plural(state.domains.length, "domain")}`;
    if (!found.length) list.append(el("p", { className: "dim" },
      state.domains.length ? "No matching domains" : state.running ? "Counting your mail…" : "Nothing to clean up here"));
    progress.textContent = [
      state.running ? "Still loading mail from the server. Counts may grow." : state.complete ? "" : "Not all mail could be loaded, so counts may be too low. See the status bar for details.",
      state.unknown ? `${plural(state.unknown, "message")} without a clear sender can’t be grouped.` : "",
    ].filter(Boolean).join(" ");
    renderChoice();
  }

  function renderChoice() {
    for (const [name, { input }] of lines) input.checked = !input.disabled && chosen.has(name);
    const count = selected().reduce((sum, d) => sum + d.count, 0);
    const all = selectable();
    everything.input.checked = all.length > 0 && all.every(d => chosen.has(d.domain));
    everything.input.disabled = !all.length;
    move.disabled = !count;
    move.textContent = count ? `Trash ${plural(count, "message")}` : "Trash selected";
  }

  const move = button("Trash selected", async () => {
    const domains = selected();
    if (!domains.length || !age.valid()) return;
    const [days, owner, lasting] = [age.days(), account.value, always.input.checked];
    const count = domains.reduce((sum, d) => sum + d.count, 0);
    const names = domains.map(d => `${d.domain} · ${plural(d.count, "message")}`).join("\n");
    const where = owner ? account.selectedOptions[0].textContent : "all connected accounts";
    const accepted = await dialog({
      title: `Trash ${state.complete ? "" : "at least "}${plural(count, "message")}?`,
      ok: "Move to trash",
      content: [
        paragraph(`Move all mail ${olderThan(days)} from ${domains.length === 1 ? "this domain" : "these domains"} to trash, in Inbox and Spam of ${where}. This happens on the server, so it affects your other devices.`.replace("  ", " ")),
        ...cautions(domains),
        lasting ? paragraph(`Future mail from ${domains.length === 1 ? "this domain" : "these domains"} goes to trash too${days ? `, once it is ${olderThan(days)}` : ""}.`, "strong") : null,
        paragraph(names, "selectable"),
        paragraph("You can restore messages from the trash in your mail service until it empties them.", "small dim"),
      ].filter(Boolean),
      submit: () => call("clean", { domains: domains.map(d => d.domain), owner, days, always: lasting }),
    });
    if (!accepted) return;
    chosen.clear();
    always.input.checked = false;
    refreshDomains();
  });
  move.className = "primary";

  // One request at a time, and at most one per second while mail is loading.
  refreshDomains = async () => {
    if (loading) { again = true; return; }
    loading = true;
    try {
      const asked = [account.value, age.days()].join();
      const result = await call("domains", { owner: account.value, days: age.days() });
      if (asked === [account.value, age.days()].join()) { state = result; render(); }
      else again = true;
    } catch (error) {
      progress.textContent = error.message;
    }
    setTimeout(() => {
      loading = false;
      if (again) { again = false; refreshDomains(); }
    }, 1000);
  };
  // A changed view must not wait, and must not keep counts of the old one selected.
  const change = () => {
    if (!age.valid()) return;
    chosen.clear();
    loading = false;
    refreshDomains();
  };
  account.onchange = age.input.onchange = change;
  filter.oninput = render;
  everything.input.onchange = () => {
    for (const d of selectable()) if (everything.input.checked) chosen.add(d.domain); else chosen.delete(d.domain);
    renderChoice();
  };

  render();
  call("count", { on: true }).then(() => refreshDomains());
  dialog({
    title: "Clean up inbox",
    aside: summary,
    wide: true,
    content: [
      el("div", { className: "filters" }, filter, account, age.node),
      list, progress,
      el("div", { className: "choice" }, el("div", {}, everything.node, always.node), move),
    ],
  }).then(() => {
    refreshDomains = () => {};
    call("count", { on: false });
  });
}

// Automatic cleanup.

let renderRules = () => {};

function openCleanup() {
  $("menu").hidePopover();
  const summary = el("span", { className: "dim" });
  const filter = el("input", { placeholder: "Find a domain or account", "aria-label": "Find a domain or account" });
  const list = el("div", { className: "entries" });
  const older = el("div", { className: "entry" });
  renderRules = () => {
    const term = filter.value.trim().toLowerCase();
    const rules = settings.rules;
    const found = rules.filter(r => (r.address + "\n" + r.account).toLowerCase().includes(term));
    summary.textContent = term ? `${found.length} of ${rules.length}` : rules.length === 1 ? "1 rule" : `${rules.length} rules`;
    const exact = rules.filter(r => r.exact && !r.caution);
    older.hidden = !exact.length;
    older.replaceChildren(
      paragraph(`${plural(exact.length, "older rule")} ${exact.length === 1 ? "matches" : "match"} one exact address instead of a domain.`),
      button("Switch to domains", () => widenRules(exact)));
    list.replaceChildren(...found.map(rule => el("div", { className: "entry" },
      el("div", {},
        el("div", { className: "strong selectable" }, rule.address),
        el("div", { className: "small dim" },
          [rule.account, rule.exact ? "This address only" : "", olderThan(rule.days)].filter(Boolean).join(" · "))),
      el("span", { className: "dim" }, `${rule.count.toLocaleString()} removed`),
      button("Remove rule", () => act("removeRule", { key: rule.key })))));
    if (!found.length) list.append(el("p", { className: "dim" },
      rules.length ? "No matching rules" : "Open a message and choose “Always trash domain” to add your first rule."));
  };
  filter.oninput = () => renderRules();
  renderRules();
  dialog({
    title: "Automatic cleanup",
    aside: summary,
    wide: true,
    content: [filter, older, list, paragraph("Rules move all mail from a domain and its subdomains to trash while swiftbox is running. Removing a rule stops future cleanup. Restore previous messages from trash in your mail service.", "small dim")],
  }).then(() => { renderRules = () => {}; });
}

/** Rules of older versions name one address. Shows what a whole domain adds before switching. */
async function widenRules(rules) {
  let found;
  try { found = await call("domains", { owner: "", days: 0 }); }
  catch (error) { return notice("Something went wrong", error.message); }
  const counts = new Map(found.domains.map(d => [d.domain, d.count]));
  const names = [...new Set(rules.map(r => r.domain))].sort()
    .map(name => `${name} · ${plural(counts.get(name) ?? 0, "more message")} loaded now`).join("\n");
  if (await confirm("Switch to whole domains?",
    `These rules will trash existing and future mail from every address at these domains. Rules for shared mail services such as gmail.com keep their exact address.\n\n${names}`,
    "Switch")) act("widenRules", { keys: rules.map(r => r.key) });
}

// Settings.

function setBadge(rgb) {
  const channel = shift => {
    const v = (rgb >> shift & 255) / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  };
  const luminance = 0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0);
  const style = document.documentElement.style;
  style.setProperty("--badge", hex(rgb));
  style.setProperty("--badge-text", luminance > 0.179 ? "black" : "white");
}
const hex = rgb => "#" + rgb.toString(16).padStart(6, "0");

function applySettings() {
  setBadge(settings.badge);
  if (!resizing) setListWidth(settings.listWidth);
  const count = settings.accounts.length;
  $("searchBox").hidden = !count;
  $("count").textContent = count === 1 ? "1 account" : count + " accounts";
  $("update").hidden = !settings.update;
  $("update").title = `Install swiftbox ${settings.update} and open it again`;
  renderList();
  renderRules();
  renderAccounts();
}

let renderAccounts = () => {};

function openSettings() {
  $("menu").hidePopover();
  const theme = el("select", {}, ...["System", "Light", "Dark"].map(name => el("option", {}, name)));
  theme.selectedIndex = settings.theme;
  theme.onchange = () => act("theme", { value: theme.selectedIndex });
  const color = button("Unread color", pickColor);
  color.append(el("span", { className: "unread-title" }, "Unread"));
  const tray = checkbox("Check mail every 5 minutes when minimized", settings.tray);
  tray.input.onchange = () => act("tray", { value: tray.input.checked });
  const robot = checkbox("Notify AWESOM-O of new inbox mail", settings.awesomo);
  robot.input.onchange = () => act("awesomo", { value: robot.input.checked });
  const alerts = checkbox("Show a Windows notification for new inbox mail", settings.notify);
  alerts.input.onchange = () => act("notify", { value: alerts.input.checked });
  const startup = checkbox("Start with Windows, in the notification area", settings.startup);
  startup.input.onchange = () => call("startup", { value: startup.input.checked }).catch(error => {
    startup.input.checked = settings.startup;
    notice("Something went wrong", error.message);
  });
  const accounts = el("div", { style: "display: contents" });
  renderAccounts = () => accounts.replaceChildren(...settings.accounts.flatMap(a => [
    el("div", { className: "entry" }, el("div", {}, a.email, el("div", { className: "small dim" }, a.kind)),
      button("Remove", () => removeAccount(a))),
    a.error ? paragraph(a.error, "error") : null,
  ]).filter(Boolean));
  renderAccounts();
  dialog({
    title: "Settings",
    cancel: "Done",
    content: [
      el("label", {}, "Theme", theme), color, startup.node, tray.node, alerts.node, robot.node,
      paragraph("Accounts", "strong"), accounts,
      ...Object.entries(connect).map(([, { label, run }]) => button(label, run)),
      el("details", {}, el("summary", {}, "OAuth app setup"),
        paragraph("Changes apply to new sign-ins. Connected accounts keep their existing registration."),
        button("Microsoft app setup", () => setup(false)), " ",
        button("Google app setup", () => setup(true))),
      paragraph("swiftbox " + settings.version),
    ],
  }).then(() => { renderAccounts = () => {}; });
}

async function pickColor() {
  const input = el("input", { type: "color", value: hex(settings.badge), "aria-label": "Unread color" });
  const value = () => parseInt(input.value.slice(1), 16);
  input.oninput = () => setBadge(value());
  const reset = button("Reset to blue", () => { input.value = "#1264c5"; setBadge(value()); });
  const preview = el("div", { className: "unread-title" }, "Unread mail title");
  if (!await dialog({ title: "Unread color", ok: "Save", content: [input, preview, reset], submit: () => call("badge", { value: value() }) }))
    setBadge(settings.badge);
}

async function removeAccount(a) {
  if (await confirm("Remove account?", `Remove ${a.email} and its cache from this device? Server mail will stay where it is.`, "Remove"))
    act("removeAccount", { key: a.key });
}

// Connecting accounts.

const hasGlobalRule = () => settings.rules.some(r => r.key.startsWith("*|"));

const connect = {
  microsoft: { label: "Sign in with Microsoft", run: () => signIn(false) },
  gmail: { label: "Gmail via IMAP", run: () => addImap(true) },
  purelymail: { label: "Purelymail via IMAP", run: () => addImap(false) },
  google: { label: "Sign in with Google (OAuth)", run: () => signIn(true) },
};

function addImap(gmail) {
  const email = el("input", { type: "email", placeholder: gmail ? "you@gmail.com" : "you@yourdomain.com", autocomplete: "off", spellcheck: false });
  const password = el("input", { type: "password", autocomplete: "off" });
  return dialog({
    title: gmail ? "Gmail via IMAP" : "Purelymail via IMAP",
    ok: "Connect",
    content: [
      paragraph(`${gmail ? "imap.gmail.com" : "imap.purelymail.com"}  ·  993  ·  SSL/TLS`, "strong"),
      el("label", {}, "Full email address", email),
      el("label", {}, gmail ? "Google app password" : "Mailbox or app password", password),
      gmail ? paragraph("Enable 2-Step Verification and generate an app password for swiftbox. Your regular Google password won’t work. If app passwords are unavailable, choose Google OAuth instead.") : null,
      gmail ? linkButton("Create a Google app password", "https://myaccount.google.com/apppasswords") : null,
      paragraph("swiftbox checks the connection before saving your credentials with Windows user protection."),
      hasGlobalRule() ? paragraph("Your all-account rules will move matching existing and future messages to trash.", "strong") : null,
    ],
    async submit(progress) {
      email.disabled = password.disabled = true;
      progress("Checking your mailbox…");
      try {
        if (!await call("addImap", { gmail, email: email.value, password: password.value })) throw new Error("");
      } finally {
        email.disabled = password.disabled = false;
      }
    },
  }).then(done => {
    password.value = "";
    if (!done) call("cancelSignIn");
  });
}

async function signIn(google) {
  if (hasGlobalRule() && !await confirm("Apply existing cleanup rules?",
    "All-account rules will move matching existing and future messages in the new account to trash. Review rules in Automatic cleanup before connecting if needed.", "Continue")) return;
  let pending = true;
  const work = call("signIn", { google }).finally(() => { pending = false; });
  const result = work.catch(error => error);
  // An unconfigured provider answers at once, before a waiting dialog would make sense.
  const first = await Promise.race([result, new Promise(resolve => setTimeout(resolve, 150, "waiting"))]);
  if (first === "setup") {
    if (await setup(google, true)) signIn(google);
    return;
  }
  if (first === "waiting") {
    dialog({ title: "Finish signing in in your browser", cancel: "Cancel sign-in", content: [paragraph("swiftbox continues as soon as your browser is done.")] })
      .then(() => { if (pending) call("cancelSignIn"); });
    const box = document.querySelector("dialog:last-of-type");
    await result;
    box.close();
  }
  const error = await result;
  if (error instanceof Error)
    notice("Sign-in didn’t finish", error.message + "\n\nYou can change the registration in Settings → OAuth app setup.");
}

function setup(google, thenSignIn = false) {
  const ok = thenSignIn ? "Save and sign in" : "Save";
  const intro = paragraph("This copy of swiftbox needs one desktop app registration for this provider. You can reuse it for every account.");
  if (google) {
    const chosen = el("div", { className: "strong" });
    const pick = button("Choose downloaded JSON…", async () => {
      try {
        const name = await call("pickGoogle");
        if (name) chosen.textContent = "Desktop client ready · " + name;
      } catch (error) { chosen.textContent = error.message; }
    });
    return dialog({
      title: "Set up Google once", ok,
      content: [
        intro,
        paragraph("1. Select or create a Google Cloud project and enable the Gmail API."),
        linkButton("Open Gmail API", "https://console.cloud.google.com/apis/library/gmail.googleapis.com"),
        paragraph("2. Configure Google Auth Platform. For personal testing choose External, add your Gmail addresses as test users and add the gmail.modify scope under Data Access."),
        linkButton("Open Google Auth Platform", "https://console.cloud.google.com/auth/overview"),
        paragraph("3. Create a Desktop app client and download its JSON file. swiftbox only reads the client ID and desktop secret."),
        linkButton("Create Google OAuth client", "https://console.cloud.google.com/auth/clients/create"),
        pick, chosen,
        paragraph("Google includes sending access with the permission required for trash. swiftbox has no send action."),
      ],
      submit: () => call("saveRegistration", { google, client: "", personal: false }),
    });
  }
  const personal = checkbox("Personal Microsoft accounts only", settings.microsoft?.personal ?? true);
  const client = el("input", { placeholder: "Paste the ID here", value: settings.microsoft?.client ?? "", spellcheck: false });
  return dialog({
    title: "Set up Microsoft once", ok,
    content: [
      intro,
      paragraph("1. Choose the supported account type from your swiftbox registration. For Outlook.com, Hotmail or Live, use personal accounts."),
      personal.node,
      paragraph("Uncheck for registrations supporting both work or school and personal accounts."),
      linkButton("Open Microsoft app registrations", "https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade"),
      paragraph("2. In Authentication, add Mobile and desktop applications with this redirect URI."),
      paragraph("http://localhost", "strong selectable"),
      paragraph("3. Add Microsoft Graph delegated permissions Mail.ReadWrite and User.Read. Copy the Application (client) ID from Overview."),
      el("label", {}, "Application (client) ID", client),
    ],
    submit: () => call("saveRegistration", { google, client: client.value, personal: personal.input.checked }),
  });
}

// Resizing the list.

let resizing = false;
let listWidth = 360;

function setListWidth(width) {
  listWidth = width;
  fitList();
}
/** Fits the preferred width into the window without forgetting it. */
function fitList() {
  const room = Math.max(240, $("split").clientWidth - 24 - 416);
  $("listCard").style.width = Math.max(240, Math.min(listWidth, room)) + "px";
}
new ResizeObserver(fitList).observe($("split"));

$("divider").onpointerdown = event => {
  const offset = event.clientX - $("listCard").offsetWidth;
  $("divider").setPointerCapture(event.pointerId);
  $("divider").classList.add("dragging");
  document.body.classList.add("resizing");
  resizing = true;
  $("divider").onpointermove = move => setListWidth(Math.max(240, move.clientX - offset));
  $("divider").onlostpointercapture = () => {
    $("divider").onpointermove = null;
    $("divider").classList.remove("dragging");
    document.body.classList.remove("resizing");
    resizing = false;
    saveListWidth();
  };
};
$("divider").onkeydown = event => {
  const step = { ArrowLeft: -20, ArrowRight: 20 }[event.key];
  if (step) {
    setListWidth($("listCard").offsetWidth + step);
    saveListWidth();
  }
};
function saveListWidth() {
  listWidth = $("listCard").offsetWidth;
  act("listWidth", { value: listWidth });
}

// Everything else.

/** Opens a menu below its button, aligned to the edge that keeps it on screen. */
for (const [menu, opener] of [["menu", "menuButton"], ["fileMenu", "files"]]) {
  $(menu).addEventListener("toggle", event => {
    if (event.newState !== "open") return;
    const from = $(opener).getBoundingClientRect();
    const width = $(menu).offsetWidth;
    const left = from.right - width >= 8 ? from.right - width : from.left;
    $(menu).style.left = Math.max(8, Math.min(left, innerWidth - width - 8)) + "px";
    $(menu).style.top = from.bottom + 4 + "px";
  });
}

$("undoButton").onclick = undo;
$("update").onclick = async () => {
  $("update").disabled = true;
  await act("restart");
  $("update").disabled = false;
};
$("refreshButton").onclick = () => act("refresh");
$("older").onclick = () => act("more");
$("delete").onclick = () => { const m = current(); if (m) trash(m); };
$("images").onclick = () => whileDisabled($("images"), "Unable to load images", "images");
$("fullText").onclick = () => whileDisabled($("fullText"), "Unable to load message", "fullText");
$("inboxItem").onclick = openInbox;
$("cleanupItem").onclick = openCleanup;
$("settingsItem").onclick = openSettings;
$("sample").onclick = () => act("sample");
for (const node of document.querySelectorAll("[data-connect]")) node.onclick = connect[node.dataset.connect].run;

document.addEventListener("keydown", event => {
  if (event.key === "F5") {
    event.preventDefault();
    act("refresh");
  } else if (event.ctrlKey && !event.shiftKey && !event.altKey && !document.querySelector("dialog")) {
    const key = event.key.toLowerCase();
    if (key === "f" && !$("searchBox").hidden) {
      event.preventDefault();
      $("search").select();
    } else if (key === "z" && !event.target.matches("input")) {
      event.preventDefault();
      undo();
    }
  }
});

// The window stays off the screen until the first list is drawn.
const frame = () => new Promise(resolve => {
  requestAnimationFrame(resolve);
  setTimeout(resolve, 100);
});
act("ready").then(frame).then(frame).then(() => call("drawn"));
