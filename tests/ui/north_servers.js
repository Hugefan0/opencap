// Browser test of the North servers page (docs/northbound/, D-610), against a real engine with a simulator device only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/north_servers.js <opencap-engine binary> [screenshot-dir]
// The Modbus TCP server, the IEC 60870-5-104 server and the DNP3 outstation are on, each with a small map. The page shows the
// first two listening on their ports, with the points they serve and the one map entry that does not resolve, and the third
// failing to start because its port is taken (the error in red). A raw client on each (a Modbus read and a write, an IEC 104
// STARTDT, an interrogation and a command, a DNP3 link frame, a read and a write of the time) moves the connection counts and the
// counters of the cards; the writes and commands are counted on their own. Then the port is freed, the node starts the outstation
// again and its error is gone. A viewer reads the page too; the pseudo language checks that every visible string comes from the
// table. Fails on any assertion, console error or Content-Security-Policy violation.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no Logix simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, net, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const tags = [
    { name: "LEVEL", address: "CONST(12.5)", dtype: "float32", description: "Tank level" },
    { name: "RUN", address: "SQUARE(1500, 0, 1)", dtype: "bool" },
    { name: "COUNT", address: "COUNTER", dtype: "int32" },
  ];
  return {
    version: 2, revision: 1, name: "north-ui", title: "North servers UI",
    channels: [{ name: "Sim", devices: [{ id: "Sim/S1", channel: "Sim", name: "S1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_S1" }, tags }] }],
  };
}

