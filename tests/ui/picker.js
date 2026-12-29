// Browser test of the tag picker (UI-08) and of the address help in the tag dialog (UI-07; D-775), against a real engine with
// simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright> node tests/ui/picker.js <opentag-engine binary> [screenshot-dir]
// The tree a level and a page at a time, the search, Ctrl, Shift and the keys, whole branches, the system tags, and each of the pages
// that use it: streams, derived tags, the data logger, the Quick Client (alarms: alarms.js). Fails on any assertion, console error or
// Content-Security-Policy violation. No PLC, no broker, no real data.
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
const { person, writeAccounts, signIn } = require("./accounts.js");
const { openTo, pick } = require("./pick.js");
const ADA = person("ada");
const problems = [];

function check(cond, what) {
  if (!cond) throw new Error("check failed: " + what);
  console.log("ok   " + what);
}

function freePort() {
  return new Promise((resolve) => { const s = net.createServer().listen(0, "127.0.0.1", () => { const p = s.address().port; s.close(() => resolve(p)); }); });
}

function device(channel, name, names) {
  return { id: `${channel}/${name}`, channel, name, driver: "simulator", host: "sim", port: 0, scan_ms: 1000,
           tags: names.map((n) => ({ name: n, address: "CONST(7)", dtype: "float32", description: n === "Level" ? "Height of the water" : "" })) };
}

function project() {
  const many = Array.from({ length: 450 }, (_, i) => "T" + String(i).padStart(3, "0"));
  return {
    version: 2, revision: 1, name: "picker-ui", title: "Picker UI",
    channels: [{ name: "North", devices: [device("North", "P1", ["Level", "Speed", "Temp", "Pump.Run", "Pump.Motor.Amps"]), device("North", "Many", many)] },
               { name: "South", devices: [device("South", "P1", ["Level"])] }],
    derived: [{ id: "sum", path: "Derived/Calc/Sum", dtype: "float64", inputs: { a: "North/P1/Level" }, expression: "a + 1" }],
  };
}

