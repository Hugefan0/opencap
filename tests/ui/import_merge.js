// Browser test of the KEPServerEX import into a project v2 (the three-way merge, D-412), against a real engine:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/import_merge.js <opentag-engine binary> [screenshot-dir]
// A project made by an import, then edited by "the operator" (a confirmed SubDeviceId, a changed address, an own tag, an own device, an
// alarm); a second export in which KEPServerEX changed, added, dropped and renamed devices. File > Import KEPServerEX project... shows the
// merge before anything is written (added, changed, removed, kept, conflicts, probable renames), applies it, and the same file again
// changes nothing. A viewer cannot import. Run once in English with screenshots and once in a pseudo language, where every visible
// string must come from the string table. Fails on any assertion, console error or Content-Security-Policy violation.
// No PLC, no broker: the devices of the sample project are documentation addresses nobody answers.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { stored, store } = require("./stored.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const { spawnSync } = require("child_process");
const engine = path.resolve(process.argv[2]);

const sample = path.join(__dirname, "../fixtures/project_sample.json");

function readJson(p) { return JSON.parse(fs.readFileSync(p, "utf8").replace(/^﻿/, "")); }
function kepDevice(exp, channel, device) {
  return exp.project.channels.find((c) => c["common.ALLTYPES_NAME"] === channel).devices.find((d) => d["common.ALLTYPES_NAME"] === device);
}
function kepTag(dev, name) { return dev.tags.find((t) => t["common.ALLTYPES_NAME"] === name); }

