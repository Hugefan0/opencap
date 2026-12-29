// Browser test of the page Writes against a real engine with a simulated PLC (D-757): an admin makes tags writable, with values of
// any name, without touching a file; an operator picks a value and confirms it; the page shows what came of it.
//   NODE_PATH=<dir with playwright> node tests/ui/writes.js <opentag-engine binary> [screenshot-dir]
// In English and in the pseudo language. Fails on any assertion, console error or Content-Security-Policy violation. Everybody is invented.
"use strict";
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, path, check, shot, http, person, problems, waitFor } = w;
const { stored } = require("./stored.js");
const { shows, visible, hidden, node, visitor } = require("./accounts_world.js");

const OTTO = person("otto"), VERA = person("vera"), ADMIN = w.ADMIN;
const PLC = "Sim/S1", WRITES = "writes: {enabled: true, interfaces: [rest, opcua_server]}\n";
const row = (tag) => `tr[data-tag="${PLC}#${tag}"]`;
const project = (n) => stored(path.resolve(process.argv[2]), n.dir, "project.json").channels[0].devices[0];
const tagOf = (n, name) => project(n).tags.find((t) => t.name === name);

async function open(browser, pseudo, n, who, label, size) {
  const page = await visitor(browser, pseudo, label, { size });
  for (const s of ["PUMP", "MODE", "SPEED", "Open", "Shut", "Off", "Hand", "Auto", "otto", "rest", "vendor", "model", "simulated", "simulator", "true"]) page.known.add(s);
  await page.goto(n.base + "/ui/#/writes");
  await w.signIn(page, who);
  await visible(page, "#view-writes");
  return page;
}

async function addTags(n) {
  const { json } = await http(n.port, "GET", "/api/v1/devices/Sim/S1", ADMIN);
  const tags = [["PUMP", "CONST(false)", "bool"], ["MODE", "CONST(0)", "int16"], ["SPEED", "CONST(10)", "float32"]].map(([name, address, dtype]) => ({ name, address, dtype }));
  const r = await fetch(n.base + "/api/v1/devices/Sim/S1/tags", { method: "POST", body: JSON.stringify(tags),
    headers: { ...w.basic(ADMIN), "If-Match": `"${json.revision}"`, "Content-Type": "application/json" } });
  check(r.status === 201, "three tags to write " + (r.ok ? "" : await r.text()));
  check((await http(n.port, "POST", "/api/v1/reload", ADMIN)).status === 200, "and they are loaded");
}

// a tag is found by typing a part of its name
async function pickTag(page, name) {
  await page.click("#wr-add");
  await page.selectOption("#wr-grant-device", PLC);
  await page.fill("#wr-grant-find", name.toLowerCase());
  await page.locator("#wr-grant-tags button", { hasText: name }).click();
  await visible(page, "#wr-grant-values");
}

async function saved(page, tag) {
  await page.click("#wr-grant-save");
  await hidden(page, "#wr-grant");
  await visible(page, row(tag));
}

async function makeWritable(browser, pseudo, n) {
  const page = await open(browser, pseudo, n, ADMIN, "ada");
  await shows(page, "#wr-none", "writes.none");
  // on and off, with the names of this plant; the PLC is switched on in the same step
  await pickTag(page, "PUMP");
  await page.locator(".wr-row-name").nth(0).fill("Open");
  await page.locator(".wr-row-name").nth(1).fill("Shut");
  await page.check("input[name=device-on]");
  await shows(page, "#wr-grant-device-switch", "writes.grant_pin_hint");
  await page.translated("#wr-grant", "the rules of an on and off tag");
  await shot(page, "rules-bool");
  await saved(page, "PUMP");
  check(JSON.stringify(tagOf(n, "PUMP").write.labels) === JSON.stringify([{ value: true, label: "Open" }, { value: false, label: "Shut" }]), "the names are in the project");
  check(JSON.stringify(project(n).writes) === JSON.stringify({ enabled: true, identity: { vendor: "opentag", model: "simulator" } }), "the PLC is switched on, and is checked before a write: " + JSON.stringify(project(n).writes));
  // three values of a number
  await pickTag(page, "MODE");
  await page.check("input[name=only]");
  await page.click("#wr-grant-row");
  for (const [i, [value, name]] of [["0", "Off"], ["1", "Hand"], ["2", "Auto"]].entries()) {
    await page.locator(".wr-row-value").nth(i).fill(value);
    await page.locator(".wr-row-name").nth(i).fill(name);
  }
  await shot(page, "rules-values");
  await saved(page, "MODE");
  check(JSON.stringify(tagOf(n, "MODE").write.allowed) === "[0,1,2]", "only these values are allowed");
  // a range: what is wrong is said in the dialog, and nothing is saved
  await pickTag(page, "SPEED");
  await page.fill("input[name=min]", "0");
  await page.click("#wr-grant-save");
  await visible(page, "#wr-grant-error");
  check(!tagOf(n, "SPEED").write, "a rule without its highest value is not saved");
  await page.fill("input[name=max]", "60");
  await page.uncheck("input[name=operator]");
  // where it can be written from: not over OPC UA unless somebody says so, and at least from somewhere
  const overUa = "#wr-grant-ways input[name=way-opcua_server]", here = "#wr-grant-ways input[name=way-rest]";
  check(await page.isChecked(here) && !await page.isChecked(overUa), "OPC UA clients write nothing by themselves");
  await page.uncheck(here);
  await page.click("#wr-grant-save");
  await shows(page, "#wr-grant-error", "writes.grant_no_way");
  await page.check(here);
  await page.check(overUa);
  await shows(page, "#wr-grant-ways", "writes.grant_way_opcua_hint");
  await page.translated("#wr-grant", "where the tag can be written from");
  await shot(page, "rules-opcua");
  await saved(page, "SPEED");
  // changed, and only that is changed
  await page.locator(row("SPEED") + " button.link").click();
  await page.fill("input[name=step]", "20");
  await saved(page, "SPEED");
  await waitFor(async () => tagOf(n, "SPEED").write.max_step === 20, "the largest step is saved");
  check(tagOf(n, "SPEED").write.interfaces.join() === "rest,opcua_server" && tagOf(n, "MODE").write.interfaces.join() === "rest", "the interfaces are the ones that were chosen");
  check(tagOf(n, "SPEED").write.max === 60 && tagOf(n, "SPEED").write.roles.join() === "admin", "the other rules are as they were");
  check(!await page.isVisible("#pending"), "it is all in force: nothing waits for a reload");
  await page.translated("#view-writes", "the page Writes");
  await page.context().close();
}

