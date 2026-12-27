// Browser test of signing in (RFC 0005), against real engines with a simulator device and accounts of their own:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/signing_in.js <opentag-engine binary> [screenshot-dir]
// The login page with each of its messages, the first login, a session that ends under a form that is half filled (the same person
// goes on, and somebody else gets a new page), and a live feed that is closed with its session, also while the dialog for one's own
// password is open. In English and in the pseudo
// language. Fails on any assertion, console error or Content-Security-Policy violation. Everybody and every password is invented.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const { spawnSync } = require("child_process");
const w = require("./live_world.js");
const { stored } = require("./stored.js");
const { fs, path, check, shot, waitFor, http, person, PASSWORD, ADMIN, problems } = w;
const { GONE, NEW_PASSWORD, words, shows, visible, hidden, session, keyboardAt, fill, node, visitor, readable, expecting } = require("./accounts_world.js");

// ---------------------------------------------------------------------------------------------- the login page
async function loginPage(browser, pseudo) {
  const n = await node("login" + pseudo, { people: { ada: "admin", vera: "viewer", otto: "operator" } });
  const page = await visitor(browser, pseudo, "login");
  await page.addInitScript(() => sessionStorage.setItem("opentag.token", "from before"));
  const asked = [];
  page.on("request", (r) => { if (r.url().includes("/api/v1/")) asked.push(r); });
  await page.goto(n.base + "/ui/#/streams");
  await visible(page, "#view-login form");
  check(await page.evaluate(() => sessionStorage.getItem("opentag.token")) === null, "a token from before there were accounts is removed");
  const form = await page.evaluate(() => [...document.querySelectorAll("#view-login form input:not([type=checkbox])")].map((i) => [i.name, i.type, i.autocomplete].join(" ")));
  check(form.join() === "username text username,password password current-password", "a password manager knows the fields: " + form.join());
  await keyboardAt(page, "input[name=username]");
  await fill(page, "#view-login", { username: "ada", password: "not the password" });
  await page.check("#view-login input[name=reveal]");
  check(await page.getAttribute("#view-login input[name=password]", "type") === "text", "the password can be shown");
  await page.uncheck("#view-login input[name=reveal]");
  await page.focus("#view-login input[name=password]");
  await page.keyboard.press("Enter");
  await shows(page, "#login-error", "login.wrong");
  await readable(page, "#view-login", "the login page with a wrong password");
  await page.translated("#view-login", "a wrong password");
  await shot(page, "login-wrong");

  // ---- too many wrong tries for one name: that name waits, with the seconds, and the others do not. The first wait is one second
  // long, so the clock of the page stands still until everything has been looked at
  await page.clock.install();
  await page.clock.pauseAt(Date.now() + 60000);
  await waitFor(async () => {
    await fill(page, "#view-login", { username: "otto", password: "wrong" });
    const answer = page.waitForResponse((r) => r.url().endsWith("/login"));
    await page.click("#view-login button[type=submit]");
    return (await answer).status() === 429;
  }, "the engine to make otto wait");
  // the page draws with its clock: a few frames pass, and no second does
  await waitFor(async () => { await page.clock.runFor(20); return page.isVisible("#login-wait"); }, "the sentence with the seconds", 15000);
  check(/[1-9]/.test(await page.innerText("#login-wait")), "the page says how long to wait: " + await page.innerText("#login-wait"));
  await shows(page, "#login-error", "login.too_many");
  check(await page.isDisabled("#view-login button[type=submit]"), "nobody can press the button while the page counts the seconds");
  await page.translated("#view-login", "waiting");
  await shot(page, "login-wait");
  await page.clock.resume();
  await waitFor(async () => page.isEnabled("#view-login button[type=submit]"), "the end of the waiting", 90000);
  await hidden(page, "#login-wait");
  await hidden(page, "#login-error");
  check(true, "the message goes with the last second");

  await fill(page, "#view-login", { username: "ADA", password: PASSWORD });
  await page.keyboard.press("Enter");
  await visible(page, "#view-streams");
  check(page.url().endsWith("#/streams") && (await page.innerText("#who-button")).includes("ada · admin"), "the page that was asked for opens, and the name is as the account has it");
  const sent = asked.filter((r) => r.headers()["x-opentag-session"]);
  check(sent.length > 0 && sent.every((r) => r.headers()["x-opentag-session"].length === 64) && !asked.some((r) => r.headers().authorization), "the page sends its session, and no password in a header");
  await page.reload();
  await visible(page, "#view-streams");
  check(true, "the tab stays signed in when it is loaded again");

  // ---- an engine that cannot read its accounts, and one that is not there
  await page.context().close();
  const other = await visitor(browser, pseudo, "no accounts to read");
  fs.renameSync(path.join(n.dir, "users.json"), path.join(n.dir, "kept.json"));
  fs.writeFileSync(path.join(n.dir, "users.json"), "{broken");
  await waitFor(async () => (await http(n.port, "GET", "/api/v1/auth-info")).json.problem, "the engine to see the broken file");
  await other.goto(n.base + "/ui/");
  await shows(other, "#login-unreadable", "login.unreadable");
  check((await other.innerText("#login-unreadable code")).includes("users.json") && !(await other.isVisible("#view-login form")), "the page says which file it is, and does not ask for a password");
  await other.translated("#view-login", "accounts that cannot be read");
  await shot(other, "login-unreadable");
  const kept = JSON.parse(fs.readFileSync(path.join(n.dir, "kept.json"), "utf8"));
  kept.users[0].token_env = "OPENTAG_API_TOKEN";         // the password is still the token of before
  fs.writeFileSync(path.join(n.dir, "users.json"), JSON.stringify(kept));
  await visible(other, "#view-login form");
  check(true, "the page goes on by itself when the file is repaired");
  await shows(other, "#login-tokens", "login.tokens_are_passwords");
  check(true, "whoever has a token is told that it is the password of an account now");
  await other.translated("#view-login", "the sentence about tokens");
  await shot(other, "login-tokens");
  await other.alone();
  await expecting(GONE, async () => {
    await n.stop();
    await fill(other, "#view-login", { username: "ada", password: PASSWORD });
    await other.click("#view-login button[type=submit]");
    await shows(other, "#login-error", "login.no_answer");
    check(true, "the page says that the engine does not answer");
  });
  await other.context().close();
}

