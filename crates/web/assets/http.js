import {locale, t} from "./i18n.js";
import {serverMessage} from "./messages.js";

export const el = id => document.getElementById(id);

export function notice(message, error = false) {
  el("notice").textContent = message;
  el("notice").classList.toggle("error", error);
}

export async function api(path, data, {text = false, keepalive = false} = {}) {
  const options = {credentials: "same-origin", cache: "no-store", keepalive};
  if (data !== undefined) {
    options.method = "POST";
    options.headers = {"Content-Type": "application/json"};
    options.body = JSON.stringify(data);
  }
  let response;
  try {
    response = await fetch("/pagermaid/api/" + path, options);
  } catch {
    throw new Error(t("requestFailed"));
  }
  if (text && response.ok) return response.text();
  const result = await response.json().catch(() => null);
  if (response.status === 400 && path !== "login" && result?.detail === "登录验证失败或已失效，请重新登录") {
    location.replace("/login");
  }
  if (!response.ok || !result || result.status < 0) {
    const message = result?.msg || result?.detail;
    throw new Error(typeof message === "string" ? serverMessage(message, locale) : t("requestFailed"));
  }
  return result;
}

export async function manage(path, data) {
  const result = await api(path, data);
  if (result.status !== undefined && result.status !== 0) {
    throw new Error(serverMessage(result.msg, locale) || t("requestFailed"));
  }
  return result.data ?? result;
}

export function showError(error) {
  notice(error instanceof Error ? error.message : t("requestFailed"), true);
}

window.addEventListener("localechange", () => notice(""));
