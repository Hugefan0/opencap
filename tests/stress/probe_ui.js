"use strict";
// One browser, one route at a time on an engine already running, with the accounts that load_ui.js gives it: the time each page
// takes to settle, the main thread's long tasks, the requests it makes, the size of their answers and the DOM size.
//   node tests/stress/probe_ui.js <api-port> "#/tree" "#/quick" ...
const { chromium } = require("playwright");
const { person, signIn } = require("../ui/accounts.js");
const [port, ...routes] = process.argv.slice(2);
(async () => {
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  await ctx.addInitScript(() => {
    window.__long = [];
    new PerformanceObserver((l) => { for (const e of l.getEntries()) window.__long.push(e.duration); }).observe({ type: "longtask", buffered: true });
  });
  const page = await ctx.newPage();
  let inflight = 0, reqs = 0, bytes = 0;
  page.on("request", () => { inflight++; reqs++; });
  page.on("requestfinished", (r) => { inflight--; r.sizes().then((s) => { bytes += s.responseBodySize; }, () => {}); });
  page.on("requestfailed", () => inflight--);
  await page.goto(`http://127.0.0.1:${port}/ui/#/dashboard`, { waitUntil: "load" });
  await signIn(page, person("ada"));
  await page.waitForTimeout(3000);
  for (const r of routes) {
    await page.evaluate(() => { window.__long = []; });
    reqs = 0; bytes = 0;
    const t = Date.now();
    await page.evaluate((h) => { location.hash = h; }, r);
    let settled = null;
    try { await page.waitForLoadState("networkidle", { timeout: 30000 }); settled = Date.now() - t; } catch (e) {}
    const t2 = Date.now();
    const info = await page.evaluate(() => ({ long: window.__long.slice(), dom: document.getElementsByTagName("*").length }));
    const evalMs = Date.now() - t2;
    await page.waitForTimeout(10000);
    const after = await page.evaluate(() => ({ long: window.__long.slice(), dom: document.getElementsByTagName("*").length }));
    console.log(JSON.stringify({ route: r, settle_ms: settled, eval_ms: evalMs, requests_10s: reqs, answers_kb: Math.round(bytes / 1024), inflight, dom: after.dom,
      longtasks: info.long.length, longest: Math.round(Math.max(0, ...info.long)), long_total_ms: Math.round(info.long.reduce((a, b) => a + b, 0)),
      long_next10s_total_ms: Math.round(after.long.reduce((a, b) => a + b, 0)) }));
  }
  await browser.close();
})();
