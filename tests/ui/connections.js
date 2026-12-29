// Browser test of the connections of the streams (docs/configuration/streams.md), against a real engine that starts with none:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/connections.js <opentag-engine binary> [screenshot-dir]
// A person who has never seen node.yaml makes a connection of every kind, tries one against a server that listens and one that does
// not, uses one in a new stream without losing what was typed there, changes and deletes; a viewer sees and cannot touch; the
// pseudo language. The servers are a web service and a small MQTT broker in this file. No PLC, no real data.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { stored, store } = require("./stored.js");
const ENGINE = w.path.resolve(process.argv[2]);
const { fs, path, net, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const webServer = require("http");
const { execFileSync } = require("child_process");

const TOKEN = "erp-token-77", PASSWORD = "line-secret-5";

// a web service that takes one token and keeps the paths it was given
async function startWeb() {
  const got = [];
  const server = webServer.createServer((req, res) => {
    const ok = req.headers.authorization === "Bearer " + TOKEN;
    if (ok && req.method === "POST") got.push(req.url);
    req.resume();
    res.writeHead(ok ? 200 : 401).end();
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  return { port: server.address().port, got };
}
// a web service that lets in whoever has a certificate of the authority `ca.pem` in `dir`; `line.pem` is one, `other.pem` another authority
async function startSecureWeb(dir) {
  const openssl = (...args) => execFileSync("openssl", args, { cwd: dir, stdio: "pipe" });
  const file = (name) => path.join(dir, name);
  const key = (name) => ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", name + ".key", "-subj", "/CN=" + name];
  for (const name of ["ca", "other"]) openssl("req", "-x509", ...key(name), "-out", name + ".pem", "-days", "2");
  fs.writeFileSync(file("names"), "subjectAltName=IP:127.0.0.1\n");
  for (const name of ["web", "line"]) {
    openssl("req", ...key(name), "-out", name + ".csr");
    openssl("x509", "-req", "-in", name + ".csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", name + ".pem", "-days", "2", "-extfile", "names");
  }
  const read = (name) => fs.readFileSync(file(name));
  const server = require("https").createServer({ key: read("web.key"), cert: read("web.pem"), ca: read("ca.pem"), requestCert: true, rejectUnauthorized: true }, (req, res) => { req.resume(); res.writeHead(200).end(); });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  return { port: server.address().port, file };
}
// a broker that knows CONNECT, PINGREQ and a PUBLISH, and one password
async function startBroker() {
  const server = net.createServer((s) => {
    let buf = Buffer.alloc(0);
    s.on("error", () => { /* the client left */ });
    s.on("data", (d) => {
      buf = Buffer.concat([buf, d]);
      while (buf.length > 1 && buf.length >= 2 + buf[1]) {           // no packet here is longer than 127 bytes
        const packet = buf.subarray(0, 2 + buf[1]);
        buf = buf.subarray(packet.length);
        if (packet[0] >> 4 === 1) s.write(Buffer.from([0x20, 2, 0, packet.includes(PASSWORD) ? 0 : 5]));
        if (packet[0] >> 4 === 12) s.write(Buffer.from([0xd0, 0]));
      }
    });
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  return { port: server.address().port };
}

// what a person types for each kind, what the engine must have then, and what the list says
function kinds(broker, nobody) {
  const database = { host: "db.example", database: "plant", user: "opentag", password: PASSWORD };
  const stored = { host: "db.example", database: "plant", tls: true };
  return [
    { kind: "mqtt", name: "plant-broker", type: { host: "127.0.0.1", port: String(broker), username: "line", password: PASSWORD },
      has: { host: "127.0.0.1", port: broker, username: "line" }, secrets: ["password"], place: "127.0.0.1:" + broker },
    { kind: "postgres", name: "reports", type: database, has: Object.assign({ port: 5432 }, stored), secrets: ["user", "password"], place: "db.example:5432/plant" },
    { kind: "mysql", name: "shop", type: database, has: Object.assign({ port: 3306 }, stored), secrets: ["user", "password"], place: "db.example:3306/plant" },
    { kind: "sqlserver", name: "mes", type: database, more: { trust_server_certificate: true }, has: Object.assign({ port: 1433, trust_server_certificate: true }, stored), secrets: ["user", "password"], place: "db.example:1433/plant" },
    { kind: "kafka", name: "events", type: { brokers: "k1.example\nk2.example:9093", tls: true, sasl: "scram_sha_256", user: "opentag", password: PASSWORD },
      has: { brokers: ["k1.example", "k2.example:9093"], tls: true, sasl: "scram_sha_256" }, secrets: ["user", "password"], place: "k1.example, k2.example:9093" },
    { kind: "nats", name: "bus", type: { servers: `nats://127.0.0.1:${nobody}` }, more: { timeout_ms: "800" }, has: { servers: [`nats://127.0.0.1:${nobody}`], auth: "none", timeout_ms: 800 }, secrets: [], place: `nats://127.0.0.1:${nobody}` },
  ];
}

// the dialog, as a person uses it
function dialog(page) {
  const box = page.locator("#cn-dlg");
  const at = () => page.evaluate(() => document.activeElement.id || document.activeElement.name || document.activeElement.className || document.activeElement.tagName);
  const field = (key) => box.locator(`[name=cn-${key}]`);
  return {
    box, field,
    // where the keyboard is: an id, a name or a class
    async keyboard(where, what) { await waitFor(async () => (await at()) === where, `the keyboard ${what}`, 15000).catch(async (e) => { throw new Error(`${e.message}: it is at ${await at()}`); }); check(true, `the keyboard is ${what}`); },
    async set(values) {
      for (const [key, value] of Object.entries(values)) {
        if (typeof value === "boolean") await field(key).setChecked(value);
        else if ((await field(key).evaluate((e) => e.tagName)) === "SELECT") await field(key).selectOption(value);
        else await field(key).fill(value);
      }
    },
    error: (key) => box.locator(`label:has([name=cn-${key}]) .field-error`),
    async pick(kind) { await box.locator(`button[name=cn-kind-${kind}]`).click(); await field("name").waitFor(); },
    async more() { if ((await page.getAttribute("#cn-more-toggle", "aria-expanded")) === "false") await page.click("#cn-more-toggle"); },
    async test(what) {
      await page.click("#cn-test");
      await waitFor(async () => /\(\d+\sms\)/.test(await page.locator("#cn-test-answer").innerText()), what, 15000);
      return page.locator("#cn-test-answer").innerText();
    },
    async save() { await page.click("#cn-save"); await box.waitFor({ state: "hidden" }); },
  };
}

async function main() {
  w.makeTmp();
  const web = await startWeb(), broker = await startBroker(), nobody = await w.freePort(), port = await w.freePort();
  const dir = w.nodeConfig("main", port, [{ id: "Plant A/PLC1", driver: "simulator", host: "sim", port: 0, tags: [{ name: "LEVEL", address: "SINE(20000, 40, 60)", dtype: "float32" }] }]);
  w.startEngine("main", dir);
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  const base = `http://127.0.0.1:${port}`, node = () => stored(ENGINE, dir, "node.yaml");
  const saved = async (name) => (await http(port, "GET", "/api/v1/connections/" + name, ADMIN)).json;
  // what another admin does at the same time
  const somebodyElse = async (method, name, body) => {
    const revision = (await http(port, "GET", "/api/v1/connections", ADMIN)).json.revision;
    const headers = { ...w.basic(ADMIN), "Content-Type": "application/json", "If-Match": `"${revision}"` };
    const answer = await fetch(`${base}/api/v1/connections${name ? "/" + name : ""}`, { method, headers, body: body && JSON.stringify(body) });
    if (!answer.ok) throw new Error(`${method} ${name}: ${answer.status} ${await answer.text()}`);
  };
  const names = async () => (await http(port, "GET", "/api/v1/connections", ADMIN)).json.connections.map((c) => c.name).sort().join();

  const browser = await w.launch();
  try {
    w.setShooting(true);
    await asAdmin();
    await withCertificates();
    w.setShooting(false);
    await inPseudo();
    await asViewer();
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } catch (e) {
    await w.keepFailure();
    throw e;
  } finally {
    await browser.close();
  }

  async function asAdmin() {
    const page = await (await w.newContext(browser, false)).newPage();
    watch(page, "admin");
    const d = dialog(page), row = (name) => page.locator(`#connections-table tr[data-name=${name}]`);
    await w.login(page, base);

    // ---- nothing there: the Streams page says what comes first, and the empty list what it is for
    await page.goto(base + "/ui/#/streams");
    await page.click("#streams-connect-first a");
    await page.waitForSelector("#connections-empty:visible");
    check((await page.innerText("#connections-empty")).includes("Set one up for each place your data should go to"), "the empty list says what a connection is for");
    await shot(page, "connections-empty");

    // ---- by keyboard alone: the button, the kind, the fields; Escape goes back to the button. The page draws late here, as on a slow computer
    await page.evaluate(() => { const draw = window.requestAnimationFrame; window.requestAnimationFrame = (f) => setTimeout(() => draw(f), 100); window.drawInTime = () => { window.requestAnimationFrame = draw; }; });
    await page.focus("#connections-first");
    await page.keyboard.press("Enter");
    await page.waitForSelector("#cn-kinds:visible");
    check((await page.locator("#cn-kinds button").count()) === 8, "a new connection asks for one of the eight kinds first");
    await shot(page, "connections-kinds");
    await page.keyboard.press("Tab"); await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await d.keyboard("cn-name", "in the first field");
    check((await d.box.locator("h2").innerText()).includes("MQTT"), "the first kind is an MQTT broker, and the form is its own");
    await page.click("#cn-pick-again");
    await waitFor(() => page.evaluate(() => document.activeElement.name === "cn-kind-mqtt"), "the keyboard at the first kind", 15000);
    check(true, "the keyboard is at the kinds when another one is asked for");
    await page.keyboard.press("Escape");
    await d.box.waitFor({ state: "hidden" });
    await d.keyboard("connections-first", "at the button again after Escape closed the dialog");

    // ---- the only connection, which somebody else made, is deleted by keyboard alone: the list is empty again
    await somebodyElse("POST", "", { name: "only", type: "file", directory: "data/exports" });
    await row("only").waitFor();
    await row("only").locator("button.cn-delete").focus();
    await page.keyboard.press("Enter");
    await d.keyboard("connections-confirm", "in the question before a delete");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await row("only").waitFor({ state: "detached" });
    await d.keyboard("connections-first", "at the button of the empty list when the only connection is gone");
    await page.evaluate(() => window.drawInTime());

    // ---- files: a folder that is not allowed is refused at its field, before and with a test
    await page.click("#connections-first");
    await d.pick("file");
    await waitFor(async () => (await d.box.innerText()).includes("Allowed here, with all folders below: data/exports"), "the hint about the folder", 15000);
    check((await d.field("directory").inputValue()) === "data/exports", "the folder that is allowed is there already, and the hint names it");
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("name").innerText()).includes("name"), "the missing name", 15000);
    await d.set({ name: "exports", directory: "/etc/opentag" });
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("directory").innerText()).includes("not below a folder that this node allows"), "the refusal at the folder", 10000);
    await shot(page, "connections-file-refused");
    await d.set({ directory: "data/exports/csv" });
    check((await d.test("the answer about the folder")).startsWith("It works"), "a folder below the allowed one can be tried before it is saved");
    check(!fs.existsSync(path.join(dir, "data")), "and a try leaves nothing behind");
    await d.save();
    await waitFor(async () => (await page.innerText("#flash")).includes("after the next reload"), "the sentence about the next reload", 8000);
    check(true, "the page says when it will be used");
    await row("exports").waitFor();
    check((await row("exports").innerText()).includes("data/exports/csv") && (await row("exports").innerText()).includes("Not in use"), "the list says where it goes and that no stream uses it");
    await waitFor(async () => (await page.innerText("#pending")).includes("connections"), "the banner of a change that waits for a reload", 15000);
    await page.locator("#pending button").waitFor();
    check(true, "the banner has the button that applies it");
    await d.keyboard("connections-new", "at the button for another one, after the first connection");

    // ---- a node that allows other folders, and one that allows none
    for (const [dirs, value, says] of [[["/srv/exports", "/mnt/csv"], "/srv/exports", "all folders below: /srv/exports, /mnt/csv"], [[], "", "This node allows no folder"]]) {
      await page.route("**/api/v1/connections", async (route) => {
        const answer = await route.fetch();
        await route.fulfill({ response: answer, json: Object.assign(await answer.json(), { file_dirs: dirs }) });
      });
      await page.click("#connections-new");
      await d.pick("file");
      await waitFor(async () => (await d.box.innerText()).includes(says), "the folders that the node allows", 15000);
      check((await d.field("directory").inputValue()) === value, `with the folders ${JSON.stringify(dirs)} the form offers ${value || "none and says so"}`);
      await page.keyboard.press("Escape");
      await page.unrouteAll({ behavior: "wait" });
    }

    // ---- a new stream finds no web service: the sentence has the way to one, and nothing typed is lost
    await page.goto(base + "/ui/#/streamnew");
    await page.waitForSelector("#stream-form:visible");
    await page.fill("input[name=id]", "to-erp");
    await page.fill("textarea[name=include]", "Plant A/**");
    await page.selectOption("select[name=stype]", "http");
    await page.fill("input[name=topic]", "v1/{{device | slug}}");
    check(await page.locator("#stream-no-connections").isVisible(), "a stream says that there is no connection of the kind it needs");
    await shot(page, "connections-stream-none");
    await page.click("#stream-new-connection");
    await d.field("base_url").waitFor();
    check(!(await page.locator("#cn-kinds").isVisible()), "the dialog has the form of the only kind that fits");
    await d.set({ name: "erp", base_url: `http://127.0.0.1:${web.port}/api`, auth: "bearer_env", token: "wrong" });
    check((await d.test("the answer of the web service")).includes("does not work"), "a wrong token is found by the test");
    await shot(page, "connections-http-refused");
    await d.set({ token: TOKEN });
    check((await page.innerText("#cn-test-answer")) === "", "an answer goes when the form changes");
    const works = await d.test("the answer to the right token");
    check(works.startsWith("It works") && works.includes("HTTP 200"), "the right one works, with the time it took: " + works);
    check((await names()) === "exports", "a test saves nothing");
    await shot(page, "connections-http-works");
    await d.save();
    await waitFor(async () => (await page.inputValue("select[name=connection]")) === "erp", "the new connection to be chosen", 10000);
    check((await page.inputValue("input[name=id]")) === "to-erp" && (await page.inputValue("textarea[name=include]")) === "Plant A/**" && (await page.inputValue("input[name=topic]")) === "v1/{{device | slug}}", "what was typed into the stream is still there");
    await page.click("#stream-save");
    await page.waitForSelector("#streams-table tr[data-id=to-erp]");
    check(true, "the stream is saved over the connection that was just made");

    // ---- one of each other kind, from the list
    await page.click("#streams-tabs a[href='#/streams/connections']");
    const all = kinds(broker.port, nobody);
    for (const k of all) {
      await page.click("#connections-new");
      await d.pick(k.kind);
      await d.set(Object.assign({ name: k.name }, k.type));
      if (k.more) { await d.more(); await d.set(k.more); }
      if (["mqtt", "postgres", "kafka"].includes(k.kind)) await shot(page, "connections-form-" + k.kind);
      if (k.kind === "kafka") {
        await d.set({ brokers: "k1.example\nhttp://k2.example" });
        await page.click("#cn-save");
        await waitFor(async () => (await d.error("brokers").innerText()).startsWith("Server 2: must be host"), "the refusal of the second server", 10000);
        await d.set({ brokers: k.type.brokers });
      }
      await d.save();
      await row(k.name).waitFor();
      const has = await saved(k.name), set = Object.keys(has.secrets).filter((s) => has.secrets[s].set).sort().join();
      check(has.type === k.kind && Object.entries(k.has).every(([key, value]) => JSON.stringify(has.settings[key]) === JSON.stringify(value)), `a ${k.kind} connection has what was typed: ` + JSON.stringify(has.settings));
      check(set === k.secrets.slice().sort().join(), `and its secrets are set: ${set || "none"}`);
      await waitFor(async () => (await row(k.name).innerText()).includes(k.place), "the place in the list: " + k.place, 10000);
    }
    check(!node().includes(PASSWORD) && !node().includes(TOKEN), "no secret is in node.yaml");

    // ---- the reload applies them: the stream sends, the list shows it
    check((await row("erp").innerText()).includes("Starts at the next reload"), "a connection of a stream waits for the reload");
    await page.click("#pending button");
    await waitFor(() => web.got.length > 0, "a message at the web service", 30000);
    check(web.got[0] === "/api/v1/plc1", "the stream sends over the connection: " + web.got[0]);
    await waitFor(async () => (await row("erp").innerText()).includes("Connected"), "the connected state", 15000);
    check((await row("erp").locator("a[href='#/stream/to-erp']").count()) === 1, "the list has the stream that uses it, as a link");
    await waitFor(async () => !(await page.locator("#pending").isVisible()), "the banner to go", 15000);
    await shot(page, "connections-list");
    await page.route("**/api/v1/streams/_status", (route) => route.fulfill({ status: 502, json: { detail: "busy" } }));
    await waitFor(async () => (await row("erp").innerText()).includes("State not known"), "the list without a status", 30000);
    check(!(await row("erp").innerText()).includes("next reload"), "without a status the list does not say that a running connection starts at the next reload");
    await page.unrouteAll({ behavior: "wait" });
    await waitFor(async () => (await row("erp").innerText()).includes("Connected"), "the status again", 30000);

    // ---- edit: a secret says that it is set and is kept; at another address it is asked for again, at its field
    await row("erp").locator("button.cn-edit").click();
    await d.field("token").waitFor();
    check((await d.field("token").inputValue()) === "" && (await d.field("token").getAttribute("placeholder")) === "is set" && (await d.field("token").getAttribute("type")) === "password", "the token is not shown, only that it is set");
    check(!(await d.field("name").isVisible()), "a name cannot be changed");
    await d.keyboard("cn-base_url", "in the first field of a form that was opened");
    check((await d.test("a test with the kept token")).startsWith("It works"), "a test uses the token that is kept");
    await d.keyboard("cn-test", "still at the test when its answer is there");
    await d.more();
    await d.set({ timeout_ms: "fast" });
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("timeout_ms").innerText()).includes("100 to 600000"), "the refusal of a time that is no number", 15000);
    await d.set({ timeout_ms: "2500" });
    await d.save();
    check((await saved("erp")).settings.timeout_ms === 2500 && (await saved("erp")).secrets.token.set, "a change without the token keeps it");
    await waitFor(async () => (await row("erp").innerText()).includes("old settings until the next reload"), "the state of a changed connection", 10000);
    check(!(await row("erp").innerText()).includes("Connected"), "what runs with the settings of before is not called connected beside the new ones");
    await row("erp").locator("button.cn-edit").click();
    await d.field("base_url").waitFor();
    check(await d.field("timeout_ms").isVisible(), "a setting that is not the usual one is not hidden");
    await d.set({ base_url: `http://127.0.0.1:${nobody}/api` });
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("token").innerText()).includes("type the token again: Address (URL) has changed"), "the token asked for again", 10000);
    await d.keyboard("cn-token", "at the field with the error");
    await shot(page, "connections-token-again");
    await d.set({ token: TOKEN });
    check((await d.test("the answer of nobody")).includes("does not work"), "where nothing listens the test says so");
    await page.keyboard.press("Escape");
    check((await saved("erp")).settings.base_url === `http://127.0.0.1:${web.port}/api`, "Escape changes nothing");

    // ---- closed before its answer came, and another one opened: the late answer is not for that form
    let late = () => {};
    const held = new Promise((go) => { late = go; });
    await page.route("**/api/v1/connections/erp", async (route) => { await held; await route.continue(); });
    await row("erp").locator("button.cn-edit").click();
    await d.box.waitFor();
    await page.keyboard.press("Escape");
    await d.box.waitFor({ state: "hidden" });
    await row("bus").locator("button.cn-edit").click();
    await d.field("servers").waitFor();
    const came = page.waitForResponse("**/api/v1/connections/erp");
    late();
    await (await came).finished();
    await page.evaluate(() => new Promise((next) => requestAnimationFrame(() => requestAnimationFrame(next))));
    check(await d.field("servers").isVisible() && (await d.box.locator("h2").innerText()).includes("bus"), "a late answer of a closed form does not get into the next one");
    await page.unrouteAll({ behavior: "wait" });
    await page.keyboard.press("Escape");

    // ---- a broker: the port follows TLS, and the password is checked by the broker itself
    await row("plant-broker").locator("button.cn-edit").click();
    await d.field("host").waitFor();
    check((await d.test("the answer of the broker")).includes("the broker takes the login"), "the broker takes the kept password");
    await d.set({ password: "wrong" });
    check((await d.test("the refusal of the broker")).includes("does not work"), "and not another one");
    await d.set({ port: "1883", tls: true });
    check((await d.field("port").inputValue()) === "8883", "the usual port follows the box for TLS");
    await d.set({ port: "1999", tls: false });
    check((await d.field("port").inputValue()) === "1999", "a port of your own stays");

    // ---- somebody else changes the configuration while the form is open: something else, this connection, and it goes away
    await d.set({ port: String(broker.port), password: PASSWORD, username: "press" });
    store(ENGINE, dir, "project.json", Object.assign(stored(ENGINE, dir, "project.json"), { title: "Somebody was here" }));
    await d.save();
    check((await saved("plant-broker")).settings.username === "press", "a change of something else does not stop a save");
    await row("plant-broker").locator("button.cn-edit").click();
    await d.field("host").waitFor();
    await d.set({ username: "line", port: "1884" });
    await somebodyElse("PUT", "plant-broker", { type: "mqtt", host: "127.0.0.1", port: broker.port, username: "night", client_id: "theirs" });
    await page.click("#cn-save");
    await waitFor(async () => (await page.innerText("#cn-errors")).includes("changed this connection: Client id."), "the change of somebody else", 10000);
    check((await page.innerText("#cn-errors")).includes("changed this too: User name."), "a field that both changed is named");
    await d.field("client_id").waitFor();
    check((await d.field("client_id").inputValue()) === "theirs", "their value is in the form, where it can be seen");
    check((await d.field("username").inputValue()) === "line" && (await d.field("port").inputValue()) === "1884", "what was typed stays");
    await d.keyboard("cn-save", "still at the refused save");
    await shot(page, "connections-changed-by-both");
    await d.set({ port: String(broker.port) });
    await d.save();
    const merged = (await saved("plant-broker")).settings;
    check(merged.client_id === "theirs" && merged.username === "line", "and the second save undoes nothing of theirs: " + JSON.stringify(merged));
    // somebody who is in another field as soon as the form is there. The page looks for its first field with a timer that is set
    // by then, and a timer that is set later and runs longer comes after it on any computer
    const isAt = await row("plant-broker").locator("button.cn-edit").evaluate((edit) => new Promise((done, failed) => {
      const early = setInterval(() => {
        const user = document.querySelector("#cn-dlg [name=cn-username]");
        if (!user || !user.getClientRects().length) return;
        clearInterval(early); user.focus();
        setTimeout(() => done(document.activeElement.name), 100);
      }, 1);
      setTimeout(() => { clearInterval(early); failed(new Error("timed out waiting for the form of plant-broker")); }, 15000);
      edit.click();
    }));
    check(isAt === "cn-username", "the keyboard stays with somebody who was faster than the page: " + isAt);
    await page.keyboard.press("Escape");
    await d.box.waitFor({ state: "hidden" });
    await row("plant-broker").locator("button.cn-edit").click();
    await d.field("host").waitFor();
    const says = () => d.box.locator("label:has([name=cn-password]) .cn-hint").innerText();
    const before = await says();
    await d.set({ username: "" });
    check(before.includes("keep the one that is set") && (await says()).includes("the password that is set is removed"), "without a user name the form says that the password goes: " + (await says()));
    await d.save();
    check((await saved("plant-broker")).secrets.password.set === false, "and so it does");
    await row("mes").locator("button.cn-edit").click();
    await d.field("host").waitFor();
    await somebodyElse("DELETE", "mes");
    await page.click("#cn-save");
    await waitFor(async () => (await page.innerText("#cn-errors")).includes("deleted the connection mes"), "the connection that is gone", 10000);
    await page.keyboard.press("Escape");
    await page.click("#connections-new");
    await d.pick("sqlserver");
    await d.set({ name: "mes", host: "db.example", database: "plant", user: "opentag" });
    await somebodyElse("POST", "", { name: "mes", type: "sqlserver", host: "other.example", database: "plant", user: "opentag" });
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("name").innerText()).includes("There is a connection mes already"), "the name that somebody else took", 10000);
    await page.keyboard.press("Escape");

    // ---- delete: refused while a stream uses it, also when the page did not know yet
    await row("erp").locator("button.cn-delete").click();
    check((await page.innerText("#connections-confirm")).includes("to-erp") && !(await page.locator("#connections-confirm-yes").isVisible()), "a connection in use is not deleted, and the page names the stream");
    await shot(page, "connections-in-use");
    await page.click("#connections-confirm-no");
    await d.keyboard("danger cn-delete", "back at the button that asked");
    await page.route("**/api/v1/connections", async (route) => {           // the list as it was before the stream
      const answer = await route.fetch(), body = await answer.json();
      for (const c of body.connections) c.used_by = [];
      await route.fulfill({ response: answer, json: body });
    });
    await waitFor(async () => (await row("erp").innerText()).includes("no stream"), "the list without the stream", 30000);
    await row("erp").locator("button.cn-delete").click();
    await page.click("#connections-confirm-yes");
    await waitFor(async () => (await page.innerText("#connections-error")).includes("to-erp"), "the refusal of the engine", 10000);
    await page.unrouteAll({ behavior: "wait" });
    await row("shop").locator("button.cn-delete").click();
    check((await page.innerText("#connections-confirm")).includes("Delete the connection shop?"), "a delete asks first");
    await page.click("#connections-confirm-yes");
    await row("shop").waitFor({ state: "detached" });
    check(!(await names()).includes("shop") && !node().includes("shop:"), "and then it is gone");
    await d.keyboard("connections-new", "at the button for a new one when the row is gone");

    // ---- the dialog of a stream is closed before the answer to its Save: the connection is made, and the stream keeps the one it has
    await page.goto(base + "/ui/#/stream/to-erp");
    await waitFor(async () => (await page.inputValue("select[name=connection]")) === "erp", "the connection of the stream", 10000);
    let answer = () => {};
    const answered = new Promise((go) => { answer = go; });
    await page.route("**/api/v1/connections", async (route) => {
      const made = await route.fetch();
      if (route.request().method() === "POST") await answered;
      await route.fulfill({ response: made });
    });
    await page.click("#stream-new-connection");
    await d.field("base_url").waitFor();
    await d.set({ name: "erp-2", base_url: "http://erp.example/api" });
    await page.click("#cn-save");
    await waitFor(async () => (await names()).includes("erp-2"), "the connection to be made", 10000);
    await page.keyboard.press("Escape");
    await d.box.waitFor({ state: "hidden" });
    answer();
    await page.locator("select[name=connection] option", { hasText: "erp-2" }).waitFor({ state: "attached" });
    await page.evaluate(() => new Promise((next) => requestAnimationFrame(() => requestAnimationFrame(next))));
    check((await page.inputValue("select[name=connection]")) === "erp", "a save that is answered after the dialog was closed chooses nothing in the stream");
    await page.unrouteAll({ behavior: "wait" });

    // ---- a stream is saved over a change of a connection somewhere else, and not over one of the stream itself
    const toErp = async () => (await http(port, "GET", "/api/v1/streams", ADMIN)).json.streams.find((s) => s.id === "to-erp");
    await page.fill("input[name=name]", "To the ERP");
    await somebodyElse("DELETE", "erp-2");
    await page.click("#stream-save");
    await page.waitForSelector("#streams-table tr[data-id=to-erp]:visible");
    check((await toErp()).name === "To the ERP", "a stream is saved although somebody changed a connection meanwhile");
    await page.goto(base + "/ui/#/stream/to-erp");
    await waitFor(async () => (await page.inputValue("input[name=name]")) === "To the ERP", "the stream", 10000);
    await page.fill("input[name=name]", "Mine");
    store(ENGINE, dir, "project.json", JSON.stringify(stored(ENGINE, dir, "project.json")).replace("To the ERP", "Theirs"));
    await page.click("#stream-save");
    await waitFor(async () => (await page.innerText("#view-stream")).includes("The streams changed since"), "the refusal", 10000);
    check((await toErp()).name === "Theirs", "and not over what somebody changed of the stream itself");

    // ---- a stream to a database: the dialog offers the three kinds that fit
    await page.goto(base + "/ui/#/streamnew");
    await waitFor(async () => (await page.inputValue("input[name=id]")) === "", "the form of a new stream in place of the last one", 15000);
    await page.selectOption("select[name=stype]", "sql");
    check((await page.locator("select[name=connection] option").allInnerTexts()).slice(1).sort().join() === "mes,reports", "a stream to a database offers the databases");
    await page.click("#stream-new-connection");
    await page.waitForSelector("#cn-kinds:visible");
    check((await page.locator("#cn-kinds button").count()) === 3, "a new connection for it is one of the three databases");
    await page.keyboard.press("Escape");

    // ---- many streams and a long error: nothing is cut off, at the size of a small screen and on a phone
    const many = Array.from({ length: 12 }, (_, i) => `packing-line-${i + 1}-to-the-warehouse`);
    const refused = "HTTP 503 from http://warehouse.example/api/v1/measurements: " + "the service is closed for maintenance until the next shift, ".repeat(5) + "END";
    await page.route("**/api/v1/connections", async (route) => {
      const made = await route.fetch(), body = await made.json();
      for (const c of body.connections) if (c.name === "erp") Object.assign(c, { used_by: many, address: "https://warehouse.example/api/v1/plants/north/measurements/of/the/packing/lines" });
      await route.fulfill({ response: made, json: body });
    });
    await page.route("**/api/v1/project/pending", (route) => route.fulfill({ json: { available: true, pending_reload: false } }));
    await page.route("**/api/v1/streams/_status", (route) => route.fulfill({ json: { running: true, streams: [], builtin: [], connections: [{ name: "erp", kind: "http", connected: false, delivered: 0, last_error: refused }] } }));
    await page.goto(base + "/ui/#/streams/connections");
    for (const [width, height] of [[1280, 800], [390, 844]]) {
      await page.setViewportSize({ width, height });
      await waitFor(async () => (await row("erp").innerText()).includes("END") && (await row("erp").locator(".cn-users a").count()) === many.length, "the long row", 10000);
      await row("erp").locator(".cn-place code").waitFor();
      const cut = await row("erp").locator("td").evaluateAll((cells) => cells.filter((td) => {
        const box = td.getBoundingClientRect();
        return Array.from(td.querySelectorAll("code, a, .cn-last-error, button")).some((e) => Array.from(e.getClientRects()).some((r) => r.right > box.right + 0.5 || r.bottom > box.bottom + 0.5));
      }).map((td) => td.dataset.label || "buttons"));
      const place = await row("erp").locator(".cn-place code").boundingBox();
      check(!cut.length && place.width >= 120, `nothing of a long row is cut off at ${width} pixels: ${cut.join() || "all in sight"}, an address of ${Math.round(place.width)} pixels`);
      await shot(page, "connections-long-row-" + width);
    }
    await page.unrouteAll({ behavior: "wait" });

    // ---- a phone, and the dark theme
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto(base + "/ui/#/streams/connections");
    await row("erp").waitFor();
    const wide = () => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
    check((await wide()) <= 0, "the list fits a phone");
    await page.click("#streams-tabs a[href='#/streams']");
    await page.waitForSelector("#streams-table tr[data-id=to-erp]:visible");
    check((await wide()) <= 0, "so does the list of the streams");
    await page.goto(base + "/ui/#/stream/to-erp");
    await page.waitForSelector("#fields-table:visible");
    check((await wide()) <= 0, "and the form of a stream");
    await page.click("#stream-new-connection");
    await d.field("base_url").waitFor();
    await page.goBack();
    await d.box.waitFor({ state: "hidden" });
    check(true, "the way back closes the dialog");
    await page.click("#streams-tabs a[href='#/streams/connections']");
    await row("erp").waitFor();
    await shot(page, "connections-phone-list");
    await row("reports").locator("button.cn-edit").click();
    await d.field("host").waitFor();
    const edge = await d.box.boundingBox();
    check((await wide()) <= 0 && edge.x >= 0 && edge.x + edge.width <= 390 && edge.y >= 0 && edge.y + edge.height <= 844, "and the form of a connection: " + JSON.stringify(edge));
    check(await page.locator("#cn-save").isVisible() && await page.locator("#cn-test").isVisible(), "with its buttons in sight");
    await shot(page, "connections-phone-form");
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.emulateMedia({ colorScheme: "dark" });
    check((await wide()) <= 0, "the list fits 1280 pixels");
    await shot(page, "connections-dark-list");
    await row("events").locator("button.cn-edit").click();
    await d.field("brokers").waitFor();
    await shot(page, "connections-dark-form");
    await page.context().close();
  }

  // an authority of one's own, a certificate for a server that asks for one, and the logins of NATS: files on the node, by their path
  async function withCertificates() {
    const files = path.join(dir, "certificates");
    fs.mkdirSync(files);
    const secure = await startSecureWeb(files);
    const page = await (await w.newContext(browser, false)).newPage();
    watch(page, "certificates");
    const d = dialog(page), row = (name) => page.locator(`#connections-table tr[data-name=${name}]`);
    // the form has the fields `shown` and not those of `hidden`
    const fields = async (what, shown, hidden) => {
      const right = async () => { for (const key of shown.concat(hidden)) if ((await d.field(key).isVisible()) !== shown.includes(key)) return false; return true; };
      await waitFor(right, "the fields: " + what, 10000);
      check(true, what);
    };
    await w.login(page, base);
    await page.goto(base + "/ui/#/streams/connections");
    await page.click("#connections-new");
    await d.pick("http");
    await d.set({ name: "mes-web", base_url: `http://127.0.0.1:${secure.port}/in` });
    await d.more();
    await fields("a web service without encryption has no fields for certificates", ["timeout_ms"], ["ca_file", "trust_server_certificate", "certificate", "private_key"]);
    await d.set({ base_url: `https://127.0.0.1:${secure.port}/in` });
    await fields("one with https:// has them", ["ca_file", "trust_server_certificate", "certificate", "private_key"], []);
    check((await d.test("the answer without a certificate file")).includes("name the file of the right one in ca_file"), "a server of an unknown authority is refused, with what to do");
    await d.set({ ca_file: secure.file("ca.pem") });
    await d.test("the answer to a client without a certificate").then((said) => check(said.includes("does not work"), "the server lets nobody in without a certificate: " + said));
    await d.set({ certificate: secure.file("line.pem") });
    await page.click("#cn-test");
    await waitFor(async () => (await d.error("private_key").innerText()).includes("needed"), "the missing key", 10000);
    await d.keyboard("cn-private_key", "at the field of the key that is missing");
    await d.set({ private_key: secure.file("web.key") });
    check((await d.test("the answer about the wrong key")).includes("line.pem with private_key"), "a key that belongs to another certificate is found, and the file is named");
    await d.set({ private_key: secure.file("line.key") });
    check((await d.test("the answer to the right files")).startsWith("It works"), "with the right files it works");
    await shot(page, "connections-certificates");
    await d.set({ ca_file: secure.file("other.pem") });
    check((await d.test("the answer with another authority")).includes("does not work"), "and with the file of another authority it does not");
    await d.set({ trust_server_certificate: true });
    await fields("whoever does not check the server needs no authority", ["certificate"], ["ca_file"]);
    await d.set({ trust_server_certificate: false, ca_file: secure.file("ca.pem") });
    await d.save();
    await row("mes-web").waitFor();
    const has = (await saved("mes-web")).settings;
    check(has.ca_file === secure.file("ca.pem") && has.certificate === secure.file("line.pem") && has.private_key === secure.file("line.key"), "the node has the paths of the files: " + JSON.stringify(has));
    check(!node().includes("BEGIN") && node().includes("line.key"), "and nothing of what is in them");
    await row("mes-web").locator("button.cn-edit").click();
    await d.field("base_url").waitFor();
    check((await d.field("private_key").inputValue()) === secure.file("line.key"), "a form that is opened again shows them");
    await page.keyboard.press("Escape");

    // ---- NATS: a credentials file by its path, the seed of an NKey like a password
    const SEED = "SUANOTAREALSEEDOFANYBODY";
    await page.click("#connections-new");
    await d.pick("nats");
    await d.set({ name: "site-bus", servers: `tls://127.0.0.1:${nobody}`, auth: "creds_file" });
    await fields("a credentials file is all that this login asks for", ["creds_file"], ["nkey", "token", "user", "password"]);
    await page.click("#cn-save");
    await waitFor(async () => (await d.error("creds_file").innerText()).includes("needed"), "the missing credentials file", 10000);
    await d.set({ creds_file: secure.file("line.pem") });
    check((await d.test("the answer about a file of another kind")).includes("not a credentials file"), "a file that is no credentials file is named");
    await shot(page, "connections-nats-creds");
    await d.set({ auth: "nkey_env", nkey: SEED });
    await fields("the login with an NKey asks for its seed", ["nkey"], ["creds_file"]);
    check((await d.field("nkey").getAttribute("type")) === "password", "which is typed in unseen");
    await d.save();
    await row("site-bus").waitFor();
    const bus = await saved("site-bus");
    check(bus.settings.auth === "nkey_env" && bus.secrets.nkey.set && !JSON.stringify(bus).includes(SEED) && !node().includes(SEED), "it is kept and shown nowhere: " + JSON.stringify(bus.secrets));
    for (const name of ["mes-web", "site-bus"]) await somebodyElse("DELETE", name);
    await page.context().close();
  }

  // every text of the list and of the form of every kind comes from the table
  async function inPseudo() {
    const page = await (await w.newContext(browser, true)).newPage();
    watch(page, "pseudo");
    const data = await w.collectData(page), d = dialog(page), translated = w.translator(page, data, true);
    for (const s of ["to-erp", "erp", "localhost", "http://", "https://", "mqtt://"]) data.add(s);
    await w.login(page, base);
    await page.goto(base + "/ui/#/streams/connections");
    await page.waitForSelector("#connections-table tr[data-name=erp]");
    await waitFor(async () => (await page.innerText("#connections-table")).includes("/api"), "the addresses", 10000);
    await translated("#view-streams", "the list of connections");
    await page.click("#connections-table tr[data-name=bus] button.cn-delete");
    await translated("#connections-confirm", "the question before a delete");
    await page.click("#connections-confirm-no");
    await page.click("#connections-new");
    await page.waitForSelector("#cn-kinds:visible");
    await translated("#cn-dlg", "the choice of the kind");
    for (const kind of ["mqtt", "http", "postgres", "mysql", "sqlserver", "kafka", "nats", "file"]) {
      await d.pick(kind);
      if (kind === "kafka" || kind === "nats") await d.set({ tls: true });
      if (kind === "http") await d.set({ base_url: "https://" });
      const login = { http: ["auth", "basic_env"], kafka: ["sasl", "plain"], nats: ["auth", "user_env"] }[kind];
      if (login) await d.set({ [login[0]]: login[1] });
      if (await page.locator("#cn-more-toggle").isVisible()) await d.more();
      await page.click("#cn-save");
      await d.error("name").waitFor();
      await translated("#cn-dlg", "the form of " + kind);
      for (const other of kind === "nats" ? ["creds_file", "nkey_env"] : []) {
        await d.set({ auth: other });
        await translated("#cn-dlg", `the form of ${kind} with the login ${other}`);
      }
      await page.click("#cn-pick-again");
      await page.waitForSelector("#cn-kinds:visible");
    }
    await page.context().close();
  }

  // a viewer sees the list, and nothing that would be refused
  async function asViewer() {
    const page = await (await w.newContext(browser, false)).newPage();
    watch(page, "viewer");
    await w.login(page, base, VIEWER);
    await page.goto(base + "/ui/#/streams/connections");
    const erp = page.locator("#connections-table tr[data-name=erp]");
    await erp.waitFor();
    check((await erp.innerText()).includes("Web service (HTTP)") && (await erp.innerText()).includes("to-erp"), "a viewer sees the connections and who uses them");
    check((await erp.innerText()).includes(`127.0.0.1:${web.port}/api`), "and where each one goes");
    check((await page.locator("#view-streams button:visible").count()) === 0, "and no button that would be refused");
    for (const width of [1181, 1240, 1280, 1360]) {
      await page.setViewportSize({ width, height: 800 });
      const out = await page.locator("#who-button").evaluate((e) => e.getBoundingClientRect().right), top = await page.locator(".top").evaluate((e) => e.offsetHeight);
      check(out <= width, `the name, whose menu has the way out, is in sight at ${width} pixels: it ends at ${Math.round(out)}, and the bar is ${top} high`);
    }
    await page.goto(base + "/ui/#/stream/to-erp");
    await page.waitForSelector("#stream-form:visible");
    check(!(await page.locator("#stream-new-connection").isVisible()), "nor one in a stream");
    await page.context().close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
