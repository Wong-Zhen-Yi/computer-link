// Optional UI checks. With Playwright and its browsers installed, run
// node --test tests/phone_panel.cjs (set BROWSER=webkit to use WebKit).
"use strict";

const assert = require("node:assert/strict");
const { after, before, test } = require("node:test");
const path = require("node:path");
const playwright = require("playwright");

const hosts = ["Workstation", "Studio Mac", "Laptop"].map((name, i) => ({
  address: "100.70.0." + (i + 1), port: 47820, name, online: i !== 2,
}));
const status = {
  online: true, reachable: true,
  displays: { screens: [{ x: 0, y: 0, name: "Display 1", primary: true, index: 0, width: 1920, height: 1080 }] },
  load: { cpu_percent: 95, gpu_percent: 33 },
  jobs: ["Blender", "Renderer"].map(name => ({
    name, kind: "render", cpu_tenths: 950, memory: 16 * 2 ** 30, elapsed_secs: 50822,
  })),
};

let browser;
before(async () => {
  const engine = process.env.BROWSER || "chromium";
  browser = engine === "chrome" ? await playwright.chromium.launch({ channel: "chrome" })
    : await playwright[engine].launch();
});
after(() => browser?.close());

async function panel(t) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, reducedMotion: "reduce",
    viewport: { width: 390, height: 844 } });
  t.after(() => page.close());
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  t.after(() => assert.deepEqual(errors, []));
  // Intercept all requests, including uploads. No real relay or host is used.
  await page.route("**/*", route => {
    const file = new URL(route.request().url()).pathname.slice("/power/".length) || "index.html";
    if (/^[a-z]+\.(js|css|html)$/.test(file)) {
      return route.fulfill({ path: path.join(__dirname, "../web/power", file) });
    }
    if (file === "devices") return route.fulfill({ json: hosts });
    if (file === "sessions") return route.fulfill({ json: [] });
    if (file === "status") {
      const address = new URL(route.request().url()).searchParams.get("address");
      return route.fulfill({ json: address === hosts[2].address ? { online: false } : status });
    }
    return route.fulfill({ status: 404 });
  });
  await page.goto("http://panel.test/power/");
  await page.waitForSelector("[data-on] .jobs-banner");
  return page;
}

test("job names and stats stay inside the banner above hardware readings", async t => {
  const page = await panel(t);
  for (const [width, height] of [[320, 568], [844, 390], [768, 1024], [1024, 768]]) {
    await page.setViewportSize({ width, height });
    const fits = await page.locator("[data-on] .jobs-banner").evaluate(banner => {
      const box = banner.getBoundingClientRect();
      const readings = banner.nextElementSibling.getBoundingClientRect();
      return box.bottom <= readings.top && [...banner.querySelectorAll(".job-name, .job-kind, .job-stats")].every(node => {
        const r = node.getBoundingClientRect();
        return r.width > 30 && r.left >= box.left && r.right <= box.right && r.bottom <= box.bottom;
      });
    });
    assert.ok(fits, `${width}×${height}`);
  }
});

test("switching computers during upload keeps the whole batch on its original host", async t => {
  const page = await panel(t);
  const uploads = [];
  const { promise, resolve } = Promise.withResolvers();
  await page.route("**/files/upload?*", async route => {
    uploads.push(Object.fromEntries(new URL(route.request().url()).searchParams));
    await promise;
    await route.fulfill({ body: "OK" });
  });
  const files = page.locator('[data-on] [data-tool="files"]');
  await files.tap();
  await page.locator('[data-files-tab="sync"]').tap();
  await page.locator("#sync-delete").check();
  await page.locator('[data-files-tab="send"]').tap();
  await page.locator("#upload-folder").fill("/home/work");
  const names = ["one.txt", "two.txt"];
  await page.locator("#upload-input").setInputFiles(names.map(name => ({
    name, buffer: Buffer.from("text"), mimeType: "text/plain",
  })));
  await page.locator("#upload-go").tap();
  await page.locator("#upload-cancel").waitFor();
  await page.locator("#files-sheet [data-close]").tap();
  const tab = page.locator("#tabs button").first();
  await tab.focus();
  await page.keyboard.press("ArrowRight");
  assert.equal(new URL(page.url()).hash, "#" + hosts[0].address);
  await page.keyboard.press("Enter");
  await files.tap();
  assert.match(await page.locator("#files-title").innerText(), /Studio Mac/);
  assert.equal(await page.locator("#upload-folder").inputValue(), "");
  assert.equal(await page.locator("#sync-delete").isChecked(), false);
  resolve();
  await page.locator("#upload-cancel").waitFor({ state: "hidden" });
  assert.deepEqual(uploads, names.map(name => ({
    name, address: hosts[0].address, port: "47820", folder: "/home/work",
  })));
});

