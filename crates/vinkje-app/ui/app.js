// The settings window. Everything it shows comes from the Vinkje service,
// through the `rpc` command of the app.
"use strict";

const tauri = window.__TAURI__;
const invoke = (cmd, args) => tauri.core.invoke(cmd, args);
const rpc = (method, params) => invoke("rpc", { method, params: params || {} });
const $ = (id) => document.getElementById(id);

function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (k === "class") node.className = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else if (v === true) node.setAttribute(k, "");
    else if (v !== false && v != null) node.setAttribute(k, v);
  }
  for (const c of children) if (c != null) node.append(c);
  return node;
}

function bytes(n) {
  const units = ["B", "kB", "MB", "GB", "TB"];
  let u = 0;
  while (n >= 1000 && u < units.length - 1) { n /= 1000; u++; }
  return u === 0 ? `${n} B` : `${n.toFixed(1)} ${units[u]}`;
}

function ago(seconds) {
  if (!seconds) return "never";
  const s = Math.floor(Date.now() / 1000) - seconds;
  if (s < 5) return "just now";
  if (s < 120) return `${s} s ago`;
  if (s < 7200) return `${Math.floor(s / 60)} min ago`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ago`;
  return new Date(seconds * 1000).toLocaleDateString();
}

const message = (e) => (e && e.message) || String(e);

// ---- tabs ---------------------------------------------------------------

let tab = "accounts";
function show(name) {
  tab = name;
  for (const s of document.querySelectorAll(".tab")) s.classList.toggle("on", s.id === name);
  for (const b of document.querySelectorAll("#tabs button")) b.classList.toggle("on", b.dataset.tab === name || (name === "picker" && b.dataset.tab === "accounts"));
  refresh();
}
for (const b of document.querySelectorAll("#tabs button")) b.addEventListener("click", () => show(b.dataset.tab));

// ---- accounts -----------------------------------------------------------

function look(a) {
  if (a.phase === "needs_sign_in" || a.phase === "error" || a.phase === "offline") return "needs";
  if (a.deletes_waiting > 0 || a.problems > 0 || a.waiting_folders > 0) return "needs";
  if (a.phase === "paused") return "paused";
  if (a.phase === "syncing" || a.phase === "starting") return "working";
  return "ticked";
}

function sentence(a) {
  switch (a.phase) {
    case "starting": case "syncing": return "Syncing…";
    case "paused": return "Paused";
    case "offline": return "Cannot reach the server. Vinkje keeps trying.";
    case "needs_sign_in": return "The sign-in stopped working.";
    case "error": return a.message || "Stopped.";
    default:
      if (a.deletes_waiting > 0) return `${a.deletes_waiting} items would be deleted.`;
      if (a.problems > 0) return `${a.problems} ${a.problems === 1 ? "item" : "items"} could not be synced.`;
      return `Up to date, checked ${ago(a.last_sync)}`;
  }
}

function tick() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 72 72");
  svg.setAttribute("class", "tick");
  svg.setAttribute("aria-hidden", "true");
  for (const cls of ["ghost", "mark"]) {
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M12 38 L29 55 L60 16");
    p.setAttribute("pathLength", "100");
    p.setAttribute("class", cls);
    svg.append(p);
  }
  return svg;
}

async function act(button, work) {
  button.disabled = true;
  try { await work(); } catch (e) { alertLine(message(e)); }
  button.disabled = false;
  refresh();
}

function alertLine(text) {
  $("headline").textContent = text;
  $("headline").className = "needs";
}

function accountRow(a, globallyPaused) {
  const row = el("div", { class: `account ${look(a)}` }, tick());
  row.append(el("h3", {}, a.name, el("small", {}, a.user ? `${a.service} · ${a.user}` : a.service)));
  row.append(el("div", { class: "state" }, sentence(a)));
  row.append(el("div", { class: "where path" }, a.mode === "folder" ? a.folder : "In the sidebar of Finder"));

  if (a.deletes_waiting > 0) {
    row.append(el("div", { class: "ask" },
      el("p", {}, `${a.deletes_waiting} items were deleted on one side. Vinkje stopped before deleting them on the other.`),
      el("button", { onclick: (e) => act(e.target, () => rpc("confirm_deletes", { account: a.id })) }, "Delete them")));
  }
  if (a.waiting_folders > 0) {
    row.append(el("div", { class: "ask" },
      el("p", {}, `${a.waiting_folders} new large ${a.waiting_folders === 1 ? "folder waits" : "folders wait"} for your answer.`),
      el("button", { onclick: () => openPicker(a) }, "Choose")));
  }

  const actions = el("div", { class: "row actions" });
  if (a.phase === "needs_sign_in") actions.append(el("button", { class: "primary", onclick: (e) => act(e.target, () => signIn("account.reauth", { account: a.id })) }, "Sign in again"));
  if (a.mode === "folder" && a.phase !== "error") actions.append(el("button", { onclick: () => invoke("open", { target: a.folder }).catch((e) => alertLine(message(e))) }, "Open folder"));
  if (a.phase !== "needs_sign_in" && a.phase !== "error") {
    actions.append(el("button", { onclick: () => openPicker(a) }, "Choose folders"));
    if (!globallyPaused) {
      actions.append(a.paused
        ? el("button", { onclick: (e) => act(e.target, () => rpc("resume", { account: a.id })) }, "Resume")
        : el("button", { onclick: (e) => act(e.target, () => rpc("pause", { account: a.id })) }, "Pause"));
    }
  }
  actions.append(el("button", { class: "danger", onclick: (e) => removeAccount(e.target, a) }, "Remove"));
  row.append(actions);
  return row;
}

function removeAccount(button, a) {
  if (button.dataset.armed) {
    act(button, () => rpc("account.remove", { account: a.id }));
  } else {
    // A second press confirms. The files on this device stay either way.
    button.dataset.armed = "1";
    button.textContent = a.mode === "folder" ? "Really remove? Your files stay." : "Really remove?";
    setTimeout(() => { delete button.dataset.armed; button.textContent = "Remove"; }, 4000);
  }
}

let lastStatus = null;

async function refreshAccounts() {
  let status;
  try {
    status = await rpc("status");
  } catch (e) {
    alertLine(message(e));
    return;
  }
  lastStatus = status;
  const list = $("account-list");
  list.replaceChildren();
  for (const a of status.accounts) list.append(accountRow(a, status.paused));
  if (status.accounts.length === 0) list.append(el("div", { class: "empty" }, "Nothing is synced yet. Add an account to start."));

  const looks = status.accounts.map(look);
  const needs = looks.filter((l) => l === "needs").length;
  const head = $("headline");
  if (status.accounts.length === 0) { head.textContent = "No accounts yet."; head.className = ""; }
  else if (status.paused) { head.textContent = "Syncing is paused."; head.className = ""; }
  else if (needs > 0) { head.textContent = needs === 1 ? "One account needs you." : `${needs} accounts need you.`; head.className = "needs"; }
  else if (looks.includes("working")) { head.textContent = "Syncing…"; head.className = ""; }
  else { head.textContent = "Everything is ticked."; head.className = "ticked"; }

  const open = status.accounts.reduce((n, a) => n + a.conflicts + a.problems, 0);
  $("attention-count").textContent = open > 0 ? String(open) : "";
}

// ---- adding an account --------------------------------------------------

let adding = null;
const labels = { nextcloud: "Nextcloud", dropbox: "Dropbox", google: "Google Drive" };

for (const b of document.querySelectorAll("#add button")) {
  b.addEventListener("click", async () => {
    adding = b.dataset.add;
    $("add-title").textContent = `Add ${labels[adding]}`;
    $("add-server-row").hidden = adding !== "nextcloud";
    $("add-name").value = labels[adding];
    $("add-folder").value = "";
    $("add-error").textContent = "";
    $("add-note").textContent = "";
    $("add-go").disabled = false;
    $("add-folder-row").hidden = navigator.platform.startsWith("Mac");
    if (adding !== "nextcloud") {
      const s = await rpc("settings.get").catch(() => null);
      if (s && !s.apps_available[adding]) {
        $("add-note").textContent = `${labels[adding]} needs an app registration of your own first. Fill it in under Settings.`;
        $("add-go").disabled = true;
      }
    }
    $("add-form").hidden = false;
    $("add").hidden = true;
    (adding === "nextcloud" ? $("add-server") : $("add-name")).focus();
  });
}
function closeAdd() { $("add-form").hidden = true; $("add").hidden = false; }
$("add-cancel").addEventListener("click", closeAdd);
$("add-browse").addEventListener("click", async () => {
  const picked = await invoke("pick_folder");
  if (picked) $("add-folder").value = picked;
});

async function signIn(method, params) {
  const started = await rpc(method, params);
  if (!started.pending) return started;
  $("add-note").textContent = "Finish signing in in your browser. This window continues by itself.";
  await invoke("open", { target: started.url });
  return rpc("account.add_wait", { pending: started.pending });
}

$("add-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  $("add-error").textContent = "";
  $("add-go").disabled = true;
  try {
    await signIn("account.add", { kind: adding, server: $("add-server").value.trim(), name: $("add-name").value.trim(), folder: $("add-folder").value.trim() });
    closeAdd();
  } catch (err) {
    $("add-error").textContent = message(err);
    $("add-note").textContent = "";
  }
  $("add-go").disabled = false;
  refresh();
});

// ---- choosing folders ---------------------------------------------------

let picking = null;

function openPicker(a) {
  picking = a;
  $("picker-title").textContent = a.name;
  $("picker-error").textContent = "";
  $("tree").replaceChildren(el("ul"));
  show("picker");
  loadFolder("", $("tree").firstChild);
}
$("picker-back").addEventListener("click", () => show("accounts"));

async function loadFolder(path, ul) {
  let items;
  try {
    items = (await rpc("selection.tree", { account: picking.id, path })).items;
  } catch (e) {
    $("picker-error").textContent = message(e);
    return;
  }
  ul.replaceChildren();
  for (const n of items) {
    const box = el("input", { type: "checkbox", "aria-label": n.name });
    box.checked = n.selection === "included" || n.selection === "partial";
    box.indeterminate = n.selection === "partial";
    const kids = el("ul", { hidden: true });
    const twist = el("button", { class: "twist", "aria-label": `Open ${n.name}`, disabled: !n.is_folder }, "▸");
    twist.addEventListener("click", () => {
      kids.hidden = !kids.hidden;
      twist.textContent = kids.hidden ? "▸" : "▾";
      if (!kids.hidden) loadFolder(n.path, kids);
    });
    box.addEventListener("change", async () => {
      $("picker-error").textContent = "";
      box.disabled = true;
      try {
        if (n.selection === "waiting") await rpc("selection.answer", { account: picking.id, path: n.path, sync: box.checked });
        else await rpc("selection.set", { account: picking.id, path: n.path, selected: box.checked });
      } catch (e) {
        $("picker-error").textContent = message(e);
      }
      // Read the folder again: the tick of the parent may have changed.
      const parent = n.path.includes("/") ? n.path.slice(0, n.path.lastIndexOf("/")) : "";
      loadFolder(parent, ul);
    });
    const line = el("div", {}, twist, box, el("span", {}, n.name));
    if (n.selection === "waiting") line.append(el("span", { class: "waiting" }, "new and large: tick to sync it"));
    line.append(el("span", { class: "size" }, n.is_folder && n.size === 0 ? "" : bytes(n.size)));
    ul.append(el("li", {}, line, kids));
  }
  if (items.length === 0) ul.append(el("li", { class: "note" }, "Empty"));
}

// ---- activity and attention ---------------------------------------------

async function refreshActivity() {
  const { items } = await rpc("activity", { limit: 200 });
  const list = $("activity-list");
  list.replaceChildren();
  for (const a of items) {
    list.append(el("div", { class: "entry" }, el("time", {}, ago(a.time)), el("span", { class: `kind ${a.kind}` }, a.kind.replace(/_/g, " ")), el("span", { class: "path" }, a.local_path || a.path, a.detail ? ` (${a.detail})` : "")));
  }
  if (items.length === 0) list.append(el("div", { class: "empty" }, "Nothing has been synced yet."));
}

function parentOf(p) {
  const cut = Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\"));
  return cut > 0 ? p.slice(0, cut) : p;
}

async function refreshAttention() {
  const [conflicts, problems] = await Promise.all([rpc("conflicts"), rpc("problems")]);
  const cl = $("conflict-list");
  cl.replaceChildren();
  for (const c of conflicts.items) {
    cl.append(el("div", { class: "issue" },
      el("p", { class: "path" }, c.local_path),
      el("p", { class: "note" }, `The other version is beside it as ${c.kept_as}.`),
      el("div", { class: "row" },
        el("button", { onclick: () => invoke("open", { target: parentOf(c.local_path) }).catch((e) => alertLine(message(e))) }, "Open folder"),
        el("button", { onclick: (e) => act(e.target, () => rpc("conflicts.dismiss", { account: c.account, id: c.id })) }, "Dismiss"))));
  }
  if (conflicts.items.length === 0) cl.append(el("div", { class: "note" }, "None."));
  const pl = $("problem-list");
  pl.replaceChildren();
  for (const p of problems.items) pl.append(el("div", { class: "issue" }, el("p", { class: "path" }, p.local_path), el("p", { class: "error" }, p.message)));
  if (problems.items.length === 0) pl.append(el("div", { class: "note" }, "None."));
}

// ---- settings -----------------------------------------------------------

let settingsLoaded = false;

async function loadSettings() {
  const s = await rpc("settings.get");
  $("set-up").value = s.settings.upload_limit_kbps;
  $("set-down").value = s.settings.download_limit_kbps;
  $("set-big").value = s.settings.big_folder_mb;
  $("set-poll").value = s.settings.poll_seconds;
  $("set-ignore").value = s.settings.ignore.join("\n");
  $("set-google-id").value = s.apps.google_client_id;
  $("set-google-secret").value = s.apps.google_client_secret;
  $("set-dropbox-key").value = s.apps.dropbox_app_key;
  $("set-dropbox-secret").value = s.apps.dropbox_app_secret;
  $("default-ignore").textContent = `Always ignored: ${s.default_ignore.join("  ")}`;
  $("set-autostart").checked = await invoke("autostart_get");
  const version = lastStatus ? lastStatus.version : "";
  $("about").textContent = `Vinkje ${version}. Sign-ins are kept in ${s.secret_store}. Settings file: ${s.config_file}`;
  settingsLoaded = true;
  invoke("newer_version").then((v) => {
    if (!v) return;
    const note = $("update");
    note.replaceChildren(`Vinkje ${v.version} is out. `, el("button", { onclick: () => invoke("open", { target: v.url }) }, "Show the release"));
    note.hidden = false;
  });
}

$("set-autostart").addEventListener("change", (e) => invoke("autostart_set", { enabled: e.target.checked }).catch((err) => { $("settings-error").textContent = message(err); }));

$("settings-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  $("settings-error").textContent = "";
  $("settings-saved").textContent = "";
  const number = (id) => Math.max(0, parseInt($(id).value, 10) || 0);
  try {
    await rpc("settings.set", {
      settings: {
        upload_limit_kbps: number("set-up"),
        download_limit_kbps: number("set-down"),
        big_folder_mb: number("set-big"),
        poll_seconds: Math.min(3600, Math.max(5, number("set-poll"))),
        ignore: $("set-ignore").value.split("\n").map((l) => l.trim()).filter(Boolean),
      },
      apps: {
        google_client_id: $("set-google-id").value.trim(),
        google_client_secret: $("set-google-secret").value.trim(),
        dropbox_app_key: $("set-dropbox-key").value.trim(),
        dropbox_app_secret: $("set-dropbox-secret").value.trim(),
      },
    });
    $("settings-saved").textContent = "Saved.";
  } catch (err) {
    $("settings-error").textContent = message(err);
  }
});

// ---- keeping current ----------------------------------------------------

let queued = false;
function refresh() {
  if (queued) return;
  queued = true;
  setTimeout(async () => {
    queued = false;
    try {
      await refreshAccounts();
      if (tab === "activity") await refreshActivity();
      if (tab === "attention") await refreshAttention();
      if (tab === "settings" && !settingsLoaded) await loadSettings();
    } catch (e) {
      alertLine(message(e));
    }
  }, 150);
}

tauri.event.listen("vinkje", (e) => {
  if (e.payload.event === "settings") settingsLoaded = tab === "settings" ? settingsLoaded : false;
  refresh();
});
// "Checked 3 min ago" moves on without an event.
setInterval(refresh, 30000);
refresh();