// ---------------------------------------------------------------------------------------------- a node without accounts
async function firstLogin(browser, pseudo) {
  const n = await node("network" + pseudo, { people: null, network: true });
  // ---- from another computer there is nothing to sign in with, and the page says what to do
  const far = await visitor(browser, pseudo, "another computer", { headers: { "X-Forwarded-For": "192.0.2.7" } });
  await far.goto(n.base + "/ui/#/streams");
  await shows(far, "#login-no-accounts", "login.no_accounts");
  check((await far.innerText("#login-no-accounts")).includes(`http://localhost:${n.port}/ui/`) && !(await far.isVisible("#view-login form")), "another computer is told what to do on this one");
  far.known.add("http://localhost:" + n.port + "/ui/");
  await far.translated("#view-login", "no accounts yet, from another computer");
  await shot(far, "login-elsewhere");

  // ---- on this computer: the first account and the broker
  const page = await visitor(browser, pseudo, "first login");
  await page.goto(n.base + "/ui/#/streams");
  await visible(page, "#view-setup");
  check(!(await page.isVisible("#setup-skip")), "nobody can look around without an account where the engine listens on the network");
  await keyboardAt(page, "#view-setup input[name=username]");
  await fill(page, "#view-setup", { username: "anna", password: "short", "password-again": "short" });
  await page.click("#view-setup button[type=submit]");
  await shows(page, "#setup-password-error", "password.too_short", { n: 10 });
  await keyboardAt(page, "#view-setup input[name=password]");
  await readable(page, "#view-setup", "the first login with a short password");
  await fill(page, "#view-setup", { password: NEW_PASSWORD, "password-again": NEW_PASSWORD + "!" });
  await page.click("#view-setup button[type=submit]");
  await shows(page, "#setup-again-error", "password.differs");
  await page.translated("#view-setup", "the first login");
  await shot(page, "setup-errors");
  await fill(page, "#view-setup", { username: "anna k", password: NEW_PASSWORD, "password-again": NEW_PASSWORD });
  await page.click("#view-setup button[type=submit]");
  await visible(page, "#setup-name-error");
  check(!(await http(n.port, "GET", "/api/v1/auth-info")).json.accounts, "a name that the engine refuses makes no account, and the words are at the field");
  await fill(page, "#view-setup", { username: "anna", "mqtt-host": "192.0.2.20", "mqtt-prefix": "plant" });
  await page.click("#view-setup button[type=submit]");
  await visible(page, "#view-streams");
  await shows(page, "#flash", "setup.done_restart", { name: "anna" });
  check((await page.innerText("#who-button")).includes("anna · admin"), "whoever made the first account is signed in, on the page that was asked for");
  check(stored(path.resolve(process.argv[2]), n.dir, "node.yaml").includes("192.0.2.20"), "the broker is in node.yaml");
  await visible(far, "#view-login form");
  check(true, "the page on the other computer goes on by itself");
  for (const p of [page, far]) await p.context().close();

  // ---- the engine listens on this computer only: look first
  const local = await node("local" + pseudo, { people: null });
  const reader = await visitor(browser, pseudo, "reading without accounts");
  await reader.goto(local.base + "/ui/#/streams");
  await visible(reader, "#view-setup");
  await reader.click("#setup-skip");
  await visible(reader, "#view-streams");
  await shows(reader, "#no-accounts", "shell.open_mode");
  check(!(await reader.isVisible("#who-button")) && (await reader.innerText("#who-text")).includes(words("account.nobody")), "nobody is signed in, so there is no menu at the name");
  await reader.translated("#no-accounts", "the banner of a node without accounts");
  await shot(reader, "no-accounts");
  await reader.click("#no-accounts a");
  await visible(reader, "#view-setup");
  await reader.click("#setup-skip");
  await visible(reader, "#view-tree");
  const made = spawnSync(path.resolve(process.argv[2]), ["user", "add", "anna", "--role", "admin", "--password-stdin", "--keep-password", "--config", local.dir], { cwd: local.dir, input: NEW_PASSWORD });
  check(made.status === 0, "somebody makes the first account on the command line");
  await visible(reader, "#view-login form");
  check(reader.url().endsWith("#/tree"), "the page that read without an account asks for the password by itself");
  await w.signIn(reader, person("anna", NEW_PASSWORD));
  await visible(reader, "#view-tree");
  await reader.context().close();
}

