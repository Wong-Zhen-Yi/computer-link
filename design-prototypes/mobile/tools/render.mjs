// Renders each .frame of prototypes.html to <out>/<id>.png.
// usage: node render.mjs <prototypes.html> <out dir>
import { chromium } from "playwright-core";
import { writeFileSync, mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { desktopSvg } from "./desktop.mjs";

const [html, out] = process.argv.slice(2).map(p => resolve(p));
mkdirSync(out, { recursive: true });
writeFileSync(join(dirname(html), "desktop.svg"), desktopSvg(1920, 1080));
const browser = await chromium.launch({ executablePath: process.env.CHROME ?? "/usr/bin/google-chrome" });
const page = await browser.newPage({ viewport: { width: 1400, height: 900 }, deviceScaleFactor: 2 });
await page.goto("file://" + html);
await page.waitForLoadState("networkidle");
for (const frame of await page.locator(".frame").all()) {
  const id = await frame.getAttribute("id");
  await frame.screenshot({ path: join(out, id + ".png") });
  console.log("rendered", id);
}
await browser.close();
