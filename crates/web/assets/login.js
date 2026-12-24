import {api, el, notice, showError} from "./http.js";
import {locale} from "./i18n.js";
import {serverMessage} from "./messages.js";

el("login").addEventListener("submit", async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const button = form.querySelector("button");
  if (button.disabled) return;
  notice("");
  button.disabled = true;
  try {
    const result = await api("login", {password: form.elements.password.value});
    if (result.status === 0) location.replace("/admin");
    else notice(serverMessage(result.msg, locale), true);
  } catch (error) {
    showError(error);
    form.elements.password.focus();
  } finally {
    form.reset();
    button.disabled = false;
  }
});
