// Browser test of the Streams page (RFC 0006), against a real engine with a simulator device and a broker that is not there:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/streams.js <opentag-engine binary> [screenshot-dir]
// The stream's status (running, counters, queued for the broker), pause and resume, a test message, the delivery fields of the
// editor including the dead-letter limit, a viewer who sees and cannot touch, and the pseudo language. Fails on any assertion,
// console error or Content-Security-Policy violation. No PLC, no broker, no real data.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  return {
    version: 2, revision: 1, name: "streams-ui", title: "Streams UI",
    channels: [{ name: "Plant A", devices: [{ id: "Plant A/PLC1", channel: "Plant A", name: "PLC1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_PLC1" },
      tags: [{ name: "LEVEL", address: "SINE(20000, 40, 60)", dtype: "float32" }] }] }],
    streams: [{ id: "to-hist", select: { include: ["Plant A/**"] }, trigger: { kind: "interval", every_ms: 300 },
      shape: { kind: "template", content_type: "json", template: "{\"v\":{{value | json}}}" },
      sink: { type: "mqtt", connection: "hist", topic: "plant/data", qos: 1 }, delivery: { retry: { initial_ms: 100, max_ms: 500 } } }],
  };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-streams-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-streams\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-streams}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n` +
    `streams:\n  outbox_dir: '${dir}/streams-outbox'\nconnections:\n  hist: {type: mqtt, host: 127.0.0.1, port: 1}\n  erp: {type: http, base_url: "http://127.0.0.1:1/api/", timeout_ms: 500}\n  exports: {type: file, directory: '${dir}/exports'}\n  reports: {type: postgres, host: 127.0.0.1, port: 1, database: plant, user_env: UI_PG_USER, tls: false}\n  events: {type: kafka, brokers: ['127.0.0.1:1'], timeout_ms: 500}\n  bus: {type: nats, servers: ['nats://127.0.0.1:1'], timeout_ms: 500}\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, who, body) => (await http(port, method, p, who || ADMIN, body)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  const stat2 = async (id) => ((await api("GET", "/api/v1/streams/_status")).streams || []).find((s) => s.id === id) || {};
  const stat = async () => ((await api("GET", "/api/v1/streams/_status")).streams || []).find((s) => s.id === "to-hist") || {};
  await waitFor(async () => (await stat()).queued >= 2, "messages queued for the broker", 30000);

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      // what the engine says, not the page: stream and connection ids, topics, the numbers
      for (const s of ["to-hist", "hist", "plant/data", "mqtt", "template", "interval", "to-db", "reports", "js-shape", "plant/js", "by-field"]) data.add(s);
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);
      await page.goto(base + "/ui/#/streams");
      await page.waitForSelector("#streams-table tr[data-id=to-hist]");
      const row = page.locator("#streams-table tr[data-id=to-hist]");
      // The editor of a stream, or of a new one for "". All of them are the same element, so the form of the last one is there for a moment.
      const edit = async (id) => {
        const read = page.waitForResponse((r) => r.url().endsWith("/api/v1/streams") && r.request().method() === "GET");
        await page.goto(base + "/ui/#/" + (id ? "stream/" + id : "streamnew"));
        await (await read).finished();
        const form = page.locator("#stream-form"), shown = async () => (await form.isVisible()) && (await form.locator("input[name=id]").inputValue()) === id;
        await waitFor(shown, `the editor of ${id || "a new stream"}`, 15000);
      };

      // ---- the status: running, with what it made and queued for the broker
      await waitFor(async () => (await row.innerText()).includes("queued for the broker"), "the counters", 15000);
      const text = await row.innerText();
      check(text.includes("Running"), "the stream is running");
      check(/\d+ queued for the broker/.test(text), "the page says how many messages are queued for the broker");
      // ---- the built-in output is listed with its numbers; what it has is an offer to copy it
      const builtin = page.locator("#streams-builtin-table tr[data-id=_default]");
      await waitFor(async () => (await builtin.count()) === 1, "the built-in MQTT output", 15000);
      const bt = await builtin.innerText();
      check(bt.includes("SubDevice JSON") && /\d+ messages published, \d+ queued for the broker/.test(bt), "the built-in output shows its preset and counters: " + bt);
      check((await builtin.locator("button, a").count()) === 1 && (await builtin.locator("button.builtin-copy").isVisible()), "a built-in output can be copied and nothing else");
      check((await page.locator("#streams-builtin-table tr[data-id=_sparkplug]").count()) === 0, "Sparkplug is not listed while it is off");
      await translated("#view-streams", "the streams list");
      await shot(page, "streams-running");

      if (!pseudo) {
        // ---- the list cannot be read for a while
        const lists = (url) => url.pathname === "/api/v1/streams";
        await page.route(lists, (route) => route.fulfill({ status: 502, contentType: "application/json", body: JSON.stringify({ detail: "the engine is away" }) }));
        await waitFor(async () => (await page.innerText("#streams-error")) === "the engine is away", "the error", 15000);
        await page.unroute(lists);
        await waitFor(async () => !(await page.isVisible("#streams-error")), "the error to go", 15000);
        check(true, "an error of reading the list goes when it can be read again");

        // ---- pause: the state says so, the button turns into resume, nothing more is queued
        await row.locator("button.stream-pause").click();
        await waitFor(async () => (await row.innerText()).includes("Paused"), "the paused state", 15000);
        await waitFor(async () => (await row.locator("button.stream-pause").innerText()) === "Resume", "the pause button to turn into resume", 15000);
        check(true, "pause turns into resume");
        const queued = (await stat()).queued;
        await new Promise((r) => setTimeout(r, 1200));
        check((await stat()).queued === queued, "a paused stream queues nothing");
        check((await stat()).paused_dropped > 0, "what it makes while paused is counted");
        await waitFor(async () => (await row.innerText()).includes("dropped"), "the dropped count on the page", 15000);
        await shot(page, "streams-paused");

        // ---- a test message goes through while paused
        const waiting = async () => (await api("GET", "/api/v1/north/streams-hist/outbox")).messages;
        const before = await waiting();
        await row.locator("button.stream-test").click();
        await waitFor(async () => (await waiting()) === before + 1, "the test message to be queued", 15000);
        check(true, "a test message is queued even while paused");

        // ---- resume
        await row.locator("button.stream-pause").click();
        await waitFor(async () => (await row.innerText()).includes("Running"), "the resumed state", 15000);
        await waitFor(async () => (await waiting()) > before + 1, "messages again", 15000);
        const audit = fs.readFileSync(path.join(dir, "audit.jsonl"), "utf8");
        check(audit.includes("stream.pause") && audit.includes("stream.resume") && audit.includes("stream.test_publish"), "pause, resume and the test message are in the audit log");
      }

      // ---- the editor has the dead-letter limit, and saves it
      await edit("to-hist");
      await page.waitForSelector("input[name=dead_max]");
      check((await page.inputValue("input[name=dead_max]")) === (pseudo ? "25" : "1000"), pseudo ? "the dead-letter limit shows what was saved" : "the dead-letter limit shows its default");
      await translated("#view-stream", "the editor");
      // a new stream opens on the Fields tab: every text of its table is in the page's language (unit names are not words)
      await edit("");
      await page.waitForSelector("#tab-fields[aria-selected=true]");
      if (pseudo) for (const u of await page.locator("#fields-table .f-from option").allInnerTexts()) data.add(u);
      await translated("#view-stream", "the Fields tab");
      check((await page.locator("#stream-preview .preview-msg").count()) === 0, "a new stream does not show the preview of the last one");
      await edit("to-hist");
      await page.waitForSelector("textarea[name=template]:visible");
      if (!pseudo) {
        await page.fill("input[name=dead_max]", "100001");
        await page.click("#stream-save");
        await page.waitForSelector(".field-error:visible");
        check((await page.locator("input[name=dead_max]").locator("xpath=..").innerText()).includes("At most"), "a limit out of range is refused with a message");
        await page.fill("input[name=dead_max]", "25");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/to-hist")).delivery || {}).dead_max === 25, "the saved limit", 15000);
        await page.waitForSelector("#streams-table");
        check(true, "the limit is saved in the project");
        await page.locator("#pending button").waitFor({ timeout: 10000 });
        check((await page.locator("#pending button").innerText()) === "Reload now", "after a save the page offers the reload that starts the stream");
      }
      if (!pseudo) {
        // ---- a new stream that sends the result of a jq program to a web service: the editor offers the sink's own fields
        await edit("");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "jq-to-erp");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.click("#tab-jq");
        check(!(await page.locator("#tab-jq").isDisabled()), "the jq tab can be picked");
        await page.fill("textarea[name=program]", "{tag: .samples[0].tag, n: (.samples | length)}");
        await page.selectOption("select[name=stype]", "http");
        check(await page.locator("select[name=method]").isVisible() && !(await page.locator("select[name=qos]").count()), "an http sink shows the method, not QoS");
        check((await page.locator("select[name=connection] option").allInnerTexts()).join(",").includes("erp") && !(await page.locator("select[name=connection] option").allInnerTexts()).join(",").includes("hist"), "only the connections of that type are offered");
        await page.selectOption("select[name=connection]", "erp");
        await page.fill("input[name=topic]", "v1/{{device | slug}}/in");
        await page.fill("textarea[name=headers]", "X-Site: plant-a");
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg pre").count()) > 0, "the preview of the jq program", 15000);
        const shown = await page.locator("#stream-preview .preview-msg").first().innerText();
        check(shown.includes("v1/plc1/in") && shown.includes('"tag":"LEVEL"'), "the preview shows the path and what the program made: " + shown);
        await shot(page, "streams-new-http-jq");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/jq-to-erp")).sink || {}).type === "http", "the saved stream", 15000);
        const saved = await api("GET", "/api/v1/streams/jq-to-erp");
        await page.waitForSelector("#streams-table");
        check(saved.shape.kind === "jq" && saved.sink.path === "v1/{{device | slug}}/in" && saved.sink.headers["X-Site"] === "plant-a" && saved.sink.method === "POST", "the stream is saved with a jq shape and an http sink");
        // a program that does not compile says where
        await edit("jq-to-erp");
        await page.waitForSelector("#tab-jq[aria-selected=true]");
        await page.fill("textarea[name=program]", "{a: 1}\n| .samples[");
        await waitFor(async () => (await page.locator("#stream-preview-errors").innerText()).includes("line 2"), "the compile error with its line", 15000);
        check(true, "a jq error in the preview names the line");
        // a file sink
        await page.fill("textarea[name=program]", ".samples[0].value");
        await page.selectOption("select[name=stype]", "file");
        check(await page.locator("select[name=rotate]").isVisible() && !(await page.locator("select[name=method]").count()), "a file sink shows its rotation");
        await page.selectOption("select[name=connection]", "exports");
        await page.fill("input[name=topic]", "{{device | slug}}/level.log");
        await page.selectOption("select[name=rotate]", "size");
        await page.fill("input[name=rotate_mb]", "5");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/jq-to-erp")).sink || {}).type === "file", "the stream saved with a file sink", 15000);
        const f = (await api("GET", "/api/v1/streams/jq-to-erp")).sink;
        check(f.rotate && f.rotate.by === "size" && f.rotate.max_bytes === 5 * 1048576 && f.path === "{{device | slug}}/level.log", "the file sink keeps its rotation");
        // a size under 1 MiB is kept as it is, not rounded to 0 or to a whole MiB
        await page.waitForSelector("#streams-table");
        await edit("jq-to-erp");
        await page.waitForSelector("input[name=rotate_mb]");
        await page.fill("input[name=rotate_mb]", "0.5");
        await page.click("#stream-save");
        await waitFor(async () => (((await api("GET", "/api/v1/streams/jq-to-erp")).sink || {}).rotate || {}).max_bytes === 524288, "the saved half-MiB size", 15000);
        await page.waitForSelector("#streams-table");
        await edit("jq-to-erp");
        await page.waitForSelector("input[name=rotate_mb]");
        check((await page.inputValue("input[name=rotate_mb]")) === "0.5", "the editor shows a size under 1 MiB as it is");

        // ---- a JavaScript shape: the Script tab can be picked, and a stream that has a script opens on it with its preview
        await edit("");
        await page.waitForSelector("select[name=stype]");
        check(!(await page.locator("#tab-script").isDisabled()), "the Script tab can be picked");
        const status = (await http(port, "GET", "/api/v1/project/status", ADMIN)).json;
        const body = { id: "js-shape", select: { include: ["Plant A/**"] },
          trigger: { kind: "interval", every_ms: 1000 },
          shape: { kind: "script", source: "export default function (frame, ctx) {\n  ctx.state.n = (ctx.state.n || 0) + 1;\n  return { payload: { tags: frame.samples.length, stream: ctx.stream.id }, key: 'k' + ctx.state.n };\n}\n" },
          sink: { type: "mqtt", connection: "hist", topic: "plant/js" }, delivery: { retry: { initial_ms: 100, max_ms: 500 } } };
        const resp = await fetch(`http://127.0.0.1:${port}/api/v1/streams`, { method: "POST",
          headers: { "Content-Type": "application/json", ...w.basic(ADMIN), "If-Match": String(status.revision) }, body: JSON.stringify(body) });
        check(resp.status === 201 || resp.status === 200, "a stream with a script shape is accepted: " + resp.status + " " + (await resp.text()));
        await edit("js-shape");
        await page.waitForSelector("#tab-script[aria-selected=true]");
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg pre").count()) > 0, "the preview of the script", 20000);
        const jsOut = await page.locator("#stream-preview .preview-msg").first().innerText();
        check(jsOut.includes('"tags":1') && jsOut.includes('"stream":"js-shape"') && jsOut.includes("plant/js"), "the preview shows what the script made: " + jsOut);
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await waitFor(async () => (await stat2("js-shape")).queued >= 1, "the script stream making messages in the engine", 20000);

        // ---- a database sink: a statement and the fields for its parameters, no topic or path
        await edit("");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-db");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.click("#tab-jq");
        await page.fill("textarea[name=program]", "{ts: .at, tag: .samples[0].tag, value: .samples[0].value}");
        await page.selectOption("select[name=stype]", "sql");
        await page.waitForSelector("textarea[name=statement]");
        await page.waitForSelector("input[name=topic]", { state: "hidden" });
        check(!(await page.locator("input[name=table]").count()), "a database sink shows the statement, not a topic");
        const offered = (await page.locator("select[name=connection] option").allInnerTexts()).join(",");
        check(offered.includes("reports") && !offered.includes("erp") && !offered.includes("hist"), "only the PostgreSQL connections are offered: " + offered);
        await page.selectOption("select[name=connection]", "reports");
        await page.fill("textarea[name=statement]", "INSERT INTO levels (key, ts, tag, value) VALUES ($1, $2::timestamptz, $3, $4::double precision) ON CONFLICT (key) DO NOTHING");
        await page.fill("textarea[name=params]", "_key\nts\ntag");
        await page.click("#stream-save");
        await waitFor(async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ").includes("4 parameter"), "the mismatch between the statement and its fields", 15000);
        check(true, "a statement with four parameters and three fields named is refused before it is sent");
        await page.fill("textarea[name=params]", "_key\nts\ntag\nvalue");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/to-db")).sink || {}).type === "sql", "the stream saved with a database sink", 15000);
        const q = (await api("GET", "/api/v1/streams/to-db")).sink;
        check(q.connection === "reports" && q.params.join() === "_key,ts,tag,value" && q.statement.startsWith("INSERT INTO levels"), "the database sink keeps its statement and fields");
        await page.waitForSelector("#streams-table");
        await edit("to-db");
        await page.waitForSelector("textarea[name=statement]");
        check((await page.inputValue("textarea[name=params]")).split("\n").length === 4, "the editor shows the fields again, one per line");
        await shot(page, "streams-edit-sql");

        // ---- the Fields tab: a new stream has the usual fields, and its preview needs no template
        await edit("");
        await page.waitForSelector("#tab-fields[aria-selected=true]");
        const line = (i) => page.locator("#fields-table tbody tr").nth(i);
        const names = async () => page.locator("#fields-table .f-name").evaluateAll((l) => l.map((x) => x.value).join());
        const visibleErrors = async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ");
        check((await names()) === "ts,tag,value,quality", "a new stream starts with a time, the tag, its value and its quality: " + (await names()));
        await page.fill("input[name=id]", "by-field");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.selectOption("select[name=connection]", "hist");
        await page.fill("input[name=topic]", "plant/fields");
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg pre").count()) > 0, "the preview of the fields", 15000);
        const fout = await page.locator("#stream-preview .preview-msg pre").first().innerText();
        check(fout.includes('"tag":"Plant A/PLC1/LEVEL"') && /"value":\d/.test(fout) && fout.includes('"quality":"good"'), "the preview shows the message the fields make: " + fout);
        await page.waitForSelector("#stream-preview-rows", { state: "hidden" });
        check(!(await page.locator("#stream-preview-statement").innerText()), "a stream to a broker has no database row");

        // ---- the same fields as the columns of a table: OpenTag writes the statement, and the preview shows the row
        await page.selectOption("select[name=stype]", "sql");
        await page.waitForSelector("input[name=table]");
        check((await page.inputValue("select[name=smode]")) === "table" && !(await page.locator("textarea[name=statement]").count()), "a database with fields asks for a table, not for SQL");
        await waitFor(async () => (await line(2).locator(".f-type").inputValue()) === "number", "the value of a table to have the type of its column", 15000);
        await page.selectOption("select[name=connection]", "reports");
        await page.click("#stream-save");
        await waitFor(async () => (await visibleErrors()).includes("name of the table"), "the missing table name", 15000);
        await page.fill("input[name=table]", "plant.readings");
        await page.fill("input[name=key_column]", "uid");
        await line(2).locator(".f-from").selectOption("degC");
        await waitFor(async () => (await line(2).locator(".f-to option").allInnerTexts()).slice(1).join() === "degC,degF,K", "the units of the same kind, and only those", 15000);
        await line(2).locator(".f-to").selectOption("degF");
        await line(2).locator(".f-round").fill("1");
        await page.click("#field-add");
        await waitFor(async () => (await names()) === "ts,tag,value,quality,", "a new line", 15000);
        await line(4).locator(".f-name").fill("site");
        await line(4).locator(".f-fixed").fill("Plant A");
        await line(4).locator(".f-up").click();
        await waitFor(async () => (await names()) === "ts,tag,value,site,quality", "the field to move up", 15000);
        await waitFor(async () => (await page.locator("#stream-preview-statement").innerText()).includes('INSERT INTO "plant"."readings" ("uid", "ts", "tag", "value", "site", "quality")'), "the statement of the table", 15000);
        check((await page.locator("#stream-preview-statement").innerText()).includes('ON CONFLICT ("uid") DO NOTHING'), "with a key column a row is written once");
        const cols = await page.locator("#stream-preview-rows th").allInnerTexts();
        const cells = await page.locator("#stream-preview-rows tbody tr").first().locator("td").allInnerTexts();
        check(cols.join() === "uid,ts,tag,value,site,quality" && cells[2] === "Plant A/PLC1/LEVEL" && /^\d+(\.\d)?$/.test(cells[3]) && cells[4] === "Plant A" && cells[5] === "good", "the preview shows the row under its columns: " + cols + " / " + cells);
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg").count()) === 0, "the row not to be shown a second time as a message", 15000);
        await shot(page, "streams-fields-table");
        // a name the engine refuses is said at its line, and so is a field without a name
        await line(3).locator(".f-name").fill("my site");
        await page.click("#stream-save");
        await waitFor(async () => (await line(3).locator(".field-error").innerText()).length > 0, "the refusal of a column name", 15000);
        check(!(await line(2).locator(".field-error").isVisible()), "only that line has the error");
        await line(3).locator(".f-name").fill("");
        await page.click("#stream-save");
        await waitFor(async () => (await line(3).locator(".field-error").innerText()).includes("name"), "a field without a name", 15000);
        await line(3).locator(".f-remove").click();
        await waitFor(async () => (await names()) === "ts,tag,value,quality" && !(await page.locator("#fields-table .field-error:visible").count()), "the error to go with its line", 15000);
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/by-field")).sink || {}).table === "plant.readings", "the stream saved with a table", 15000);
        const byField = await api("GET", "/api/v1/streams/by-field");
        check(JSON.stringify(byField.shape.fields[2]) === JSON.stringify({ name: "value", source: "value", type: "number", convert: { from: "degC", to: "degF" }, round: 1 }) && byField.sink.key_column === "uid" && byField.sink.statement === undefined, "the fields and the table are saved: " + JSON.stringify(byField.shape));
        await page.waitForSelector("#streams-table");
        check((await page.locator("#streams-table tr[data-id=by-field]").innerText()).includes("plant.readings"), "the list names the table");
        await edit("by-field");
        await page.waitForSelector("#tab-fields[aria-selected=true]");
        await waitFor(async () => (await names()) === "ts,tag,value,quality", "the fields of the saved stream", 15000);
        check((await line(2).locator(".f-from").inputValue()) === "degC" && (await line(2).locator(".f-to").inputValue()) === "degF" && (await page.inputValue("input[name=table]")) === "plant.readings", "the editor shows the fields and the table again");

        // ---- one row of all tags: a field per tag, and the trigger it needs
        await page.selectOption("select[name=rows]", "snapshot");
        await waitFor(async () => (await names()) === "ts", "a row of all tags to start with its time", 15000);
        await page.click("#field-add-tags");
        await waitFor(async () => (await names()) === "ts,level", "a field for the selected tag", 15000);
        await waitFor(async () => (await line(1).locator(".f-tag").inputValue()) === "Plant A/PLC1/LEVEL" && (await line(1).locator(".f-type").inputValue()) === "number", "the field to read the tag, as a number", 15000);
        await page.click("#stream-save");
        await waitFor(async () => (await visibleErrors()).includes("interval"), "a row of all tags on change is refused", 15000);
        await page.selectOption("select[name=tkind]", "interval");
        await waitFor(async () => (await page.locator("#stream-preview-rows th").allInnerTexts()).join() === "uid,ts,level", "the row of all tags", 15000);
        await shot(page, "streams-fields-snapshot");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/by-field")).shape || {}).rows === "snapshot", "the snapshot saved", 15000);
        await page.waitForSelector("#streams-table");

        // ---- a statement of your own: a parameter the message does not have is said before the stream is saved
        await edit("to-db");
        await page.waitForSelector("textarea[name=params]");
        await waitFor(async () => (await page.locator("#stream-preview-rows td").count()) === 4, "the row of the statement", 15000);
        await page.fill("textarea[name=params]", "_key\nts\ntag\nvalve");
        await waitFor(async () => (await page.locator("#stream-preview-errors").innerText()).includes("valve"), "the field that is missing", 15000);
        check((await page.locator("#stream-preview-errors").innerText()).startsWith("Row:"), "a wrong parameter name is an error of the row");
        await shot(page, "streams-row-error");

        // ---- Kafka: a topic, a record key, only the Kafka connections; the preview shows the key the record would have
        await edit("");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-kafka");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.click("#tab-template");
        await page.fill("textarea[name=template]", "{\"v\":{{value | json}}}");
        await page.selectOption("select[name=stype]", "kafka");
        await page.waitForSelector("input[name=key]");
        await page.waitForSelector("input[name=durable]", { state: "hidden" });
        check(!(await page.locator("select[name=qos]").count()) && !(await page.locator("select[name=method]").count()), "a Kafka sink shows the record key, not QoS, a method or the memory queue");
        const kafkaOffered = (await page.locator("select[name=connection] option").allInnerTexts()).join(",");
        check(kafkaOffered.includes("events") && !kafkaOffered.includes("bus") && !kafkaOffered.includes("hist") && !kafkaOffered.includes("reports"), "only the Kafka connections are offered: " + kafkaOffered);
        check((await page.locator("label:has(input[name=topic]) > span").first().innerText()) === "Topic", "the target is a topic");
        await page.selectOption("select[name=connection]", "events");
        await page.fill("input[name=topic]", "plant/a");
        await page.click("#stream-save");
        await waitFor(async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ").includes("Kafka topic"), "the refusal of a topic with a slash", 15000);
        check(true, "a Kafka topic with a slash is refused before it is sent");
        await page.fill("input[name=topic]", "plant.{{device | slug}}");
        await page.fill("input[name=key]", "{{path}}");
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg").allInnerTexts()).join().includes("plant.plc1"), "the preview of the Kafka stream", 15000);
        const kshown = await page.locator("#stream-preview .preview-msg").first().innerText();
        check(kshown.includes("plant.plc1") && kshown.includes("key Plant A/PLC1/LEVEL"), "the preview shows the topic and the key: " + kshown);
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/to-kafka")).sink || {}).type === "kafka", "the stream saved with a Kafka sink", 15000);
        const ks = (await api("GET", "/api/v1/streams/to-kafka")).sink;
        check(ks.connection === "events" && ks.topic === "plant.{{device | slug}}" && ks.key === "{{path}}" && ks.qos === undefined, "the Kafka sink keeps its topic and key");
        await page.waitForSelector("#streams-table");
        await edit("to-kafka");
        await page.waitForSelector("input[name=key]");
        check((await page.inputValue("input[name=key]")) === "{{path}}" && (await page.inputValue("input[name=topic]")) === "plant.{{device | slug}}", "the editor shows the topic and the key again");
        await shot(page, "streams-edit-kafka");

        // ---- NATS: a subject (not a topic or a path), only the NATS connections, wildcards refused
        await edit("");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-nats");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.click("#tab-template");
        await page.fill("textarea[name=template]", "{\"v\":{{value | json}}}");
        await page.selectOption("select[name=stype]", "nats");
        check(!(await page.locator("input[name=key]").count()) && !(await page.locator("select[name=qos]").count()), "a NATS sink has no key and no QoS");
        check((await page.locator("label:has(input[name=topic]) > span").first().innerText()) === "Subject", "the target is a subject");
        const natsOffered = (await page.locator("select[name=connection] option").allInnerTexts()).join(",");
        check(natsOffered.includes("bus") && !natsOffered.includes("events") && !natsOffered.includes("hist"), "only the NATS connections are offered: " + natsOffered);
        await page.selectOption("select[name=connection]", "bus");
        await page.fill("input[name=topic]", "plant.*");
        await page.click("#stream-save");
        await waitFor(async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ").includes("subject to publish to"), "the refusal of a wildcard subject", 15000);
        check(true, "a subject with a wildcard is refused before it is sent");
        await page.fill("input[name=topic]", "plant.{{device | slug}}.data");
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/to-nats")).sink || {}).type === "nats", "the stream saved with a NATS sink", 15000);
        const ns = (await api("GET", "/api/v1/streams/to-nats")).sink;
        check(ns.connection === "bus" && ns.subject === "plant.{{device | slug}}.data" && ns.topic === undefined, "the NATS sink keeps its subject");
        await page.waitForSelector("#streams-table");
        check((await page.locator("#streams-table tr[data-id=to-nats]").innerText()).includes("plant.{{device | slug}}.data"), "the list shows the subject");
        // the engine's own refusal of a subject is shown at the field too (a hole can make a wildcard only when it runs)
        await edit("to-nats");
        await page.waitForSelector("input[name=topic]");
        await page.fill("input[name=topic]", "$JS.API.INFO");
        await page.click("#stream-save");
        await waitFor(async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ").length > 0, "an error at the subject", 15000);
        await shot(page, "streams-edit-nats");
      }
      // ---- Customise: what a copy would not do as the original does is there before it is made, then the copy is open for editing
      const copyId = pseudo ? "copy-two" : "copy-one";
      await page.goto(base + "/ui/#/streams");
      await builtin.locator("button.builtin-copy").click();
      await page.waitForSelector("#sc-dlg #sc-differences li");
      const plan = await api("GET", "/api/v1/streams/_copy");
      const [part] = plan.parts;
      const shownCodes = await page.locator("#sc-differences li").evaluateAll((all) => all.map((li) => li.dataset.code));
      check(shownCodes.join() === part.differences.map((d) => d.code).join() && shownCodes.length > 5, "every difference is shown before the copy is made: " + shownCodes);
      check((await page.innerText("#sc-devices")).includes("Plant A/PLC1"), "the devices of the copy are named");
      check((await page.innerText("#sc-connection")).includes("hist"), "the connection to the same broker is used");
      check(!(await page.locator("select[name=sc-part]").isVisible()), "there is nothing to choose with one way to send");
      // the engine's own words, as its warnings are
      for (const d of part.differences) data.add(d.text);
      for (const s of ["copy-one", "copy-two", "_default", "Plant A/PLC1", part.stream.id, part.stream.name]) data.add(s);
      await translated("#sc-dlg", "the dialog of a copy");
      await shot(page, "streams-customise");
      await page.fill("input[name=sc-id]", "to-hist");
      await page.click("#sc-create");
      await waitFor(async () => (await page.innerText("#sc-error")).length > 0, "the refusal of an id that is taken", 15000);
      check(await page.isVisible("#sc-dlg"), "a refused copy leaves the dialog open");
      await page.fill("input[name=sc-id]", copyId);
      await page.click("#sc-create");
      await waitFor(async () => page.url().endsWith("#/stream/" + copyId), "the editor of the copy", 15000);
      await waitFor(async () => (await page.locator("#stream-form").isVisible()) && (await page.inputValue("#stream-form input[name=id]")) === copyId, "the copy in the editor", 15000);
      check(!(await page.isChecked("input[name=enabled]")), "the copy is disabled");
      check((await page.inputValue("select[name=tkind]")) === "interval" && (await page.inputValue("select[name=frame_per]")) === "device", "its trigger can be edited: an interval per device");
      const made = await api("GET", "/api/v1/streams/" + copyId);
      check(made.enabled === false && made.shape.source.includes("SIM_PLC1") && made.sink.connection === "hist", "the copy is a stream of the project");
      if (!pseudo) {
        // edited and enabled: it keeps what it is, and the page says that both send to the same topic
        await page.fill("input[name=every]", "2000");
        await page.check("input[name=enabled]");
        await page.click("#stream-save");
        await waitFor(async () => (await api("GET", "/api/v1/streams/" + copyId)).enabled === true, "the saved copy", 15000);
        const saved = await api("GET", "/api/v1/streams/" + copyId);
        check(saved.trigger.per === "device" && saved.trigger.every_ms === 2000 && saved.shape.source === made.shape.source, "the editor keeps the frame per device and the script");
        await waitFor(async () => (await page.innerText(".flash")).includes("built-in MQTT output"), "the warning about the same topics", 15000);
        check((await page.innerText(".flash")).includes("Plant A/PLC1"), "the warning names the device");
        await shot(page, "streams-customise-twice");
        // the original is switched off for the device: nothing is sent twice
        const publishing = async (enabled) => {
          const headers = { ...w.basic(ADMIN), "Content-Type": "application/json", "If-Match": `"${(await api("GET", "/api/v1/streams")).revision}"` };
          const r = await fetch(base + "/api/v1/devices/Plant%20A%2FPLC1", { method: "PATCH", headers, body: JSON.stringify({ publish: { enabled } }) });
          return { status: r.status, json: await r.json() };
        };
        const { json, status } = await publishing(false);
        check(status === 200 && !(json.warnings || []).some((w) => w.startsWith("stream " + copyId)), "with the original off there is no warning");
        await page.goto(base + "/ui/#/tree");
        await page.goto(base + "/ui/#/streams");
        await builtin.locator("button.builtin-copy").click();
        await page.waitForSelector("#sc-left li");
        check(await page.isDisabled("#sc-create"), "with no device left there is nothing to copy");
        await page.keyboard.press("Escape");
        await waitFor(async () => !(await page.locator("#sc-dlg").count()), "the dialog to close", 15000);
        check((await publishing(null)).status === 200, "the device publishes again");
      }
      await ctx.close();

      // ---- a viewer sees the state and is offered no controls
      if (!pseudo) {
        const vctx = await w.newContext(browser, false);
        const v = await vctx.newPage();
        watch(v, "viewer");
        await w.login(v, base, VIEWER);
        await v.goto(base + "/ui/#/streams");
        await v.waitForSelector("#streams-table tr[data-id=to-hist]");
        check((await v.locator("#streams-table button:visible").count()) === 0, "a viewer has no pause, test, disable or delete button");
        await v.waitForSelector("#streams-builtin-table tr[data-id=_default]");
        check((await v.locator("#streams-builtin-table button:visible").count()) === 0, "a viewer cannot copy a built-in output");
        await vctx.close();
      }
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
