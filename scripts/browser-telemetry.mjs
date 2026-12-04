import assert from "node:assert/strict";
import {readFile, writeFile} from "node:fs/promises";
import {join} from "node:path";
import {chromium} from "playwright";

const sample = JSON.parse(await readFile(process.argv[2], "utf8")).metrics_disabled;
const web = process.env.STRIX_BROWSER_WEB || "/source/web";
const output = process.env.STRIX_BROWSER_OUTPUT;
const browser = await chromium.launch({headless: true, executablePath: process.env.CHROMIUM_PATH});
const page = await browser.newPage({viewport: {width: 1280, height: 800}});
const errors = [];
page.on("pageerror", (error) => errors.push(error.message));
await page.route("http://fixture.test/**", async (route) => {
  const path = new URL(route.request().url()).pathname;
  const files = {"/": ["index.html", "text/html"], "/app.js": ["app.js", "text/javascript"],
    "/app.css": ["app.css", "text/css"]};
  if (!files[path]) return route.fulfill({status: 401, json: {error: "sign_in_required"}});
  const [file, contentType] = files[path];
  return route.fulfill({body: await readFile(join(web, file)), contentType});
});
try {
  await page.goto("http://fixture.test/");
  await page.waitForFunction(() => typeof updateStatus === "function");
  await page.evaluate((captured) => {
    catalog = {models: [], runtimes: []};
    status = {role: "viewer", simulated: false, now: 1000, jobs: [], benchmarks: [],
      deployment: {desired: "chain-no-metrics", last_good: "chain-no-metrics"},
      active_profile: {id: "chain-no-metrics", alias: "chain-no-metrics", model: {id: "sample"},
        runtime: {id: "sample"}, settings: {context: 2048}},
      history: [{...captured, timestamp: 1000, active_profile: "chain-no-metrics", soc_watts: null}]};
    document.getElementById("login").hidden = true;
    document.getElementById("app").hidden = false;
    updateStatus();
  }, sample);
  const metrics = page.locator("#metrics");
  for (const name of ["Active requests", "Queued requests", "Aggregate generation", "SoC power"]) {
    const item = metrics.locator(".metric").filter({hasText: name});
    assert.match(await item.innerText(), /Unavailable/);
  }
  assert.equal(await page.locator("#ready").innerText(), "ready");
  if (output) await page.screenshot({path: join(output, "telemetry-unavailable.png"), fullPage: true});
  await page.evaluate(() => { status.now += 31; updateStatus(); });
  assert.match(await page.locator("#sample-age").innerText(), /stale/);
  assert.equal(await page.locator("#ready").innerText(), "stale");
  if (output) await page.screenshot({path: join(output, "telemetry-stale.png"), fullPage: true});
  assert.deepEqual(errors, []);
  if (output) await writeFile(join(output, "telemetry-browser.json"), JSON.stringify({
    source: "real GPU runtime sample with metrics disabled",
    sensor: "synthetic missing SoC power",
    stale: "synthetic 31-second sample age",
    verified: ["runtime metrics unavailable", "SoC power unavailable", "stale sample", "stale readiness"]
  }, null, 2) + "\n");
  console.log("PASS: captured unavailable runtime metrics, simulated missing power and stale sample render in Chromium");
} finally {
  await browser.close();
}
