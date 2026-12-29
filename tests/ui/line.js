// Browser test of the Channel properties dialog and the timing fields of the Edit device dialog (D-766), against a real engine
// with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright> node tests/ui/line.js <opentag-engine binary> [screenshot-dir]
// What is typed is what the project has afterwards; a value out of range is refused at its field; an emptied field takes the
// setting away. A second pass in the pseudo language. Fails on any assertion, console error or Content-Security-Policy violation.
"use strict";
let playwright;
try { playwright = require("playwright"); } catch (e) { playwright = require("playwright-core"); }
const { chromium } = playwright;
const { spawn } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const net = require("net");
const w = require("./live_world.js");

const [engine, shots] = process.argv.slice(2);
const { person, basic, writeAccounts, signIn } = require("./accounts.js");
const ADA = person("ada");
const AUTH = basic(ADA);
const problems = [];

function check(cond, what) {
  if (!cond) throw new Error("check failed: " + what);
  console.log("ok   " + what);
}

function freePort() {
  return new Promise((resolve) => { const s = net.createServer().listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); }); });
}

function project() {
  const dev = {
    id: "Sim/S1", channel: "Sim", name: "S1", driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    tags: [{ name: "Level", address: "CONST(7)", dtype: "float32" }],
  };
  const net = { id: "Net/P1", channel: "Net", name: "P1", driver: "modbus_tcp", host: "127.0.0.1", port: 1, tags: [{ name: "T", address: "400001", dtype: "int16" }] };
  return { version: 2, revision: 1, name: "line-ui", title: "Line UI", channels: [{ name: "Sim", devices: [dev] }, { name: "Net", devices: [net] }] };
}