const holder = { page: null };

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-picker-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-picker\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n` +
    `logger:\n  destinations:\n    lite: {type: sqlite, path: ${dir}/log.sqlite}\n`);
  writeAccounts(path.join(dir, "cfg"), { ada: "admin" });
  const child = spawn(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, stdio: "ignore" });
  const base = `http://127.0.0.1:${port}`;
  const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
  try {
    for (let i = 0; ; i++) {
      try { const r = await fetch(base + "/health/ready"); if (r.ok) break; } catch (e) { /* not yet */ }
      if (i > 300) throw new Error("the engine did not become ready");
      await new Promise((r) => setTimeout(r, 100));
    }
    const page = await browser.newPage({ viewport: { width: 1280, height: 860 } });
    holder.page = page;
    page.on("console", (m) => { if ((m.type() === "error" || m.type() === "warning") && !m.location().url.endsWith("/favicon.ico")) problems.push(`console ${m.type()}: ${m.text()}`); });
    page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
    await run(page, base);
    if (problems.length) throw new Error(problems.join("\n"));
  } catch (e) {
    if (shots) await holder.page.screenshot({ path: path.join(shots, "picker-failed.png") }).catch(() => {});
    if (problems.length) console.error(problems.join("\n"));
    throw e;
  } finally {
    await browser.close();
    child.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const shot = async (page, name) => { if (shots) await page.screenshot({ path: path.join(shots, name + ".png") }); };
const row = (path) => `#pick-tree [data-path="${path}"]`;
const paths = (page) => page.$$eval("#pick-tree [data-path]", (rows) => rows.map((r) => r.getAttribute("data-path")));
const picked = (page) => page.$$eval("#pick-tree [aria-selected=true]", (rows) => rows.map((r) => r.getAttribute("data-path")));
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const gone = (page) => page.waitForSelector("#pick-dlg", { state: "detached" });
const until = (page, wanted, what) => page.waitForFunction((w) => JSON.stringify(Array.from(document.querySelectorAll("#pick-tree [data-path]")).map((r) => r.getAttribute("data-path"))) === w, JSON.stringify(wanted), { timeout: 15000 })
  .then(() => check(true, what));

async function run(page, base) {
  const fetched = [], asked = [];
  page.on("request", (r) => {
    if (r.url().endsWith("/picker.js")) fetched.push(r.url());
    if (r.url().includes("/api/v1/browse?")) asked.push(new URL(r.url()).searchParams);
  });
  await page.goto(base + "/ui/");
  await signIn(page, ADA);
  await page.waitForSelector("#view-tree");

  // ---- a stream: branches, Ctrl, Shift, a page at a time
  await page.goto(base + "/ui/#/streamnew");
  await page.waitForSelector("#stream-pick", { state: "visible" });
  await shot(page, "stream-form");
  check(fetched.length === 0, "the picker is not fetched before somebody opens it");
  await page.click("#stream-pick");
  await page.waitForSelector("#pick-dlg");
  await until(page, ["North", "South", "Derived"], "the picker opens on the channels, the derived tags among them");
  check(fetched.length === 1 && asked.length === 1, "one question gives one level");
  check(await page.isDisabled("#pick-ok"), "nothing is picked yet");
  await openTo(page, "North/P1/Pump.Motor");
  check(same(await paths(page), ["North", "North/P1", "North/P1/Pump", "North/P1/Pump.Motor", "North/P1/Pump.Run", "North/P1/Level", "North/P1/Speed", "North/P1/Temp", "North/Many", "South", "Derived"]), "the levels open below each other, groups before tags");
  await page.click(row("North/P1/Level"));
  await page.click(row("North/P1/Temp"), { modifiers: ["Shift"] });
  check(same(await picked(page), ["North/P1/Level", "North/P1/Speed", "North/P1/Temp"]), "Shift picks all from the last one to this one");
  await page.click(row("North/P1/Speed"), { modifiers: ["Control"] });
  await page.click(row("North/P1/Pump.Motor"), { modifiers: ["Control"] });
  await page.click(row("South"), { modifiers: ["Control"] });
  check(same(await picked(page), ["North/P1/Pump.Motor", "North/P1/Level", "North/P1/Temp", "South"]), "Ctrl adds one and takes one away");
  check((await page.textContent("#pick-count")) === "4 picked", "the number of picked entries is said");
  await shot(page, "picker-tree");
  await page.click("#pick-ok");
  await gone(page);
  const include = await page.inputValue("textarea[name=include]");
  check(same(include.split("\n").sort(), ["North/P1/Level", "North/P1/Temp", "South/**", "group:North/P1/Pump.Motor"]), "tags are paths and branches are patterns: " + include.replace(/\n/g, ", "));
  await pick(page, "#stream-pick", "North/P1/Level");
  check((await page.inputValue("textarea[name=include]")) === include, "what is there is not added again");
  await pick(page, "#stream-pick-not", "North/P1");
  check((await page.inputValue("textarea[name=exclude]")) === "North/P1/**", "a device is an exception too");

  // pages of a long level, and the search on all levels
  await page.click("#stream-pick");
  await openTo(page, "North/Many");
  asked.length = 0;
  await page.click(row("North/Many") + " .br-chev");
  // of a long tree only the rows in view are drawn (D-795): somebody scrolls down with the wheel until the row is there
  const scrollTo = async (name) => {
    await page.hover("#pick-tree");
    for (const end = Date.now() + 15000; !(await page.locator(row(name)).count());) {
      if (Date.now() > end) throw new Error("the wheel does not get to " + name);
      await page.mouse.wheel(0, 400);
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    }
  };
  await scrollTo("North/Many/T199");
  check((await page.locator(row("North/Many/T200")).count()) === 0 && /250/.test(await page.textContent(".pick-more")), "a long level comes a page at a time and says what is left");
  await page.click(".pick-more");
  await scrollTo("North/Many/T399");
  check(same(asked.map((q) => q.get("offset")), ["0", "200"]), "the next page is asked for, not the level again");
  await page.fill("input[name=pick-search]", "height of the");
  await until(page, ["North/P1/Level", "South/P1/Level"], "a search finds tags on every level, by their description too");
  await shot(page, "picker-search");
  await page.fill("input[name=pick-search]", "no such tag");
  await page.waitForFunction(() => /No tag with this/.test(document.querySelector("#pick-tree").textContent));
  await page.keyboard.press("Escape");
  await gone(page);
  check((await page.inputValue("textarea[name=include]")) === include, "Escape changes nothing");
  check(await page.evaluate(() => document.activeElement && document.activeElement.id === "stream-pick"), "the keyboard is back where it was");

  // ---- derived tags: a branch is all its tags; the keys do it all
  await page.goto(base + "/ui/#/tree/advanced");
  await page.click("#drv-new");
  await page.waitForSelector("#drv-pick", { state: "visible" });
  await page.click("#drv-pick");
  await page.waitForSelector(row("North"));
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowRight");
  await page.waitForSelector(row("North/P1"));
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press(" ");
  await page.keyboard.press("Enter");
  await gone(page);
  const inputs = () => page.$$eval("#drv-inputs .drv-input", (all) => all.map((r) => r.querySelector(".drv-in-name").value + "=" + r.querySelector(".drv-in-path").value));
  check(same((await inputs()).map((i) => i.split("=")[1]).sort(), ["North/P1/Level", "North/P1/Pump.Motor.Amps", "North/P1/Pump.Run", "North/P1/Speed", "North/P1/Temp"]), "a device picked with the keys gives an input for each of its tags");
  check(new Set((await inputs()).map((i) => i.split("=")[0])).size === 5, "each input has a name of its own");
  await page.click("#drv-pick");
  await openTo(page, "North/Many");
  await page.click(row("North/Many"));
  await page.click("#pick-ok");
  await page.waitForFunction(() => /North\/Many has 450 tags; at most 64/.test(document.querySelector("#pick-error").textContent));
  check((await inputs()).length === 5, "too many tags are refused with their number, and none is added");
  await page.keyboard.press("Escape");
  await gone(page);
  check(await page.isVisible("#drv-dlg"), "Escape closed the picker and not the dialog below it");
  await page.keyboard.press("Escape");

  // ---- the data logger: a column for each tag needs the tags themselves
  await page.goto(base + "/ui/#/logger");
  await page.click("#dl-new");
  await page.waitForSelector("#dl-pick", { state: "visible" });
  await shot(page, "logger-form");
  await pick(page, "#dl-pick", "North/P1/Pump");
  check((await page.inputValue("textarea[name=dl-include]")) === "group:North/P1/Pump", "a log group takes a tag group as a pattern");
  await page.fill("textarea[name=dl-include]", "");
  await page.selectOption("select[name=dl-layout]", "wide");
  await pick(page, "#dl-pick", "North/P1/Pump");
  check(same((await page.inputValue("textarea[name=dl-include]")).split("\n").sort(), ["North/P1/Pump.Motor.Amps", "North/P1/Pump.Run"]), "a wide table takes the tags of the group");
  await page.keyboard.press("Escape");

  // ---- the Quick Client: one tag, and the system tags when they are asked for
  await page.goto(base + "/ui/#/quick");
  await page.click("#quick-pick");
  await until(page, ["North", "South", "Derived"], "no system tag is there before it is asked for");
  await page.click(row("North"));
  await page.waitForSelector(row("North/P1"));
  check((await picked(page)).length === 0, "a branch is no answer where one tag is wanted");
  await page.click(row("North/P1"));
  await page.dblclick(row("North/P1/Speed") + " .br-name");
  await gone(page);
  await page.waitForSelector("#quick-values tbody tr");
  check(page.url().endsWith("#/quick/North/P1") && /Speed/.test(await page.textContent("#quick-values tbody")), "the device of the tag opens with the tag in the table");
  check((await page.locator("#quick-values tbody tr").count()) === 1, "and with that tag alone");
  await page.click("#quick-pick");
  await page.check("input[name=pick-system]");
  await page.waitForSelector(row("_System"));
  await openTo(page, "North/P1");
  await page.click(row("North/P1"));
  await page.click(row("North/P1/_System"));
  await page.click(row("North.P1._System._Error"));
  await shot(page, "picker-system");
  await page.uncheck("input[name=pick-system]");
  await until(page, ["North", "South", "Derived"], "the system tags go when they are no longer asked for");
  check(await page.isDisabled("#pick-ok"), "and what was picked of them");
  await page.check("input[name=pick-system]");
  await page.fill("input[name=pick-search]", "north.p1._system._error");
  await page.click(row("North.P1._System._Error"));
  await page.click("#pick-ok");
  await gone(page);
  await page.waitForFunction(() => decodeURIComponent(location.hash) === "#/tree/sys/North.P1._System._Error");
  check(true, "a system tag opens in the project tree");

  // ---- the help beside the address of a tag, and what the driver says while somebody types
  await page.goto(base + "/ui/#/tree/dev/North/P1");
  await page.waitForSelector("#ws-tags tbody tr");
  let written = 0;
  page.on("request", (r) => { if (r.method() !== "GET" && !r.url().endsWith("/tags/validate")) written += 1; });
  await page.locator("#ws-tags tbody tr", { hasText: "Level" }).first().click({ button: "right" });
  await page.locator("#ws-ctx button[role=menuitem]", { hasText: "Edit tag" }).click();
  await page.waitForSelector("#ws-tdlg input[name=tag-address]", { state: "visible" });
  await page.waitForSelector(".tag-examples button.chip");
  const says = (text) => page.waitForFunction((t) => (document.querySelector("#tag-address-says") || {}).textContent.indexOf(t) === 0, text, { timeout: 15000 });
  await page.fill("#ws-tdlg input[name=tag-address]", "WAVE(1,2");
  await says("Not valid:");
  check((await page.textContent("#tag-address-says")).length > 15, "a wrong address says why while somebody types: " + (await page.textContent("#tag-address-says")));
  await page.fill("#ws-tdlg input[name=tag-address]", "CONST(5)");
  await says("The driver can read this address.");
  check(true, "a right address says so");
  const chip = page.locator(".tag-examples button.chip").first();
  check(/: /.test(await chip.getAttribute("title")), "an example says what it is: " + (await chip.getAttribute("title")));
  await chip.click();
  await says("The driver can read this address.");
  check((await page.inputValue("#ws-tdlg input[name=tag-address]")) === (await chip.textContent()), "an example goes into the field and is right");
  await shot(page, "tag-address-live");
  check(written === 0, "nothing is written by looking");
}

main().then(() => console.log("all picker checks passed"), (e) => { console.error(e.message); process.exit(1); });
