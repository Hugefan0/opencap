// Browser test of the Trace tab of the event log (#137, D-783), against a real engine whose OPC UA client device reads the
// engine's own OPC UA server, so that there is a client to trace:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/trace.js <opentag-engine binary> [screenshot-dir]
// The script of the tab is not loaded before the tab is opened; start, live, pause, the filter by service and its sets
// (saved in the browser, exported, imported), find, export and reopen of a saved file (and of the recorded one next to this
// test), stop, the audit log, a viewer who has no tab, and the pseudo language. Fails on any assertion, console error or
// Content-Security-Policy violation.
"use strict";
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);

function project(dir, uaPort) {
  const device = (channel, name, more) => Object.assign({ id: `${channel}/${name}`, channel, name, port: 0, scan_ms: 200, min_scan_ms: 200,
    publish: { sub_device_id: `${channel}_${name}`.replace(/ /g, "_") } }, more);
  return {
    version: 2, revision: 1, name: "trace-ui", title: "Trace UI",
    channels: [
      { name: "Plant A", devices: [device("Plant A", "PLC1", { driver: "simulator", host: "sim", tags: [{ name: "LEVEL", address: "SINE(60000,0,3000)", dtype: "float32" }] })] },
      { name: "Upstream", devices: [device("Upstream", "UA", { driver: "opcua_client", host: "127.0.0.1", port: uaPort,
        params: { endpoint: `opc.tcp://127.0.0.1:${uaPort}/opentag`, pki_dir: path.join(dir, "client-pki") },
        tags: [{ name: "Level", address: "ns=2;s=Plant A.PLC1.LEVEL", dtype: "float32" }] })] },
    ],
  };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-trace-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  const port = await w.freePort(), uaPort = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project(dir, uaPort)));
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-trace\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-trace}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n` +
    `opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:${uaPort}/opentag\n  anonymous: true\n  update_ms: 100\n  pki_dir: '${path.join(dir, "pki")}'\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (p) => (await http(port, "GET", p, ADMIN)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  await waitFor(async () => (await api("/api/v1/opcua-server/status")).sessions.current >= 1, "the client device to connect", 90000);

  const browser = await w.launch();
  try {
    for (const pseudo of [true, false]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const asked = [];
      page.on("request", (r) => asked.push(r.url()));
      const data = pseudo ? await w.collectData(page) : new Set();
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);
      await page.goto(base + "/ui/#/tree/events");
      await page.waitForSelector("#ev-tab-trace");
      check(!asked.some((u) => u.endsWith("/ui/trace.js")), "the script of the tab is not loaded with the page");
      await page.click("#ev-tab-trace");
      await page.waitForSelector("#tc-status");
      check(asked.some((u) => u.endsWith("/ui/trace.js")), "it is loaded when the tab is opened");
      if (pseudo) {
        await translated("#tc", "trace");
        await ctx.close();
        continue;
      }
      await run(page, ctx, base, api, dir);
      await ctx.close();
    }
    const vctx = await w.newContext(browser, false);
    const v = await vctx.newPage();
    watch(v, "viewer");
    await w.login(v, base, VIEWER);
    await v.goto(base + "/ui/#/tree/events");
    await v.waitForSelector("#ws-pane-events");
    check((await v.locator("#ev-tab-trace").isVisible()) === false, "a viewer has no Trace tab");
    check((await http(port, "GET", "/api/v1/diagnostics/north/opcua/trace", VIEWER)).status === 403, "and may not read the trace");
    await vctx.close();
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

async function run(page, ctx, base, api, dir) {
  const rows = () => page.locator("#tc-rows tbody tr").count();
  const services = async () => page.locator("#tc-rows tbody tr td:nth-child(2)").allInnerTexts();
  const saved = async (button) => {
    const [download] = await Promise.all([page.waitForEvent("download"), page.click(button)]);
    const file = path.join(dir, download.suggestedFilename());
    await download.saveAs(file);
    return file;
  };
  check((await page.innerText("#tc-status")) === "No trace is running.", "no trace runs by itself");
  check(!(await page.isChecked("#tc input[name=tc-values]")), "values are not recorded unless asked for");
  await page.fill("#tc input[name=tc-minutes]", "61");
  await page.click("#tc button[name=tc-start]");
  await waitFor(async () => (await page.innerText("#tc")).includes("1 to 60 minutes"), "the refusal of 61 minutes", 10000);
  await page.fill("#tc input[name=tc-minutes]", "5");
  await page.click("#tc button[name=tc-start]");
  await waitFor(async () => (await page.innerText("#tc-status")).startsWith("Tracing until"), "the trace to run", 10000);

  // ---- live, and pause
  await waitFor(async () => (await services()).includes("Read"), "the Reads of the client", 30000);
  check((await page.locator("#tc-rows").innerText()).includes("ns=2;s=Plant A.PLC1.LEVEL"), "with the node it reads");
  const before = await rows();
  await waitFor(async () => (await rows()) > before, "more entries while live", 30000);
  await page.click("#tc button[name=tc-pause]");
  await waitFor(async () => (await page.innerText("#tc-mode")).startsWith("Paused"), "the pause", 10000);
  const held = await rows();
  const caught = (await api("/api/v1/diagnostics/north/opcua/trace?limit=1")).entries;
  await waitFor(async () => (await api("/api/v1/diagnostics/north/opcua/trace?limit=1")).entries > caught + 2, "the engine to go on catching", 30000);
  check((await rows()) === held, "nothing is added while paused");
  await shot(page, "trace-paused");

  // ---- the filter by service and its sets
  await page.uncheck("#tc-filter input[name=Read]");
  check(!(await services()).includes("Read") && (await rows()) < held, "Reads are filtered out");
  await page.fill("#tc input[name=tc-set-name]", "without reads");
  await page.click("#tc button[name=tc-set-save]");
  await page.click("#tc button[name=tc-all]");
  check((await rows()) === held, "show all brings them back");
  await page.selectOption("#tc select[name=tc-set]", "without reads");
  check(!(await services()).includes("Read"), "a saved set filters again");
  const sets = await saved("#tc button[name=tc-sets-export]");
  check(JSON.stringify(JSON.parse(fs.readFileSync(sets, "utf8"))) === JSON.stringify([{ name: "without reads", hide: ["Read"] }]), "the sets are exported as JSON");

  // ---- export says that it was filtered; reopening shows the same
  const file = await saved("#tc button[name=tc-export]");
  const lines = fs.readFileSync(file, "utf8").trim().split("\n").map((l) => JSON.parse(l));
  check(lines[0].filtered === true && lines[0].hidden_services.join() === "Read", "the export says that a filter was applied");
  check(lines.length - 1 === (await rows()) && lines.slice(1).every((e) => e.service !== "Read"), "and holds the rows that were shown");
  const shown = await rows();
  await page.setInputFiles("#tc input[name=tc-file]", file);
  await waitFor(async () => (await page.innerText("#tc-mode")).includes("exported with a filter"), "the saved file", 10000);
  check((await rows()) === shown, "the file shows what was exported");
  await page.click("#tc button[name=tc-close]");
  await waitFor(async () => (await page.innerText("#tc-mode")).startsWith("Paused"), "the live trace again", 10000);

  // ---- the recorded file, and find
  await page.setInputFiles("#tc input[name=tc-file]", path.join(__dirname, "trace_fixture.jsonl"));
  await waitFor(async () => (await rows()) === 5, "the recorded trace", 10000);
  check((await page.innerText("#tc-mode")).includes("No filter was applied"), "which says it was not filtered");
  check((await page.locator("#tc-rows tbody tr.tc-bad").count()) === 1, "the dropped entry stands out");
  const found = () => page.innerText("#tc-found");
  await page.fill("#tc input[name=tc-find]", "pumpb");
  check((await found()) === "0 of 0", "the nodes are not searched without search details");
  await page.check("#tc input[name=tc-details]");
  check((await found()) === "0 of 1", "with it they are");
  await page.check("#tc input[name=tc-case]");
  check((await found()) === "0 of 0", "match case");
  await page.fill("#tc input[name=tc-find]", "scada");
  await page.click("#tc button[name=tc-next]");
  check((await found()) === "1 of 3", "next goes to the first");
  await page.click("#tc button[name=tc-next]");
  check((await found()) === "2 of 3" && (await page.locator("#tc-rows tr.tc-at td:nth-child(2)").innerText()) === "Read", "then to the second");
  await page.click("#tc button[name=tc-prev]");
  check((await found()) === "1 of 3", "and back");
  await shot(page, "trace-file");

  // ---- a file that is none, imported sets, then stop
  const wrong = path.join(dir, "wrong.jsonl");
  fs.writeFileSync(wrong, "{\"kind\":\"request\"}\nnot json\n");
  await page.setInputFiles("#tc input[name=tc-file]", wrong);
  await waitFor(async () => (await page.innerText("#tc")).includes("not a trace file: line 2"), "the refusal", 10000);
  check((await rows()) === 5, "what was shown stays");
  const other = path.join(dir, "sets.json");
  fs.writeFileSync(other, JSON.stringify([{ name: "only sessions", hide: ["Read", "Publish", "Browse"] }]));
  await page.setInputFiles("#tc input[name=tc-sets-file]", other);
  await page.waitForSelector("#tc select[name=tc-set] option[value='only sessions']", { state: "attached" });
  await page.selectOption("#tc select[name=tc-set]", "only sessions");
  check((await rows()) === 2, "an imported set filters");
  await page.reload();
  await page.click("#ev-tab-trace");
  await page.waitForSelector("#tc select[name=tc-set] option[value='without reads']", { state: "attached" });
  check(true, "the sets are kept in the browser");
  await page.click("#tc button[name=tc-stop]");
  await waitFor(async () => (await page.innerText("#tc-status")) === "No trace is running.", "the stop", 10000);
  check((await api("/api/v1/diagnostics/north/opcua/trace")).running === false, "the engine says so too");
  const audit = fs.readFileSync(path.join(dir, "audit.jsonl"), "utf8");
  check(audit.includes("diagnostics.trace.start") && audit.includes("diagnostics.trace.stop"), "start and stop are in the audit log");
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
