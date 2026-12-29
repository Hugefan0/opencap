// Browser test of another name for a channel and a device (D-765), against a real engine with a simulator device only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright> node tests/ui/move.js <opentag-engine binary> [screenshot-dir]
// The dialog shows what a rename would do before it can be made; a device goes to another channel with a new name and what names
// its tags follows; a channel gets another name; what cannot follow is listed and nothing changes; another name typed after the
// look asks for another look. After a reload the values are under the new path. A second pass in the pseudo language.
// Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker, no real data.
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
    publish: { sub_device_id: "SIM_S1", interval_ms: 500 },
    tags: [{ name: "Level", address: "CONST(7)", dtype: "float32" }],
  };
  const stream = (id, include) => ({ id, enabled: false, select: { include, exclude: [] }, trigger: { kind: "on_change" },
    shape: { kind: "template", content_type: "json", template: '{"v":{{value | json}}}' }, sink: { type: "mqtt", connection: "broker", topic: "t/x" } });
  return {
    version: 2, revision: 1, name: "move-ui", title: "Move UI", channels: [{ name: "Sim", devices: [dev] }, { name: "Other", devices: [] }],
    derived: [{ id: "dbl", path: "Derived/Calc/Double", dtype: "float64", inputs: { s: "Sim/S1/Level" }, expression: "s * 2" }],
    streams: [stream("ends-in-er", ["Othe?/**"])],
  };
}

const holder = { page: null };

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-move-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-move\nconnections:\n  broker: {type: mqtt, host: 127.0.0.1}\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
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

const DLG = "#ws-mvdlg";
const OK = DLG + " button[name=move-ok]";
const row = (key) => `#tree-list li[data-key='${key}']`;

async function api(base, urlPath) {
  const r = await fetch(base + urlPath, { headers: AUTH });
  return r.json();
}

// right-click a tree row and pick an item of its context menu by its label
async function menu(page, rowSel, label) {
  await page.click(rowSel + " .tree-link", { button: "right" });
  await page.waitForSelector("#ws-ctx", { state: "visible" });
  await page.locator("#ws-ctx button:not([disabled])", { hasText: label }).first().click();
}

async function run(base) {
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  const context = await browser.newContext({ viewport: { width: 1280, height: 860 } });
  const page = await context.newPage();
  holder.page = page;
  // the refused delete below answers 409 on purpose; any other console error fails the run
  page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !/status of 4\d\d/.test(m.text())) problems.push(`console ${m.type()}: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  await page.goto(base + "/ui/");
  await signIn(page, ADA);
  await page.waitForSelector("#view-tree");

  const open = async (page, key, label) => {
    await menu(page, row(key), label);
    await page.waitForSelector(DLG, { state: "visible" });
  };
  const project = () => api(base, "/api/v1/project");

  // ---- a device: nothing to do with the name it has, then a look, then the change
  await page.goto(base + "/ui/#/tree/dev/Sim/S1");
  await open(page, "dev:Sim/S1", "Rename or move device");
  check(await page.locator(OK).isDisabled(), "the name it has is nothing to change");
  await page.fill(DLG + " input[name=move-name]", "Tank");
  await page.selectOption(DLG + " select[name=move-channel]", "Other");
  check((await page.locator(OK).textContent()) === "Show what changes", "the first step only looks");
  await page.click(OK);
  await page.waitForSelector("#ws-mv-follows li");
  check(/dbl, inputs\.s: Sim\/S1\/Level → Other\/Tank\/Level/.test(await page.locator("#ws-mv-follows").textContent()), "what follows is listed");
  check(/MQTT subscribers/.test(await page.locator("#ws-mv-warnings").textContent()), "and what cannot follow");
  check(/now also selects 1 tag/.test(await page.locator("#ws-mv-warnings").textContent()), "and a stream that would send it from now on");
  check(JSON.stringify(await project()).includes("Sim/S1/Level"), "a look changes nothing");
  await shot(page, "move-device-look");
  await page.fill(DLG + " input[name=move-name]", "Tank 1");
  await page.waitForSelector("#ws-mv-told", { state: "hidden" });
  check((await page.locator(OK).textContent()) === "Show what changes", "another name needs another look");
  await page.click(OK);
  await page.waitForSelector("#ws-mv-follows li");
  check((await page.locator(OK).textContent()) === "Rename to Other/Tank 1", "the button says the new name");
  await page.click(OK);
  await page.waitForSelector(DLG, { state: "hidden" });
  await page.waitForFunction(() => location.hash === "#/tree/dev/Other/Tank%201");
  const moved = await project();
  check(JSON.stringify(moved).includes("Other/Tank 1/Level") && !JSON.stringify(moved).includes("Sim/S1"), "the device and what names it have the new path");

  // ---- a channel: refused with the reason, then with a name the pattern reaches
  await page.waitForSelector(row("ch:Other"));
  await open(page, "ch:Other", "Rename channel");
  await page.fill(DLG + " input[name=move-name]", "North");
  await page.click(OK);
  await page.waitForSelector("#ws-mv-errors li");
  check(/ends-in-er would stop selecting 1 tag/.test(await page.locator("#ws-mv-errors").textContent()), "a selection that would lose a tag is the reason");
  await shot(page, "move-channel-refused");
  await page.fill(DLG + " input[name=move-name]", "Othex");
  await page.waitForSelector("#ws-mv-errors", { state: "hidden" });
  check(true, "the reasons were about the other name");
  await page.click(OK);
  await page.waitForSelector("#ws-mv-told", { state: "visible" });
  await page.click(OK);
  await page.waitForSelector(DLG, { state: "hidden" });
  const rev = (await api(base, "/api/v1/project/status")).revision;
  check((await fetch(base + "/api/v1/reload", { method: "POST", headers: { ...AUTH, "If-Match": '"' + rev + '"' } })).ok, "the project is reloaded");
  for (let i = 0; ; i++) {
    const values = await fetch(base + "/api/v1/devices/Othex/Tank%201/values", { headers: AUTH });
    if (values.ok && JSON.stringify(await values.json()).includes('"good"')) break;
    if (i > 100) throw new Error("no value under the new path");
    await new Promise((r) => setTimeout(r, 100));
  }
  check(true, "the engine reads the device under its new path");

  // ---- the pseudo language: every text of the dialog comes from the table
  const pctx = await w.newContext(browser, true);
  const ppage = await pctx.newPage();
  ppage.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  const data = await w.collectData(ppage);
  for (const d of ["Othex", "Tank 1", "Sim", "Level", "dbl", "East"]) data.add(d);
  const translated = w.translator(ppage, data, true);
  await ppage.goto(base + "/ui/");
  await signIn(ppage, ADA);
  await ppage.waitForSelector("#view-tree");
  await ppage.goto(base + "/ui/#/tree/dev/Othex/Tank%201");
  await open(ppage, "dev:Othex/Tank 1", "Rename or move device");
  await translated(DLG, "the dialog of a device");
  await ppage.click(DLG + " button.close");
  await ppage.waitForSelector(DLG, { state: "hidden" });
  await open(ppage, "ch:Sim", "Rename channel");
  await translated(DLG, "the dialog of a channel");

  check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
  await browser.close();
}

main().catch(async (e) => {
  console.error(e);
  const dir = process.env.UI_TRACE_DIR || shots;
  if (dir && holder.page) { try { fs.mkdirSync(dir, { recursive: true }); await holder.page.screenshot({ path: path.join(dir, "FAILED-move.png"), timeout: 5000 }); } catch (e2) { /* page gone */ } }
  process.exit(1);
});