test("Send here never offers the previous folder after navigation fails", async t => {
  const page = await panel(t);
  await page.route("**/files/list?*", route => {
    const query = new URL(route.request().url()).searchParams;
    if (query.has("path")) return route.fulfill({ status: 403, body: "Folder unavailable" });
    return route.fulfill({ json: { path: "D:\\Photos", folders: ["Private"] } });
  });
  await page.locator('[data-on] [data-tool="files"]').tap();
  await page.locator('[data-files-tab="browse"]').tap();
  await page.locator("#browse-list button").tap();
  await page.locator("#browse-list .err-text").waitFor();
  assert.ok(await page.locator("#browse-use-dest").isDisabled());
  assert.equal(await page.locator("#upload-folder").inputValue(), "");
});

test("view-only sessions expose a way back to interactive controls", async t => {
  const page = await panel(t);
  await page.goto("http://panel.test/power/desktop.html?address=100.70.0.1&port=47820");
  await page.locator("#more").tap();
  await page.locator("#opt-viewonly").tap();
  await page.locator("#view-only").tap();
  assert.equal(await page.locator("#keyboard").isVisible(), false);
  assert.equal(await page.locator("#open-clip").isVisible(), false);
  await page.locator("#opt-viewonly").tap();
  await page.locator("#keyboard").waitFor();
  await page.locator("#more").tap();
  await page.locator("#open-clip").tap();
  await page.locator("#clip-local").fill("draft");
  await page.locator("#clip-put").tap();
  assert.equal(await page.locator("#clip-local").inputValue(), "draft");
  assert.ok(await page.locator("#clip-status").isVisible());
});

test("hardware shows idle swap and ignores a late reply from another computer", { timeout: 15000 }, async t => {
  const page = await panel(t);
  const first = Promise.withResolvers();
  const release = Promise.withResolvers();
  const done = Promise.withResolvers();
  await page.route("**/status?*detail=1*", async route => {
    const old = new URL(route.request().url()).searchParams.get("address") === hosts[0].address;
    if (old) {
      first.resolve();
      await release.promise;
    }
    await route.fulfill({ json: {
      ...status, hardware: { memory_total: 8 * 2 ** 30, memory_used: 2 ** 30 },
      detail: { swap_total: 2 ** 30, swap_used: 0, uptime_label: old ? "old host" : "new host" },
    } });
    if (old) done.resolve();
  });
  const open = host => page.evaluate(target => window.PanelTools.open("hardware", target), host);
  await open(hosts[0]);
  await first.promise;
  await page.evaluate(() => document.getElementById("hardware-sheet").close());
  await open(hosts[1]);
  await page.waitForSelector("#hw-uptime:text('new host')");
  assert.match(await page.locator("#hw-sections").innerText(), /Swap 0.* · 0%/);
  release.resolve();
  await done.promise;
  await page.waitForLoadState("networkidle");
  assert.equal(await page.locator("#hw-uptime").innerText(), "Uptime: new host");
});

test("missed polls expire the last hardware sample", async t => {
  const page = await panel(t);
  await page.route("**/status?*", route => route.fulfill({ json: { online: true, reachable: true } }));
  await page.clock.setFixedTime(new Date(Date.now() + 10000));
  await page.locator("[data-on] .readings").waitFor({ state: "hidden" });
  assert.equal(await page.locator("[data-on] .readings").innerText(), "");
});