// ---------------------------------------------------------------------------------------------- a session that ends
async function sessionEnds(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "session");
  const halfFilled = async (id) => {
    await page.goto(n.base + "/ui/#/streamnew");
    await visible(page, "#stream-form input[name=id]");
    await page.fill("#stream-form input[name=id]", id);
    await page.fill("#stream-form textarea[name=include]", "Sim/**");
    await page.selectOption("#stream-form select[name=connection]", "hist");
    await page.fill("#stream-form input[name=topic]", "plant/data");
    await page.evaluate(() => { window.sameAsBefore = true; });
  };
  const same = () => page.evaluate(() => window.sameAsBefore === true);
  await page.goto(n.base + "/ui/#/streamnew");
  await w.signIn(page, ADMIN);
  await halfFilled("half-filled");
  await page.focus("#stream-form textarea[name=include]");
  await page.alone();                                    // in the pseudo language: the engine is not there for a while

  // ---- the engine is started again under the form
  await expecting(GONE, async () => { await n.stop(); await n.start(); await visible(page, "#again"); });
  await shows(page, "#again", "again.goes_on", { name: "ada" });
  await keyboardAt(page, "#again input[name=password]");
  check(await page.inputValue("#stream-form input[name=id]") === "half-filled" && page.url().endsWith("#/streamnew"), "the dialog lies over the page, which stays as it is");
  await page.translated("#again", "signing in again");
  await shot(page, "session-ended");
  for (let i = 0; i < 8; i++) {
    await page.keyboard.press("Tab");
    if (await page.evaluate(() => document.activeElement !== document.body && !document.activeElement.closest("#again"))) throw new Error("the keyboard reaches the page behind the dialog");
  }
  await page.keyboard.press("Escape");
  check(await page.isVisible("#again"), "the keyboard stays in the dialog, and Escape does not close it");
  await fill(page, "#again", { password: "not the password" });
  await page.keyboard.press("Enter");
  await shows(page, "#again-error", "login.wrong");
  await readable(page, "#again", "signing in again");
  await page.keyboard.type(PASSWORD);                    // the wrong one is marked, so this goes in its place
  await page.keyboard.press("Enter");
  await hidden(page, "#again");
  await keyboardAt(page, "#stream-form textarea[name=include]");
  check(await same() && await page.inputValue("#stream-form input[name=id]") === "half-filled" && await page.inputValue("#stream-form textarea[name=include]") === "Sim/**", "ada goes on with the form, where the keyboard was");

  // ---- a request that failed because of it is asked again. What the page asks by itself is held back, so that this one is the first
  let letGo;
  const held = new Promise((resolve) => { letGo = resolve; });
  await page.route("**/api/v1/**", async (route) => { if (route.request().method() === "GET") await held; await route.continue().catch(() => {}); });
  const refused = page.waitForResponse((r) => r.url().endsWith("/api/v1/streams") && r.status() === 401);
  await fetch(n.base + "/api/v1/logout", { method: "POST", headers: { "X-OpenTag-Session": await session(page) } });
  await page.click("#stream-save");
  check((await (await refused).json()).reason === "session_ended", "the engine refuses to save the stream");
  await visible(page, "#again");
  letGo();
  await fill(page, "#again", { password: PASSWORD });
  await page.keyboard.press("Enter");
  await waitFor(async () => (await http(n.port, "GET", "/api/v1/streams/half-filled", ADMIN)).status === 200, "the stream to be saved without another click", 15000);
  await visible(page, "#streams-table");                 // the page goes there when it has the answer
  check(await same(), "what was asked before goes on by itself");
  await page.alone();

  // ---- another 401 is not a session that has ended
  await page.route("**/api/v1/project/pending", (route) => route.fulfill({ status: 401, contentType: "application/json", body: JSON.stringify({ detail: "no", reason: "wrong_password" }) }));
  await Promise.all([page.waitForResponse((r) => r.url().endsWith("/pending") && r.status() === 401), page.click(".nav a[href='#/dashboard']")]);
  await visible(page, "#view-dashboard");
  check(!(await page.isVisible("#again")) && await session(page) !== null, "only session_ended asks for the password again");
  await page.unroute("**/api/v1/project/pending");

  // ---- somebody else signs in there: a new page
  await halfFilled("of-ada");
  await page.evaluate(() => sessionStorage.setItem("opentag.import", "of ada"));
  await fetch(n.base + "/api/v1/logout", { method: "POST", headers: { "X-OpenTag-Session": await session(page) } });
  await visible(page, "#again");
  await page.click("#again-other");
  await shows(page, "#again", "again.other_warning", { name: "ada" });
  await keyboardAt(page, "#again input[name=username]");
  await page.translated("#again", "somebody else signs in");
  await shot(page, "session-somebody-else");
  await page.click("#again-back");
  await keyboardAt(page, "#again input[name=password]");
  await page.click("#again-other");
  await keyboardAt(page, "#again input[name=username]");
  await fill(page, "#again", { username: "vera", password: PASSWORD });
  await page.keyboard.press("Enter");
  await waitFor(async () => (await page.innerText("#who-button")).includes("vera · viewer"), "vera at the name", 15000);
  const typed = page.locator("#stream-form input[name=id]");
  check(!(await same()) && await page.evaluate(() => sessionStorage.getItem("opentag.import")) === null && ((await typed.count()) === 0 || await typed.inputValue() === ""), "vera has a new page, with nothing of ada in it");
  await page.context().close();
}

