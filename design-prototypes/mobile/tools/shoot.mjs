// Screenshots of the phone panel and the phone desktop, with mocked data.
// usage: node shoot.mjs <web root> <out dir> (ONLY=<part of a name> for some)
import { chromium } from "playwright-core";
import { readFileSync, mkdirSync } from "node:fs";
import { join, extname } from "node:path";
import { desktopSvg } from "./desktop.mjs";

const [root, out] = process.argv.slice(2);
mkdirSync(out, { recursive: true });

const ORIGIN = "http://100.86.235.83:47821";
const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".png": "image/png" };

const SCREENS = [
  { index: 0, name: "HDMI-0", x: 0, y: 0, width: 1920, height: 1080, primary: true },
  { index: 1, name: "DP-1", x: 1920, y: -180, width: 2560, height: 1440, primary: false },
];
const DEVICES = [
  { address: "100.86.235.83", name: "Room-PC", online: true, port: 47820 },
  { address: "100.71.2.40", name: "MacBook", online: true, port: 47820 },
  { address: "100.90.11.7", name: "rbn", online: false, port: 47820 },
];
function status(address) {
  if (address === "100.71.2.40") return { online: true, reachable: false };
  if (address === "100.90.11.7") return { online: false, reachable: false };
  return {
    online: true, reachable: true, busy: false, os: "windows",
    displays: { screens: SCREENS, whole: true },
    load: { cpu_percent: 23, cpu_celsius: 51, gpu_percent: 64, gpu_celsius: 67 },
    hardware: { memory_used: 21.4e9, memory_total: 34.3e9, power_watts: 212 },
  };
}

