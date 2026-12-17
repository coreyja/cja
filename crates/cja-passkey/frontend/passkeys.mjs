function decode(value) {
  const binary = atob(value.replaceAll("-", "+").replaceAll("_", "/"));
  return Uint8Array.from(binary, c => c.charCodeAt(0));
}

function encode(buffer) {
  let binary = "";
  for (const byte of new Uint8Array(buffer)) binary += String.fromCharCode(byte);
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

function prepare(options) {
  const key = structuredClone(options.publicKey);
  key.challenge = decode(key.challenge);
  if (key.user) key.user.id = decode(key.user.id);
  for (const list of [key.allowCredentials, key.excludeCredentials]) {
    for (const descriptor of list ?? []) descriptor.id = decode(descriptor.id);
  }
  return key;
}

async function prompt(method, options) {
  const api = globalThis.navigator?.credentials;
  if (!api?.[method]) throw new Error("WebAuthn unavailable");
  const credential = await api[method](options);
  if (!credential) throw new Error("No credential returned");
  return credential;
}

export async function register(options, {signal} = {}) {
  const credential = await prompt("create", {publicKey: prepare(options), signal});
  const {id, type, rawId, response} = credential;
  const {credProps} = credential.getClientExtensionResults();
  return {
    id, type, rawId: encode(rawId),
    response: {
      clientDataJSON: encode(response.clientDataJSON),
      attestationObject: encode(response.attestationObject),
      transports: response.getTransports?.() ?? [],
    },
    clientExtensionResults: credProps ? {credProps} : {},
  };
}

export async function authenticate(options, {signal, conditional = false} = {}) {
  const request = {publicKey: prepare(options), signal};
  if (conditional) request.mediation = "conditional";
  const {id, type, rawId, response} = await prompt("get", request);
  return {
    id, type, rawId: encode(rawId),
    response: {
      clientDataJSON: encode(response.clientDataJSON),
      authenticatorData: encode(response.authenticatorData),
      signature: encode(response.signature),
      userHandle: response.userHandle == null ? null : encode(response.userHandle),
    },
    clientExtensionResults: {},
  };
}