// ---- the live feed closes with 4401: an admin gave the account another password
async function feedEnds(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "feed"), sockets = [];
  page.on("websocket", (s) => sockets.push(s));
  await page.clock.install();
  await page.goto(n.base + "/ui/#/quick");
  await w.signIn(page, person("otto"));
  await page.locator("#view-quick button, #view-quick a", { hasText: "S1" }).first().click();
  const value = () => page.locator("#view-quick table tbody tr").first().innerText();
  const moves = async () => { const now = await value(); await waitFor(async () => (await value()) !== now, "the values to move", 15000); };
  await moves();
  await waitFor(async () => (await page.innerText("#quick-mode")).replace(/[⟦⟧]/g, "") === words("quick.mode_live"), "the live feed", 15000);
  await page.evaluate(() => { window.sameAsBefore = true; });
  await page.alone();
  // nothing but the feed can tell the page: what it asks of the engine gets no answer
  let letGo;
  const held = new Promise((resolve) => { letGo = resolve; });
  await page.route("**/api/v1/**", async (route) => { if (route.request().method() === "GET") await held; await route.continue().catch(() => {}); });
  check((await http(n.port, "PATCH", "/api/v1/users/otto", ADMIN, { password: "given by ada", change_password: true })).status === 200, "ada gives otto another password");
  await visible(page, "#again");
  check(true, "a feed that ends with its session asks for the password");
  const opened = sockets.length;
  await page.clock.runFor(60000);
  check(sockets.length === opened, "and is not tried again before somebody has signed in: " + (sockets.length - opened));
  letGo();
  await fill(page, "#again", { password: "given by ada" });
  await page.keyboard.press("Enter");
  await visible(page, "#own-password");
  check(!(await page.isVisible("#again")), "and otto chooses a password of his own before he goes on");
  await fill(page, "#own-password", { "new-password": NEW_PASSWORD, "new-password-again": NEW_PASSWORD });
  await page.keyboard.press("Enter");
  await hidden(page, "#own-password");
  await moves();
  check(await page.evaluate(() => window.sameAsBefore) && !(await page.isVisible("#again")), "the page goes on where it was, and the values move again");
  await page.context().close();
}