async function change(browser, pseudo, n) {
  const page = await open(browser, pseudo, n, OTTO, "otto");
  await visible(page, row("PUMP") + " button.small");
  check(!await page.isVisible("#wr-add") && !await page.isVisible(row("PUMP") + " button.link"), "an operator changes no rules");
  await waitFor(async () => (await page.locator(row("SPEED") + " .wr-blocked").innerText()).includes("operator"), "why the operator cannot write the speed");
  check(await page.locator(row("MODE") + " .user-actions button:visible").count() === 3, "a button for each value");
  await shot(page, "writes-page");
  // a value is clicked and the dialog closed before the engine has answered: the answer does not end up in the next dialog
  let answer;
  const held = new Promise((go) => { answer = go; });
  await page.route("**/api/v1/writes/request", async (r) => { await held; await r.continue(); }, { times: 1 });
  await waitFor(async () => await page.locator(row("PUMP") + " .user-actions").isVisible(), "PUMP can be written");
  await page.locator(row("PUMP") + " .user-actions button", { hasText: "Open" }).click();
  await page.keyboard.press("Escape");
  await hidden(page, "#ws-wrdlg");
  await page.locator(row("MODE") + " .user-actions button", { hasText: "Hand" }).click();
  await visible(page, "#ws-wr-preview");
  const cancelled = page.waitForResponse((r) => r.url().endsWith("/cancel"));
  answer();
  await cancelled;
  check((await page.locator("#ws-wr-preview").innerText()).includes("MODE"), "a late answer is dropped, and its preview is cancelled");
  await page.keyboard.press("Escape");
  await hidden(page, "#ws-wrdlg");
  for (const [tag, pick, value, name] of [["PUMP", "Open", "true", true], ["MODE", "Auto", "2", 2], ["PUMP", "Shut", "false", false]]) {
    await waitFor(async () => await page.locator(row(tag) + " .user-actions").isVisible(), tag + " can be written");
    await page.locator(row(tag) + " .user-actions button", { hasText: pick }).click();
    await visible(page, "#ws-wr-preview");
    check(!await page.isEnabled("#ws-wr-confirm"), "nothing is sent before the value is chosen again");
    await page.selectOption("#ws-wr-pick-again", { label: await page.locator("#ws-wr-pick-again option", { hasText: pick }).innerText() });
    if (value === "2") { await page.translated("#ws-wrdlg", "the preview"); await shot(page, "preview"); }
    await page.click("#ws-wr-confirm");
    await shows(page, "#ws-wr-state", "writes.state_written");
    if (value === "2") await shot(page, "written");
    await page.locator("#ws-wrdlg .ws-dlg-foot button.primary:visible").click();
    await waitFor(async () => (await http(n.port, "GET", "/api/v1/devices/Sim/S1/values", VERA)).json[tag].value === name, `${tag} is ${value} in the engine`);
    await waitFor(async () => (await page.locator(row(tag) + " .wr-value").innerText()).includes(pick), `the page says ${pick}`);
  }
  await page.context().close();
}

