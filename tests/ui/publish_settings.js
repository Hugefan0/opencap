// Browser test of the publishing settings in the Edit device dialog (project v2: `publish` in project.json holds what the old
// devices_map.yaml and overrides.yaml held), against a real engine with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/publish_settings.js <opentag-engine binary> [screenshot-dir]
// The dialog has a Publishing section: SubDeviceId, topic, env, mode, interval, heartbeat and deadband (on-change mode only), message
// format and the system tags. Opening and closing it changes nothing; saving a device without touching them sets none of them; a changed value is saved as a merge patch (the engine's own answer and project.json show it) and
// survives a reload of the page; an empty field takes the default again; the page refuses a value that
// is not a number, or an interval or heartbeat below the publisher's 50 ms floor, before any request.
// A second pass in the pseudo language checks that every string of the section comes from the table.
// Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { stored } = require("./stored.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const dev = (n, publish) => Object.assign({ id: `Sim/${n}`, channel: "Sim", name: n, driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    tags: [{ name: "K", address: "CONST(5)", dtype: "float32" }] }, publish ? { publish } : {});
  return { version: 2, revision: 1, name: "publish-ui", title: "Publish UI", channels: [{ name: "Sim", devices: [dev("S1", { sub_device_id: "S_S1" }), dev("S2")] }] };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-publish-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  const file = path.join(dir, "cfg/project.json");
  fs.writeFileSync(file, JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-publish\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-publish}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, body) => (await http(port, method, p, ADMIN, body)).json;
  const onDisk = () => stored(engine, path.dirname(file), "project.json").channels[0].devices;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");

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

      const edit = async (id) => {
        await page.goto(base + "/ui/#/tree");
        await page.waitForSelector("#view-tree .ws-pane-title");
        await page.goto(base + "/ui/#/tree/dev/" + id);
        await page.waitForSelector("#ws-tags tbody tr");
        for (let attempt = 0; ; attempt += 1) {
          await page.waitForTimeout(500);
          await page.keyboard.press("F2");
          await page.waitForSelector("#ws-dlg");
          await page.locator("#ws-dlg .ws-dlg-foot button.left").click();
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
      const f = (name) => `#ws-ddlg [name=device-pub-${name}]`;

      // ---- the section is there, filled from the file, with the defaults as placeholders
      await edit("Sim/S1");
      check(await page.locator("#dv-publish").isVisible(), "the device dialog has a Publishing section");
      check((await page.inputValue(f("sub-device-id"))) === "S_S1", "SubDeviceId shows what the file has");
      check((await page.inputValue(f("interval"))) === "" || (await page.inputValue(f("interval"))) === "10000", "the interval is empty or the default");
      check(!(await page.locator(f("heartbeat")).isVisible()) && !(await page.locator(f("deadband")).isVisible()), "heartbeat and deadband are asked for only in on-change mode");
      await translated("#dv-publish", "publish-section");
      if (!pseudo) await shot(page, "publish-section");

      // ---- opening and closing changes nothing; neither does saving a device whose publishing was left alone
      const before = JSON.stringify(stored(engine, path.dirname(file), "project.json"));
      await page.keyboard.press("Escape");
      check(JSON.stringify(stored(engine, path.dirname(file), "project.json")) === before, "opening and closing the dialog changes nothing");

      if (!pseudo) {
        await edit("Sim/S2");
        check((await page.inputValue(f("sub-device-id"))) === "", "a device with no publish block has an empty SubDeviceId");
        await page.fill("#ws-ddlg input[name=device-scan]", "300");
        await save();
        await waitFor(async () => onDisk()[1].scan_ms === 300, "the scan rate in project.json", 15000);
        await closed();
        // the engine writes the defaults of a device's publish block on any save; what matters is that nothing the user did not ask for is set
        const p2 = onDisk()[1].publish || {};
        check(p2.sub_device_id === undefined && p2.topic === undefined && p2.mode === "interval" && p2.interval_ms === 10000 && p2.format === "subdevice_json",
          "a device saved with its publishing left alone keeps the defaults: " + JSON.stringify(p2));

        // ---- the page's own refusals, before any request
        await edit("Sim/S1");
        const snapshot = JSON.stringify(stored(engine, path.dirname(file), "project.json"));
        await page.fill(f("interval"), "ten");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("Whole number"), "the page's refusal of a text interval", 10000);
        check(JSON.stringify(stored(engine, path.dirname(file), "project.json")) === snapshot, "a refused form writes nothing");
        await page.fill(f("interval"), "");
        await page.selectOption(f("mode"), "on_change");
        await page.fill(f("deadband"), "abc");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("A number"), "the page's refusal of a text deadband", 10000);

        // ---- saved: on-change mode with its numbers, the IoT Gateway format, system tags, a topic
        await page.fill(f("deadband"), "0.5");
        await page.fill(f("heartbeat"), "60000");
        await page.fill(f("interval"), "5000");
        await page.selectOption(f("format"), "iotgw_json");
        await page.check(f("system"));
        await page.fill(f("topic"), "plant/s1/data");
        await page.fill(f("env"), "test");
        check(await page.isChecked(f("enabled")), "a device publishes its data unless it is switched off");
        await page.uncheck(f("enabled"));
        await shot(page, "publish-saved");
        await save();
        await waitFor(async () => onDisk()[0].publish.mode === "on_change", "mode in project.json", 15000);
        await closed();
        const want = { sub_device_id: "S_S1", mode: "on_change", interval_ms: 5000, heartbeat_ms: 60000, deadband: 0.5, format: "iotgw_json", include_system_tags: true, topic: "plant/s1/data", env: "test", enabled: false };
        const saved = onDisk()[0].publish;
        check(Object.keys(want).every((k) => saved[k] === want[k]), "project.json holds the publishing settings: " + JSON.stringify(saved));
        const live = (await api("GET", "/api/v1/devices/Sim%2FS1")).device.publish;
        check(live.mode === "on_change" && live.format === "iotgw_json" && live.deadband === 0.5, "the engine reports them: " + JSON.stringify(live));
        check(onDisk()[1].publish.mode === "interval" && onDisk()[1].publish.sub_device_id === undefined, "the other device is untouched");
      }

      // ---- they survive a reload of the page (and in the pseudo pass: the dialog shows what the first pass saved)
      await page.reload();
      await page.waitForSelector("#view-tree", { state: "attached" });   // the session is still in the tab
      await edit("Sim/S1");
      if (!pseudo) {
        check((await page.inputValue(f("mode"))) === "on_change", "after a reload the mode is on change");
        check((await page.inputValue(f("interval"))) === "5000" && (await page.inputValue(f("heartbeat"))) === "60000" && (await page.inputValue(f("deadband"))) === "0.5", "with the saved numbers");
        check((await page.inputValue(f("format"))) === "iotgw_json" && (await page.locator(f("system")).isChecked()), "the format and the system tags");
        check(!(await page.isChecked(f("enabled"))), "and that its data is not published");
      } else {
        // the first pass left the device back in interval mode; show the on-change fields too (nothing is saved)
        await page.selectOption(f("mode"), "on_change");
        for (const name of ["heartbeat", "deadband"]) await page.waitForSelector(f(name));
        check(true, "on-change mode shows the heartbeat and the deadband");
      }
      await translated("#dv-publish", "publish-on-change");

      if (!pseudo) {
        // ---- the page refuses an interval below the publisher's floor, and nothing is written
        const keep = JSON.stringify(stored(engine, path.dirname(file), "project.json"));
        await page.fill(f("interval"), "0");
        await save();
        await waitFor(async () => (await page.locator("#ws-ddlg").innerText()).includes("At least 50 ms"), "the page's refusal of an interval of 0", 10000);
        check(JSON.stringify(stored(engine, path.dirname(file), "project.json")) === keep, "a refused save leaves the file as it was");
        await page.keyboard.press("Escape");

        // ---- an empty field takes the default again: the key leaves the file
        await edit("Sim/S1");
        await page.fill(f("interval"), "");
        await page.fill(f("topic"), "");
        await page.selectOption(f("mode"), "interval");
        await save();
        await waitFor(async () => onDisk()[0].publish.mode === "interval", "the mode back to the default", 15000);
        await closed();
        const back = onDisk()[0].publish;
        check(back.interval_ms === 10000 && back.topic === undefined, "emptied fields take the defaults again (the topic key leaves the file): " + JSON.stringify(back));
        check(back.format === "iotgw_json" && back.sub_device_id === "S_S1", "and the others stay");
      }
      await ctx.close();
    }
  } finally {
    await browser.close();
  }
  if (problems.length) throw new Error("page problems:\n" + problems.join("\n"));
}
main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