// ---- raw clients
function tcp(port) {
  return new Promise((resolve, reject) => {
    const s = net.connect(port, "127.0.0.1");
    s.chunks = [];
    s.on("data", (d) => s.chunks.push(d));
    s.once("connect", () => resolve(s));
    s.once("error", reject);
  });
}
// an IEC 104 master that acknowledges every I frame it receives with an S frame, as a master must (else the server's t1 ends it)
function acking(s) {
  let buf = Buffer.alloc(0), received = 0;
  s.received = () => received;
  s.on("data", (d) => {
    buf = Buffer.concat([buf, d]);
    while (buf.length >= 2 && buf.length >= 2 + buf[1]) {
      const frame = buf.subarray(0, 2 + buf[1]);
      buf = buf.subarray(2 + buf[1]);
      if ((frame[2] & 1) === 0) { received += 1; s.write(Buffer.from([0x68, 4, 1, 0, (received << 1) & 0xFF, (received << 1) >> 8])); }
    }
  });
  return s;
}
// what has arrived since the last call, once it has been quiet for a moment
async function heard(s, ms = 400) {
  await new Promise((r) => setTimeout(r, ms));
  const out = Buffer.concat(s.chunks);
  s.chunks.length = 0;
  return out;
}
// Modbus TCP: unit 1, the PDU as given
function modbus(tid, pdu) {
  const f = Buffer.alloc(7 + pdu.length);
  f.writeUInt16BE(tid, 0); f.writeUInt16BE(0, 2); f.writeUInt16BE(pdu.length + 1, 4); f[6] = 1;
  Buffer.from(pdu).copy(f, 7);
  return f;
}
// IEC 104: an I frame with the ASDU as hex
function iFrame(ns, nr, asduHex) {
  const a = Buffer.from(asduHex.replace(/\s+/g, ""), "hex");
  const f = Buffer.alloc(6 + a.length);
  f[0] = 0x68; f[1] = 4 + a.length; f.writeUInt16LE(ns << 1, 2); f.writeUInt16LE(nr << 1, 4);
  a.copy(f, 6);
  return f;
}
// DNP3: CRC-16 of IEEE 1815 (polynomial 0x3D65, reflected 0xA6BC, complemented), low byte first
function crc(buf) {
  let c = 0;
  for (const b of buf) {
    c ^= b;
    for (let i = 0; i < 8; i++) c = c & 1 ? (c >>> 1) ^ 0xA6BC : c >>> 1;
  }
  c = ~c & 0xFFFF;
  return Buffer.from([c & 0xFF, c >> 8]);
}
// a link frame from master 1 to outstation 10: control, then the user data in blocks of 16 octets with their CRCs
function dnp3(control, user) {
  const head = Buffer.from([0x05, 0x64, 5 + user.length, control, 10, 0, 1, 0]);
  const parts = [head, crc(head)];
  for (let i = 0; i < user.length; i += 16) { const blk = Buffer.from(user.subarray(i, i + 16)); parts.push(blk, crc(blk)); }
  return Buffer.concat(parts);
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-north-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  const mbPort = await w.freePort(), iecPort = await w.freePort(), dnpPort = await w.freePort();
  // the outstation's port is taken until the test lets go of it
  const taken = net.createServer();
  await new Promise((r) => taken.listen(dnpPort, "127.0.0.1", r));
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-north\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-north}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n    - {name: vera, role: viewer, token_env: UI_VIEWER}\n` +
    `modbus_server:\n  enabled: true\n  bind: 127.0.0.1\n  port: ${mbPort}\n  map:\n    - {tag: Sim.S1.LEVEL, table: holding, address: 0, type: float32}\n    - {tag: Sim.S1.RUN, table: coils, address: 0, type: bool}\n    - {tag: Sim.S1.GONE, table: holding, address: 10, type: uint16}\n` +
    `iec104_server:\n  enabled: true\n  bind: 127.0.0.1\n  port: ${iecPort}\n  time_zone: UTC\n  map:\n    - {tag: Sim.S1.LEVEL, ioa: 1, type: M_ME_NC_1}\n    - {tag: Sim.S1.RUN, ioa: 2, type: M_SP_NA_1}\n` +
    `dnp3_server:\n  enabled: true\n  bind: 127.0.0.1\n  port: ${dnpPort}\n  outstation_address: 10\n  master_addresses: [1]\n  map:\n    - {tag: Sim.S1.LEVEL, type: analog_input, index: 0}\n    - {tag: Sim.S1.RUN, type: binary_input, index: 0}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: Object.assign({}, process.env, { UI_ADMIN: ADMIN, UI_VIEWER: VIEWER }) }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (p) => (await http(port, "GET", p, ADMIN)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  await waitFor(async () => (await api("/api/v1/modbus-server/status")).running === true, "the Modbus server", 30000);
  await waitFor(async () => (await api("/api/v1/iec104-server/status")).running === true, "the IEC 104 server", 30000);
  await waitFor(async () => typeof (await api("/api/v1/dnp3-server/status")).last_error === "string", "the outstation's error", 30000);

  const browser = await w.launch();
  const clients = [];
  try {
    const ctx = await w.newContext(browser, false);
    const page = await ctx.newPage();
    watch(page, "en");
    w.setShooting(true);
    await w.login(page, base);

    // ---- the page is in the navigation, and shows the three servers
    check((await page.locator('nav.nav a[href="#/north"]').count()) === 1, "the top navigation has North servers");
    await page.click('nav.nav a[href="#/north"]');
    await page.waitForSelector("#north-modbus .n-facts");
    check((await page.locator('nav.nav a[href="#/north"]').getAttribute("aria-current")) === "page", "and marks it as the current page");
    const card = (id) => page.locator(`#north-${id}`);
    const fact = async (id, key) => (await card(id).locator(`.n-facts tr[data-id=${key}] .n-value`).innerText()).trim();
    const count = async (id, key) => (await card(id).locator(`.al-count[data-id=${key}] .n-count`).innerText()).trim();
    const state = async (id) => (await card(id).locator(".n-state").first().innerText()).trim();

    check((await page.innerText("#north-note")).includes("read-only"), "the page says the servers are read-only");
    check((await page.innerText("#north-note")).includes("node.yaml"), "and that their settings are in node.yaml");
    await waitFor(async () => (await state("modbus")) === "Listening", "the Modbus card to say it listens", 15000);
    check((await state("iec104")) === "Listening", "the IEC 104 card says it listens");
    check((await fact("modbus", "listen")) === `127.0.0.1:${mbPort}`, "the Modbus card has its address and port");
    check((await fact("iec104", "listen")) === `127.0.0.1:${iecPort}`, "the IEC 104 card has its address and port");
    check((await fact("modbus", "points")) === "2 mapped, 1 not resolved", "Modbus: two points mapped, one not resolved");
    check((await fact("iec104", "points")) === "2 mapped, 0 not resolved", "IEC 104: two points mapped");
    check((await fact("iec104", "common_address")) === "1", "the IEC 104 card has the common address");
    check((await fact("dnp3", "outstation")) === "10" && (await fact("dnp3", "masters")) === "1", "the DNP3 card has the outstation and master addresses");
    check((await card("modbus").locator(".n-unresolved tbody tr").count()) === 1, "the map entry that did not resolve is listed");
    const unresolved = await card("modbus").locator(".n-unresolved tbody tr").innerText();
    check(unresolved.includes("Sim.S1.GONE") && unresolved.includes("device Sim.S1 has no tag GONE"), "with its tag and the reason: " + unresolved.replace(/\s+/g, " "));
    check((await card("iec104").locator(".n-unresolved").isVisible()) === false, "a map that resolves lists nothing");
    check((await card("modbus").locator("a.n-docs").getAttribute("href")).endsWith("/northbound/modbus-server/"), "each card links to its documentation page");
    check((await card("dnp3").locator("a.n-docs").getAttribute("href")).endsWith("/northbound/dnp3-outstation/"), "also the DNP3 one");
    check((await card("modbus").locator(".n-no-connections").isVisible()), "no client yet");
    check((await fact("modbus", "connections")) === "0 of 16", "with the limit of connections");
    check((await card("opcua").locator(".n-state").innerText()).trim() === "Off", "the OPC UA server is shown as a line, off");

    // ---- the outstation's port is taken: it fails, in red, and says why
    check((await state("dnp3")) === "Failed to start", "the DNP3 card says it failed to start");
    check(await card("dnp3").locator(".n-failed").isVisible(), "with an error box");
    const why = await card("dnp3").locator(".n-error").innerText();
    check(why.includes(`127.0.0.1:${dnpPort}`) && why.toLowerCase().includes("in use"), "that names the port and why: " + why);
    const red = await card("dnp3").locator(".n-failed").evaluate((el) => { const m = getComputedStyle(el).color.match(/\d+/g).map(Number); return m[0] > m[1] + 40 && m[0] > m[2] + 40; });
    check(red, "the error is red");
    check((await fact("dnp3", "listen")).startsWith("not listening"), "the DNP3 card does not claim an address");
    check((await card("modbus").locator(".n-failed").isVisible()) === false, "the servers that run show no error");
    const summary = (await api("/api/v1/north-servers")).items;
    check(summary.map((i) => i.name).join() === "opcua,modbus,iec104,dnp3" && summary[3].running === false, "the summary route agrees");
    await page.setViewportSize({ width: 1360, height: 1300 });
    await shot(page, "north-failed");
    await page.setViewportSize({ width: 1360, height: 900 });

    // ---- clients: a Modbus read, a Modbus write, ...
    const mb = await tcp(mbPort); clients.push(mb);
    mb.write(modbus(1, [3, 0, 0, 0, 2]));
    const read = await heard(mb);
    check(read.length === 13 && read[7] === 3 && read.readUInt16BE(9) === 0x4148, "the Modbus server answers the read with 12.5");
    await waitFor(async () => (await count("modbus", "answered")) === "1", "the Modbus answer to be counted", 10000);
    check((await fact("modbus", "connections")) === "1 of 16", "the Modbus card shows the connection");
    mb.write(modbus(2, [6, 0, 0, 0, 9]));
    const refused = await heard(mb);
    check(refused[7] === 0x86 && refused[8] === 1, "a write is exception 01");
    await waitFor(async () => (await count("modbus", "refused_commands")) === "1", "the refused write to be counted", 10000);
    check((await count("modbus", "refused")) === "1" && (await count("modbus", "answered")) === "1", "answered 1, refused 1");
    check((await count("modbus", "exceptions")) === "1", "one exception");
    check((await card("modbus").locator(".n-extras").innerText()).includes("Exception 01: illegal function"), "and the exception code is named");
    const row = card("modbus").locator(".n-connections tbody tr");
    check((await row.count()) === 1, "the connection is listed");
    check((await row.locator('td[data-id=peer]').innerText()).startsWith("127.0.0.1:"), "with the client's address");
    check((await row.locator('td[data-id=requests]').innerText()).trim() === "2" && (await row.locator('td[data-id=commands]').innerText()).trim() === "1", "its requests and refused commands");
    check(Number(await row.locator('td[data-id=bytes_in]').innerText()) === 24 && Number(await row.locator('td[data-id=bytes_out]').innerText()) === 22, "its bytes");

    // ---- ... an IEC 104 master that starts data transfer, interrogates and sends a command
    const iec = acking(await tcp(iecPort)); clients.push(iec);
    iec.write(Buffer.from([0x68, 4, 0x07, 0, 0, 0]));
    check((await heard(iec)).subarray(0, 6).equals(Buffer.from([0x68, 4, 0x0B, 0, 0, 0])), "STARTDT is confirmed");
    await waitFor(async () => (await count("iec104", "started")) === "1", "data transfer to show", 10000);
    check((await card("iec104").locator('.n-connections td[data-id=transfer]').innerText()).trim() === "on", "the connection row says data transfer is on");
    iec.write(iFrame(0, iec.received(), "64 01 06 00 01 00 00 00 00 14"));
    check((await heard(iec)).length > 20, "the interrogation is answered");
    await waitFor(async () => (await count("iec104", "interrogations")) === "1", "the interrogation to be counted", 10000);
    iec.write(iFrame(1, iec.received(), "2D 01 06 00 01 00 88 13 00 01"));
    await heard(iec);
    await waitFor(async () => (await count("iec104", "refused_commands")) === "1", "the refused command to be counted", 10000);
    check((await count("iec104", "answered")) === "1" && (await count("iec104", "refused")) === "1", "answered 1, refused 1");
    check((await fact("iec104", "connections")).startsWith("1 of"), "the IEC 104 card shows the master");
    await shot(page, "north-traffic");

    // ---- the page for a viewer, and the pseudo language
    const vctx = await w.newContext(browser, false);
    const v = await vctx.newPage();
    watch(v, "viewer");
    await v.goto(base + "/ui/");
    await v.waitForSelector("#view-login");
    await v.fill("#view-login input[name=token]", VIEWER);
    await v.click("#view-login button[type=submit]");
    await waitFor(async () => !v.url().includes("login"), "the viewer's login", 15000);
    await v.goto(base + "/ui/#/north");
    await v.waitForSelector("#north-iec104 .n-facts");
    check((await v.locator("#north-iec104 .n-state").first().innerText()).trim() === "Listening", "a viewer sees the cards");
    await vctx.close();

    const pctx = await w.newContext(browser, true);
    const pp = await pctx.newPage();
    watch(pp, "pseudo");
    const data = await w.collectData(pp);
    const translated = w.translator(pp, data, true);
    await w.login(pp, base);
    await pp.goto(base + "/ui/#/north");
    await pp.waitForSelector("#north-modbus .n-connections tbody tr");
    await pp.waitForSelector("#north-iec104 .n-connections tbody tr");
    await translated("#view-north", "failed outstation, two servers with a client each");
    await pctx.close();

    // ---- the port is freed: the node starts the outstation again, and the error is gone
    await new Promise((r) => taken.close(r));
    await waitFor(async () => (await state("dnp3")) === "Listening", "the DNP3 card to say it listens", 60000);
    check((await card("dnp3").locator(".n-failed").isVisible()) === false, "the error is gone");
    check((await fact("dnp3", "listen")) === `127.0.0.1:${dnpPort}`, "the outstation has its address");
    check((await fact("dnp3", "points")) === "2 mapped, 0 not resolved", "and its two points");

    // ---- a DNP3 master: a link frame, a read of class 0 and a write of the time that is refused
    const d = await tcp(dnpPort); clients.push(d);
    d.write(dnp3(0xC9, Buffer.alloc(0)));
    const link = await heard(d);
    check(link.length === 10 && link[0] === 0x05 && link[1] === 0x64 && (link[3] & 0x0F) === 0x0B, "the link frame is answered with LINK_STATUS");
    await waitFor(async () => (await count("dnp3", "answered")) === "1", "the link frame to be counted", 10000);
    d.write(dnp3(0xC4, Buffer.from([0xC0, 0xC0, 0x01, 0x3C, 0x01, 0x06])));
    check((await heard(d)).length > 10, "the class 0 poll is answered");
    d.write(dnp3(0xC4, Buffer.from([0xC0, 0xC1, 0x02, 0x32, 0x01, 0x07, 0x01, 0x00, 0x68, 0xE5, 0xCF, 0x8B, 0x01])));
    check((await heard(d)).length > 10, "the write of the time is answered, with a refusal");
    await waitFor(async () => (await count("dnp3", "refused_commands")) === "1", "the refused write to be counted", 10000);
    check((await count("dnp3", "answered")) === "2" && (await count("dnp3", "refused")) === "1", "answered 2, refused 1");
    check((await card("dnp3").locator(".n-extras").innerText()).includes("function 2 WRITE"), "the refusal is counted by function");
    const drow = card("dnp3").locator(".n-connections tbody tr");
    check((await drow.locator("td[data-id=master]").innerText()).trim() === "1", "the DNP3 connection row has the master's address");
    check((await fact("dnp3", "connections")).startsWith("1 of"), "and the card the connection");
    // all three cards in one picture: a tall window
    await page.setViewportSize({ width: 1360, height: 1750 });
    await shot(page, "north-all");
    await page.setViewportSize({ width: 1360, height: 900 });

    // ---- the clients leave: the connections are gone, the counters stay
    for (const c of clients.splice(0)) c.destroy();
    await waitFor(async () => (await card("modbus").locator(".n-no-connections").isVisible()) && (await card("iec104").locator(".n-no-connections").isVisible()) && (await card("dnp3").locator(".n-no-connections").isVisible()), "the connection lists to empty", 15000);
    check((await fact("modbus", "connections")) === "0 of 16" && (await count("modbus", "answered")) === "1", "the Modbus counters stay");
    check((await count("iec104", "started")) === "0", "no master has data transfer on");

    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    for (const c of clients) c.destroy();
    taken.close();
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
