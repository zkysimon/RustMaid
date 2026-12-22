import {api, el, notice, showError} from "./http.js";

el("login").addEventListener("submit", async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const button = form.querySelector("button");
  if (button.disabled) return;
  button.disabled = true;
  try {
    const result = await api("login", {password: form.elements.password.value});
    form.reset();
    if (result.status === 0) location.replace("/admin");
    else notice(result.msg);
  } catch (error) {
    showError(error);
  } finally {
    button.disabled = false;
  }
});
