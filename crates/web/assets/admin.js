import {api, el, manage, notice, showError} from "./http.js";

function textElement(tag, text) {
  const element = document.createElement(tag);
  element.textContent = text ?? "";
  return element;
}

function button(label, run) {
  const element = textElement("button", label);
  element.type = "button";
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

function table(target, columns, rows, actions) {
  if (!rows.length) {
    target.replaceChildren(textElement("p", "No entries."));
    return;
  }
  const table = document.createElement("table");
  const head = table.createTHead().insertRow();
  for (const [, label] of columns) head.append(textElement("th", label));
  if (actions) head.append(textElement("th", "Actions"));
  const body = table.createTBody();
  for (const item of rows) {
    const row = body.insertRow();
    for (const [key] of columns) row.insertCell().textContent = item[key] ?? "";
    if (actions) row.insertCell().append(...actions(item));
  }
  target.replaceChildren(table);
}

async function overview() {
  const health = async () => {
    el("health").textContent = JSON.stringify(await api("health"), null, 2);
  };
  const status = async () => {
    const data = await api("status");
    const fields = [];
    for (const [key, value] of Object.entries(data)) {
      if (key === "health") continue;
      fields.push(textElement("dt", key.replaceAll("_", " ")), textElement("dd", value));
    }
    el("metrics").replaceChildren(...fields);
  };
  await Promise.all([health(), status()]);
}

async function commands() {
  const {rows} = await manage("help");
  table(el("command-list"), [["command", "Command"], ["plugin", "Plugin"], ["use", "Usage"]], rows);
}

function showDetails(item) {
  el("plugin-title").textContent = item.name;
  const fields = [];
  for (const [label, value] of [
    ["Version", item.version], ["State", item.state], ["Description", item.des || item.des_short],
    ["Maintainer", item.maintainer], ["Source", item.remote_source], ["Section", item.section],
    ["Size", item.size], ["Error", item.error],
  ]) {
    if (value != null && value !== "") fields.push(textElement("dt", label), textElement("dd", value));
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
  el("settings-title").textContent = plugin + " settings";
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
      el("setting-result").textContent = result.value == null ? "No value stored." : "Value loaded.";
    } else if (action === "unset") {
      form.elements.value.value = "";
      el("setting-result").textContent = "Value removed.";
    } else {
      el("setting-result").textContent = "Value saved.";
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
  const details = button("Details", async () => {
    const query = new URLSearchParams({plugin});
    showDetails(localOnly ? item : await manage("get_remote_plugin?" + query));
  });
  if (localOnly) {
    const toggle = button(item.status ? "Disable" : "Enable", async () => {
      await manage("set_local_plugin_status", {plugin, status: !item.status});
      await plugins();
    });
    const remove = button("Remove", async () => {
      if (!confirm("Remove " + plugin + "?")) return;
      await manage("remove_local_plugin", {plugin});
      await plugins();
    });
    return [details, button("Settings", () => editSettings(plugin)), toggle, remove];
  }
  const actions = [details];
  if (installed) {
    actions.push(button("Settings", () => editSettings(plugin)));
    actions.push(button("Update", async () => {
      await manage("update_plugin", {plugin});
      await plugins();
    }));
  }
  actions.push(button(installed ? "Uninstall" : "Install", async () => {
    if (installed && !confirm("Uninstall " + plugin + "?")) return;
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
  try {
    const query = catalogQuery ? "?" + new URLSearchParams({query: catalogQuery}) : "";
    const {rows} = await manage(local ? "get_local_plugins" : "get_remote_plugins" + query);
    if (request !== requests[panel]) return;
    const columns = local
      ? [["name", "Plugin"], ["version", "Version"], ["state", "State"]]
      : [["name", "Plugin"], ["version", "Version"], ["des_short", "Description"]];
    table(target, columns, rows, item => pluginActions(item, local));
  } catch (error) {
    if (request === requests[panel]) target.textContent = error.message;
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
  notice("Plugins reloaded.");
});

function aliasRow(item = {command: "", alias: ""}) {
  const row = document.createElement("div");
  row.className = "alias-row";
  for (const [name, title] of [["command", "Command"], ["alias", "Alias"]]) {
    const label = textElement("label", title);
    const input = document.createElement("input");
    input.name = name;
    input.value = item[name];
    input.required = true;
    label.append(input);
    row.append(label);
  }
  row.append(button("Remove", () => row.remove()));
  return row;
}

async function aliases() {
  el("save-aliases").disabled = true;
  el("add-alias").disabled = true;
  const {items} = await manage("command_alias");
  el("alias-list").replaceChildren(...items.map(aliasRow));
  el("save-aliases").disabled = false;
  el("add-alias").disabled = false;
}

el("add-alias").addEventListener("click", () => {
  const row = aliasRow();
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
  el("save-aliases").disabled = true;
  try {
    await manage("command_alias", {items});
    notice("Aliases saved.");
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
  table(el("group-list"), [["id", "Group ID"], ["title", "Name"]], data.groups, item => [
    button(item.status ? "Stop ignoring" : "Ignore", async () => {
      await manage("set_ignore_group_status", {id: item.id, status: !item.status});
      await groups();
    }),
  ]);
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
  if (!confirm("Clear all ignored groups?")) return;
  await manage("clear_ignore_group", {});
  await groups();
});

for (const operation of ["update", "restart"]) {
  onAction(el(operation), async () => {
    if (!confirm(operation === "restart" ? "Restart RustMaid?" : "Update RustMaid?")) return;
    await manage("bot_" + operation, {});
    notice(operation === "restart" ? "Restart requested." : "Update complete.");
  });
}

async function logs() {
  const query = new URLSearchParams(new FormData(el("tail")));
  el("log").textContent = await api("log?" + query, undefined, {text: true});
}

el("tail").addEventListener("submit", event => {
  event.preventDefault();
  logs().catch(showError);
});

const panels = {overview, commands, aliases, plugins, groups, logs};
function openPanel() {
  const name = location.hash.slice(1);
  const current = Object.hasOwn(panels, name) ? name : "overview";
  for (const section of Object.keys(panels)) {
    el(section).hidden = section !== current;
    const link = document.querySelector('a[href="#' + section + '"]');
    if (section === current) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  notice("");
  panels[current]().catch(showError);
}
window.addEventListener("hashchange", openPanel);
openPanel();
