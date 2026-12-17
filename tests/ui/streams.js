// Browser test of the Streams page (RFC 0006), against a real engine with a simulator device and a broker that is not there:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/streams.js <opencap-engine binary> [screenshot-dir]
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
      tags: [{ name: "LEVEL", address: "SINE(20000, 50, 40)", dtype: "float32" }] }] }],
    streams: [{ id: "to-hist", select: { include: ["Plant A/**"] }, trigger: { kind: "interval", every_ms: 300 },
      shape: { kind: "template", content_type: "json", template: "{\"v\":{{value | json}}}" },
      sink: { type: "mqtt", connection: "hist", topic: "plant/data", qos: 1 }, delivery: { retry: { initial_ms: 100, max_ms: 500 } } }],
  };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-streams-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-streams\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-streams}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n    - {name: vera, role: viewer, token_env: UI_VIEWER}\n` +
    `streams:\n  outbox_dir: '${dir}/streams-outbox'\nconnections:\n  hist: {type: mqtt, host: 127.0.0.1, port: 1}\n  erp: {type: http, base_url: "http://127.0.0.1:1/api/", timeout_ms: 500}\n  exports: {type: file, directory: '${dir}/exports'}\n  reports: {type: postgres, host: 127.0.0.1, port: 1, database: plant, user_env: UI_PG_USER, tls: false}\n  events: {type: kafka, brokers: ['127.0.0.1:1'], timeout_ms: 500}\n  bus: {type: nats, servers: ['nats://127.0.0.1:1'], timeout_ms: 500}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: Object.assign({}, process.env, { UI_ADMIN: ADMIN, UI_VIEWER: VIEWER }) }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, token, body) => (await http(port, method, p, token || ADMIN, body)).json;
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
      for (const s of ["to-hist", "hist", "plant/data", "mqtt", "template", "interval", "to-db", "reports", "js-shape", "plant/js"]) data.add(s);
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);
      await page.goto(base + "/ui/#/streams");
      await page.waitForSelector("#streams-table tr[data-id=to-hist]");
      const row = page.locator("#streams-table tr[data-id=to-hist]");

      // ---- the status: running, with what it made and queued for the broker
      await waitFor(async () => (await row.innerText()).includes("queued for the broker"), "the counters", 15000);
      const text = await row.innerText();
      check(text.includes("Running"), "the stream is running");
      check(/\d+ queued for the broker/.test(text), "the page says how many messages are queued for the broker");
      // ---- the built-in output is listed read-only, with its numbers and no controls
      const builtin = page.locator("#streams-builtin-table tr[data-id=_default]");
      await waitFor(async () => (await builtin.count()) === 1, "the built-in MQTT output", 15000);
      const bt = await builtin.innerText();
      check(bt.includes("SubDevice JSON") && /\d+ messages published, \d+ queued for the broker/.test(bt), "the built-in output shows its preset and counters: " + bt);
      check((await builtin.locator("button, a").count()) === 0, "a built-in output has no controls");
      check((await page.locator("#streams-builtin-table tr[data-id=_sparkplug]").count()) === 0, "Sparkplug is not listed while it is off");
      await translated("#view-streams", "the streams list");
      await shot(page, "streams-running");

      if (!pseudo) {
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
      await page.goto(base + "/ui/#/stream/to-hist");
      await page.waitForSelector("input[name=dead_max]");
      check((await page.inputValue("input[name=dead_max]")) === (pseudo ? "25" : "1000"), pseudo ? "the dead-letter limit shows what was saved" : "the dead-letter limit shows its default");
      await translated("#view-stream", "the editor");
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
      }
      if (!pseudo) {
        // ---- a new stream that sends the result of a jq program to a web service: the editor offers the sink's own fields
        await page.goto(base + "/ui/#/streamnew");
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
        await page.goto(base + "/ui/#/stream/jq-to-erp");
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
        await page.goto(base + "/ui/#/stream/jq-to-erp");
        await page.waitForSelector("input[name=rotate_mb]");
        await page.fill("input[name=rotate_mb]", "0.5");
        await page.click("#stream-save");
        await waitFor(async () => (((await api("GET", "/api/v1/streams/jq-to-erp")).sink || {}).rotate || {}).max_bytes === 524288, "the saved half-MiB size", 15000);
        await page.waitForSelector("#streams-table");
        await page.goto(base + "/ui/#/stream/jq-to-erp");
        await page.waitForSelector("input[name=rotate_mb]");
        check((await page.inputValue("input[name=rotate_mb]")) === "0.5", "the editor shows a size under 1 MiB as it is");

        // ---- a JavaScript shape: the Script tab can be picked, and a stream that has a script opens on it with its preview
        await page.goto(base + "/ui/#/streamnew");
        await page.waitForSelector("select[name=stype]");
        check(!(await page.locator("#tab-script").isDisabled()), "the Script tab can be picked");
        const status = (await http(port, "GET", "/api/v1/project/status", ADMIN)).json;
        const body = { id: "js-shape", select: { include: ["Plant A/**"] },
          trigger: { kind: "interval", every_ms: 1000 },
          shape: { kind: "script", source: "export default function (frame, ctx) {\n  ctx.state.n = (ctx.state.n || 0) + 1;\n  return { payload: { tags: frame.samples.length, stream: ctx.stream.id }, key: 'k' + ctx.state.n };\n}\n" },
          sink: { type: "mqtt", connection: "hist", topic: "plant/js" }, delivery: { retry: { initial_ms: 100, max_ms: 500 } } };
        const resp = await fetch(`http://127.0.0.1:${port}/api/v1/streams`, { method: "POST",
          headers: { "Content-Type": "application/json", Authorization: "Bearer " + ADMIN, "If-Match": String(status.revision) }, body: JSON.stringify(body) });
        check(resp.status === 201 || resp.status === 200, "a stream with a script shape is accepted: " + resp.status + " " + (await resp.text()));
        await page.goto(base + "/ui/#/stream/js-shape");
        await page.waitForSelector("#tab-script[aria-selected=true]");
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg pre").count()) > 0, "the preview of the script", 20000);
        const jsOut = await page.locator("#stream-preview .preview-msg").first().innerText();
        check(jsOut.includes('"tags":1') && jsOut.includes('"stream":"js-shape"') && jsOut.includes("plant/js"), "the preview shows what the script made: " + jsOut);
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await waitFor(async () => (await stat2("js-shape")).queued >= 1, "the script stream making messages in the engine", 20000);

        // ---- a database sink: a statement and the fields for its parameters, no topic or path
        await page.goto(base + "/ui/#/streamnew");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-db");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.click("#tab-jq");
        await page.fill("textarea[name=program]", "{ts: .at, tag: .samples[0].tag, value: .samples[0].value}");
        await page.selectOption("select[name=stype]", "sql");
        check(await page.locator("textarea[name=statement]").isVisible() && !(await page.locator("input[name=topic]").isVisible()), "a database sink shows the statement, not a topic");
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
        await page.goto(base + "/ui/#/stream/to-db");
        await page.waitForSelector("textarea[name=statement]");
        check((await page.inputValue("textarea[name=params]")).split("\n").length === 4, "the editor shows the fields again, one per line");
        await shot(page, "streams-edit-sql");

        // ---- Kafka: a topic, a record key, only the Kafka connections; the preview shows the key the record would have
        await page.goto(base + "/ui/#/streamnew");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-kafka");
        await page.fill("textarea[name=include]", "Plant A/**");
        await page.fill("textarea[name=template]", "{\"v\":{{value | json}}}");
        await page.selectOption("select[name=stype]", "kafka");
        check(await page.locator("input[name=key]").isVisible() && !(await page.locator("select[name=qos]").count()) && !(await page.locator("select[name=method]").count()) && !(await page.locator("input[name=durable]").isVisible()), "a Kafka sink shows the record key, not QoS, a method or the memory queue");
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
        await waitFor(async () => (await page.locator("#stream-preview .preview-msg").count()) > 0, "the preview of the Kafka stream", 15000);
        const kshown = await page.locator("#stream-preview .preview-msg").first().innerText();
        check(kshown.includes("plant.plc1") && kshown.includes("key Plant A/PLC1/LEVEL"), "the preview shows the topic and the key: " + kshown);
        await page.click("#stream-save");
        await waitFor(async () => ((await api("GET", "/api/v1/streams/to-kafka")).sink || {}).type === "kafka", "the stream saved with a Kafka sink", 15000);
        const ks = (await api("GET", "/api/v1/streams/to-kafka")).sink;
        check(ks.connection === "events" && ks.topic === "plant.{{device | slug}}" && ks.key === "{{path}}" && ks.qos === undefined, "the Kafka sink keeps its topic and key");
        await page.waitForSelector("#streams-table");
        await page.goto(base + "/ui/#/stream/to-kafka");
        await page.waitForSelector("input[name=key]");
        check((await page.inputValue("input[name=key]")) === "{{path}}" && (await page.inputValue("input[name=topic]")) === "plant.{{device | slug}}", "the editor shows the topic and the key again");
        await shot(page, "streams-edit-kafka");

        // ---- NATS: a subject (not a topic or a path), only the NATS connections, wildcards refused
        await page.goto(base + "/ui/#/streamnew");
        await page.waitForSelector("select[name=stype]");
        await page.fill("input[name=id]", "to-nats");
        await page.fill("textarea[name=include]", "Plant A/**");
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
        await page.goto(base + "/ui/#/stream/to-nats");
        await page.waitForSelector("input[name=topic]");
        await page.fill("input[name=topic]", "$JS.API.INFO");
        await page.click("#stream-save");
        await waitFor(async () => (await page.locator(".field-error:visible").allInnerTexts()).join(" ").length > 0, "an error at the subject", 15000);
        await shot(page, "streams-edit-nats");
      }
      await ctx.close();

      // ---- a viewer sees the state and is offered no controls
      if (!pseudo) {
        const vctx = await w.newContext(browser, false);
        const v = await vctx.newPage();
        watch(v, "viewer");
        await v.goto(base + "/ui/");
        await v.waitForSelector("#view-login");
        await v.fill("#view-login input[name=token]", VIEWER);
        await v.click("#view-login button[type=submit]");
        await waitFor(async () => !v.url().includes("login"), "the viewer's login", 15000);
        await v.goto(base + "/ui/#/streams");
        await v.waitForSelector("#streams-table tr[data-id=to-hist]");
        check((await v.locator("#streams-table button:visible").count()) === 0, "a viewer has no pause, test, disable or delete button");
        await vctx.close();
      }
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
