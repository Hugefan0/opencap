// Browser test of the advice on the check page (#121, D-776), against a real engine and no device:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright> node tests/ui/check.js <opentag-engine binary> [screenshot-dir]
// A channel with more to do than time says which device to move and what is left; two channels on one endpoint are named with their
// connections; the outbox that is too small for the outage says how long it lasts. A project with nothing to say shows no hints.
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

const [engine, shots] = process.argv.slice(2);
const { person, basic, writeAccounts, signIn } = require("./accounts.js");
const ADA = person("ada");
const problems = [];

function check(cond, what) {
  if (!cond) throw new Error("check failed: " + what);
  console.log("ok   " + what);
}

function freePort() {
  return new Promise((resolve) => { const s = net.createServer().listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); }); });
}

// `requests` tags far apart are as many requests in each pass
function device(channel, name, port, requests) {
  const tags = [];
  for (let i = 0; i < requests; i += 1) tags.push({ name: "T" + i, address: String(400001 + i * 200), dtype: "int16" });
  return { id: channel + "/" + name, channel, name, driver: "modbus_tcp", host: "127.0.0.1", port, scan_ms: 1000, tags };
}

const holder = { page: null };

async function withNode(name, channels, settings, body) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-check-"));
  const cfg = path.join(dir, "cfg");
  fs.mkdirSync(cfg);
  fs.writeFileSync(path.join(cfg, "project.json"), JSON.stringify({ version: 2, revision: 1, name, title: name, channels }));
  const port = await freePort();
  fs.writeFileSync(path.join(cfg, "node.yaml"),
    `instance: ${name}\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\n${settings(dir)}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  writeAccounts(cfg, { ada: "admin" });
  const child = spawn(engine, ["run", "--config", cfg], { cwd: dir, stdio: "ignore" });
  const base = `http://127.0.0.1:${port}`;
  try {
    for (let i = 0; ; i++) {
      try { const r = await fetch(base + "/health"); if (r.ok) break; } catch (e) { /* not yet */ }
      if (i > 300) throw new Error("the engine did not start");
      await new Promise((r) => setTimeout(r, 100));
    }
    await body(base);
  } finally {
    child.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function open(browser, base) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 860 } });
  holder.page = page;
  page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !m.location().url.endsWith("/favicon.ico")) problems.push(`console ${m.type()}: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  await page.goto(base + "/ui/#/check");
  await signIn(page, ADA);
  await page.goto(base + "/ui/#/check");
  await page.waitForSelector("#view-check table tbody");
  return page;
}

async function main() {
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  const closed = await freePort();
  const [g1, g2] = [await freePort(), await freePort()];
  try {
    const busy = [
      { name: "Busy", devices: [device("Busy", "Small", closed, 2), device("Busy", "Large", closed, 9)] },
      { name: "Other", devices: [device("Other", "Same", closed, 1)] },
      { name: "G1", serialization_group: "Radio", devices: [device("G1", "D", g1, 6)] },
      { name: "G2", serialization_group: "Radio", devices: [device("G2", "D", g2, 7)] },
    ];
    await withNode("busy", busy, (dir) => `check: {est_rtt_ms: 100, outage_hours: 48}\nsaf: {path: ${dir}/saf.sqlite, max_bytes: 100000}`, async (base) => {
      const page = await open(browser, base);
      await page.waitForSelector("#check-hints li");
      const move = await page.locator("#check-hints li[data-kind=own_channel]").allTextContents();
      check(move.length === 1 && move[0] === "Busy has an estimated load of 110%. To a channel of its own: Busy/Large. That leaves 20%.", "the overloaded channel says what to move: " + move.join("|"));
      const medium = await page.locator("#check-hints li[data-kind=shared_medium]").allTextContents();
      check(medium.length === 1 && medium[0].startsWith("The group Radio (G1, G2) has an estimated load of 130%."), "channels that take turns are judged together: " + medium.join("|"));
      const shared = await page.locator("#check-hints li[data-kind=shared_endpoint]").allTextContents();
      check(shared.length === 1 && shared[0] === `127.0.0.1:${closed} is polled by 3 device(s) of: Busy, Other. That is up to 3 connection(s).`, "two channels on one endpoint are named: " + shared.join("|"));
      check(/outage of 48 h/.test(await page.locator("#check-outboxes h2").textContent()), "the outage it is sized for is said");
      const row = await page.locator("#check-outboxes tbody tr").allTextContents();
      check(row.length === 1 && /mqtt/.test(row[0]) && /97\.7 KiB/.test(row[0]) && /too small/.test(row[0]), "the outbox says what it may hold and that this is too small: " + row.join("|"));
      if (shots) await page.screenshot({ path: path.join(shots, "check-hints.png"), fullPage: true });
      await page.close();
    });
    const calm = [{ name: "Calm", devices: [device("Calm", "One", closed, 1)] }];
    await withNode("calm", calm, (dir) => `saf: {path: ${dir}/saf.sqlite}`, async (base) => {
      const page = await open(browser, base);
      check(!(await page.locator("#check-hints").isVisible()), "a project with nothing to say shows no hints");
      check(await page.locator("#check-outboxes tbody tr").count() === 1 && !/too small/.test(await page.locator("#check-outboxes tbody tr:visible").innerText()), "and an outbox that is large enough");
      await page.close();
    });
    check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
  } catch (e) {
    if (process.env.UI_TRACE_DIR && holder.page) {
      fs.mkdirSync(process.env.UI_TRACE_DIR, { recursive: true });
      await holder.page.screenshot({ path: path.join(process.env.UI_TRACE_DIR, "check.png") }).catch(() => {});
    }
    throw e;
  } finally {
    await browser.close();
  }
}

main().catch((e) => { console.error(e.message); if (problems.length) console.error(problems.join("\n")); process.exit(1); });
