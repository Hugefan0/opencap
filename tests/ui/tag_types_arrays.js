// Browser test of the tag data types of D-470 (int8, uint8, bcd16, bcd32, date) and of array tags (D-471) in the
// Configuration window, against a real engine with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright> node tests/ui/tag_types_arrays.js <opentag-engine binary> [screenshot-dir]
// The type picker offers what the device's driver reads; the tag dialog has an Array field for a driver that reads arrays
// and none for a driver that does not; a shape is created, changed and removed; an array's value shows as a list.
// Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker, no real data.
"use strict";
let chromium;
try { chromium = require("playwright-core").chromium; } catch (e) { chromium = require("playwright").chromium; }
const { spawn } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const net = require("net");

const [engine, shots] = process.argv.slice(2);
const { person, basic, writeAccounts, signIn } = require("./accounts.js");
const ADA = person("ada");
const problems = [];
const holder = { page: null };

function check(cond, what) {
  if (!cond) throw new Error("check failed: " + what);
  console.log("ok   " + what);
}

function freePort() {
  return new Promise((resolve) => { const s = net.createServer().listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); }); });
}

function project() {
  const sim = {
    id: "Sim/S1", channel: "Sim", name: "S1", driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    tags: [
      { name: "Wave", address: "RAMP(1000, 0, 100, 1)", dtype: "int16", array: [4] },
      { name: "Grid", address: "CONST(7)", dtype: "uint16", array: [2, 3] },
      { name: "Stamp", address: "CONST(\"2026-11-16T10:15:00Z\")", dtype: "date" },
      { name: "Byte", address: "CONST(200)", dtype: "uint8" },
      { name: "Bcd", address: "CONST(1234)", dtype: "bcd16" },
    ],
  };
  // a driver that reads single values only; disabled, so nothing is polled (the address is a documentation range)
  const agent = {
    id: "Sim/Agent", channel: "Sim", name: "Agent", driver: "snmp", host: "192.0.2.8", port: 161, enabled: false,
    tags: [{ name: "Up", address: "1.3.6.1.2.1.1.3.0", dtype: "uint32" }],
  };
  // a driver that takes the shape from the Array field alone (D-472); disabled, so nothing is polled
  const logix = {
    id: "Sim/Logix", channel: "Sim", name: "Logix", driver: "ab_logix", host: "192.0.2.9", port: 44818, enabled: false,
    tags: [{ name: "Speed", address: "Pump1_Speed", dtype: "float32" }],
  };
  return { version: 2, revision: 1, name: "types-ui", title: "Types UI", channels: [{ name: "Sim", devices: [sim, agent, logix] }] };
}

