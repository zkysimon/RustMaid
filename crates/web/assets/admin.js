import {api, el, manage, notice, showError} from "./http.js";
import {locale, t, translate} from "./i18n.js";

function textElement(tag, text) {
  const element = document.createElement(tag);
  element.textContent = text ?? "";
  return element;
}

function label(tag, key) {
  const element = document.createElement(tag);
  translate(element, key);
  return element;
}

function button(key, run) {
  const element = label("button", key);
  element.type = "button";
  if (["remove", "uninstall"].includes(key)) element.className = "danger";
  onAction(element, run);
  return element;
}

function onAction(element, run) {
  element.addEventListener("click", async () => {
    element.disabled = true;
    notice("");
    try {
      await run();
    } catch (error) {
      showError(error);
    } finally {
      element.disabled = false;
    }
  });
}

function stateBadge(value) {
  if (!["enabled", "disabled", "failed"].includes(value)) return value ?? "—";
  const badge = label("span", value);
  badge.className = "badge " + value;
  return badge;
}

function table(target, columns, rows, actions, empty = "empty") {
  if (!rows.length) {
    const message = label("p", empty);
    message.className = "empty";
    target.replaceChildren(message);
    return;
  }
  const table = document.createElement("table");
  const head = table.createTHead().insertRow();
  for (const [, key] of columns) head.append(label("th", key));
  if (actions) head.append(label("th", "actions"));
  const body = table.createTBody();
  for (const item of rows) {
    const row = body.insertRow();
    for (const [field, key] of columns) {
      const cell = row.insertCell();
      const caption = label("span", key);
      caption.className = "mobile-label";
      const value = item[field];
      cell.append(caption);
      if (field === "state") cell.append(stateBadge(value));
      else if (field === "command") cell.append(textElement("code", value));
      else cell.append(value ?? "—");
    }
    if (actions) {
      const group = document.createElement("div");
      group.className = "actions";
      group.append(...actions(item));
      row.insertCell().append(group);
    }
  }
  target.replaceChildren(table);
}

function duration(seconds) {
  const parts = [];
  for (const [unit, n] of [["day", 86400], ["hour", 3600], ["minute", 60], ["second", 1]]) {
    const value = Math.floor(seconds / n);
    if (value || (unit === "second" && !parts.length)) {
      parts.push(new Intl.NumberFormat(locale, {style: "unit", unit, unitDisplay: "short"}).format(value));
    }
    seconds %= n;
    if (parts.length === 3 || (unit === "minute" && parts.length)) break;
  }
  return parts.join(" ");
}

let snapshot;
function renderOverview() {
  if (!snapshot) return;
  const {version, plugins, health} = snapshot;
  const {connected, uptime_seconds, last_update_unix, updates_received, plugin_load_errors} = health;
  const state = typeof connected !== "boolean" ? "unknown" : connected ? "connected" : "disconnected";
  translate(el("connection"), state);
  el("connection").className = state;
  el("uptime").textContent = Number.isFinite(uptime_seconds) ? duration(uptime_seconds) : snapshot.run_time ?? "—";
  el("last-update").textContent = last_update_unix == null ? "—" : !last_update_unix ? t("never")
    : new Date(last_update_unix * 1000).toLocaleString(locale, {dateStyle: "medium", timeStyle: "medium"});
  el("version").textContent = version ?? "";
  const counts = {
    done: health.updates_completed, active: health.active_updates, failed: health.updates_failed,
    received: updates_received, installed: plugins, reloads: health.reloads, recoveries: health.legacy_worker_restarts,
  };
  const numbers = new Intl.NumberFormat(locale);
  for (const [id, value] of Object.entries(counts)) {
    el(id).textContent = Number.isFinite(value) ? numbers.format(value) : "—";
  }
  if (updates_received >= 100000) {
    el("received").textContent = new Intl.NumberFormat(locale, {notation: "compact"}).format(updates_received);
    el("received").title = numbers.format(updates_received);
  } else el("received").removeAttribute("title");

  let offset = 0;
  for (const id of ["done", "active", "failed"]) {
    const share = updates_received ? (counts[id] || 0) * 100 / updates_received : 0;
    const arc = el(id + "-arc");
    arc.setAttribute("stroke-dasharray", share + " 100");
    arc.setAttribute("stroke-dashoffset", -offset);
    offset += share;
  }
  el("issues").hidden = !plugin_load_errors?.length;
  if (plugin_load_errors?.length) {
    table(el("errors"), [["plugin", "plugin"], ["error", "error"]], plugin_load_errors);
  }
  el("health").textContent = JSON.stringify(snapshot, null, 2);
}

