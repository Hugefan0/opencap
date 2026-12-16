// Browser test of the Data Logger page (docs/spec/data-logger.md), against a real engine with simulator devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/datalogger.js <opencap-engine binary> [screenshot-dir]
// Log groups running and logging into a SQLite and a CSV destination, the table mapping of a narrow and a wide group, the
// status of the destinations with the backlog of one that cannot be written to, the group editor (client refusal, the
// engine's refusal, save, new wide group with its column names, delete), a viewer, and the pseudo language. Fails on any
// assertion, console error or Content-Security-Policy violation. No PLC, no broker, no database server, no real data.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no Logix simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const tags = [
    { name: "LEVEL", address: "SINE(20000, 50, 40)", dtype: "float32", description: "Tank level" },
    { name: "TEMP", address: "CONST(61.5)", dtype: "float32" },
    { name: "RUN", address: "SQUARE(1500, 0, 1)", dtype: "bool" },
    { name: "COUNT", address: "COUNTER", dtype: "int32" },
  ];
  return {
    version: 2, revision: 1, name: "logger-ui", title: "Data Logger UI",
    channels: [{ name: "Plant A", devices: [{ id: "Plant A/PLC1", channel: "Plant A", name: "PLC1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_PLC1" }, tags }] }],
    log_groups: [
      { id: "tanks", name: "Tank process values", select: { include: ["Plant A/PLC1/LEVEL", "Plant A/PLC1/TEMP"] }, trigger: { kind: "interval", every_ms: 500 },
        destination: "db", table: "plant_tanks" },
      { id: "pumps", name: "Pump state", select: { include: ["Plant A/PLC1/RUN", "Plant A/PLC1/COUNT"] }, trigger: { kind: "on_change", heartbeat_ms: 5000 },
        destination: "files", table: "pumps", layout: "wide", columns: { "Plant A/PLC1/RUN": "running", "Plant A/PLC1/COUNT": "starts" } },
      { id: "offsite", select: { include: ["Plant A/PLC1/TEMP"] }, trigger: { kind: "interval", every_ms: 500 }, destination: "offsite", table: "offsite_temps" },
    ],
  };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-logger-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  fs.writeFileSync(path.join(dir, "blocker"), "a file where the directory of a database should be");
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-logger\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-logger}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n    - {name: vera, role: viewer, token_env: UI_VIEWER}\n` +
    `logger:\n  outbox_dir: '${dir}/outbox'\n  destinations:\n    db: {type: sqlite, path: '${dir}/log.sqlite'}\n    files: {type: csv, directory: '${dir}/csv'}\n    offsite: {type: sqlite, path: '${dir}/blocker/x.sqlite'}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: Object.assign({}, process.env, { UI_ADMIN: ADMIN, UI_VIEWER: VIEWER }) }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, token, body) => (await http(port, method, p, token || ADMIN, body)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  const group = async (id) => ((await api("GET", "/api/v1/logger/status")).groups || []).find((g) => g.id === id);
  await waitFor(async () => ((await group("tanks")) || {}).rows >= 2, "the first rows of the tank group", 30000);
  await waitFor(async () => ((await api("GET", "/api/v1/logger/status")).destinations.find((d) => d.name === "offsite") || {}).queued >= 3, "a backlog", 30000);

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      for (const s of ["true", "false", "time", "tag", "value", "text", "quality"]) data.add(s);   // column names, as the engine has them
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);

      // ---- the log groups
      await page.goto(base + "/ui/#/logger");
      await page.waitForSelector("#dl-table tr[data-id=tanks]");
      check((await page.locator("#dl-table tbody tr").count()) === 3, "the three log groups are listed");
      await waitFor(async () => (await page.locator("#dl-table tr[data-id=tanks] .dl-state").innerText()).trim().length > 0 && Number(await page.locator("#dl-table tr[data-id=tanks] td.num").nth(1).innerText()) > 0, "rows logged", 20000);
      await translated("#view-logger", "log groups");
      if (!pseudo) {
        const tanks = page.locator("#dl-table tr[data-id=tanks]");
        const text = await tanks.innerText();
        check(text.includes("Tank process values") && text.includes("plant_tanks") && text.includes("every 500 ms"), "a group shows its name, table and trigger");
        check(text.includes("Logging"), "and that it is logging");
        const offsite = await page.locator("#dl-table tr[data-id=offsite]").innerText();
        check(offsite.includes("Waiting for the destination"), "a group whose destination is down says it waits");
        check((await page.locator("#dl-table tr[data-id=pumps]").innerText()).includes("when changed".replace("when changed", "on change")), "an on-change group says so");
        await shot(page, "logger-groups");
      }

      // ---- the table mapping
      await page.click("#dl-tab-mapping");
      await page.selectOption("#dl-mapping select[name=dl-map-group]", "pumps");
      await page.waitForSelector("#dl-map-table tr[data-column=running]");
      const names = await page.locator("#dl-map-table tbody tr").evaluateAll((rows) => rows.map((r) => r.getAttribute("data-column")));
      check(JSON.stringify(names) === JSON.stringify(["time", "running", "starts"]), "a wide group's table has the time and one column per tag, named as mapped: " + names);
      await waitFor(async () => (await page.locator("#dl-map-table tr[data-column=running]").innerText()).includes("boolean"), "the column types from the tags", 15000);
      check((await page.locator("#dl-map-table tr[data-column=starts]").innerText()).includes("bigint"), "an int32 tag is a bigint column");
      await translated("#view-logger", "table mapping");
      if (!pseudo) {
        check((await page.innerText("#dl-map-heading")).includes("files"), "the heading names the destination");
        await shot(page, "logger-mapping");
      }
      await page.selectOption("#dl-mapping select[name=dl-map-group]", "tanks");
      await page.waitForSelector("#dl-map-table tr[data-column=quality]");
      const narrow = await page.locator("#dl-map-table tbody tr").evaluateAll((rows) => rows.map((r) => r.getAttribute("data-column")));
      check(JSON.stringify(narrow) === JSON.stringify(["time", "tag", "value", "text", "quality"]), "a narrow table has the five fixed columns: " + narrow);

      // ---- the status
      await page.click("#dl-tab-status");
      await page.waitForSelector("#dl-status-table tr[data-name=offsite]");
      check((await page.locator("#dl-status-table tbody tr").count()) === 3, "the three destinations are listed");
      await waitFor(async () => (await page.locator("#dl-status-table tr[data-name=db]").innerText()).includes("Connected"), "the SQLite destination to connect", 20000);
      const off = page.locator("#dl-status-table tr[data-name=offsite]");
      check((await off.innerText()).includes("Not connected"), "a destination that cannot be written to is not connected");
      check((await off.locator(".dl-connected .error").innerText()).length > 5, "with the reason");
      check(Number((await off.locator("td.num").first().innerText()).split(" ")[0]) >= 3, "and a queue of waiting firings");
      await off.locator("a.dl-backlog").click();
      await page.waitForSelector("#dl-backlog-table tbody tr");
      check((await page.locator("#dl-backlog-table tbody tr").count()) >= 3, "the backlog lists the waiting firings");
      check((await page.locator("#dl-backlog-table tbody tr").first().innerText()).includes("offsite_temps"), "with their table");
      await translated("#view-logger", "status and backlog");
      if (!pseudo) await shot(page, "logger-status");
      await page.click("#dl-backlog-close");
      await page.waitForSelector("#dl-backlog", { state: "hidden" });

      if (!pseudo) {
        // ---- the editor: what the page refuses, what the engine refuses, then a change
        await page.click("#dl-tab-groups");
        await page.locator("#dl-table tr[data-id=tanks] button.dl-edit").click();
        await page.waitForSelector("#dl-dlg", { state: "visible" });
        check((await page.inputValue("#dl-dlg textarea[name=dl-include]")).includes("Plant A/PLC1/LEVEL"), "the editor shows the items of the group");
        check((await page.inputValue("#dl-dlg input[name=dl-every]")) === "500", "and its interval");
        await shot(page, "logger-editor");
        await page.fill("#dl-dlg input[name=dl-every]", "5");
        await page.click("#dl-save");
        await waitFor(async () => (await page.locator("#dl-dlg").innerText()).includes("from 100 to 86400000"), "the refusal of an interval below the minimum", 10000);
        check(true, "an interval below the minimum is refused by the page");
        await page.fill("#dl-dlg input[name=dl-every]", "750");
        // the same table as the CSV group with other columns: only the engine knows
        await page.selectOption("#dl-dlg select[name=dl-destination]", "files");
        await page.fill("#dl-dlg input[name=dl-table]", "pumps");
        await page.click("#dl-save");
        await waitFor(async () => (await page.locator("#dl-errors").isVisible()) || (await page.locator("#dl-dlg .error:visible").count()) > 0, "the engine's refusal", 15000);
        check((await api("GET", "/api/v1/logger/groups/tanks")).table === "plant_tanks", "a refused group changes nothing");
        await page.selectOption("#dl-dlg select[name=dl-destination]", "db");
        await page.fill("#dl-dlg input[name=dl-table]", "plant_tanks");
        await page.click("#dl-save");
        await page.waitForSelector("#dl-dlg", { state: "hidden" });
        check((await api("GET", "/api/v1/logger/groups/tanks")).trigger.every_ms === 750, "the change is in the project");

        // ---- a new wide group: pick the tag, name its column
        await page.click("#dl-new");
        await page.waitForSelector("#dl-dlg", { state: "visible" });
        await waitFor(async () => (await page.locator("#dl-dlg select[name=dl-device] option").count()) > 1, "the device list", 15000);
        await page.selectOption("#dl-dlg select[name=dl-device]", "Plant A/PLC1");
        await waitFor(async () => (await page.locator("#dl-dlg select[name=dl-tag] option").count()) > 1, "the tag list", 15000);
        await page.selectOption("#dl-dlg select[name=dl-tag]", "COUNT");
        await page.click("#dl-add-tag");
        check((await page.inputValue("#dl-dlg textarea[name=dl-include]")) === "Plant A/PLC1/COUNT", "the picked tag is added to the items");
        await page.fill("#dl-dlg input[name=dl-id]", "counter");
        await page.selectOption("#dl-dlg select[name=dl-kind]", "on_change");
        await page.selectOption("#dl-dlg select[name=dl-layout]", "wide");
        await page.waitForSelector("#dl-wide-columns tr[data-path='Plant A/PLC1/COUNT']");
        check((await page.getAttribute("#dl-wide-columns .dl-wide-name", "placeholder")) === "count", "a wide table shows the column a tag gets by default");
        await page.fill("#dl-dlg input[name=dl-table]", "counter_log");
        await page.selectOption("#dl-dlg select[name=dl-destination]", "db");
        await page.fill("#dl-wide-columns .dl-wide-name", "starts_total");
        await shot(page, "logger-new");
        await page.click("#dl-save");
        await page.waitForSelector("#dl-dlg", { state: "hidden" });
        await page.waitForSelector("#dl-table tr[data-id=counter]");
        const made = await api("GET", "/api/v1/logger/groups/counter");
        check(made.layout === "wide" && made.columns["Plant A/PLC1/COUNT"] === "starts_total" && made.trigger.kind === "on_change", "the new group is in the project with its column name");
        check((await page.locator("#dl-table tr[data-id=counter] .dl-state").innerText()).includes("Starts at the next reload"), "and says it starts at the next reload");
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await waitFor(async () => (await page.locator("#dl-table tr[data-id=counter] .dl-state").innerText()).includes("Logging"), "the new group to log", 25000);
        await waitFor(async () => ((await group("counter")) || {}).rows >= 1, "its first row", 20000);

        // ---- a group on a condition, inside a run window (docs/spec/data-logger.md sections 4a and 4b)
        await page.click("#dl-new");
        await page.waitForSelector("#dl-dlg", { state: "visible" });
        check((await page.locator("#dl-dlg [data-cond=when]").isVisible()) === false, "the condition fields are hidden for an interval trigger");
        check((await page.locator("#dl-dlg input[name=dl-use-run]").isChecked()) === false, "and a new group has no run window");
        await page.fill("#dl-dlg input[name=dl-id]", "hot");
        await page.fill("#dl-dlg textarea[name=dl-include]", "Plant A/PLC1/TEMP");
        await page.selectOption("#dl-dlg select[name=dl-kind]", "condition");
        await page.waitForSelector("#dl-dlg [data-cond=when]", { state: "visible" });
        check(true, "a condition trigger shows its condition");
        await page.selectOption("#dl-dlg select[name=dl-mode]", "while_true");
        await page.fill("#dl-dlg input[name=dl-every]", "1000");
        await page.fill("#dl-dlg input[name=dl-when-tag]", "Plant A/PLC1/*");
        await page.fill("#dl-dlg input[name=dl-when-value]", "40");
        await page.selectOption("#dl-dlg select[name=dl-destination]", "db");
        await page.fill("#dl-dlg input[name=dl-table]", "hot_rows");
        await page.click("#dl-save");
        await waitFor(async () => (await page.locator("#dl-dlg").innerText()).includes("without a pattern"), "the refusal of a pattern in a condition", 10000);
        check(true, "a pattern for the tag of a condition is refused by the page");
        await page.fill("#dl-dlg input[name=dl-when-tag]", "Plant A/PLC1/LEVEL");
        await page.selectOption("#dl-dlg select[name=dl-when-op]", ">");
        await page.selectOption("#dl-dlg select[name=dl-when-join]", "and");
        await page.waitForSelector("#dl-dlg input[name=dl-when-tag2]", { state: "visible" });
        check(true, "a joined condition shows its second comparison");
        await page.fill("#dl-dlg input[name=dl-when-tag2]", "Plant A/PLC1/RUN");
        await page.selectOption("#dl-dlg select[name=dl-when-op2]", ">=");
        await page.fill("#dl-dlg input[name=dl-when-value2]", "true");
        await page.click("#dl-save");
        await waitFor(async () => (await page.locator("#dl-dlg").innerText()).includes("compared with == or !="), "the refusal of an ordering on a bool", 10000);
        check(true, "a bool compared with >= is refused by the page");
        await page.selectOption("#dl-dlg select[name=dl-when-op2]", "==");
        await page.check("#dl-dlg input[name=dl-use-run]");
        await page.waitForSelector("#dl-dlg [data-cond=start]", { state: "visible" });
        check((await page.locator("#dl-dlg [data-cond=stop]").count()) === 0, "a run window shows its start condition and no stop yet");
        await page.fill("#dl-dlg input[name=dl-start-tag]", "Plant A/PLC1/TEMP");
        await page.selectOption("#dl-dlg select[name=dl-start-op]", ">");
        await page.fill("#dl-dlg input[name=dl-start-value]", "100");
        await page.check("#dl-dlg input[name=dl-use-stop]");
        await page.fill("#dl-dlg input[name=dl-stop-tag]", "Plant A/PLC1/LEVEL");
        await page.selectOption("#dl-dlg select[name=dl-stop-op]", "<");
        await page.fill("#dl-dlg input[name=dl-stop-value]", "10");
        await shot(page, "logger-condition");
        await page.click("#dl-save");
        await page.waitForSelector("#dl-dlg", { state: "hidden" });
        await page.waitForSelector("#dl-table tr[data-id=hot]");
        const hot = await api("GET", "/api/v1/logger/groups/hot");
        check(JSON.stringify(hot.trigger) === JSON.stringify({ kind: "condition", when: { and: [{ tag: "Plant A/PLC1/LEVEL", op: ">", value: 40 }, { tag: "Plant A/PLC1/RUN", op: "==", value: true }] }, mode: "while_true", every_ms: 1000 }), "the condition is in the project as written: " + JSON.stringify(hot.trigger));
        check(JSON.stringify(hot.run) === JSON.stringify({ start: { tag: "Plant A/PLC1/TEMP", op: ">", value: 100 }, stop: { tag: "Plant A/PLC1/LEVEL", op: "<", value: 10 } }), "and so is the run window: " + JSON.stringify(hot.run));
        const hotText = await page.locator("#dl-table tr[data-id=hot]").innerText();
        check(hotText.includes("every 1 s while Plant A/PLC1/LEVEL > 40 and Plant A/PLC1/RUN == true") && hotText.includes("from Plant A/PLC1/TEMP > 100 until Plant A/PLC1/LEVEL < 10"), "the list says when the group logs and when it runs: " + hotText);
        // started by a reload: the window never opens (TEMP is 61.5), and the list says so
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload with the condition group");
        await waitFor(async () => (await page.locator("#dl-table tr[data-id=hot] .dl-state").innerText()).includes("Waiting for its start condition"), "the group to wait for its start condition", 25000);
        check(((await group("hot")) || {}).active === false, "and the status says it is outside its window");
        await page.locator("#dl-table tr[data-id=hot] button.dl-edit").click();
        await page.waitForSelector("#dl-dlg", { state: "visible" });
        check((await page.inputValue("#dl-dlg input[name=dl-when-tag2]")) === "Plant A/PLC1/RUN" && (await page.inputValue("#dl-dlg select[name=dl-start-op]")) === ">" && (await page.inputValue("#dl-dlg input[name=dl-stop-value]")) === "10", "the editor shows the condition and the window it was saved with");
        await page.click("#dl-delete");
        await page.click("#dl-delete-yes");
        await page.waitForSelector("#dl-table tr[data-id=hot]", { state: "detached" });
        check((await http(port, "GET", "/api/v1/logger/groups/hot", ADMIN)).status === 404, "deleted too");

        // ---- delete it again
        await page.locator("#dl-table tr[data-id=counter] button.dl-edit").click();
        await page.click("#dl-delete");
        await page.click("#dl-delete-yes");
        await page.waitForSelector("#dl-table tr[data-id=counter]", { state: "detached" });
        check((await http(port, "GET", "/api/v1/logger/groups/counter", ADMIN)).status === 404, "deleted");

        // ---- a viewer reads, and is offered nothing else
        const vctx = await w.newContext(browser, false);
        const v = await vctx.newPage();
        watch(v, "viewer");
        await v.goto(base + "/ui/");
        await v.waitForSelector("#view-login");
        await v.fill("#view-login input[name=token]", VIEWER);
        await v.click("#view-login button[type=submit]");
        await waitFor(async () => !v.url().includes("login"), "the viewer's login", 15000);
        await v.goto(base + "/ui/#/logger");
        await v.waitForSelector("#dl-table tr[data-id=tanks]");
        check((await v.locator("#dl-new").isVisible()) === false, "a viewer has no new log group button");
        await v.locator("#dl-table tr[data-id=tanks] button.dl-edit").click();
        await v.waitForSelector("#dl-dlg", { state: "visible" });
        check((await v.locator("#dl-save").isVisible()) === false && (await v.locator("#dl-delete").isVisible()) === false, "and cannot save or delete");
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
