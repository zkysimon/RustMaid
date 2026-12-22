import {api, el, notice, showError} from "./http.js";

let poll;
let busy = false;
let passwordRoute = "web_login";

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
    throw new Error("This browser requires a secure context with passkey support.");
  }
  const publicKey = {...options, challenge: fromBase64(options.challenge)};
  if (options.allowCredentials) {
    publicKey.allowCredentials = options.allowCredentials.map(item => ({...item, id: fromBase64(item.id)}));
  }
  const credential = await navigator.credentials.get({publicKey});
  if (!credential) throw new Error("No credential was selected.");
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

function show(result) {
  el("qr-image").hidden = !result.qr_svg;
  if (result.qr_svg) {
    el("qr-image").src = "data:image/svg+xml," + encodeURIComponent(result.qr_svg);
    poll = setTimeout(() => run(loadQr), 5000);
  } else {
    el("qr-image").removeAttribute("src");
  }
  if (result.status === 0) {
    location.replace("/admin");
    return;
  }
  if (result.status === 2 || result.status === 4) {
    el("code").hidden = result.status !== 4;
    el("password").hidden = result.status !== 2;
    el("hint").textContent = result.status === 2 && result.content ? "Hint: " + result.content : "";
    el(result.status === 4 ? "code" : "password").querySelector("input").focus();
  }
  notice(result.msg || "");
}

async function run(action) {
  if (busy) return;
  clearTimeout(poll);
  busy = true;
  for (const button of document.querySelectorAll("button")) button.disabled = true;
  try {
    show(await action());
  } catch (error) {
    showError(error);
  } finally {
    busy = false;
    for (const button of document.querySelectorAll("button")) button.disabled = false;
  }
}

function loadQr() {
  passwordRoute = "web_login";
  return api("web_login?image=true");
}

el("qr").addEventListener("click", () => run(loadQr));
el("passkey").addEventListener("click", () => run(async () => {
  passwordRoute = "web_login_passkey_2fa";
  const options = await api("web_login_passkey");
  if (options.status !== 1) return options;
  return api("web_login_passkey", await assertion(options.content));
}));

for (const [name, path] of [["phone", "web_login_phone"], ["code", "web_login_code"], ["password", null]]) {
  el(name).addEventListener("submit", event => {
    event.preventDefault();
    const form = event.currentTarget;
    run(() => {
      if (name === "phone") passwordRoute = "web_login";
      const value = form.elements[name].value;
      if (name !== "phone") form.reset();
      return api(path ?? passwordRoute, {[name]: value});
    });
  });
}
window.addEventListener("pagehide", () => clearTimeout(poll));
el(location.pathname === "/web_login_passkey" ? "passkey" : "qr").focus();