async function overview() {
  try {
    const status = await api("status");
    // Native status already contains the health sample. Older adapters expose it separately.
    snapshot = {...status, health: status.health ?? await api("health")};
    renderOverview();
  } catch (error) {
    if (!snapshot) translate(el("connection"), "unknown");
    throw error;
  }
}

let commandRows = [];
let commandRequest = 0;
function filterCommands() {
  const search = el("filter").value.trim().toLowerCase();
  const rows = commandRows.filter(row => [row.command, row.plugin, row.use, row.parameters]
    .some(value => String(value ?? "").toLowerCase().includes(search)));
  el("count").textContent = t("count", rows.length);
  table(el("command-list"), [["command", "command"], ["plugin", "plugin"], ["use", "usage"]], rows, null, search ? "noResults" : "empty");
}
el("filter").addEventListener("input", filterCommands);

async function commands() {
  const request = ++commandRequest;
  const {rows} = await manage("help?lang=" + locale);
  if (request !== commandRequest) return;
  commandRows = rows.map(row => ({
    ...row,
    plugin: row.builtin || ["@pagermaid", "@pagermaid-management", "@pagermaid-account"].includes(row.plugin)
      ? t("builtin") : row.plugin,
    use: [row.parameters, row.use || row.description].filter(Boolean).join("\n"),
  }));
  filterCommands();
}

function showDetails(item) {
  el("plugin-title").textContent = item.name;
  const fields = [];
  for (const [key, value] of [
    ["version", item.version], ["state", item.state], ["description", item.des || item.des_short],
    ["maintainer", item.maintainer], ["source", item.remote_source], ["section", item.section],
    ["size", item.size], ["error", item.error],
  ]) {
    if (value == null || value === "") continue;
    const field = document.createElement("dd");
    field.append(key === "state" ? stateBadge(value) : value);
    fields.push(label("dt", key), field);
  }
  el("plugin-fields").replaceChildren(...fields);
  el("plugin-details").showModal();
}

let settingRequest = 0;
function editSettings(plugin) {
  const form = el("plugin-setting");
  settingRequest++;
  form.reset();
  form.dataset.plugin = plugin;
  el("setting-fields").disabled = false;
  el("settings-title").textContent = t("pluginSettings", plugin);
  el("setting-result").textContent = "";
  el("plugin-settings").showModal();
}

el("plugin-settings").addEventListener("close", () => {
  settingRequest++;
  el("plugin-setting").reset();
  el("setting-result").textContent = "";
});

el("plugin-setting").elements.key.addEventListener("input", () => {
  el("plugin-setting").elements.value.value = "";
  el("setting-result").textContent = "";
});

el("plugin-setting").addEventListener("submit", async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const request = ++settingRequest;
  const action = event.submitter?.value ?? "read";
  const body = {plugin: form.dataset.plugin, key: form.elements.key.value};
  if (action === "set") body.value = form.elements.value.value;
  if (action === "unset") body.unset = true;
  el("setting-fields").disabled = true;
  try {
    const result = await manage("plugin_setting", body);
    if (request !== settingRequest) return;
    if (action === "read") {
      form.elements.value.value = result.value ?? "";
      el("setting-result").textContent = result.value == null ? t("noValue") : t("loaded");
    } else if (action === "unset") {
      form.elements.value.value = "";
      el("setting-result").textContent = t("removed");
    } else {
      el("setting-result").textContent = t("saved");
    }
  } catch (error) {
    if (request === settingRequest) el("setting-result").textContent = error.message;
  } finally {
    if (request === settingRequest) el("setting-fields").disabled = false;
  }
});

