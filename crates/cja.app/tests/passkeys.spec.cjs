const {test, expect} = require("@playwright/test");
const origin = `http://localhost:${process.env.PORT || 3000}`;
const url = origin + "/passkeys";
test.use({viewport:{width:375,height:812}, trace:"off"});
test.beforeEach(async ({page}) => {
  await page.route("https://fonts.**", r => r.abort());
});

async function device(page, run) {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  const {authenticatorId} = await cdp.send("WebAuthn.addVirtualAuthenticator", {options:{
    protocol:"ctap2",transport:"internal",hasResidentKey:true,hasUserVerification:true,
    isUserVerified:true,automaticPresenceSimulation:true
  }});
  const send = (method, args={}) => cdp.send("WebAuthn."+method,{authenticatorId,...args});
  try { await run(send); } finally { await send("removeVirtualAuthenticator"); }
}

async function mobile(page, action) {
  const button=page.locator(`[data-action="${action}"]`);
  await expect(button).toBeEnabled();
  await button.focus();
  await expect(button).toBeFocused();
  expect((await button.boundingBox()).height).toBeGreaterThanOrEqual(44);
  await expect(page.getByRole("status")).toBeVisible();
  expect(await page.evaluate(()=>document.documentElement.scrollWidth<=document.documentElement.clientWidth)).toBe(true);
}

const cookie = async page => (await page.context().cookies(url)).find(c=>c.name==="cja-demo-local");
async function rotated(page,old) {
  expect((await cookie(page)).value!==old.value).toBeTruthy();
  const isolated=await page.context().browser().newContext();
  try {
    await isolated.addCookies([old]);
    const html=await (await isolated.request.get(url)).text();
    expect(html.includes("Signed in as")).toBeFalsy();
    expect(html.includes("Create passkey")).toBeTruthy();
  } finally { await isolated.close(); }
}

test("resident signup, refusal, replay, fresh login and deletion",async({page,context})=>{
 await device(page,async send=>{
  await page.goto(origin);
  await page.getByText("Try the passkey demo",{exact:false}).click();
  await mobile(page,"signup");
  const signup=page.locator('[data-action=signup]');
  const login=page.locator('[data-action=login]');
  const status=page.getByRole("status");
  const alias=page.locator("main strong");
  const first=await cookie(page);
  await send("setAutomaticPresenceSimulation",{enabled:false});
  await signup.click();
  await page.locator("#cancel").click();
  await expect(status).toContainText("Canceled");
  await expect(alias).toHaveCount(0);
  await send("setAutomaticPresenceSimulation",{enabled:true});
  await signup.click();
  await expect(alias).toHaveText(/^CJA demo [a-f0-9]{12}$/);
  const name=await alias.textContent();
  const keys=(await send("getCredentials")).credentials;
  expect(keys.length).toBe(1);
  expect(keys[0].isResidentCredential).toBe(true);
  await rotated(page,first);
  await mobile(page,"logout");
  await page.screenshot({path:"/tmp/cja-demo-3210.png",fullPage:true});
  await page.getByText("Sign out",{exact:true}).click();
  await expect(signup).toBeVisible();
  await context.clearCookies();
  await page.reload();
  await mobile(page,"login");
  const fresh=await cookie(page);
  const csrf=await page.locator("main").getAttribute("data-csrf");
  const headers={Origin:origin,"X-Demo-CSRF":csrf};
  let original;
  await page.route("**/login/finish",async route=>{
    original=route.request().postDataJSON();
    const changed=structuredClone(original);
    const sig=changed.response.signature;
    changed.response.signature=sig.slice(0,-2)+(sig.at(-2)==="A"?"B":"A")+sig.at(-1);
    await route.continue({postData:JSON.stringify(changed)});
  },{times:1});
  const start=page.waitForResponse(url+"/login/start");
  const finish=page.waitForResponse(url+"/login/finish");
  await login.click();
  expect((await (await start).json()).publicKey.allowCredentials??[]).toEqual([]);
  const refused=await finish;
  expect(refused.status()).toBe(409);
  expect(await refused.json()).toEqual({error:"refused"});
  await expect(status).toContainText("refused");
  await expect(alias).toHaveCount(0);
  const replay=await page.request.post(url+"/login/finish",{headers,data:original});
  expect(replay.status()).toBe(409);
  expect(await replay.json()).toEqual({error:"refused"});
  await page.reload();
  await expect(signup).toBeVisible();
  await login.click();
  await expect(alias).toHaveText(name);
  await rotated(page,fresh);
  const other=await context.newPage();
  await other.goto(url,{waitUntil:"domcontentloaded"});
  await expect(other.locator("main strong")).toHaveText(name);
  await mobile(page,"delete");
  await page.locator("[data-action=delete]").click();
  await expect(signup).toBeVisible();
  for(const tab of [page,other]){
    await tab.reload({waitUntil:"domcontentloaded"});
    await expect(tab.locator("main strong")).toHaveCount(0);
    await expect(tab.locator("[data-action=signup]")).toBeVisible();
  }
  const missing=page.waitForResponse(url+"/login/finish");
  await login.click();
  expect((await missing).status()).toBe(409);
  await expect(status).toContainText("refused");
  await mobile(page,"login");
  await expect(alias).toHaveCount(0);
 });
});

test("request guards and capacity guidance",async({page})=>{
 await device(page,async()=>{
  await page.addInitScript(()=>{
    window.calls=0;
    const create=navigator.credentials.create.bind(navigator.credentials);
    navigator.credentials.create=(...args)=>{window.calls++;return create(...args)};
  });
  await page.goto(url);
  const token=await page.locator("main").getAttribute("data-csrf");
  const post=(headers,data="{}")=>page.request.post(url+"/login/start",{headers:{"Content-Type":"application/json",Origin:origin,...headers},data});
  const auth={"X-Demo-CSRF":token};
  for(const h of [{},{"X-Demo-CSRF":"synthetic-csrf-marker"},{...auth,Origin:"https://invalid.example"}]){
    expect((await post(h)).status()).toBe(403);
  }
  expect((await post(auth,'{"marker":"synthetic-body-marker"}')).status()).toBe(400);
  expect((await post(auth,"[]")).status()).toBe(400);
  expect((await post(auth,"{}".padEnd(65536))).status()).toBe(200);
  expect((await post(auth,"{}".padEnd(65537))).status()).toBe(413);
  const status=page.getByRole("status");
  const signup=page.locator("[data-action=signup]");
  for(const [phase,error,text] of [["start","busy","Wait a minute"],["start","account_full","existing passkey"],["finish","account_full",/Remove the unusable CJA demo [a-f0-9]{12} entry/]]){
    await page.route("**/signup/"+phase,r=>r.fulfill({status:429,json:{error}}),{times:1});
    await signup.click();
    await expect(status).toContainText(text);
    expect(await page.evaluate(()=>window.calls)).toBe(phase==="start"?0:1);
    await mobile(page,"login");
    await expect(page.locator("main strong")).toHaveCount(0);
  }
 });
});

test("unsupported browser",async({page})=>{
 await page.addInitScript(()=>Object.defineProperty(window,"PublicKeyCredential",{value:undefined}));
 await page.goto(url);
 await expect(page.getByRole("status")).toContainText("Passkeys unavailable");
 await expect(page.locator("[data-action=signup]")).toBeDisabled();
 await expect(page.locator("[data-action=login]")).toBeDisabled();
 await expect(page.locator("main strong")).toHaveCount(0);
});