async function api(base, method, urlPath, body, headers) {
  const res = await fetch(base + urlPath, {
    method, headers: { ...basic(ADA), "Content-Type": "application/json", ...(headers || {}) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  let json = null;
  try { json = await res.json(); } catch (e) { /* no body */ }
  return { status: res.status, json };
}

async function tagOf(base, name) {
  const r = await api(base, "GET", "/api/v1/devices/Sim/S1/tags");
  return (r.json.tags || []).find((t) => t.name === name) || null;
}

async function until(fn, what, ms = 30000) {
  const t0 = Date.now();
  for (;;) {
    if (await fn()) return;
    if (Date.now() - t0 > ms) throw new Error("timed out waiting for " + what);
    await new Promise((r) => setTimeout(r, 150));
  }
}

async function shot(page, name) {
  if (shots) { fs.mkdirSync(shots, { recursive: true }); await page.screenshot({ path: path.join(shots, name + ".png"), fullPage: false }); }
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-types-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-types\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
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
  }
}

// the cells of one row of the tag table, by tag name
async function row(page, name) {
  const tr = page.locator("#ws-tags tbody tr").filter({ has: page.locator("td:nth-child(2)", { hasText: new RegExp("^" + name + "$") }) });
  return { tr, dtype: (await tr.locator("td[data-col=dtype]").innerText()).trim(), value: (await tr.locator("td.num").last().innerText()).trim() };
}

async function openNewTag(page) {
  await page.click(".ws-toolbar button:has(.ico-new-tag)");
  await page.waitForSelector("#ws-tdlg input[name=tag-name]", { state: "visible" });
}

async function openEditTag(page, name) {
  const r = await row(page, name);
  await r.tr.locator("td:nth-child(2)").click({ button: "right" });
  await page.locator("#ws-ctx button[role=menuitem]", { hasText: "Edit tag" }).click();
  await page.waitForSelector("#ws-tdlg input[name=tag-address]", { state: "visible" });
}

async function submit(page) {
  await page.click("#ws-tdlg button.primary");
}

async function run(base) {
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  const context = await browser.newContext({ viewport: { width: 1280, height: 860 } });
  const page = await context.newPage();
  holder.page = page;
  page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !/status of 4\d\d/.test(m.text())) problems.push(`console ${m.type()}: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));

  // the catalogue says which drivers read arrays and which types
  const sim = (await api(base, "GET", "/api/v1/drivers/simulator")).json;
  const snmp = (await api(base, "GET", "/api/v1/drivers/snmp")).json;
  check(sim.arrays === true && snmp.arrays === false, "the driver catalogue says the simulator reads arrays and snmp does not");
  const single = [];
  for (const d of ["snmp", "dnp3", "iec104"]) single.push((await api(base, "GET", "/api/v1/drivers/" + d)).json.arrays);
  check(single.every((a) => a === false), "and neither do SNMP, DNP3 and IEC 104 (D-507): " + single.join(" "));
  const fieldDrivers = [];
  for (const d of ["ab_logix", "ads", "opcua_client", "ab_pccc", "ab_df1", "bacnet_ip"]) fieldDrivers.push((await api(base, "GET", "/api/v1/drivers/" + d)).json.arrays);
  check(fieldDrivers.every((a) => a === true), "and that Logix, ADS, the OPC UA client (D-472), PCCC, DF1 and BACnet (D-505, D-506) read arrays: " + fieldDrivers.join(" "));
  check(["int8", "uint8", "bcd16", "bcd32", "date"].every((d) => sim.dtypes.includes(d)), "the simulator reads the five types of D-470");

  await page.goto(base + "/ui/");
  await signIn(page, ADA);
  await page.waitForSelector("#view-tree");

  // ---------------------------------------------------------------- the tag table: shapes, types and values
  await page.goto(base + "/ui/#/tree/dev/Sim/S1");
  await page.waitForSelector("#ws-tags tbody tr");
  await until(async () => /^\[/.test((await row(page, "Wave")).value), "the first values");
  const wave = await row(page, "Wave");
  check(wave.dtype === "int16[4]", "an array tag shows its shape with the data type: " + wave.dtype);
  const waveValue = JSON.parse(wave.value);
  check(Array.isArray(waveValue) && waveValue.length === 4 && waveValue[1] === (waveValue[0] + 1) % 101, "its value is a list of four elements, one ramp step apart: " + wave.value);
  const grid = await row(page, "Grid");
  check(grid.dtype === "uint16[2][3]" && grid.value === "[[7,7,7],[7,7,7]]", "two dimensions are rows of columns: " + grid.dtype + " " + grid.value);
  check((await row(page, "Stamp")).value === "2026-11-16T10:15:00.000Z", "a date tag shows as ISO 8601 UTC");
  check((await row(page, "Byte")).value === "200" && (await row(page, "Bcd")).value === "1234", "uint8 and bcd16 show their numbers");
  await shot(page, "01-tag-table");

  // ---------------------------------------------------------------- a new array tag
  await openNewTag(page);
  await page.waitForFunction(() => document.querySelectorAll("#ws-tdlg select[name=tag-dtype] option").length > 10);
  const offered = await page.locator("#ws-tdlg select[name=tag-dtype] option").allTextContents();
  check(["int8", "uint8", "bcd16", "bcd32", "date"].every((d) => offered.includes(d)), "the type picker offers the types of D-470 for the simulator: " + offered.join(" "));
  check(await page.locator("#ws-tdlg input[name=tag-array]").isVisible(), "the tag dialog has an Array field for a driver that reads arrays");
  await page.fill("#ws-tdlg input[name=tag-name]", "Row");
  await page.fill("#ws-tdlg input[name=tag-address]", "COUNTER");
  await page.selectOption("#ws-tdlg select[name=tag-dtype]", "int8");
  await page.fill("#ws-tdlg input[name=tag-array]", "2 x 0");
  await submit(page);
  await page.waitForFunction(() => /at least 1/.test(document.querySelector("#ws-tdlg")?.textContent || ""));
  check((await tagOf(base, "Row")) === null, "a shape with a zero is refused in the dialog and nothing is saved");
  await shot(page, "02-array-error");
  await page.fill("#ws-tdlg input[name=tag-array]", "3");
  await page.fill("#ws-tdlg input[name=tag-name]", "_Row");
  await submit(page);
  const rule = page.locator("#ws-tdlg .error:visible", { hasText: "_Row" }).first();
  await rule.waitFor();
  check(/^Sim\/S1: tag name '_Row' has a segment starting with '_'/.test((await rule.innerText()).trim()), "a rule of the project is told in the engine's words, without the file it is about: " + (await rule.innerText()));
  await page.fill("#ws-tdlg input[name=tag-name]", "Row");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  await until(async () => (await tagOf(base, "Row")) !== null, "the new tag");
  const saved = await tagOf(base, "Row");
  check(saved.dtype === "int8" && JSON.stringify(saved.array) === "[3]", "the tag is saved with dtype int8 and array [3]: " + JSON.stringify(saved));

  // ---------------------------------------------------------------- change the shape, then remove it
  await page.goto(base + "/ui/#/tree/dev/Sim/S1");
  await until(async () => (await page.locator("#ws-tags tbody tr").count()) === 6, "the table with the new tag");
  await openEditTag(page, "Row");
  check((await page.inputValue("#ws-tdlg input[name=tag-array]")) === "3", "the dialog shows the shape of the tag");
  await page.fill("#ws-tdlg input[name=tag-array]", "2 x 2");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  await until(async () => JSON.stringify((await tagOf(base, "Row")).array) === "[2,2]", "the changed shape");
  check(true, "2 x 2 is saved as array [2, 2]");
  const res = await api(base, "POST", "/api/v1/reload");
  check(res.status === 200, "reload");
  await page.goto(base + "/ui/#/tree/dev/Sim/S1");
  await until(async () => /^\[\[/.test((await row(page, "Row")).value), "the value of the new array tag");
  const rowNow = await row(page, "Row");
  const cells = JSON.parse(rowNow.value);
  check(rowNow.dtype === "int8[2][2]" && cells.length === 2 && cells[0].length === 2 && cells[1][1] === cells[0][0] + 3, "after the reload the tag is read as two rows of two: " + rowNow.value);
  await shot(page, "03-array-tag");
  await openEditTag(page, "Row");
  await page.fill("#ws-tdlg input[name=tag-array]", "");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  await until(async () => (await tagOf(base, "Row")).array === undefined, "the removed shape");
  check(true, "an empty Array field makes the tag a single value again");

  // ---------------------------------------------------------------- the scaled data type (D-780), which an edit must not drop
  await openEditTag(page, "Row");
  await page.check("#ws-tdlg input[name=tag-scaled]");
  await page.selectOption("#ws-tdlg select[name=tag-scale-dtype]", "int16");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  await until(async () => ((await tagOf(base, "Row")).scale || {}).dtype === "int16", "the saved scaled type");
  await openEditTag(page, "Row");
  check((await page.inputValue("#ws-tdlg select[name=tag-scale-dtype]")) === "int16", "the dialog shows the scaled data type");
  await page.fill("#ws-tdlg input[name=tag-description]", "counted");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  await until(async () => (await tagOf(base, "Row")).description === "counted", "the edited description");
  check((await tagOf(base, "Row")).scale.dtype === "int16", "another edit keeps the scaled data type");

  // ---------------------------------------------------------------- a driver that reads single values only
  await page.goto(base + "/ui/#/tree/dev/Sim/Agent");
  await page.waitForSelector("#ws-tags tbody tr");
  await openNewTag(page);
  await page.waitForFunction(() => document.querySelectorAll("#ws-tdlg select[name=tag-dtype] option").length > 5);
  const snmpTypes = await page.locator("#ws-tdlg select[name=tag-dtype] option").allTextContents();
  check(snmpTypes.includes("uint8") && !snmpTypes.includes("bcd16") && !snmpTypes.includes("date"), "the picker for snmp offers uint8 and neither bcd16 nor date: " + snmpTypes.join(" "));
  check(!(await page.locator("#ws-tdlg input[name=tag-array]").isVisible()), "there is no Array field for a driver that reads single values only");
  await shot(page, "04-single-value-driver");
  await page.keyboard.press("Escape");
  // the engine refuses the field for that driver, whoever sends it
  const rev = (await api(base, "GET", "/api/v1/project/status")).json.revision;
  const refused = await api(base, "POST", "/api/v1/devices/Sim%2FAgent/tags", { name: "Arr", address: "1.3.6.1.2.1.1.5.0", dtype: "uint32", array: [4] }, { "If-Match": `"${rev}"` });
  check(refused.status === 422 && /reads single values only/.test(JSON.stringify(refused.json)), "the API refuses an array on the snmp device with the reason: " + refused.status);

  // ---------------------------------------------------------------- a driver that reads arrays from the field alone
  await page.goto(base + "/ui/#/tree/dev/Sim/Logix");
  await page.waitForSelector("#ws-tags tbody tr");
  await openNewTag(page);
  await page.waitForSelector("#ws-tdlg input[name=tag-array]", { state: "visible" });
  check(true, "the tag dialog of a Logix device has the Array field");
  await page.fill("#ws-tdlg input[name=tag-name]", "Recipe");
  await page.fill("#ws-tdlg input[name=tag-address]", "Recipe[4]");
  await page.selectOption("#ws-tdlg select[name=tag-dtype]", "int32");
  await page.fill("#ws-tdlg input[name=tag-array]", "4");
  await shot(page, "05-logix-array");
  await submit(page);
  await page.waitForSelector("#ws-tdlg", { state: "hidden" });
  let recipe = null;
  await until(async () => {
    const r = await api(base, "GET", "/api/v1/devices/Sim%2FLogix/tags");
    recipe = ((r.json && r.json.tags) || []).find((t) => t.name === "Recipe") || null;
    return recipe !== null;
  }, "the saved Logix tag");
  check(recipe.address === "Recipe[4]" && JSON.stringify(recipe.array) === "[4]", "a Logix tag is saved with its start element in the address and its shape in the field: " + JSON.stringify(recipe));
  check((await row(page, "Recipe")).dtype === "int32[4]", "and the table shows int32[4]");
  // what the driver cannot read as an array is refused with its reason
  const rev2 = (await api(base, "GET", "/api/v1/project/status")).json.revision;
  const bools = await api(base, "POST", "/api/v1/devices/Sim%2FLogix/tags", { name: "Flags", address: "Flags", dtype: "bool", array: [32] }, { "If-Match": `"${rev2}"` });
  check(bools.status === 422 && /uint32 array/.test(JSON.stringify(bools.json)), "the API refuses a BOOL array on Logix and says to read the words: " + bools.status);

  check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
  await browser.close();
}

main().catch(async (e) => {
  console.error(e);
  const dir = process.env.UI_TRACE_DIR || shots;
  if (dir && holder.page) { try { fs.mkdirSync(dir, { recursive: true }); await holder.page.screenshot({ path: path.join(dir, "FAILED-tag_types_arrays.png"), timeout: 5000 }); } catch (e2) { /* page gone */ } }
  process.exit(1);
});