function pluginActions(item, local) {
  const localOnly = local || item.source_available === false;
  const plugin = item.name;
  const installed = item.installed ?? item.status;
  const details = button("details", async () => {
    const query = new URLSearchParams({plugin});
    showDetails(localOnly ? item : await manage("get_remote_plugin?" + query));
  });
  if (localOnly) {
    const toggle = button(item.status ? "disable" : "enable", async () => {
      await manage("set_local_plugin_status", {plugin, status: !item.status});
      await plugins();
    });
    const remove = button("remove", async () => {
      if (!confirm(t("confirmRemove", plugin))) return;
      await manage("remove_local_plugin", {plugin});
      await plugins();
    });
    return [details, button("settings", () => editSettings(plugin)), toggle, remove];
  }
  const actions = [details];
  if (installed) {
    actions.push(button("settings", () => editSettings(plugin)));
    actions.push(button("update", async () => {
      await manage("update_plugin", {plugin});
      await plugins();
    }));
  }
  actions.push(button(installed ? "uninstall" : "install", async () => {
    if (installed && !confirm(t("confirmUninstall", plugin))) return;
    await manage("set_remote_plugin_status", {plugin, status: !installed});
    await plugins();
  }));
  return actions;
}

let catalogQuery = "";
const requests = {"local-plugins": 0, "remote-plugins": 0};
async function loadPlugins(local) {
  const panel = local ? "local-plugins" : "remote-plugins";
  const target = el(panel);
  const request = ++requests[panel];
  target.setAttribute("aria-busy", "true");
  if (!target.firstChild) target.replaceChildren(label("p", "loading"));
  try {
    const query = catalogQuery ? "?" + new URLSearchParams({query: catalogQuery}) : "";
    const {rows} = await manage(local ? "get_local_plugins" : "get_remote_plugins" + query);
    if (request !== requests[panel]) return;
    const columns = local
      ? [["name", "plugin"], ["version", "version"], ["state", "state"]]
      : [["name", "plugin"], ["version", "version"], ["des_short", "description"]];
    table(target, columns, rows, item => pluginActions(item, local), local ? "noPlugins" : catalogQuery ? "noResults" : "empty");
  } catch (error) {
    if (request === requests[panel]) target.textContent = error.message;
  } finally {
    if (request === requests[panel]) target.removeAttribute("aria-busy");
  }
}

el("search-plugins").addEventListener("submit", event => {
  event.preventDefault();
  catalogQuery = event.currentTarget.elements.query.value.trim();
  loadPlugins(false);
});

function plugins() {
  return Promise.all([loadPlugins(true), loadPlugins(false)]);
}

onAction(el("reload"), async () => {
  await manage("reload", {});
  await plugins();
  notice(t("reloaded"));
});

function aliasRow(item = {command: "", alias: ""}) {
  const row = document.createElement("div");
  row.className = "alias-row";
  for (const [name, title] of [["command", "command"], ["alias", "alias"]]) {
    const field = document.createElement("label");
    field.append(label("span", title));
    const input = document.createElement("input");
    input.name = name;
    input.value = item[name];
    input.required = true;
    field.append(input);
    row.append(field);
  }
  row.append(button("remove", () => {
    row.remove();
    el("no-aliases").hidden = !!el("alias-list").childElementCount;
  }));
  return row;
}

let aliasesLoaded = false;
async function aliases() {
  if (aliasesLoaded) return;
  el("save-aliases").disabled = true;
  el("add-alias").disabled = true;
  const {items} = await manage("command_alias");
  el("alias-list").replaceChildren(...items.map(aliasRow));
  el("no-aliases").hidden = !!items.length;
  aliasesLoaded = true;
  el("save-aliases").disabled = false;
  el("add-alias").disabled = false;
}

el("add-alias").addEventListener("click", () => {
  const row = aliasRow();
  el("no-aliases").hidden = true;
  el("alias-list").append(row);
  row.querySelector("input").focus();
});

