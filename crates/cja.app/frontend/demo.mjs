const root = document.querySelector(".demo");
const urls = root.dataset;
const status = root.querySelector('[role="status"]');
const cancel = root.querySelector("#cancel");
const actions = [...root.querySelectorAll("[data-action]")];
const supported = isSecureContext && window.PublicKeyCredential &&
  navigator.credentials?.create && navigator.credentials?.get;
const ceremony = action => action === "signup" || action === "login";

function announce(message) {
  if (status.textContent !== message) status.textContent = message;
}

async function post(url, data = {}) {
  const response = await fetch(url, {
    method: "POST", mode: "same-origin", cache: "no-store",
    headers: { "Content-Type": "application/json", "X-Demo-CSRF": urls.csrf },
    body: JSON.stringify(data)
  });
  if (!response.ok) {
    const { error } = await response.json();
    throw Object.assign(new Error(), { codeName: error, status: response.status });
  }
  return response.json();
}

async function run(action) {
  let saved;
  try {
    if (ceremony(action)) {
      const { register, authenticate } = await import(urls.client);
      const options = await post(urls[action + "Start"]);
      const controller = new AbortController();
      cancel.hidden = false;
      cancel.onclick = () => controller.abort();
      cancel.focus();
      announce("Follow your device prompt or cancel to try again.");
      const result = await (action === "signup" ? register : authenticate)(
        options, { signal: controller.signal });
      cancel.hidden = true;
      if (action === "signup") saved = options.publicKey.user.name;
      announce("Checking passkey…");
      await post(urls[action + "Finish"], result);
    } else {
      await post(urls[action]);
    }
    location.reload();
  } catch (error) {
    if (error.codeName === "account_full") {
      announce(saved
        ? `Signup is full. Remove the unusable ${saved} entry from your device or password manager before trying later.`
        : "Signup is full. Try later or sign in with an existing passkey.");
    } else if (error.name === "NotAllowedError") {
      announce("Canceled, timed out or no matching passkey. Try again.");
    } else if (error.name === "AbortError") {
      announce("Canceled. Try again when ready.");
    } else if (error.status === 429) {
      announce("Too many attempts. Wait a minute and try again.");
    } else if ([401,403].includes(error.status)) {
      announce("This page is stale. Reload the demo to retry.");
    } else if (error.status === 409) {
      announce("Passkey refused. Try again with a current demo passkey.");
    } else {
      announce("Couldn’t confirm the result. Check your connection and reload before retrying.");
    }
  }
}

for (const button of actions) {
  const action = button.dataset.action;
  if (ceremony(action) && !supported) {
    button.disabled = true;
    announce("Passkeys unavailable. Retry in a secure browser with passkey support.");
    continue;
  }
  button.onclick = async () => {
    actions.forEach(b => b.disabled = true);
    announce("Working…");
    try {
      if (navigator.locks) {
        await navigator.locks.request("cja-demo", { ifAvailable: true }, lock =>
          lock ? run(action) : announce("Finish in the other tab, then reload."));
      } else await run(action);
    } catch {
      announce("Couldn’t start. Reload the demo and retry.");
    } finally {
      cancel.hidden = true;
      actions.forEach(b => b.disabled = false);
      button.focus();
    }
  };
}