const holder = { page: null };

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-line-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-line\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  writeAccounts(path.join(dir, "cfg"), { ada: "admin" });
  const child = spawn(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, stdio: "ignore" });
  const base = `http://127.0.0.1:${port}`;
  try {
    for (let i = 0; ; i++) {
      try { const r = await fetch(base + "/health/ready"); if (r.ok) break; } catch (e) { /* not yet */ }
      if (i > 300) throw new Error("the engine did not become ready");
      await new Promise((r) => setTimeout(r, 100));
    }
    await run(base);
  } finally {
    child.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function shot(page, name) {
  if (shots) await page.screenshot({ path: path.join(shots, name + ".png"), fullPage: false });
}

const CH = "#ws-cpdlg";
const DEV = "#ws-ddlg";
const row = (key) => `#tree-list li[data-key='${key}']`;

async function get(base, what) {
  const r = await fetch(base + "/api/v1/" + what, { headers: AUTH });
  return r.json();
}

// right-click a tree row and pick an item of its context menu by its label
async function menu(page, key, label, dialog) {
  await page.waitForSelector(row(key));
  await page.click(row(key) + " .tree-link", { button: "right" });
  await page.waitForSelector("#ws-ctx", { state: "visible" });
  await page.locator("#ws-ctx button:not([disabled])", { hasText: label }).first().click();
  await page.waitForSelector(dialog, { state: "visible" });
}

async function save(page, dialog) {
  await page.locator(dialog + " .ws-dlg-foot button.primary").click();
  await page.waitForSelector(dialog, { state: "hidden" });
}

async function run(base) {
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  const context = await browser.newContext({ viewport: { width: 1280, height: 860 } });
  const page = await context.newPage();
  holder.page = page;
  page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !/status of 4\d\d/.test(m.text())) problems.push(`console ${m.type()}: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  await page.goto(base + "/ui/");
  await signIn(page, ADA);
  await page.waitForSelector("#view-tree");
  await page.goto(base + "/ui/#/tree/dev/Sim/S1");

  // ---- the channel
  await menu(page, "ch:Sim", "Channel properties", CH);
  await page.fill(CH + " input[name=channel-device-delay]", "60001");
  await page.click(CH + " button[name=channel-ok]");
  await page.waitForSelector(CH + " label .error:visible");
  check(/0 to 60000/.test(await page.locator(CH + " label .error:visible").textContent()), "a pause out of range is refused at its field");
  await page.fill(CH + " input[name=channel-device-delay]", "250");
  await shot(page, "line-channel");
  await save(page, CH);
  let c = await get(base, "channels/Sim");
  check(c.inter_device_delay_ms === 250 && c.devices.length === 1, "the channel has the pause, and its device still");
  await menu(page, "ch:Sim", "Channel properties", CH);
  check((await page.inputValue(CH + " input[name=channel-device-delay]")) === "250", "the dialog shows what the project has");
  await page.fill(CH + " input[name=channel-device-delay]", "");
  await save(page, CH);
  c = await get(base, "channels/Sim");
  check(!("inter_device_delay_ms" in c), "an emptied field takes the setting away");

  await menu(page, "ch:Sim", "Channel properties", CH);
  await page.fill(CH + " input[name=channel-group]", "Radio 1");
  await page.fill(CH + " input[name=channel-per-turn]", "100");
  await page.click(CH + " button[name=channel-ok]");
  await page.waitForSelector(CH + " label .error:visible");
  check(/1 to 99/.test(await page.locator(CH + " label .error:visible").textContent()), "too many requests per turn are refused");
  await page.fill(CH + " input[name=channel-per-turn]", "5");
  await shot(page, "line-group");
  await save(page, CH);
  c = await get(base, "channels/Sim");
  check(c.serialization_group === "Radio 1" && c.transactions_per_turn === 5, "the channel is in the group");
  await menu(page, "ch:Sim", "Channel properties", CH);
  check((await page.inputValue(CH + " input[name=channel-group]")) === "Radio 1", "the dialog shows the group");
  await page.fill(CH + " input[name=channel-group]", "");
  await page.fill(CH + " input[name=channel-per-turn]", "");
  await save(page, CH);
  c = await get(base, "channels/Sim");
  check(!("serialization_group" in c) && !("transactions_per_turn" in c), "and out of it again");

  await menu(page, "ch:Sim", "Channel properties", CH);
  await page.fill(CH + " input[name=channel-description]", " intake ");
  await save(page, CH);
  check((await get(base, "channels/Sim")).description === "intake", "the channel has a description");
  await menu(page, "ch:Sim", "Channel properties", CH);
  check((await page.inputValue(CH + " input[name=channel-description]")) === "intake", "the dialog shows the description");
  await page.fill(CH + " input[name=channel-description]", "");
  await save(page, CH);
  check(!("description" in await get(base, "channels/Sim")), "an emptied description is taken away");

  // ---- the device
  await menu(page, "dev:Sim/S1", "Edit device", DEV);
  await page.fill(DEV + " input[name=device-connect-timeout]", "10");
  await page.locator(DEV + " .ws-dlg-foot button.primary").click();
  await page.waitForSelector(DEV + " label .error:visible");
  check(/1000 to 30000/.test(await page.locator(DEV + " label .error:visible").first().textContent()), "a connect timeout out of range is refused");
  await page.fill(DEV + " input[name=device-connect-timeout]", "1500");
  await page.fill(DEV + " input[name=device-request-delay]", "40");
  await shot(page, "line-device");
  await save(page, DEV);
  let d = (await get(base, "devices/Sim/S1")).device;
  check(d.connect_timeout_ms === 1500 && d.inter_request_delay_ms === 40, "the device has both");
  await menu(page, "dev:Sim/S1", "Edit device", DEV);
  await page.fill(DEV + " input[name=device-connect-timeout]", "");
  await save(page, DEV);
  d = (await get(base, "devices/Sim/S1")).device;
  check(!("connect_timeout_ms" in d) && d.inter_request_delay_ms === 40, "one is taken away and the other stays");

  // ---- the other addresses
  await page.goto(base + "/ui/#/tree/dev/Net/P1");
  await menu(page, "dev:Net/P1", "Edit device", DEV);
  await page.fill(DEV + " textarea[name=device-hosts]", "192.0.2.11");
  await page.locator(DEV + " .ws-dlg-foot button.primary").click();
  await page.waitForSelector(DEV + " label .error:visible");
  check(/write host:port/.test(await page.locator(DEV + " label .error:visible").first().textContent()), "an address without a port is refused");
  await page.fill(DEV + " textarea[name=device-hosts]", "192.0.2.11:502\nplc1-b.plant.example:5020");
  await shot(page, "line-hosts");
  await save(page, DEV);
  d = (await get(base, "devices/Net/P1")).device;
  check(JSON.stringify(d.hosts) === '[{"host":"192.0.2.11","port":502},{"host":"plc1-b.plant.example","port":5020}]', "the device has its other addresses");
  await menu(page, "dev:Net/P1", "Edit device", DEV);
  check((await page.inputValue(DEV + " textarea[name=device-hosts]")) === "192.0.2.11:502\nplc1-b.plant.example:5020", "and the dialog shows them");
  await page.fill(DEV + " textarea[name=device-hosts]", "");
  await save(page, DEV);
  check(!("hosts" in (await get(base, "devices/Net/P1")).device), "an emptied field takes them away");

  // ---- the pseudo language: every text of the dialogs comes from the table
  const pctx = await w.newContext(browser, true);
  const ppage = await pctx.newPage();
  ppage.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  const data = await w.collectData(ppage);
  for (const t of ["Sim", "S1", "Level", "Net", "P1"]) data.add(t);
  const translated = w.translator(ppage, data, true);
  await ppage.goto(base + "/ui/");
  await signIn(ppage, ADA);
  await ppage.waitForSelector("#view-tree");
  await ppage.goto(base + "/ui/#/tree/dev/Sim/S1");
  await menu(ppage, "ch:Sim", "Channel properties", CH);
  await translated(CH, "the dialog of a channel");

  check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
  await browser.close();
}

main().catch(async (e) => {
  console.error(e);
  const dir = process.env.UI_TRACE_DIR || shots;
  if (dir && holder.page) { try { fs.mkdirSync(dir, { recursive: true }); await holder.page.screenshot({ path: path.join(dir, "FAILED-line.png"), timeout: 5000 }); } catch (e2) { /* page gone */ } }
  process.exit(1);
});
