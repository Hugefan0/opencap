// Browser test of the Derived Tags branch of the Configuration window (docs/spec/derived-tags.md), against a real engine
// with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/derived.js <opencap-engine binary> [screenshot-dir]
// Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker, no real data.
"use strict";
const { chromium } = require("playwright-core");
const { spawn } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const net = require("net");

const [engine, shots] = process.argv.slice(2);
const TOKEN = "ui-derived-admin";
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
    tags: [{ name: "A", address: "CONST(7)", dtype: "float32" }, { name: "B", address: "CONST(5)", dtype: "float32" },
           { name: "Status", address: "CONST(13)", dtype: "uint16" }, { name: "Flow", address: "CONST(36000)", dtype: "float32" }],
  };
  return {
    version: 2, revision: 1, name: "derived-ui", title: "Derived UI", channels: [{ name: "Sim", devices: [dev] }],
    derived: [
      { id: "sum", path: "Derived/Calc/Sum", dtype: "float64", inputs: { a: "Sim/S1/A", b: "Sim/S1/B" }, expression: "a + b" },
      { id: "bit2", path: "Derived/Calc/Bit2", dtype: "bool", inputs: { s: "Sim/S1/Status" }, expression: "bit(s, 2)" },
      // 36000 an hour is 10 a second: the total moves fast enough to see a reset
      { id: "total", path: "Derived/Calc/Total", dtype: "float64", kind: "totalizer", inputs: { f: "Sim/S1/Flow" }, rate: "f", per: "hour", trigger: { kind: "interval", every_ms: 200 } },
    ],
  };
}

