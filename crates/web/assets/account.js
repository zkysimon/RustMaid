import {api, el, notice, showError} from "./http.js";
import {locale, t} from "./i18n.js";
import {serverMessage} from "./messages.js";

let poll;
let busy = false;
let passwordRoute = "web_login";
let currentOwner;
let attempt;
let verified;
let statusLabel;

function sessionStatus() {
  return api("web_relogin", {action: "status"});
}

async function initialize() {
  const result = await sessionStatus();
  if (result.status !== 0) throw new Error(serverMessage(result.msg, locale));
  currentOwner = result.owner;
  if (result.string_session) {
    statusLabel = "stringSession";
  } else {
    step("phone");
    el(location.pathname === "/web_login_passkey" ? "passkey" : "qr").focus();
  }
  explain();
}

// Only the explicit browser flow can open a replacement. Keep its random
// identifier in this page, never in local storage, URLs or access logs.
function login(method, value, path, data, start = false) {
  if (currentOwner == null) return api(path, data);
  if (start) {
    attempt = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2, "0")).join("");
  }
  return api("web_relogin", {
    action: start ? "start" : "step", id: attempt, owner: currentOwner, step: {method, value},
  });
}

function fromBase64(value) {
  const data = atob(value.replaceAll("-", "+").replaceAll("_", "/"));
  return Uint8Array.from(data, ch => ch.charCodeAt(0));
}

function toBase64(buffer) {
  const bytes = new Uint8Array(buffer);
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text);
}

async function assertion(options) {
  if (!window.PublicKeyCredential || !navigator.credentials) {
    throw new Error(t("secure"));
  }
  const publicKey = {...options, challenge: fromBase64(options.challenge)};
  if (options.allowCredentials) {
    publicKey.allowCredentials = options.allowCredentials.map(item => ({...item, id: fromBase64(item.id)}));
  }
  const credential = await navigator.credentials.get({publicKey});
  if (!credential) throw new Error(t("cancelled"));
  const response = credential.response;
  return {
    id: credential.id, rawId: toBase64(credential.rawId), type: credential.type,
    response: {
      authenticatorData: toBase64(response.authenticatorData),
      clientDataJSON: toBase64(response.clientDataJSON),
      signature: toBase64(response.signature),
      userHandle: response.userHandle ? toBase64(response.userHandle) : null,
    },
  };
}

let message = "";
let hint = "";
let failed = false;

function explain() {
  el("current").hidden = currentOwner == null || !!statusLabel;
  el("current").textContent = t("currentSession", currentOwner);
  el("verified").textContent = t("verifiedSession", verified);
  el("hint").textContent = hint ? t("hint", hint) : "";
  notice(statusLabel ? t(statusLabel) : serverMessage(message, locale), failed);
}
window.addEventListener("localechange", explain);

function step(name) {
  for (const id of ["phone", "code", "password"]) el(id).hidden = id !== name;
  el("review").hidden = name !== "review";
  el("retry").hidden = name === "phone" || name === "restart";
  el("qr").parentElement.hidden = name !== "phone";
  if (name === "review") el("replace").focus();
  else if (name && name !== "restart") el(name).querySelector("input").focus();
}

async function show(result) {
  el("qr-image").hidden = !result.qr_svg;
  if (result.qr_svg) {
    el("qr-image").src = "data:image/svg+xml," + encodeURIComponent(result.qr_svg);
    poll = setTimeout(() => run(() => loadQr(false)), 5000);
  } else {
    el("qr-image").removeAttribute("src");
  }
  if (result.status === 0 && currentOwner == null) {
    location.replace("/admin");
    return;
  }
  if (result.status === 6) {
    attempt = undefined;
    step("restart");
    statusLabel = result.installed ? "switchingSession" : "replaceFailed";
    failed = !result.installed;
    explain();
    if (!result.installed) return;
    // The Web listener is stopped and rebound as part of the account restart.
    for (let i = 0; i < 60; i++) {
      await new Promise(resolve => setTimeout(resolve, 1000));
      const state = await sessionStatus().catch(() => null);
      if (state?.owner === verified) {
        location.replace("/admin");
        return;
      }
    }
    failed = true;
    statusLabel = "restartTimeout";
    explain();
    return;
  }
  if (result.status === 5) {
    verified = result.owner;
    step("review");
  }
  if (result.qr_svg) step(null);
  if (result.status === 2) step("password");
  if (result.status === 4) step("code");
  if (result.expired) cancelAttempt();
  if (result.status === 3 && (result.expired || el("code").hidden && el("password").hidden)) step("phone");
  hint = result.status === 2 ? result.content : "";
  message = result.msg || "";
  failed = result.status === 3 || message === "密码错误";
  explain();
}

el("replace").addEventListener("click", () => run(() =>
  api("web_relogin", {action: "confirm", id: attempt, owner: verified})));

function cancelAttempt() {
  if (!attempt) return;
  api("web_relogin", {action: "cancel", id: attempt}, {keepalive: true}).catch(() => {});
  attempt = verified = undefined;
}

el("retry").addEventListener("click", () => {
  clearTimeout(poll);
  cancelAttempt();
  el("qr-image").hidden = true;
  el("qr-image").removeAttribute("src");
  el("password").reset();
  el("code").reset();
  message = hint = "";
  explain();
  step("phone");
});

async function run(action) {
  if (busy) return;
  clearTimeout(poll);
  busy = true;
  for (const button of document.querySelectorAll("button")) button.disabled = true;
  try {
    await show(await action());
  } catch (error) {
    message = "";
    showError(error.name === "NotAllowedError" ? new Error(t("cancelled")) : error);
  } finally {
    busy = false;
    for (const button of document.querySelectorAll("button")) button.disabled = false;
  }
}

function loadQr(start) {
  passwordRoute = "web_login";
  return login("qr", undefined, "web_login?image=true", undefined, start);
}

el("qr").addEventListener("click", () => run(() => loadQr(true)));
el("passkey").addEventListener("click", () => run(async () => {
  passwordRoute = "web_login_passkey_2fa";
  const options = await login("passkey_options", undefined, "web_login_passkey", undefined, true);
  if (options.status !== 1) return options;
  const credential = await assertion(options.content);
  return login("passkey", credential, "web_login_passkey", credential);
}));

for (const [name, path] of [["phone", "web_login_phone"], ["code", "web_login_code"], ["password", null]]) {
  el(name).addEventListener("submit", event => {
    event.preventDefault();
    const form = event.currentTarget;
    run(() => {
      if (name === "phone") passwordRoute = "web_login";
      const value = form.elements[name].value;
      if (name !== "phone") form.reset();
      return login(name, value, path ?? passwordRoute, {[name]: value}, name === "phone");
    });
  });
}
window.addEventListener("pagehide", () => {
  clearTimeout(poll);
  cancelAttempt();
});
initialize().catch(showError);