/** The second export: what somebody did in KEPServerEX since the first. */
function secondExport() {
  const exp = readJson(sample);
  kepTag(kepDevice(exp, "SITE MODBUS", "Device1"), "FLOW_1")["servermain.TAG_ADDRESS"] = "400046";          // the operator changed it too: a conflict
  kepTag(kepDevice(exp, "SITE LOGIX", "STP"), "RUN_SECONDS")["servermain.TAG_ADDRESS"] = "RUN_SECONDS";      // the operator did not: taken
  kepDevice(exp, "SITE M800", "8 PUMP")["servermain.DEVICE_ID_STRING"] = "192.0.2.99";                        // the operator changed the host too
  const added = JSON.parse(JSON.stringify(kepDevice(exp, "SITE M800", "8 PUMP")));
  added["common.ALLTYPES_NAME"] = "9 PUMP";
  added["servermain.DEVICE_ID_STRING"] = "192.0.2.21";
  exp.project.channels.find((c) => c["common.ALLTYPES_NAME"] === "SITE M800").devices.push(added);           // a new device
  const s7 = exp.project.channels.find((c) => c["common.ALLTYPES_NAME"] === "SITE S7");
  s7.devices = [];                                                                                            // dropped, but an alarm uses it
  const multi = exp.project.channels.find((c) => c["common.ALLTYPES_NAME"] === "S7 MULTI");
  multi.devices = multi.devices.filter((d) => d["common.ALLTYPES_NAME"] !== "OUT-2");                         // dropped, nobody touched it
  kepDevice(exp, "SITE MELSEC", "STP")["common.ALLTYPES_NAME"] = "STP2";                                      // renamed
  kepDevice(exp, "Test OPC", "E+H")["servermain.DEVICE_DATA_COLLECTION"] = false;                             // now excluded
  return exp;
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-import-merge-"));
  const cfg = path.join(dir, "cfg");
  fs.copyFileSync(sample, path.join(dir, "export-1.json"));
  fs.writeFileSync(path.join(dir, "export-2.json"), JSON.stringify(secondExport()));
  // the first import, by the command line: a project v2 with its base
  let r = spawnSync(engine, ["import-kep", path.join(dir, "export-1.json"), "-c", cfg, "--reports", path.join(dir, "rep")], { cwd: dir, encoding: "utf8" });
  if (r.status !== 0) throw new Error("the first import failed: " + r.stdout + r.stderr);
  check(fs.existsSync(path.join(cfg, ".import-base.json")), "the first import records its base");
  // the operator's work
  const p = stored(engine, cfg, "project.json");
  const dev = (id) => p.channels.flatMap((c) => c.devices).find((d) => d.id === id);
  dev("SITE MODBUS/Device1").tags.find((t) => t.name === "FLOW_1").address = "400050";
  dev("SITE M800/8 PUMP").host = "10.20.0.5";
  dev("SITE M800/8 PUMP").publish.sub_device_id = "PLANT_M800_PUMP";
  dev("SITE LOGIX/STP").tags.push({ name: "MY_TAG", address: "MY_TAG", dtype: "float32" });
  const mine = JSON.parse(JSON.stringify(dev("SITE LOGIX/STP")));
  Object.assign(mine, { id: "SITE LOGIX/MINE", name: "MINE", host: "10.20.0.9" });
  mine.publish.sub_device_id = "PLANT_MINE";
  p.channels.find((c) => c.name === "SITE LOGIX").devices.push(mine);
  p.alarms = [{ id: "s7-flow-high", tag: "SITE S7/PLC/FLOW_1", type: "limit", limits: { hi: { value: 80 } } }];
  p.title = "Plant A";
  store(engine, cfg, "project.json", p);
  const port = await w.freePort();
  store(engine, cfg, "node.yaml",
    `instance: ui-import\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-import}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  w.writeAccounts(cfg, { ada: "admin", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", cfg], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p2, who, body) => (await http(port, method, p2, who || ADMIN, body));
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  const project = () => stored(engine, cfg, "project.json");
  const revision = () => project().revision;

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      if (pseudo) {
        // the second pass imports the same file again: nothing to do, and nothing was written by the first pass's discard
        check(revision() >= 2, "the first pass applied its import");
      }
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      for (const s of ["project.json", ".import-base.json", "SITE", "FLOW_1", "MY_TAG", "400045", "400046", "400050", "STP2"]) data.add(s);
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);

      // ---- File > Import KEPServerEX project...
      await page.goto(base + "/ui/#/tree");
      await page.waitForSelector("#view-tree .ws-menubar");
      await page.click("#view-tree .ws-menubar button:has-text('" + (pseudo ? "File" : "File") + "')");
      if (!pseudo) {
        await page.waitForSelector(".ws-dropdown button:has-text('Import KEPServerEX project')");
        await shot(page, "01-file-menu");
        await page.click(".ws-dropdown button:has-text('Import KEPServerEX project')");
      } else {
        await page.keyboard.press("Escape");
        await page.goto(base + "/ui/#/import");
      }
      await page.waitForSelector("#import-form");
      check((await page.locator("#view-import p.muted code").allInnerTexts()).join("|").includes("project.json"),
        "the intro shows the file name in monospace (x-rich)");
      await translated("#view-import", "the upload step");
      if (!pseudo) await shot(page, "02-upload");

      // ---- the review of the first pass: a merge, nothing written yet
      const before = JSON.stringify(stored(engine, cfg, "project.json"));
      await page.setInputFiles("#import-form input[type=file]", path.join(dir, pseudo ? "export-1.json" : "export-2.json"));
      await page.click("#import-form button[type=submit]");
      await page.waitForSelector("#import-merge");
      check(JSON.stringify(stored(engine, cfg, "project.json")) === before, "the review writes nothing");
      if (!pseudo) {
        const cards = await page.innerText("#import-merge-cards");
        check(/Added\s+2/i.test(cards), "two devices are added (the new pump and the renamed melsec): " + cards.replace(/\n/g, " "));
        check(/Conflicts\s+4/i.test(cards), "four conflicts: two settings and a host both changed, and the device the alarm uses");
        const conf = await page.innerText("#import-conflicts");
        console.log(conf);
        check(conf.includes("SITE MODBUS/Device1#FLOW_1/address") && conf.includes("400050") && conf.includes("400046"), "the address both changed is a conflict with both values");
        check(conf.includes("SITE M800/8 PUMP/host") && conf.includes("10.20.0.5") && conf.includes("192.0.2.99"), "so is the host");
        check(conf.includes("yours kept"), "and yours is kept");
        check(conf.includes("SITE S7/PLC") && conf.includes("still used by alarm s7-flow-high"), "a device the export dropped but an alarm uses is kept, with the reason");
        check(!conf.includes("RUN_SECONDS"), "an address the operator did not touch is no conflict");
        const ren = await page.innerText("#import-renames");
        check(ren.includes("SITE MELSEC/STP") && ren.includes("SITE MELSEC/STP2"), "the renamed device is listed as a probable rename");
        check((await page.innerText("#import-merge-base")).includes("Compared with the import of"), "the base is named");
        check(await page.locator("#import-stubs").count() === 1, "a new device gets a SubDeviceId to confirm");
        check(await page.isDisabled("#import-result >> text=Apply import"), "apply waits for that confirmation");
      }
      if (!pseudo) check((await page.innerText("#view-import")).includes("added to the project with a generated SubDeviceId"), "the SubDeviceId note says where the devices go");
      await translated("#view-import", "the merge review");
      if (!pseudo) await shot(page, "03-merge-review");

      if (!pseudo) {
        await page.check("#import-stubs input[name=stubs_ok]");
        await page.uncheck("#import-result input[name=reload]");
        await page.click("#import-result >> text=Apply import");
        await page.waitForSelector("#import-result .flash-ok");
        check((await page.innerText("#import-result .flash-ok")).includes("project.json"), "the import says what it wrote");
        await shot(page, "04-applied");
        const after = project();
        const ids = after.channels.flatMap((c) => c.devices).map((d) => d.id);
        const d = (id) => after.channels.flatMap((c) => c.devices).find((x) => x.id === id);
        check(ids.includes("SITE M800/9 PUMP") && ids.includes("SITE MELSEC/STP2"), "the new devices are in the project");
        check(!ids.includes("S7 MULTI/OUT-2") && !ids.includes("Test OPC/E+H"), "devices dropped or excluded by the export, which nobody touched, are gone");
        check(ids.includes("SITE S7/PLC") && ids.includes("SITE LOGIX/MINE"), "the device the alarm uses and the operator's own device stay");
        check(d("SITE MODBUS/Device1").tags.find((t) => t.name === "FLOW_1").address === "400050", "the operator's address wins the conflict");
        check(d("SITE M800/8 PUMP").host === "10.20.0.5" && d("SITE M800/8 PUMP").publish.sub_device_id === "PLANT_M800_PUMP", "so do the host and the confirmed SubDeviceId");
        check(d("SITE LOGIX/STP").tags.find((t) => t.name === "RUN_SECONDS").address === "RUN_SECONDS", "what KEPServerEX changed alone is taken");
        check(d("SITE LOGIX/STP").tags.some((t) => t.name === "MY_TAG"), "the operator's tag stays");
        check(after.alarms.length === 1 && after.title === "Plant A", "alarms and the title are untouched");
        check(after.revision === p.revision + 1, "one new revision");
        check((await http(port, "GET", "/api/v1/config/versions", ADMIN)).json.versions.length > 2, "the version before is kept");
        const aud = (await api("GET", "/api/v1/audit?action=config.import_kep")).json;
        const mine = aud.entries.filter((e) => e.who === "ada");
        check(mine.length === 1 && JSON.stringify(mine[0]).includes("project_v2"), "the audit log has the import: " + JSON.stringify(aud.entries).slice(0, 600));
        // the same file again changes nothing
        await page.click("#import-result >> text=Import another file");
        await page.setInputFiles("#import-form input[type=file]", path.join(dir, "export-2.json"));
        await page.click("#import-form button[type=submit]");
        await page.waitForSelector("#import-merge");
        const again = (await page.innerText("#import-merge-cards")).replace(/\s+/g, " ");
        console.log(again);
        check(/conflicts 0/i.test(again), "the same export again has no conflicts left to report");
        check(await page.isDisabled("#import-result >> text=Apply import"), "and nothing to apply");
        await shot(page, "05-nothing-to-do");
        await page.click("#import-result >> text=Discard");
        await page.waitForSelector("#import-form >> text=discarded");
        // a viewer cannot import
        const viewer = await (await w.newContext(browser, false)).newPage();
        watch(viewer, "viewer");
        await w.login(viewer, base, VIEWER);
        await viewer.waitForSelector("#view-dashboard, #view-tree", { state: "attached" });
        await viewer.goto(base + "/ui/#/import");
        await viewer.waitForSelector("#view-import");
        check(!(await viewer.locator("#import-form").isVisible()), "a viewer has no upload form");
        check((await api("POST", "/api/v1/project/import", VIEWER)).status === 403, "and the API refuses it");
        await viewer.context().close();
      } else {
        // pseudo language: the second pass walks the screens of the first and checks every string comes from the table
        await page.click("#import-result >> text=Discard");
        await page.waitForSelector("#import-form");
      }
      await ctx.close();
    }
  } finally {
    await browser.close();
  }
  if (problems.length) throw new Error("browser problems:\n" + problems.join("\n"));
  fs.rmSync(dir, { recursive: true, force: true });
  console.log("PASS");
}

main().then(() => w.cleanup(0), (e) => { console.error(e); w.dump(); w.cleanup(1); });
