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
  table(el("command-list"), [["command", "Command"], ["plugin", "Plugin"], ["dialect", "Dialect"], ["use", "Usage"]], rows);
}

async function loadPlugins(local) {
  const target = el(local ? "local-plugins" : "remote-plugins");
  try {
    const {rows} = await manage(local ? "get_local_plugins" : "get_remote_plugins");
    const columns = local
      ? [["name", "Plugin"], ["family", "Family"], ["dialect", "Dialect"]]
      : [["name", "Plugin"], ["version", "Version"], ["des_short", "Description"]];
    table(target, columns, rows, item => {
      const active = local ? item.status : (item.installed ?? item.status);
      const selector = local ? (item.selector ?? item.name) : (item.qualified_name ?? item.name);
      const label = local ? (active ? "Disable" : "Enable") : (active ? "Uninstall" : "Install");
      const toggle = button(label, async () => {
        if (!local && active && !confirm("Uninstall " + selector + "?")) return;
        await manage(local ? "set_local_plugin_status" : "set_remote_plugin_status",
          {plugin: selector, status: !active});
        await plugins();
      });
      if (!local) return [toggle];
      const remove = button("Remove", async () => {
        if (!confirm("Remove " + selector + "?")) return;
        await manage("remove_local_plugin", {plugin: selector});
        await plugins();
      });
      return [toggle, remove];
    });
  } catch (error) {
    target.textContent = error.message;
  }
}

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