const holder = { page: null, dir: "" };

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-derived-"));
  holder.dir = dir;
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-derived\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADA}\nderived:\n  persist_interval_s: 3600\n`);
  const child = spawn(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: { ...process.env, UI_ADA: TOKEN }, stdio: "ignore" });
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
  }
}

async function shot(page, name) {
  if (shots) await page.screenshot({ path: path.join(shots, name + ".png"), fullPage: false });
}

async function run(base) {
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  const context = await browser.newContext({ viewport: { width: 1280, height: 860 } });
  const page = await context.newPage();
  holder.page = page;
  page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !/status of 4\d\d/.test(m.text())) problems.push(`console ${m.type()}: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  await page.goto(base + "/ui/");
  await page.waitForSelector("#view-login");
  await page.fill("#view-login input[name=token]", TOKEN);
  await page.click("#view-login button[type=submit]");
  await page.waitForSelector("#view-tree");

  // the branch is in the tree, with the tags under it and live values
  const branch = page.locator("#tree-list li[data-key=advanced]");
  await branch.waitFor();
  check((await branch.textContent()).includes("Derived Tags"), "the tree has a Derived Tags branch");
  await page.click("#tree-list li[data-key=advanced] .tree-toggle");
  await page.waitForSelector("#tree-list li[data-key='derived:sum']");
  await page.waitForFunction(() => /12/.test(document.querySelector("#tree-list li[data-key='derived:sum']").textContent), null, { timeout: 30000 });
  check(true, "the tree shows the derived tag Sum with its live value 12");
  await page.click("#tree-list li[data-key=advanced] a.tree-link");
  await page.waitForSelector("#ws-pane-derived tbody tr");
  check((await page.locator("#ws-pane-derived tbody tr").count()) === 3, "the table lists the three derived tags");
  const row = (await page.locator("#ws-pane-derived tbody tr").first().textContent());
  check(/Derived\/Calc\/(Sum|Bit2)/.test(row), "a row has the path of the tag");
  await shot(page, "derived-tree");

  // a new tag: the dialog, the picker, the editor, the live preview
  await page.click("#drv-new");
  await page.waitForSelector("#drv-dlg");
  await page.fill("#drv-dlg input[name=drv-id]", "diff");
  await page.fill("#drv-dlg input[name=drv-path]", "Derived/Calc/Diff");
  await page.selectOption("#drv-dlg select[name=drv-pick-device]", "Sim/S1");
  await page.waitForFunction(() => document.querySelectorAll("#drv-dlg select[name=drv-pick-tag] option").length > 1);
  await page.selectOption("#drv-dlg select[name=drv-pick-tag]", "A");
  await page.fill("#drv-dlg input[name=drv-pick-name]", "a");
  await page.click("#drv-pick-add");
  await page.selectOption("#drv-dlg select[name=drv-pick-tag]", "B");
  await page.fill("#drv-dlg input[name=drv-pick-name]", "b");
  await page.click("#drv-pick-add");
  check((await page.locator("#drv-inputs .drv-input").count()) === 2, "the picker added two inputs");
  const frame = page.frameLocator("#script-frame");
  await frame.locator(".monaco-editor").waitFor({ timeout: 30000 });
  await frame.locator(".monaco-editor .view-lines").click();
  await page.keyboard.type("a - b");
  await page.waitForFunction(() => /plain/.test(document.querySelector("#drv-pv-engine")?.textContent || ""), null, { timeout: 15000 });
  await page.waitForFunction(() => /2/.test(document.querySelector("#drv-pv-result")?.textContent || ""), null, { timeout: 15000 });
  check(/2/.test(await page.textContent("#drv-pv-result")), "the preview shows the result 2 of a - b on the live inputs");
  check(/plain/.test(await page.textContent("#drv-pv-engine")), "the preview says the expression runs on the plain path");
  await page.keyboard.press("Escape");
  await shot(page, "derived-dialog");

  // a syntax error: the preview names the line, the error list shows it
  await page.keyboard.press("Escape");
  await frame.locator(".monaco-editor .view-lines").click({ force: true });
  await page.keyboard.press("Control+a");
  await page.keyboard.type("a +");
  await page.waitForSelector("#drv-errors li", { timeout: 15000 });
  const errs = await page.locator("#drv-errors li").allTextContents();
  check(errs.length > 0, "the error list shows the problem: " + errs[0]);
  await shot(page, "derived-error");

  // a script-engine expression, then save
  await page.keyboard.press("Escape");
  await frame.locator(".monaco-editor .view-lines").click({ force: true });
  await page.keyboard.press("Control+a");
  await page.keyboard.type("Math.max(a, b) - Math.min(a, b)");
  await page.waitForFunction(() => /script engine/.test(document.querySelector("#drv-pv-engine")?.textContent || ""), null, { timeout: 15000 });
  check(true, "an expression with Math runs in the script engine");
  await page.waitForFunction(() => document.querySelectorAll("#drv-errors li").length === 0, null, { timeout: 15000 });
  await page.click("#drv-save");
  await page.waitForSelector("#drv-dlg", { state: "hidden" });
  await page.waitForFunction(() => document.querySelectorAll("#ws-pane-derived tbody tr").length === 4);
  check(true, "the saved tag is in the table");

  // apply with a reload (the banner), then the tag has a value
  const res = await fetch(base + "/api/v1/reload", { method: "POST", headers: { Authorization: "Bearer " + TOKEN } });
  check(res.ok, "reload");
  await page.waitForFunction(() => /2/.test(document.querySelector("#tree-list li[data-key='derived:diff']")?.textContent || ""), null, { timeout: 30000 });
  check(true, "after the reload the new tag has the value 2");
  await shot(page, "derived-table");

  // delete asks first
  await page.locator("#ws-pane-derived tbody tr", { hasText: "Diff" }).locator(".drv-delete").click();
  await page.waitForSelector("#drv-confirm");
  await page.click("#drv-confirm-yes");
  await page.waitForFunction(() => document.querySelectorAll("#ws-pane-derived tbody tr").length === 3);
  check(true, "deleting asks first and removes the row");

  // the total of a totalizer: only a totalizer's row has Reset; it asks, takes a preset, and the total restarts from there
  const totalRow = page.locator("#ws-pane-derived tbody tr", { hasText: "Derived/Calc/Total" });
  const valueOf = async () => Number((await totalRow.locator("td.num").textContent()).trim());
  check((await page.locator("#ws-pane-derived .drv-reset:visible").count()) === 1, "only the totalizer's row offers Reset total");
  await page.waitForFunction(() => { const r = [...document.querySelectorAll("#ws-pane-derived tbody tr")].find((x) => /Derived\/Calc\/Total/.test(x.textContent)); return r && Number(r.querySelector("td.num").textContent) >= 30; }, null, { timeout: 40000 });
  const before = await valueOf();
  check(before >= 30, "the total has counted up to " + before);
  await totalRow.locator(".drv-reset").click();
  await page.waitForSelector("#drv-reset-box");
  check(/Derived|total|Total/.test(await page.textContent("#drv-reset-box p")), "Reset asks first, with the total it reads now");
  await shot(page, "derived-reset-ask");
  // a value that is not a number is refused in the page, nothing is sent
  await page.fill("#drv-reset-preset", "abc");
  await page.click("#drv-reset-yes");
  await page.waitForSelector("#drv-reset-error");
  check(/number/.test(await page.textContent("#drv-reset-error")), "a preset that is not a number is refused");
  // empty is 0: the total restarts, and the state file has it at once
  await page.fill("#drv-reset-preset", "");
  await page.click("#drv-reset-yes");
  await page.waitForSelector("#drv-reset-box", { state: "hidden" });
  await page.waitForFunction(() => { const r = [...document.querySelectorAll("#ws-pane-derived tbody tr")].find((x) => /Derived\/Calc\/Total/.test(x.textContent)); const v = r && Number(r.querySelector("td.num").textContent); return v >= 0 && v < 15; }, null, { timeout: 15000 });
  const after = await valueOf();
  check(after < before && after < 15, "after Reset the total restarted: " + before + " -> " + after);
  const stateFile = path.join(holder.dir, "derived-state.json");
  const saved = () => JSON.parse(fs.readFileSync(stateFile, "utf8")).totals.total.total;
  check(saved() === 0, "the state file was written at once, an hour before its next write (" + saved() + ")");
  // a preset: the total starts from it and counts on
  await totalRow.locator(".drv-reset").click();
  await page.fill("#drv-reset-preset", "5000");
  await page.click("#drv-reset-yes");
  await page.waitForFunction(() => { const r = [...document.querySelectorAll("#ws-pane-derived tbody tr")].find((x) => /Derived\/Calc\/Total/.test(x.textContent)); const v = r && Number(r.querySelector("td.num").textContent); return v >= 5000 && v < 5030; }, null, { timeout: 15000 });
  check(true, "a preset of 5000 is shown and counted on from: " + await valueOf());
  check(saved() === 5000, "and the state file has it (" + saved() + ")");
  await shot(page, "derived-reset-done");
  const audit = fs.readFileSync(path.join(holder.dir, "audit.jsonl"), "utf8");
  check(/derived\.reset_total/.test(audit) && /"ada"/.test(audit), "the audit log has the resets under the admin's name");
  // the API says the same
  const vals = await (await fetch(base + "/api/v1/devices/Derived%2FCalc/values", { headers: { Authorization: "Bearer " + TOKEN } })).json();
  check(vals.Total.value >= 5000, "the API shows the total " + vals.Total.value);

  check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
  await browser.close();
}

main().catch(async (e) => {
  console.error(e);
  const dir = process.env.UI_TRACE_DIR || shots;
  if (dir && holder.page) { try { fs.mkdirSync(dir, { recursive: true }); await holder.page.screenshot({ path: path.join(dir, "FAILED-derived.png"), timeout: 5000 }); } catch (e2) { /* page gone */ } }
  process.exit(1);
});