// ---- the session ends under the dialog for one's own password, because an admin set another one meanwhile
async function endsUnderOwnPassword(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "own password");
  await page.goto(n.base + "/ui/#/streams");
  await w.signIn(page, person("nora"));
  await page.evaluate(() => { window.sameAsBefore = true; });
  await page.alone();
  await page.click("#who-button");
  await page.click("#who-password");
  await shows(page, "#own-password h2", "password.title");
  await fill(page, "#own-password", { current: PASSWORD, "new-password": "typed before that", "new-password-again": "typed before that" });
  const sent = [];
  page.on("request", (r) => { if (r.method() === "PUT") sent.push(r.postDataJSON().new); });
  // until `letGo` the page does not hear of the end of its session, so that she presses the button first
  let letGo, held;
  const hold = () => { held = new Promise((resolve) => { letGo = resolve; }); };
  hold();
  await page.route("**/api/v1/**", async (route) => { if (route.request().method() === "GET" && !route.request().url().endsWith("/whoami")) await held; await route.continue().catch(() => {}); });
  check((await http(n.port, "PATCH", "/api/v1/users/nora", ADMIN, { password: "given by ada", change_password: true })).status === 200, "ada gives nora another password while nora changes her own");
  await page.click("#own-password button[type=submit]");
  await visible(page, "#again");
  letGo();
  await fill(page, "#again", { password: "given by ada" });
  await page.keyboard.press("Enter");
  await shows(page, "#own-password h2", "password.title_forced");
  await hidden(page, "#own-password input[name=current]");
  check(await page.inputValue("#own-password input[name=new-password]") === "", "the dialog begins again: nora has to choose a password of her own, and nothing of before is in it");
  await keyboardAt(page, "#own-password input[name=new-password]");
  // the one she had is a password of her own too, and with it the change of before would be right
  await fill(page, "#own-password", { "new-password": PASSWORD, "new-password-again": PASSWORD });
  await page.keyboard.press("Enter");
  await page.waitForResponse((r) => r.url().endsWith("/streams/_status") && r.status() === 200);
  await hidden(page, "#own-password");
  check(await page.evaluate(() => window.sameAsBefore) && await page.isVisible(".nav") && (await page.innerText("#who-button")).includes("nora"), "the page goes on where it was");
  check(sent.join() === "typed before that," + PASSWORD && (await http(n.port, "GET", "/api/v1/whoami", person("nora"))).status === 200, "and the password is the one she chose last: " + sent.join());

  // ---- nobody else chose one: what she asked for is done when she has signed in
  hold();
  await page.click("#who-button");
  await page.click("#who-password");
  await fill(page, "#own-password", { current: PASSWORD, "new-password": NEW_PASSWORD, "new-password-again": NEW_PASSWORD });
  await fetch(n.base + "/api/v1/logout", { method: "POST", headers: { "X-OpenTag-Session": await session(page) } });
  await page.click("#own-password button[type=submit]");
  await visible(page, "#again");
  letGo();
  await fill(page, "#again", { password: PASSWORD });
  await page.keyboard.press("Enter");
  await hidden(page, "#own-password");
  check((await http(n.port, "GET", "/api/v1/whoami", person("nora", NEW_PASSWORD))).status === 200, "a session that ended under the change of a password asks for the old one, and the change is made");
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      console.log(pseudo ? "---- in the pseudo language" : "---- in English");
      await loginPage(browser, pseudo);
      await firstLogin(browser, pseudo);
      const n = await node("main" + pseudo, { people: { ada: "admin", vera: "viewer", otto: "operator", nora: "operator" }, more: "connections: {hist: {type: mqtt, host: 127.0.0.1, port: 1}}\n" });
      await sessionEnds(browser, pseudo, n);
      await feedEnds(browser, pseudo, n);
      await endsUnderOwnPassword(browser, pseudo, n);
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } catch (e) {
    await w.keepFailure();
    throw e;
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
