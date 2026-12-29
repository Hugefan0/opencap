// Browser test of the dynamic tags setting of a device (TAG-13, D-650, docs/northbound/opcua-server/index.md), against a real engine
// with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/dynamic_tags.js <opentag-engine binary> [screenshot-dir]
// The Edit device dialog has the setting "Dynamic tags (OPC UA)" with Max and Idle seconds: it is off by default (the dialog opens
// with the box clear and no fields), a device that never had the setting keeps `dynamic_tags` out of project.json whatever else
// is saved, ticking it with a Max and an Idle value saves them (the engine's own answer shows them), the setting survives a
// reload of the page, the page refuses a Max or an Idle outside its range before any request, and unticking switches it off.
// The same dialog has the scan mode (#111): a device on demand is saved, run and shown as that.
// The OPC UA Server page counts the dynamic tags next to its other counters and says whether anonymous users may make them.
// A second pass in the pseudo language checks that every string of the dialog and the page comes from the table.
// Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { stored } = require("./stored.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const dev = (n) => ({ id: `Sim/${n}`, channel: "Sim", name: n, driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    publish: { sub_device_id: "S_" + n }, tags: [{ name: "K", address: "CONST(5)", dtype: "float32" }] });
  return { version: 2, revision: 1, name: "dynamic-ui", title: "Dynamic tags UI", channels: [{ name: "Sim", devices: [dev("S1"), dev("S2")] }] };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-dynamic-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  const file = path.join(dir, "cfg/project.json");
  fs.writeFileSync(file, JSON.stringify(project()));
  const port = await w.freePort();
  const uaPort = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-dynamic\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-dynamic}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n` +
    `opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:${uaPort}/opentag\n  anonymous: true\n  dynamic_tags_anonymous: true\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, body) => (await http(port, method, p, ADMIN, body)).json;
  const onDisk = () => stored(engine, path.dirname(file), "project.json").channels[0].devices;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  await waitFor(async () => (await api("GET", "/api/v1/opcua-server/status")).running === true, "the OPC UA server", 30000);

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);

      // open the Edit device dialog of a device from its Properties (F2)
      const edit = async (id) => {
        await page.goto(base + "/ui/#/tree");           // a hash that is not the device's: going to the same one again would not render it again
        await page.waitForSelector("#view-tree .ws-pane-title");
        await page.goto(base + "/ui/#/tree/dev/" + id);
        await page.waitForSelector("#ws-tags tbody tr");
        for (let attempt = 0; ; attempt += 1) {
          await page.waitForTimeout(500);
          await page.keyboard.press("F2");
          await page.waitForSelector("#ws-dlg");
          await page.locator("#ws-dlg .ws-dlg-foot button.left").click();
          // the device's own settings arrive a moment after its tag table: the dialog opens when they have
          if (await page.locator("#ws-ddlg").isVisible()) return;
          await page.waitForTimeout(500);
          if (await page.locator("#ws-ddlg").isVisible()) return;
          if (attempt >= 8) throw new Error("the Edit device dialog did not open");
          await page.keyboard.press("Escape");
        }
      };
      const save = async () => { await page.locator("#ws-ddlg .ws-dlg-foot button.primary").click(); };
      // The file changes before the page has its answer. With the answer the dialog closes, and the page goes to the device that was saved.
      const closed = () => page.waitForSelector("#ws-ddlg", { state: "hidden" });

      // ---- off by default: the box is clear, nothing else is asked, and the file has no such key
      const before = JSON.stringify(stored(engine, path.dirname(file), "project.json"));
      await edit("Sim/S2");        // never gets the setting in this test
      check(await page.locator("#ws-ddlg input[name=device-dynamic]").isVisible(), "the device dialog has the dynamic tags setting");
      check(!(await page.locator("#ws-ddlg input[name=device-dynamic]").isChecked()), "it is off by default");
      check(!(await page.locator("#ws-ddlg input[name=device-dynamic-max]").isVisible()), "Max and Idle are not asked while it is off");
      await translated("#dv-dynamic", "dynamic-off");
      if (!pseudo) await shot(page, "dynamic-tags-off");
      await page.keyboard.press("Escape");
      check(JSON.stringify(stored(engine, path.dirname(file), "project.json")) === before, "opening and closing the dialog changes nothing");
      if (!pseudo) check(onDisk().every((d) => !("dynamic_tags" in d)), "no device has a dynamic_tags key");

      if (!pseudo) {
        // ---- a device that never had the setting keeps the key out of its file whatever else is saved
        await edit("Sim/S2");
        await page.fill("#ws-ddlg input[name=device-scan]", "300");
        await save();
        await waitFor(async () => onDisk()[1].scan_ms === 300, "the scan rate in project.json", 15000);
        await closed();
        check(!("dynamic_tags" in onDisk()[1]), "a device saved with the setting off has no dynamic_tags in project.json");
        check(!("dynamic_tags" in onDisk()[0]), "nor has the other one");

        // ---- the scan mode (#111): periodic is the default and not written, a device on demand is shown as that and not as offline
        check(!("scan_mode" in onDisk()[1]), "a periodic device has no scan_mode in project.json");
        await edit("Sim/S2");
        const mode = page.locator("#ws-ddlg select[name=device-scan-mode]");
        check((await mode.inputValue()) === "periodic", "the dialog opens with periodic");
        await mode.selectOption("demand");
        await shot(page, "scan-mode-demand");
        await save();
        await waitFor(async () => onDisk()[1].scan_mode === "demand", "the scan mode in project.json", 15000);
        await closed();
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload with a device on demand");
        await waitFor(async () => (await api("GET", "/api/v1/devices/Sim%2FS2/status")).scan_mode === "demand", "the engine runs it on demand", 30000);
        await page.reload();
        await page.waitForSelector(".state-demand", { timeout: 15000 });
        check(true, "the page shows the device as on demand");
        await edit("Sim/S2");
        check((await mode.inputValue()) === "demand", "the dialog shows the mode that was saved");
        await mode.selectOption("periodic");
        await save();
        await waitFor(async () => !("scan_mode" in onDisk()[1]), "periodic takes the key out again", 15000);
        await closed();

        // ---- the page's own refusals: before any request, and nothing is written
        await edit("Sim/S1");
        await page.check("#ws-ddlg input[name=device-dynamic]");
        await page.waitForSelector("#ws-ddlg input[name=device-dynamic-max]", { state: "visible" });
        await page.waitForSelector("#ws-ddlg input[name=device-dynamic-idle]");
        check(true, "ticking the box asks for Max and Idle");
        await page.fill("#ws-ddlg input[name=device-dynamic-max]", "0");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("A whole number from 1 to 10000"), "the page's refusal of a Max of 0", 10000);
        await page.fill("#ws-ddlg input[name=device-dynamic-max]", "20000");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("A whole number from 1 to 10000"), "the page's refusal of a Max above 10000", 10000);
        check(true, "and of a Max above 10000");
        await page.fill("#ws-ddlg input[name=device-dynamic-max]", "5");
        await page.fill("#ws-ddlg input[name=device-dynamic-idle]", "3");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("A whole number from 5 to 3600"), "the page's refusal of an Idle of 3", 10000);
        check(!("dynamic_tags" in onDisk()[0]), "a refused form writes nothing");

        // ---- saved: the engine's answer and the file show it
        await page.fill("#ws-ddlg input[name=device-dynamic-idle]", "30");
        await shot(page, "dynamic-tags-on");
        await save();
        await waitFor(async () => onDisk()[0].dynamic_tags && onDisk()[0].dynamic_tags.enabled === true, "dynamic_tags in project.json", 15000);
        await closed();
        const saved = (await api("GET", "/api/v1/devices/Sim%2FS1")).device;
        check(JSON.stringify(saved.dynamic_tags) === JSON.stringify({ enabled: true, max: 5, idle_s: 30 }), "the engine reports the setting: " + JSON.stringify(saved.dynamic_tags));
        check(JSON.stringify(onDisk()[0].dynamic_tags) === JSON.stringify({ enabled: true, max: 5, idle_s: 30 }), "project.json holds it");
        check(!("dynamic_tags" in onDisk()[1]), "and the other device still has none");
      }

      // ---- it survives a reload of the page (and in the pseudo pass: the dialog shows what the first pass saved)
      await page.reload();
      await page.waitForSelector("#view-tree", { state: "attached" });   // the session is still in the tab
      await edit("Sim/S1");
      check(await page.locator("#ws-ddlg input[name=device-dynamic]").isChecked(), "after a reload of the page the box is ticked");
      check((await page.inputValue("#ws-ddlg input[name=device-dynamic-max]")) === "5" && (await page.inputValue("#ws-ddlg input[name=device-dynamic-idle]")) === "30", "with the saved Max and Idle");
      await translated("#dv-dynamic", "dynamic-on");

      if (!pseudo) {
        // The page asks for the list of the devices every few seconds. From here on no answer to that arrives, as with a slow
        // engine: neither the one that is on its way when the device is saved nor the one the save asks for (D-738).
        let release, open = false, answered = 0;
        const released = new Promise((ok) => { release = () => { open = true; ok(); }; });
        const held = [];
        const deviceList = (url) => url.pathname === "/api/v1/devices";
        const hold = async (route) => {
          const answer = await route.fetch();
          answered += 1;
          await released;
          await route.fulfill({ response: answer });
        };
        await page.route(deviceList, (route) => {
          if (open || route.request().method() !== "GET") return route.fallback();
          held.push(hold(route));
          return held[held.length - 1];
        });
        await waitFor(async () => answered > 0, "a list of the devices on its way", 30000);

        // ---- unticked: switched off, the numbers stay in the file for the next time
        await page.uncheck("#ws-ddlg input[name=device-dynamic]");
        await save();
        await waitFor(async () => onDisk()[0].dynamic_tags && onDisk()[0].dynamic_tags.enabled === false, "the setting switched off in project.json", 15000);
        await closed();
        check(onDisk()[0].dynamic_tags.max === 5 && onDisk()[0].dynamic_tags.idle_s === 30, "unticking keeps Max and Idle");
        // and on again, so the status page below has a device that has it
        await edit("Sim/S1");
        await page.check("#ws-ddlg input[name=device-dynamic]");
        await save();
        await waitFor(async () => onDisk()[0].dynamic_tags.enabled === true, "the setting on again", 15000);
        await closed();
        check(true, "a second save goes through before the page has the list the first one changed");
        // the lists arrive now, the first of them from before both saves: the page does not go back to it
        release();
        await Promise.all(held);
        await page.unroute(deviceList);
        await edit("Sim/S1");
        check(await page.locator("#ws-ddlg input[name=device-dynamic]").isChecked(), "the dialog shows the last save, not the late answer");
        await page.fill("#ws-ddlg input[name=device-scan]", "250");
        await save();
        await waitFor(async () => onDisk()[0].scan_ms === 250, "a save after a late answer", 15000);
        await closed();
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await waitFor(async () => (await api("GET", "/api/v1/devices/Sim%2FS1/dynamic-tags")).enabled === true, "the dynamic tags list of the device", 30000);
        const list = await api("GET", "/api/v1/devices/Sim%2FS1/dynamic-tags");
        check(list.count === 0 && list.max === 5 && list.idle_s === 30, "the engine runs the device with the setting: " + JSON.stringify(list));
        check((await http(port, "GET", "/api/v1/devices/Sim%2FS2/dynamic-tags", ADMIN)).status === 404, "a device without it has no list");
      }

      // ---- the OPC UA Server page counts them
      await page.goto(base + "/ui/#/opcua");
      await page.waitForSelector("#ua-facts [data-id=dynamic]");
      check((await page.locator("#ua-facts [data-id=dynamic] strong").innerText()).trim() === "0", "the page counts the dynamic tags held");
      check(await page.locator("#ua-facts [data-id=dynamic-refused]").isVisible(), "and the ones refused");
      await translated("#ua-facts", "dynamic-facts");
      await page.click("#ua-tab-security");
      await page.waitForSelector("#ua-security-table tr[data-id=dynamic-anonymous]");
      if (!pseudo) {
        check((await page.locator("#ua-security-table tr[data-id=dynamic-anonymous] td").innerText()).trim() === "yes", "the security tab says anonymous users may make dynamic tags (the node file allows it)");
        await shot(page, "dynamic-tags-opcua");
      }
      await ctx.close();
    }
  } finally {
    await browser.close();
  }
  if (problems.length) throw new Error("page problems:\n" + problems.join("\n"));
}
main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
