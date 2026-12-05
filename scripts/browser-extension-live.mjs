import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFile, writeFile} from "node:fs/promises";
import {chromium} from "playwright";

const control = "/control";
const read = async (name) => JSON.parse(await readFile(`${control}/${name}.json`, "utf8"));
const model = await read("model");
const original = await read("runtime");
const token = (await readFile(`${control}/operator`, "utf8")).trim();
const revision = (value) => createHash("sha256").update(value).digest("hex");
const extension = {...original, name:"Browser extension runtime",
  reference:{id:"browser-extension", revision:revision("browser-extension")}};
const incompatible = {...extension, name:"Browser incompatible runtime", formats:["hf_snapshot"],
  reference:{id:"browser-incompatible", revision:revision("browser-incompatible")}};
const errors = [];
const browser = await chromium.launch({headless:true, executablePath:"/usr/bin/chromium-browser"});
try {
  const context = await browser.newContext({ignoreHTTPSErrors:true, viewport:{width:1280, height:800}});
  const page = await context.newPage();
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto("https://localhost:8443");
  await page.getByLabel("Access token").fill(token);
  await page.getByRole("button", {name:"Sign in"}).click();
  await page.getByRole("heading", {name:"Overview"}).waitFor();
  assert.equal(await page.locator("#mode").innerText(), "Host-connected");
  await page.getByRole("link", {name:"Library"}).click();
  await page.getByText("Register a model manifest", {exact:true}).click();
  await page.getByLabel("Model manifest (JSON)").fill(JSON.stringify(model));
  await page.getByRole("button", {name:"Register model", exact:true}).click();
  const card = page.locator("#model-list article").filter({hasText:model.name});
  await card.getByRole("button", {name:"Use model"}).click();
  await page.getByText("Register a runtime manifest", {exact:true}).click();
  await page.getByLabel("Runtime manifest (JSON)").fill(JSON.stringify(extension));
  await page.getByRole("button", {name:"Register runtime", exact:true}).click();
  const runtime = page.locator('select[name="runtime"]');
  await runtime.selectOption(`${extension.reference.id}@${extension.reference.revision}`);
  assert.equal(await page.locator("#approval").innerText(), "Approval required");
  await page.locator("#advanced summary").click();
  for (const [name, parameter] of Object.entries(extension.parameters)) {
    const field = page.locator(`input[name="${name}"]`);
    assert.equal(await field.getAttribute("type"), "number");
    assert.equal(await field.getAttribute("min"), String(parameter.min));
    assert.equal(await field.getAttribute("max"), String(parameter.max));
  }
  await page.getByLabel("Profile name").fill("browser-extension");
  await page.getByLabel("API alias").fill("browser-extension");
  await page.getByRole("button", {name:"Preview", exact:true}).click();
  await page.locator("#preview").filter({hasText:"Approval required"}).waitFor();
  const buttons = await page.locator("#profile-form .actions").boundingBox();
  const preview = await page.locator("#preview").boundingBox();
  assert(buttons && preview && preview.y >= buttons.y + buttons.height,
    "profile preview overlaps the action buttons");
  await page.screenshot({path:"/evidence/extension-settings.png", fullPage:true});
  await page.getByLabel("Runtime manifest (JSON)").fill(JSON.stringify(incompatible));
  await page.getByRole("button", {name:"Register runtime", exact:true}).click();
  await runtime.selectOption(`${incompatible.reference.id}@${incompatible.reference.revision}`);
  await page.locator("#pairing").filter({hasText:"cannot read the model"}).waitFor();
  await page.getByRole("button", {name:"Preview", exact:true}).click();
  await page.locator("#preview").filter({hasText:"cannot read the model"}).waitFor();
  assert.deepEqual(errors, []);
  await writeFile(`${control}/done.json`, JSON.stringify({model_registered:true, runtime_registered:true,
    typed_settings:true, unapproved_preview:true, incompatible_explained:true}) + "\n");
  console.log("PASS: host-connected UI registered manifests and generated safe typed settings");
} finally {
  await browser.close();
}