el("alias-form").addEventListener("submit", async event => {
  event.preventDefault();
  if (el("save-aliases").disabled) return;
  const items = [...el("alias-list").children].map(row => ({
    command: row.querySelector("[name=command]").value,
    alias: row.querySelector("[name=alias]").value,
  }));
  if (new Set(items.map(item => item.command)).size !== items.length) {
    notice(t("duplicate"), true);
    return;
  }
  el("save-aliases").disabled = true;
  try {
    await manage("command_alias", {items});
    el("preview-result").textContent = "";
    notice(t("savedAliases"));
  } catch (error) {
    showError(error);
  } finally {
    el("save-aliases").disabled = false;
  }
});

el("preview").addEventListener("submit", async event => {
  event.preventDefault();
  const query = new URLSearchParams(new FormData(event.currentTarget));
  try {
    const result = await manage("test_command_alias?" + query);
    el("preview-result").textContent = result.new_msg;
  } catch (error) {
    showError(error);
  }
});

async function groups() {
  const data = await manage("get_ignore_group_list");
  el("clear-groups").hidden = !data.groups.some(item => item.status);
  el("clear-groups").disabled = false;
  table(el("group-list"), [["id", "groupId"], ["title", "name"]], data.groups, item => [
    button(item.status ? "unignore" : "ignore", async () => {
      await manage("set_ignore_group_status", {id: item.id, status: !item.status});
      await groups();
    }),
  ], "noGroups");
}

el("ignore-group").addEventListener("submit", async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const button = form.querySelector("button");
  button.disabled = true;
  try {
    await manage("set_ignore_group_status", {id: form.elements.group.value, status: true});
    form.reset();
    await groups();
  } catch (error) {
    showError(error);
  } finally {
    button.disabled = false;
  }
});

onAction(el("clear-groups"), async () => {
  if (!confirm(t("confirmClear"))) return;
  await manage("clear_ignore_group", {});
  await groups();
});

for (const operation of ["update", "restart"]) {
  onAction(el(operation), async () => {
    if (!confirm(operation === "restart" ? t("confirmRestart") : t("confirmUpdate"))) return;
    await manage("bot_" + operation, {});
    notice(operation === "restart" ? t("restarted") : t("updated"));
  });
}

async function logs() {
  const query = new URLSearchParams(new FormData(el("tail")));
  el("log").textContent = await api("log?" + query, undefined, {text: true}) || t("noLogs");
}

el("tail").addEventListener("submit", event => {
  event.preventDefault();
  refreshPanel();
});

const panels = {overview, commands, aliases, plugins, groups, logs};
let current;
let refreshRequest = 0;

async function refreshPanel() {
  const request = ++refreshRequest;
  notice("");
  el("refresh").disabled = true;
  try {
    await panels[current]();
  } catch (error) {
    if (request === refreshRequest) showError(error);
  } finally {
    if (request === refreshRequest) el("refresh").disabled = false;
  }
}

function toggleMenu(open) {
  el("menu").setAttribute("aria-expanded", open);
  el("navigation").classList.toggle("expanded", open);
}

function openPanel() {
  const name = location.hash.slice(1);
  current = Object.hasOwn(panels, name) ? name : "overview";
  for (const section of Object.keys(panels)) {
    el(section).hidden = section !== current;
    const link = document.querySelector('a[href="#' + section + '"]');
    if (section === current) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  translate(el("heading"), current);
  document.title = t(current) + " · RustMaid";
  // Alias edits stay in the form until saved, including across tab and language changes.
  el("refresh").hidden = current !== "overview";
  window.scrollTo(0, 0);
  refreshPanel();
}

el("menu").addEventListener("click", () => toggleMenu(el("menu").getAttribute("aria-expanded") !== "true"));
el("navigation").addEventListener("click", () => toggleMenu(false));
el("refresh").addEventListener("click", refreshPanel);
window.addEventListener("hashchange", openPanel);
window.addEventListener("localechange", () => {
  renderOverview();
  if (current === "commands" || current === "plugins" || current === "logs" || !snapshot && current === "overview") refreshPanel();
});
openPanel();