async function serve(route) {
  const url = new URL(route.request().url());
  const path = url.pathname;
  const json = body => route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
  if (path === "/power/" || path === "/power") return route.fulfill({ contentType: "text/html", body: readFileSync(join(root, "power/index.html")) });
  if (path === "/power/desktop") return route.fulfill({ contentType: "text/html", body: readFileSync(join(root, "power/desktop.html")) });
  if (path === "/power/devices") return json(DEVICES);
  if (path === "/power/status") return json(status(url.searchParams.get("address")));
  if (path === "/power/picture") {
    const screen = SCREENS[Number(url.searchParams.get("screen") ?? 0)];
    return route.fulfill({ contentType: "image/svg+xml", body: desktopSvg(screen.width, screen.height, screen.index ? "#3c2a5c" : "#1b3a5c") });
  }
  if (path === "/power/desktop/offer") return; // Left hanging: the page stays on "Connecting…".
  if (path === "/power/icon.png") return route.fulfill({ status: 404 });
  const file = join(root, path.replace(/^\//, ""));
  return route.fulfill({ contentType: TYPES[extname(file)] ?? "application/octet-stream", body: readFileSync(file) });
}

const IOS_UA = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const IPAD_UA = IOS_UA.replace("iPhone; CPU iPhone OS", "iPad; CPU OS");
export const DEVICE = {
  iphone: { viewport: { width: 390, height: 664 }, ua: IOS_UA, screen: { width: 390, height: 844 } },
  "iphone-land": { viewport: { width: 750, height: 340 }, ua: IOS_UA, screen: { width: 844, height: 390 } },
  ipad: { viewport: { width: 1194, height: 760 }, ua: IPAD_UA, screen: { width: 1194, height: 834 } },
  "ipad-portrait": { viewport: { width: 834, height: 1110 }, ua: IPAD_UA, screen: { width: 834, height: 1194 } },
};

const browser = await chromium.launch({ executablePath: process.env.CHROME ?? "/usr/bin/google-chrome", args: ["--autoplay-policy=no-user-gesture-required"] });

async function open(device, path, { mode } = {}) {
  const d = DEVICE[device];
  const context = await browser.newContext({
    viewport: d.viewport, screen: d.screen, deviceScaleFactor: 2, isMobile: true, hasTouch: true, userAgent: d.ua,
  });
  await context.addInitScript(m => { if (m) localStorage.setItem("ord-touch-mode", m); }, mode ?? null);
  await context.route(ORIGIN + "/**", serve);
  const page = await context.newPage();
  await page.goto(ORIGIN + path);
  return page;
}

async function panel(device, name, after) {
  const page = await open(device, "/power/#100.86.235.83");
  await page.waitForSelector(".card[data-on] .screen img", { timeout: 8000 }).catch(() => {});
  await page.waitForTimeout(400);
  if (after) await after(page);
  await page.screenshot({ path: join(out, name + ".png") });
  await page.context().close();
}

// Puts a made-up desktop in the video and hides "Connecting…".
async function goLive(page) {
  await page.evaluate(async svg => {
    const image = new Image();
    image.src = "data:image/svg+xml;charset=utf-8," + encodeURIComponent(svg);
    await image.decode();
    const canvas = document.createElement("canvas");
    canvas.width = 1920;
    canvas.height = 1080;
    const g = canvas.getContext("2d");
    const draw = () => { g.drawImage(image, 0, 0); requestAnimationFrame(draw); };
    draw();
    const video = document.getElementById("video");
    video.srcObject = canvas.captureStream(30);
    await video.play();
    live = true;
    remote = { width: 1920, height: 1080 };
    shape = arrow();
    pointer.width = pointer.height = 24;
    pointer.getContext("2d").putImageData(shape.image, 0, 0);
    pointer.hidden = false;
    cursor.x = 0.46;
    cursor.y = 0.4;
    overlay.hidden = true;
    layout();
  }, desktopSvg(1920, 1080));
  await page.waitForTimeout(500);
}

async function desktop(device, name, { mode, live = true, after } = {}) {
  const page = await open(device, "/power/desktop?address=100.86.235.83&port=47820&name=Room-PC", { mode });
  await page.waitForSelector("#tabs button", { timeout: 8000 }).catch(() => {});
  if (live) await goLive(page);
  if (after) await after(page);
  await page.waitForTimeout(300);
  await page.screenshot({ path: join(out, name + ".png") });
  await page.context().close();
}

const keyboardUp = page => page.evaluate(() => { showTyping(true); });
const tap = selector => page => page.locator(selector).first().click();

const only = process.env.ONLY;
const shots = [
  ["01-panel-iphone", () => panel("iphone", "01-panel-iphone")],
  ["02-panel-iphone-offline", () => panel("iphone", "02-panel-iphone-offline", async p => { await p.locator("#tabs button", { hasText: "rbn" }).click(); await p.waitForTimeout(900); })],
  ["03-panel-iphone-not-hosting", () => panel("iphone", "03-panel-iphone-not-hosting", async p => { await p.locator("#tabs button", { hasText: "MacBook" }).click(); await p.waitForTimeout(900); })],
  ["04-panel-iphone-confirm", () => panel("iphone", "04-panel-iphone-confirm", tap('.card[data-on] [data-action="restart"]'))],
  ["05-panel-iphone-settings", () => panel("iphone", "05-panel-iphone-settings", tap('.card[data-on] [data-action="settings"]'))],
  ["06-panel-iphone-landscape", () => panel("iphone-land", "06-panel-iphone-landscape")],
  ["07-panel-ipad", () => panel("ipad", "07-panel-ipad")],
  ["08-desktop-iphone-connecting", () => desktop("iphone", "08-desktop-iphone-connecting", { mode: "trackpad", live: false })],
  ["09-desktop-iphone-trackpad", () => desktop("iphone", "09-desktop-iphone-trackpad", { mode: "trackpad" })],
  ["10-desktop-iphone-touch", () => desktop("iphone", "10-desktop-iphone-touch", { mode: "touch" })],
  ["11-desktop-iphone-keyboard", () => desktop("iphone", "11-desktop-iphone-keyboard", { mode: "trackpad", after: keyboardUp })],
  ["12-desktop-iphone-shortcuts", () => desktop("iphone", "12-desktop-iphone-shortcuts", { mode: "trackpad", after: tap("#more") })],
  ["13-desktop-iphone-landscape-trackpad", () => desktop("iphone-land", "13-desktop-iphone-landscape-trackpad", { mode: "trackpad" })],
  ["14-desktop-iphone-landscape-screens", () => desktop("iphone-land", "14-desktop-iphone-landscape-screens", { mode: "trackpad", after: tap("#choose") })],
  ["15-desktop-ipad-touch", () => desktop("ipad", "15-desktop-ipad-touch", { mode: "touch" })],
  ["16-desktop-ipad-trackpad", () => desktop("ipad", "16-desktop-ipad-trackpad", { mode: "trackpad" })],
  ["17-desktop-ipad-keyboard", () => desktop("ipad", "17-desktop-ipad-keyboard", { mode: "touch", after: keyboardUp })],
  ["18-desktop-ipad-portrait-trackpad", () => desktop("ipad-portrait", "18-desktop-ipad-portrait-trackpad", { mode: "trackpad" })],
];
for (const [name, run] of shots) {
  if (only && !name.includes(only)) continue;
  await run();
  console.log("shot", name);
}
await browser.close();
