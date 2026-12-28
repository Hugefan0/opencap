// Browser test of the Project tab's day-to-day behaviour, against a real engine with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/project_view.js <opentag-engine binary> [screenshot-dir]
// Regressions found by hand: the Project tab stopped following the URL after a visit to Alarms, Quick Client, Data Logger or
// OPC UA Server (every view kept its listener in a field Alpine put on the shared outer scope); the first save of a new alarm
// begun on the Current tab was refused (no revision); the wizard kept the previous driver's port, asked the simulator for a
// host, had no SubDeviceId and refused an address with commas; a deleted device stayed in the tree while the engine still
// polled it; raw labels and JSON in headings and the Scaling column; a stray Edit device button in About. No PLC, no broker.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const dev = (n) => ({ id: `Water Plant/${n}`, channel: "Water Plant", name: n, driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    publish: { sub_device_id: "S_" + n },
    tags: [
      { name: "K", address: "CONST(5)", dtype: "float32", scale: { type: "linear", raw_lo: 0, raw_hi: 100, eng_lo: 0, eng_hi: 10, units: "bar" } },
      { name: "S", address: "CONST(5)", dtype: "float32", scale: { type: "sqrt", raw_lo: 0, raw_hi: 100, eng_lo: 0, eng_hi: 50, clamp_lo: true, clamp_hi: true, negate: true } },
      { name: "P", address: "CONST(5)", dtype: "float32" },
    ] });
  return { version: 2, revision: 1, name: "project-view", channels: [{ name: "Water Plant", description: "Intake, building 1", devices: [dev("Pump1"), dev("Pump2")] }] };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-project-view-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-project-view\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-project-view}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, body) => (await http(port, method, p, ADMIN, body)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");

  const browser = await w.launch();
  try {
    w.setShooting(true);
    const ctx = await w.newContext(browser, false);
    const page = await ctx.newPage();
    watch(page, "en");
    await w.login(page, base);
    const paneTitle = async () => (await page.locator("#view-tree .ws-pane-title").first().innerText()).replace(/\s+/g, " ");
    // the whole title: that of a device has the name of its channel in it
    const opens = async (title, what) => { await waitFor(async () => (await paneTitle()).trim() === title, what, 15000); check(true, what); };
    // the settings of the device that is open have arrived: the scale of a tag comes with them
    const scales = () => page.evaluate(() => [...document.querySelectorAll("#ws-tags tbody tr")].map((r) => r.children[5].innerText));
    const hasSettings = () => waitFor(async () => ((await scales())[0] || "").startsWith("linear"), "the settings of the device", 15000);
    const nav = async (name) => { await page.locator("nav a, header a", { hasText: new RegExp("^" + name + "$") }).first().click(); await page.waitForTimeout(1200); };
    const row = (txt) => page.locator(`#view-tree [role=treeitem]:has-text('${txt}')`).first();
    const menu = async (top, item) => {
      await page.locator(".ws-menubar button[role=menuitem]", { hasText: new RegExp("^\\s*" + top + "\\s*$") }).click();
      await page.waitForTimeout(200);
      await page.locator(".ws-menubar >> text=" + item).first().click();
    };

    // ---- the Project tab keeps following the URL after a visit to another tab
    await page.goto(base + "/ui/#/tree");
    await page.waitForSelector("#view-tree .tb-btn:not([disabled])");
    for (const tab of ["Alarms & Events", "Quick Client", "Data Logger", "OPC UA Server", "Dashboard", "Streams"]) {
      await nav("Project"); await nav(tab); await nav("Project");
      await row("Pump2").click();
      await opens("Device Water Plant/Pump2", `Project, ${tab}, Project: clicking a device shows that device`);
      await row("Water Plant").click();
      await opens("Channel Water Plant", `Project, ${tab}, Project: clicking the channel shows the channel`);
    }

    // ---- the first save of a new alarm begun on the Current tab is accepted
    await page.goto(base + "/ui/#/alarms");
    await page.waitForSelector("#al-new");
    await page.click("#al-new");
    await waitFor(async () => (await page.locator("#al-dlg select[name=al-device] option").count()) > 1, "the device list", 15000);
    await page.selectOption("#al-dlg select[name=al-device]", "Water Plant/Pump1");
    await waitFor(async () => (await page.locator("#al-dlg select[name=al-tag] option").count()) > 1, "the tag list", 15000);
    await page.selectOption("#al-dlg select[name=al-tag]", "K");
    await page.check("#al-dlg input[name=al-on-hi]");
    await page.fill("#al-dlg input[name=al-value-hi]", "50");
    await page.click("#al-save");
    await waitFor(async () => (await api("GET", "/api/v1/alarms/definitions")).total === 1, "the alarm to be saved at the first click", 15000);
    await waitFor(async () => !(await page.locator("#al-dlg").isVisible()), "the editor to close after the first save", 15000);
    check(true, "the editor closed after the first save, with no 'project changed' message");

    // ---- the display: headings, the Scaling column, the Properties note, About
    for (const [hash, title] of [["aliases", "Aliases"], ["events", "Event Log"]]) {
      await page.goto(base + "/ui/#/tree/" + hash);
      await page.waitForSelector("#view-tree .ws-pane-title");
      const t = await paneTitle();
      check(t === title, `the ${hash} pane is titled "${title}", not a raw label (got "${t}")`);
    }
    // the channel pane lists its devices with their scan rate (the device list of the API carries `scan_ms`)
    await page.goto(base + "/ui/#/tree/ch/Water%20Plant");
    await page.waitForSelector("#ws-devices tbody tr");
    const scanCells = () => page.evaluate(() => [...document.querySelectorAll("#ws-devices tbody tr")].map((r) => r.children[4].innerText.trim()));
    await waitFor(async () => { const cells = await scanCells(); return cells.length > 0 && cells.every((c) => /200/.test(c)); }, "the scan rates", 15000);
    check(true, "the channel pane shows each device's scan rate, not a dash: " + JSON.stringify((await scanCells()).slice(0, 3)));

    // ---- descriptions of a channel and a device are shown and edited, and a channel says how many tags it has (D-778)
    const api1 = async () => api("GET", "/api/v1/channels/" + encodeURIComponent("Water Plant"));
    await page.goto(base + "/ui/#/channel/Water%20Plant");
    await page.waitForSelector("#channel-form input[name=description]");
    await waitFor(async () => (await page.inputValue("#channel-form input[name=description]")) === "Intake, building 1", "the channel's description", 15000);
    const size = await page.locator("#channel-size").innerText();
    check(size === "Drivers: simulator. Tags configured: 6, switched on: 6.", "the channel page says its drivers and tag counts: " + size);
    await page.fill("#channel-form input[name=description]", "Outfall");
    await page.click("#channel-form button[type=submit]");
    await waitFor(async () => (await api1()).description === "Outfall", "the channel's new description to be saved", 15000);
    check(true, "the channel's description is saved from its page");
    await page.goto(base + "/ui/#/edit/Water%20Plant/Pump2");
    await page.waitForSelector("#device-form input[name=description]");
    await waitFor(async () => (await page.inputValue("#device-form input[name=host]")) === "sim", "the device form", 15000);
    await page.fill("#device-form input[name=description]", "Booster pump");
    await page.locator("#device-form button[type=submit]").first().click();
    const pump2 = async () => (await api("GET", "/api/v1/devices/Water%20Plant/Pump2")).device.description;
    await waitFor(async () => (await pump2()) === "Booster pump", "the device's description to be saved", 15000);
    check(true, "the device's description is saved from its editor");
    await page.goto(base + "/ui/#/tree/ch/Water%20Plant");
    await waitFor(async () => /Booster pump/.test(await page.locator("#ws-devices").innerText()), "the description in the device table", 15000);
    check(true, "the channel pane shows the device's description");
    await page.goto(base + "/ui/#/dashboard");
    await waitFor(async () => /6 tag\(s\)/.test(await page.locator("#view-dashboard .dash-grid tr.group").first().innerText()), "the tag count of the channel", 15000);
    check(true, "the dashboard says how many tags the channel has");

    await page.goto(base + "/ui/#/tree/dev/Water%20Plant/Pump1");
    await page.waitForSelector("#ws-tags tbody tr");
    await hasSettings();
    const scaling = await scales();
    check(scaling[0] === "linear 0…100 → 0…10 bar" && scaling[1] === "sqrt 0…100 → 0…50, clamped, negated" && scaling[2] === "—", "the Scaling column says the scale in words, not JSON: " + JSON.stringify(scaling));
    await page.keyboard.press("F2");
    await page.waitForSelector("#ws-dlg");
    const props = (await page.locator("#ws-dlg").innerText()).replace(/\s+/g, " ");
    check(!/Editing arrives|Read-only view/.test(props), "Properties does not say editing is not available");
    check(await page.locator("#ws-dlg .ws-dlg-foot button.left").isVisible(), "Properties of a device offers Edit device");
    await shot(page, "project-view-properties");
    await page.keyboard.press("Escape");
    await page.locator(".ws-menubar button[role=menuitem]", { hasText: /^\s*Help\s*$/ }).click();
    await page.locator("[role=menu] [role=menuitem]", { hasText: /About/ }).first().click();
    await page.waitForSelector("#ws-dlg");
    check(!(await page.locator("#ws-dlg .ws-dlg-foot button.left").isVisible()), "About has no Edit device button");
    await page.keyboard.press("Escape");

    // ---- the New Channel wizard: SubDeviceId, the simulator's endpoint, the port that follows the driver, addresses with commas
    await page.goto(base + "/ui/#/tree");
    await page.waitForSelector("#view-tree .tb-btn:not([disabled])");
    await page.locator("#view-tree .tb-btn").nth(0).click();
    await page.waitForSelector("#ws-wzdlg");
    const step = async () => (await page.locator("#ws-wzdlg .wz-step.on .wz-n").innerText()).trim();
    const next = async () => { await page.click("button[name=wiz-next]"); await page.waitForTimeout(150); };
    const back = async () => { await page.click("button[name=wiz-back]"); await page.waitForTimeout(150); };
    await page.fill("input[name=wiz-channel-name]", "Ch2"); await next();
    await page.fill("input[name=wiz-device-name]", "PLC1");
    check(await page.locator("input[name=wiz-sub-device-id]").isVisible(), "the Identification page asks for a SubDeviceId");
    await page.fill("input[name=wiz-sub-device-id]", "PLC_ONE"); await next();
    await page.click("button[name=wiz-driver-ads]"); await next();
    check((await page.inputValue("input[name=wiz-port]")) === "48898", "choosing ads filled its port");
    await back();
    await page.click("button[name=wiz-driver-simulator]"); await next();
    check((await page.inputValue("input[name=wiz-port]")) === "0", "switching to the simulator drops the previous driver's port");
    check(!(await page.locator("input[name=wiz-host]").isVisible()) && !(await page.locator("input[name=wiz-port]").isVisible()), "the simulator is asked for no host and no port");
    await next();
    check((await step()) === "5", "Next works for the simulator with no host");
    await back(); await back();
    await page.click("button[name=wiz-driver-ads]"); await next();
    check((await page.inputValue("input[name=wiz-port]")) === "48898" && (await page.inputValue("input[name=wiz-host]")) === "", "back to ads: its port returns and the host is empty again");
    await next();
    check((await step()) === "4" && (await page.locator("#ws-wzdlg .error.small:visible").count()) > 0, "a network driver still needs a host");
    await back();
    await page.click("button[name=wiz-driver-simulator]");
    for (let i = 0; i < 4; i += 1) await next();            // communications, timing, test, tags
    check((await step()) === "7", "the Tags page is reached");
    await page.fill("textarea[name=wiz-tags]", 'Ramp, RAMP(10000,0,100,1), float32\nQuoted, "RAMP(10000,0,100,1)", float32\nTwo, CONST(5)');
    await next();
    check((await step()) === "8", "tags whose address has commas are accepted, quoted or not");
    check(/SubDeviceId\s+PLC_ONE/.test((await page.locator("#ws-wzdlg").innerText()).replace(/\s+/g, " ")), "the summary shows the SubDeviceId");
    await shot(page, "project-view-wizard-summary");
    await page.locator("#ws-wzdlg button.primary:visible").last().click();
    await waitFor(async () => (await api("GET", "/api/v1/devices/" + encodeURIComponent("Ch2/PLC1"))).device, "the wizard's device", 10000);
    const made = (await api("GET", "/api/v1/devices/" + encodeURIComponent("Ch2/PLC1"))).device;
    check(made.publish.sub_device_id === "PLC_ONE" && made.host === "sim" && made.port === 0, "the device has its SubDeviceId and the simulator's endpoint");
    check(made.tags.filter((t) => t.address === "RAMP(10000,0,100,1)").length === 2 && made.tags.length === 3, "its three tags were saved, commas and all");

    // ---- a device deleted after the engine has started polling it leaves the tree at once
    // the wizard opens the device it made once the save has finished: let that navigation land before moving on (a release
    // build is fast enough for it to land after a goto of the test and take the page back to the new device)
    await waitFor(async () => /Ch2\/PLC1/.test(decodeURIComponent(await page.evaluate(() => location.hash))), "the wizard to open its device", 15000);
    await page.goto(base + "/ui/#/tree/dev/Water%20Plant/Pump1");
    await page.waitForSelector("#ws-tags tbody tr");
    // a hash change inside the page leaves the previous device's rows on screen until the route has been handled; Duplicate
    // acts on the selected device, so wait until Pump1 is the one that is selected
    await waitFor(async () => /Pump1/.test(await paneTitle()), "Pump1 to be the open device", 15000);
    await hasSettings();
    await menu("Edit", "Duplicate Device");
    await page.waitForSelector("#ws-ddlg");
    await page.click("#ws-ddlg .primary");
    await page.locator("text=Reload now").first().click();
    const tree = async () => (await page.locator("#view-tree").innerText()).replace(/\s+/g, " ").split("Event Log")[0];
    await waitFor(async () => /Pump1_copy/.test(await tree()), "the copy in the tree", 15000);
    await waitFor(async () => ((await api("GET", "/api/v1/status")).channels || []).some((c) => c.devices.some((d) => d.id === "Water Plant/Pump1_copy")), "the engine to poll the copy", 15000);
    await row("Pump1_copy").click({ button: "right" });
    await page.locator("#ws-ctx button", { hasText: /^Delete/ }).first().click();
    await page.waitForSelector("#ws-wdlg");
    await page.click("#ws-wdlg .primary");
    await waitFor(async () => !/Pump1_copy/.test(await tree()), "the deleted device to leave the tree", 8000);
    check(true, "the deleted device is gone from the tree while the engine still polls it");
    await row("Pump2").click();
    await opens("Device Water Plant/Pump2", "clicking another device shows that device");
    await page.locator("#view-tree .tb-btn[aria-label='Diagnostics']").click();
    await page.waitForSelector("#ws-dlg");
    check(/Pump2/.test(await page.locator("#ws-dlg .ws-dlg-head").innerText()), "Diagnostics opens the device that is selected");
    await page.keyboard.press("Escape");

    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
    await ctx.close();
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
