// Browser test of the Alarms & Events page (docs/spec/alarms.md), against a real engine with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/alarms.js <opentag-engine binary> [screenshot-dir]
// Current alarms and acknowledgement, history, definitions, the alarm editor (picker, save, refusal, delete), the tree's
// button, a viewer, and the pseudo language. Fails on any assertion, console error or Content-Security-Policy violation.
// No PLC, no broker, no real data.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no Logix simulator
process.argv.splice(3, 0, "unused");
process.env.UI_OPERATOR = "t-operator";
const w = require("./live_world.js");
const { pick } = require("./pick.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const tags = [
    { name: "LEVEL", address: "CONST(99)", dtype: "float32", description: "Tank level" },
    { name: "TEMP", address: "CONST(86)", dtype: "float32" },
    { name: "TRIP", address: "CONST(true)", dtype: "bool" },
    { name: "WAVE", address: "SQUARE(3000, 10, 90)", dtype: "float32" },
    { name: "SPARE", address: "CONST(60)", dtype: "float32" },
  ];
  return {
    version: 2, revision: 1, name: "alarms-ui", title: "Alarms UI",
    channels: [{ name: "Plant A", devices: [{ id: "Plant A/PLC1", channel: "Plant A", name: "PLC1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_PLC1" }, tags }] }],
    alarms: [
      { id: "tank-level", tag: "Plant A/PLC1/LEVEL", type: "limit", limits: { hihi: { value: 95, message: "Tank 1 level very high" }, hi: { value: 85 } }, deadband: 1 },
      { id: "temp", tag: "Plant A/PLC1/TEMP", type: "limit", limits: { hi: { value: 80, message: "Bearing temperature high" } } },
      { id: "pump-trip", tag: "Plant A/PLC1/TRIP", type: "digital", severity: 800, message: "Pump 1 tripped" },
      { id: "wave", tag: "Plant A/PLC1/WAVE", type: "limit", limits: { hi: { value: 50, severity: 300 } } },
    ],
  };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-alarms-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-alarms\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-alarms}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin", olga: "operator", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, who, body) => (await http(port, method, p, who || ADMIN, body)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  await waitFor(async () => (await api("GET", "/api/v1/alarms")).total >= 4, "the standing alarms");
  await waitFor(async () => (await api("GET", "/api/v1/alarms/history?key=wave:hi&event=cleared")).items.length > 0, "a cleared alarm", 30000);

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      data.add("true"); data.add("false");        // a bool tag's value, written as the engine sends it
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);
      await page.goto(base + "/ui/#/alarms");
      await page.waitForSelector("#al-table tr[data-key='tank-level:hihi']");
      check((await page.locator("#al-table tbody tr").count()) >= 4, "the current alarms are listed");
      await translated("#view-alarms", "current alarms");

      if (!pseudo) {
        const row = page.locator("#al-table tr[data-key='tank-level:hihi']");
        check((await row.innerText()).includes("Tank 1 level very high"), "with the configured message");
        check((await row.locator(".al-sev").innerText()).trim() === "900", "and its severity");
        await shot(page, "alarms-current");
        await page.fill("#al-current input[name=al-comment]", "checking the tank");
        await row.locator("button.al-ack").click();
        await waitFor(async () => (await row.getAttribute("class")).includes("al-acknowledged"), "the row to be acknowledged", 15000);
        const acked = (await api("GET", "/api/v1/alarms?alarm=tank-level")).items.find((a) => a.key === "tank-level:hihi");
        check(acked.state === "acknowledged" && acked.ack_by === "ada" && acked.comment === "checking the tank", "the engine has the acknowledgement with user and comment");
        check((await row.innerText()).includes("ada"), "and the row names the user");
        check((await row.locator("button.al-ack").isVisible()) === false, "an acknowledged alarm offers no button");

        // acknowledge all shown: only what the source filter matches
        await page.fill("#al-current input[name=al-q]", "TEMP");
        await waitFor(async () => (await page.locator("#al-table tbody tr").count()) === 1, "the filtered list", 15000);
        await page.click("#al-ack-all");
        await waitFor(async () => (await api("GET", "/api/v1/alarms?alarm=temp")).items[0].state === "acknowledged", "temp to be acknowledged", 15000);
        check((await api("GET", "/api/v1/alarms?alarm=pump-trip")).items[0].state === "active", "the alarm outside the filter is untouched");
        await page.fill("#al-current input[name=al-q]", "");
        await page.fill("#al-current input[name=al-comment]", "");
        await waitFor(async () => (await page.locator("#al-table tbody tr").count()) >= 4, "the whole list again", 15000);
        await shot(page, "alarms-acknowledged");
      }

      await page.click("#al-tab-history");
      await page.waitForSelector("#al-history-table tbody tr");
      if (!pseudo) {
        check((await page.locator("#al-history-table tr[data-event=acknowledged]").count()) >= 2, "the history shows the acknowledgements");
        check((await page.locator("#al-history-table tr[data-event=cleared]").count()) >= 1, "and a cleared alarm");
        await shot(page, "alarms-history");
        await page.selectOption("#al-history select[name=al-hevent]", "acknowledged");
        await waitFor(async () => (await page.locator("#al-history-table tbody tr:not([data-event=acknowledged])").count()) === 0, "the event filter", 15000);
      }
      await translated("#view-alarms", "history");

      await page.click("#al-tab-definitions");
      await page.waitForSelector("#al-defs-table tr[data-id='tank-level']");
      check((await page.locator("#al-defs-table tbody tr").count()) === 4, "the four definitions are listed");
      await translated("#view-alarms", "definitions");
      if (!pseudo) await shot(page, "alarms-definitions");

      await page.locator("#al-defs-table tr[data-id='tank-level'] button.al-edit").click();
      await page.waitForSelector("#al-dlg", { state: "visible" });
      check((await page.inputValue("#al-dlg input[name=al-value-hihi]")) === "95", "the editor shows the limits of the alarm");
      await translated("#al-dlg", "the alarm editor");
      if (!pseudo) {
        await shot(page, "alarms-editor");
        await page.fill("#al-dlg input[name=al-value-hi]", "99");
        await page.click("#al-save");
        await page.waitForSelector("#al-limits tr[data-limit=hi] .error", { state: "visible" });
        check((await page.innerText("#al-limits tr[data-limit=hi] .error")).includes("hihi"), "the engine's refusal is shown at the limit (hi above hihi)");
      }
      await page.keyboard.press("Escape");
      await page.waitForSelector("#al-dlg", { state: "hidden" });

      if (!pseudo) {
        // a new alarm: pick the device and the tag, save, reload, and it fires
        await page.click("#al-new");
        await page.waitForSelector("#al-dlg", { state: "visible" });
        await pick(page, "#al-pick", "Plant A/PLC1/SPARE");
        check((await page.inputValue("#al-dlg input[name=al-id]")) === "spare", "an id is proposed from the tag");
        await page.click("#al-save");
        await waitFor(async () => (await page.locator("#al-dlg").innerText()).includes("at least one limit"), "the page's refusal of a limit alarm without a limit", 10000);
        check(true, "a limit alarm without a limit is refused in the page");
        await page.check("#al-dlg input[name=al-on-hi]");
        await page.fill("#al-dlg input[name=al-value-hi]", "50");
        await page.fill("#al-dlg input[name=al-msg-hi]", "Spare input high");
        await shot(page, "alarms-new");
        // a refusal is brought into view: Save is pressed with the end of the form showing, and the wrong id is at the top
        const size = page.viewportSize();
        await page.setViewportSize({ width: size.width, height: 480 });
        await page.fill("#al-dlg input[name=al-id]", "spare_high");
        await page.evaluate(() => { const body = document.querySelector("#al-dlg .ws-dlg-body"); body.scrollTop = body.scrollHeight; });
        const inView = () => page.evaluate(() => {
          const body = document.querySelector("#al-dlg .ws-dlg-body").getBoundingClientRect();
          const error = document.querySelector("#al-dlg input[name=al-id] ~ .error").getBoundingClientRect();
          return error.height > 0 && error.top >= body.top - 1 && error.bottom <= body.bottom + 1;   // to the pixel
        });
        check(await page.evaluate(() => document.querySelector("#al-dlg input[name=al-id]").getBoundingClientRect().bottom < document.querySelector("#al-dlg .ws-dlg-body").getBoundingClientRect().top), "the id field is scrolled out of view");
        await page.click("#al-save");
        await waitFor(inView, "the id's error to be in view", 10000);
        check(await page.evaluate(() => document.activeElement.name === "al-id"), "and its field has the keyboard");
        await page.fill("#al-dlg input[name=al-id]", "spare");
        await page.setViewportSize(size);
        await page.click("#al-save");
        await page.waitForSelector("#al-dlg", { state: "hidden" });
        await page.waitForSelector("#al-defs-table tr[data-id=spare]");
        check((await api("GET", "/api/v1/alarms/definitions/spare")).limits.hi.value === 50, "the definition is in the project");
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await page.click("#al-tab-current");
        await page.waitForSelector("#al-table tr[data-key='spare:hi']", { timeout: 20000 });
        check(true, "the new alarm is raised after the reload");

        // delete it again
        await page.click("#al-tab-definitions");
        await page.locator("#al-defs-table tr[data-id=spare] button.al-edit").click();
        await page.click("#al-delete");
        await page.click("#al-delete-yes");
        await page.waitForSelector("#al-defs-table tr[data-id=spare]", { state: "detached" });
        check((await http(port, "GET", "/api/v1/alarms/definitions/spare", ADMIN)).status === 404, "deleted");

        // from the project tree: the selected tag's alarms
        await page.goto(base + "/ui/#/tree/tag/Plant%20A/PLC1/TRIP");
        await page.waitForSelector("#ws-tag-alarms", { state: "visible" });
        await page.click("#ws-tag-alarms");
        await page.waitForSelector("#al-dlg", { state: "visible" });
        await waitFor(async () => (await page.inputValue("#al-dlg input[name=al-id]")) === "pump-trip", "the tag's alarm", 15000);
        check((await page.inputValue("#al-dlg select[name=al-type]")) === "digital", "the tree opens the editor of that tag");
        await shot(page, "alarms-from-tree");
        await page.click("#al-another");
        check((await page.inputValue("#al-dlg input[name=al-id]")) === "trip", "another alarm for the same tag gets its own id");
        await page.keyboard.press("Escape");

        // a viewer reads, and is offered nothing else
        const vctx = await w.newContext(browser, false);
        const v = await vctx.newPage();
        watch(v, "viewer");
        await w.login(v, base, VIEWER);
        await v.goto(base + "/ui/#/alarms");
        await v.waitForSelector("#al-table tr[data-key='pump-trip:state']");
        check((await v.locator("#al-table button.al-ack:visible").count()) === 0, "a viewer has no acknowledge button");
        check((await v.locator("#al-ack-all").isVisible()) === false && (await v.locator("#al-new").isVisible()) === false, "nor acknowledge all or new alarm");
        await vctx.close();
      }
      await ctx.close();
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
