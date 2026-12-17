// Exploratory browser run against a LARGE, fully loaded node: not a pass/fail regression test but a measurement of how the
// web UI behaves when the project is big (many devices, many tags), with a live MQTT broker and every north server on.
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/explore_large.js <opencap-engine> <devices> <tags-per-device> [out-dir]
// It starts the engine on a simulator project, logs in, and for each page records how long it took to show and whether the
// browser logged an error or a Content-Security-Policy violation; screenshots go to <out-dir>. Needs mosquitto on the PATH.
"use strict";
process.argv.splice(3, 0, "unused");               // live_world.js reads <engine> <simulator> [shots]
const w = require("./live_world.js");
const { fs, os, path, check, waitFor, http, ADMIN, problems } = w;
const { spawn } = require("child_process");

const engine = path.resolve(process.argv[2]);
const devices = parseInt(process.argv[4], 10) || 100;
const perDev = parseInt(process.argv[5], 10) || 100;
const out = process.argv[6] ? path.resolve(process.argv[6]) : fs.mkdtempSync(path.join(os.tmpdir(), "opencap-explore-"));
fs.mkdirSync(out, { recursive: true });

function project() {
  const devs = [];
  for (let i = 0; i < devices; i++) {
    const tags = [];
    for (let t = 0; t < perDev; t++) {
      tags.push({ name: `T${t}`, address: t % 2 ? "RAMP(30000, 0, 100)" : "SINE(60000, 20, 95)", dtype: "float32" });
    }
    const id = `D${String(i).padStart(4, "0")}`;
    devs.push({ id: `Plant/${id}`, channel: "Plant", name: id, driver: "simulator", host: "sim", port: 0, scan_ms: 1000, min_scan_ms: 1000,
      publish: { sub_device_id: id, mode: "interval", interval_ms: 2000 }, tags });
  }
  const alarms = [{ id: "hi0", tag: "Plant/D0000/T0", type: "limit", limits: { hi: { value: 60, message: "T0 high" } } }];
  const derived = [{ id: "avg0", path: "Derived/Calc/Avg0", dtype: "float64", kind: "window", inputs: { a: "Plant/D0000/T0" },
    aggregate: "avg", window_ms: 30000, trigger: { kind: "interval", every_ms: 1000 } }];
  return { version: 2, revision: 1, name: "explore", title: "Explore", channels: [{ name: "Plant", devices: devs }], alarms, derived };
}

const freeBroker = async (dir) => {
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "m.conf"), `listener ${port} 127.0.0.1\nallow_anonymous true\npersistence false\n`);
  const p = spawn("mosquitto", ["-c", path.join(dir, "m.conf")], { stdio: "ignore" });
  return { port, p };
};

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-explore-run-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  const t0 = Date.now();
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const gen = Date.now() - t0;
  const port = await w.freePort(), ua = await w.freePort(), mb = await w.freePort(), i104 = await w.freePort(), dn = await w.freePort();
  const broker = await freeBroker(dir);
  const map = (n, f) => Array.from({ length: n }, (_, i) => f(i)).join("\n");
  const tagp = (i) => `Plant.D0000.T${i}`;
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: explore\nmqtt: {host: 127.0.0.1, port: ${broker.port}, client_id: explore}\nsaf: {path: ${dir}/saf.sqlite}\n` +
    `api:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n` +
    `opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:${ua}/opencap\n  anonymous: true\n  pki_dir: ${dir}/pki\n` +
    `modbus_server:\n  enabled: true\n  port: ${mb}\n  map:\n${map(Math.min(perDev, 50), (i) => `    - {tag: "${tagp(i)}", table: holding, address: ${i * 2}, type: float32}`)}\n` +
    `iec104_server:\n  enabled: true\n  port: ${i104}\n  map:\n${map(Math.min(perDev, 50), (i) => `    - {tag: "${tagp(i)}", ioa: ${1000 + i}, type: M_ME_NC_1}`)}\n` +
    `dnp3_server:\n  enabled: true\n  port: ${dn}\n  map:\n${map(Math.min(perDev, 50), (i) => `    - {tag: "${tagp(i)}", type: analog_input, index: ${i}}`)}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: Object.assign({}, process.env, { UI_ADMIN: ADMIN }) }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const tStart = Date.now();
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine", 180000);
  const readyS = (Date.now() - tStart) / 1000;
  const rows = [];
  const browser = await w.launch();
  try {
    const ctx = await w.newContext(browser, false);
    const page = await ctx.newPage();
    w.watch(page, "explore");
    await w.login(page, base);
    const visit = async (name, hash, selector, extra) => {
      const t = Date.now();
      await page.goto(base + "/ui/#" + hash);
      let ok = true;
      try { await page.waitForSelector(selector, { timeout: 60000 }); if (extra) await extra(); } catch (e) { ok = false; }
      const ms = Date.now() - t;
      const dom = await page.evaluate(() => document.querySelectorAll("*").length);
      await page.screenshot({ path: path.join(out, `${name}.png`) });
      rows.push({ page: name, ms, dom_nodes: dom, ok });
      check(ok, `${name} shows (${ms} ms, ${dom} DOM nodes)`);
    };
    await visit("dashboard", "/dashboard", "#view-dashboard");
    await visit("tree", "/tree", "#tree-list li");
    // open the first device and read its tag table (a device of `perDev` tags)
    await page.click("#tree-list li >> nth=1").catch(() => {});
    await page.waitForTimeout(1500);
    await page.screenshot({ path: path.join(out, "tree-device.png") });
    await visit("quick-client", "/quick", "#view-quick");
    await visit("alarms", "/alarms", "#view-alarms");
    await visit("alarm-definitions", "/alarms/definitions", "#view-alarms");
    await visit("logger", "/logger", "#view-logger");
    await visit("streams", "/streams", "#view-streams");
    await visit("opcua", "/opcua", "#view-opcua");
    await visit("opcua-clients", "/opcua/clients", "#view-opcua");
    await visit("check", "/check", "#view-check");
    await visit("audit", "/audit", "#view-audit");
    await visit("import", "/import", "#view-import");
    // the API the UI lives on, timed
    const timed = async (p) => { const t = Date.now(); const r = await http(port, "GET", p, ADMIN); return { path: p, ms: Date.now() - t, status: r.status }; };
    const api = [];
    for (const p of ["/api/v1/devices", "/api/v1/project", "/api/v1/devices/Plant%2FD0000/values", "/api/v1/alarms", "/api/v1/opcua-server/status", "/api/v1/logger/status", "/metrics", "/health"]) api.push(await timed(p));
    const pid = require("child_process").execSync(`pgrep -f "opencap-engine.* run --config ${dir}/cfg" | head -1`).toString().trim();
    const rss = pid ? fs.readFileSync(`/proc/${pid}/status`, "utf8").match(/VmRSS:\s+(\d+)/) : null;
    console.log(JSON.stringify({ devices, tags: devices * perDev, project_gen_ms: gen, ready_s: readyS, pages: rows, api, engine_rss_mb: rss ? Math.round(rss[1] / 1024) : null }, null, 1));
  } finally {
    await browser.close();
    broker.p.kill();
  }
  if (problems.length) { console.log("PROBLEMS:\n" + problems.join("\n")); process.exitCode = 1; }
  w.stopWorld && w.stopWorld();
  process.exit(process.exitCode || 0);
}
main().catch((e) => { console.error(e); process.exit(1); });