// several values with one preview and one confirmation
async function several(browser, pseudo, n) {
  const page = await open(browser, pseudo, n, ADMIN, "ada changes several");
  const enter = (tag) => page.locator(row(tag) + " .wr-enter:visible");
  const pick = async (tag, name) => enter(tag).selectOption({ label: await enter(tag).locator("option", { hasText: name }).innerText() });
  const values = async () => (await http(n.port, "GET", "/api/v1/devices/Sim/S1/values", VERA)).json;
  await visible(page, "#wr-several");
  await page.click("#wr-several");
  check(!await page.isEnabled("#wr-several-review"), "nothing is entered yet");
  await pick("MODE", "Hand");
  await enter("SPEED").fill("fast");
  await page.click("#wr-several-review");
  await shows(page, row("SPEED") + " .field-error", "writes.need_number");
  // what the engine refuses is said at its line, and the others are not written either
  await enter("SPEED").fill("55");
  await page.click("#wr-several-review");
  await visible(page, "#wr-batch-error");
  check((await page.locator("#wr-batch-rows tbody tr", { hasText: "SPEED" }).innerText()).includes("write.step"), "why the speed is refused");
  check((await values()).MODE.value === 2, "and the mode is as it was");
  await page.keyboard.press("Escape");
  await hidden(page, "#wr-batch");
  // what was entered is still there, also after the list was read again
  check(await enter("SPEED").inputValue() === "55" && (await enter("MODE").locator("option:checked").innerText()).includes("Hand"), "what was entered stays");
  await enter("SPEED").fill("25");
  await shot(page, "several");
  await page.translated("#view-writes", "several at once");
  await page.click("#wr-several-review");
  await visible(page, "#wr-batch-sure");
  check(!await page.isEnabled("#wr-batch-confirm"), "nothing is sent before the values are checked");
  check(await page.locator("#wr-batch-rows tbody tr").count() === 2, "a line for each value");
  await page.check("#wr-batch-sure");
  await shot(page, "several-preview");
  await page.translated("#wr-batch", "the preview of several");
  await page.click("#wr-batch-confirm");
  await visible(page, "#wr-batch-state.ok");
  await shot(page, "several-written");
  const now = await values();
  check(now.MODE.value === 1 && now.SPEED.value === 25, "both are written: " + JSON.stringify([now.MODE, now.SPEED]));
  await page.keyboard.press("Escape");
  await hidden(page, "#wr-several-bar");
  // closed instead of confirmed: the whole batch is cancelled
  await page.click("#wr-several");
  await pick("PUMP", "Open");
  await pick("MODE", "Off");
  await page.click("#wr-several-review");
  await visible(page, "#wr-batch-sure");
  await page.keyboard.press("Escape");
  await waitFor(async () => (await http(n.port, "GET", "/api/v1/writes", ADMIN)).json.items.filter((i) => i.batch_id && i.state === "cancelled").length === 2, "both are cancelled");
  await page.setViewportSize({ width: 390, height: 844 });
  check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "several at once fits a phone");
  await shot(page, "several-phone");
  await page.context().close();
}

async function elsewhere(browser, pseudo, n) {
  let page = await open(browser, pseudo, n, VERA, "vera");
  await shows(page, "#wr-notice", "writes.role_needed");
  check(!await page.isVisible("#wr-table") && !await page.isVisible("#wr-add"), "a viewer has no list");
  await page.context().close();
  // the tree has the same dialogs
  page = await open(browser, pseudo, n, ADMIN, "ada in the tree");
  await page.locator(row("MODE") + " button.link").click();
  await page.click("#wr-grant-remove");
  await hidden(page, "#wr-grant");
  await hidden(page, row("MODE"));
  check(!tagOf(n, "MODE").write, "read-only again");
  await page.setViewportSize({ width: 390, height: 844 });
  check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "the page fits a phone");
  await shot(page, "phone");
  await page.context().close();
  const log = fs.readFileSync(path.join(n.dir, "audit.jsonl"), "utf8");
  for (const action of ["write_grant.set", "device_writes.set", "write_grant.remove", "write.done"]) check(log.includes(`"${action}"`), action + " is in the audit log");
}

async function locked(browser, pseudo) {
  const off = await node("off" + pseudo, { people: { ada: "admin" } });
  let page = await open(browser, pseudo, off, ADMIN, "off");
  await shows(page, "#wr-notice", "writes.off_how");
  check(!await page.isVisible("#wr-add"), "no rules while writes are off");
  await page.context().close();
  await off.stop();
  const file = await node("file" + pseudo, { people: { ada: "admin" }, more: WRITES.replace("}", ", manage_grants: file}") });
  page = await open(browser, pseudo, file, ADMIN, "file");
  await shows(page, "#wr-by-file", "writes.by_file");
  check(!await page.isVisible("#wr-add"), "no rules where the node keeps them in its file");
  await page.context().close();
  await file.stop();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const n = await node("writes" + pseudo, { people: { ada: "admin", otto: "operator", vera: "viewer" }, more: WRITES });
      await addTags(n);
      await makeWritable(browser, pseudo, n);
      await change(browser, pseudo, n);
      await several(browser, pseudo, n);
      await elsewhere(browser, pseudo, n);
      await n.stop();
      await locked(browser, pseudo);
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
