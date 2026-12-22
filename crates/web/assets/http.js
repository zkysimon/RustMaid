export const el = id => document.getElementById(id);

export function notice(message) {
  el("notice").textContent = message;
}

export async function api(path, data, {text = false} = {}) {
  const options = {credentials: "same-origin", cache: "no-store"};
  if (data !== undefined) {
    options.method = "POST";
    options.headers = {"Content-Type": "application/json"};
    options.body = JSON.stringify(data);
  }
  const response = await fetch("/pagermaid/api/" + path, options);
  if (response.status === 400 && path !== "login") {
    const error = await response.clone().json().catch(() => ({}));
    if (error.detail === "登录验证失败或已失效，请重新登录") {
      location.replace("/login");
      throw new Error("Web sign-in required.");
    }
  }
  if (text && response.ok) return response.text();
  const result = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(result.msg || result.detail || "Request failed.");
  return result;
}

export async function manage(path, data) {
  const result = await api(path, data);
  if (result.status !== undefined && result.status !== 0) throw new Error(result.msg || "Operation failed.");
  return result.data ?? result;
}

export function showError(error) {
  notice(error instanceof Error ? error.message : "Request failed.");
}
