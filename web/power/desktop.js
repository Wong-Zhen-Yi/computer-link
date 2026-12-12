"use strict";
// A computer's desktop over WebRTC. Runs on plain http:// so it may only use
// what browsers allow there: no WebCodecs, no async clipboard, no wake lock
// (playing video keeps the screen awake).

const byId = id => document.getElementById(id);
const app = byId("app");
const stage = byId("stage");
const video = byId("video");
const audio = byId("audio");
const pointer = byId("pointer");
const overlay = byId("overlay");
const state = byId("state");
const again = byId("again");
const typing = byId("typing");
const pad = byId("pad");
const keys = byId("keys");
const stats = byId("stats");

const query = new URLSearchParams(location.search);
const target = { address: query.get("address"), port: Number(query.get("port")) };
const name = query.get("name") || "the computer";
document.title = name;

// Covers the uneven gaps between a computer's sound packets.
const SOUND_BUFFER_MS = 60;

const clamp = (n, low, high) => Math.min(high, Math.max(low, n));

// -------------------------------------------------------------- Connection

let pc = null;
let channel = null;
let attempt = 0;
let live = false;
let retryWhenVisible = false;

function show(text, canRetry = false) {
  state.textContent = text;
  again.hidden = !canRetry;
  overlay.hidden = false;
}

function send(message) {
  if (live && channel?.readyState === "open") channel.send(JSON.stringify(message));
}

function hangUp() {
  live = false;
  channel = null;
  pc?.close();
  pc = null;
}

/** `retry`: connect again by itself when the page is next shown. */
function end(why, retry) {
  attempt++;
  hangUp();
  retryWhenVisible = retry;
  show(why, true);
}

function gathered(connection) {
  if (connection.iceGatheringState === "complete") return Promise.resolve();
  return new Promise(resolve => {
    setTimeout(resolve, 1500);
    connection.addEventListener("icegatheringstatechange", () => {
      if (connection.iceGatheringState === "complete") resolve();
    });
  });
}

async function connect() {
  const mine = ++attempt;
  hangUp();
  retryWhenVisible = false;
  show("Connecting to " + name + "…");
  try {
    if (!window.RTCPeerConnection) throw new Error("This browser has WebRTC turned off.");
    await loadMonitors();
    if (mine !== attempt) return;

    const connection = pc = new RTCPeerConnection();
    const input = channel = connection.createDataChannel("input");
    input.binaryType = "arraybuffer";
    input.onmessage = event => { if (mine === attempt) received(event.data); };
    input.onclose = () => { if (mine === attempt) end("Disconnected from " + name + ".", true); };
    connection.onconnectionstatechange = () => {
      if (mine === attempt && connection.connectionState === "failed") {
        end("The connection to " + name + " was lost.", true);
      }
    };
    connection.ontrack = ({ track, receiver }) => {
      // Show frames as they come rather than smoothing them out, but hold
      // sound long enough that a late packet isn't heard. Browsers without
      // these ignore them.
      const hold = track.kind === "video" ? 0 : SOUND_BUFFER_MS;
      receiver.jitterBufferTarget = hold;
      receiver.playoutDelayHint = hold / 1000;
      const element = track.kind === "video" ? video : audio;
      element.srcObject = new MediaStream([track]);
      element.play().catch(() => {});
    };
    connection.addTransceiver("video", { direction: "recvonly" });
    connection.addTransceiver("audio", { direction: "recvonly" });
    const offer = await connection.createOffer();
    offer.sdp = offer.sdp.replace(/useinbandfec=1/g, "useinbandfec=1;stereo=1");
    await connection.setLocalDescription(offer);
    await gathered(connection);
    if (mine !== attempt) return;

    const response = await fetch("/power/desktop/offer", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        ...target,
        monitor: chosen && chosen.index !== null ? chosen.index : null,
        sdp: connection.localDescription.sdp,
      }),
      mode: "same-origin",
      credentials: "omit",
    });
    const answer = await response.text();
    if (!response.ok) throw new Error(answer);
    if (mine !== attempt) return;
    await connection.setRemoteDescription({ type: "answer", sdp: answer });
  } catch (error) {
    if (mine === attempt) end(error.message || "Could not connect.", false);
  }
}

function received(data) {
  if (typeof data !== "string") return showPointer(new DataView(data));
  const message = JSON.parse(data);
  if (message.t === "ready") {
    live = true;
    remote = { width: message.width, height: message.height };
    layout();
    // Bring the pointer to this screen; it may be on another.
    moveTo(cursor.x, cursor.y);
    show("Waiting for the picture…");
  } else if (message.t === "ended") {
    const why = message.why.charAt(0).toUpperCase() + message.why.slice(1);
    end(why, false);
  }
}

// The screen showing: `index` is what the host is asked for, and null its
// default. `screen` is the one it shows, unless it shows them all.
let chosen = null;

async function loadMonitors() {
  if (chosen) return;
  const params = new URLSearchParams(target);
  const response = await fetch("/power/status?" + params);
  if (!response.ok) throw new Error(await response.text());
  const reading = await response.json();
  if (!reading.reachable) throw new Error(name + " isn't hosting. Check that it is awake and Computer Link is running.");
  setSystem(reading.os);
  const screens = reading.displays?.screens ?? [];
  const whole = reading.displays?.whole;
  const choose = screen => {
    // Without a choice, a computer that can't show every screen shows its main
    // one. Asking for that by number misplaces the pointer on Windows hosts
    // that predate the MOUSEEVENTF_VIRTUALDESK fix.
    chosen = { screen, index: !screen || !whole && screen.primary ? null : screen.index };
    showTabs();
    drawScreens(byId("screens"), screens, { current: screen?.index, label: "Show", pick });
    byId("whole").classList.toggle("primary", !screen);
  };
  const pick = screen => {
    byId("screens-sheet").close();
    choose(screen);
    connect();
  };
  // The same choice, one tap away, where there's room for it.
  const showTabs = () => byId("tabs").replaceChildren(...[...screens, ...(whole ? [null] : [])].map(screen => {
    const tab = document.createElement("button");
    tab.type = "button";
    tab.textContent = screen ? screenName(screen) : "All";
    if (screen?.index === chosen.screen?.index) tab.setAttribute("aria-current", "true");
    tab.addEventListener("click", () => { if (screen?.index !== chosen.screen?.index) pick(screen); });
    return tab;
  }));
  byId("whole").hidden = !whole;
  byId("whole").onclick = () => pick(null);
  byId("choose").hidden = screens.length < 2 && !whole;
  const asked = query.get("screen");
  if (screens.length) {
    choose(screens.find(screen => asked !== null && screen.index === Number(asked))
      ?? screens.find(screen => screen.primary) ?? screens[0]);
  } else chosen = { screen: null, index: null };
}

function shown() {
  if (!live) return;
  overlay.hidden = true;
  layout();
}
video.addEventListener("playing", shown);
video.addEventListener("resize", () => {
  if (video.videoWidth) remote = { width: video.videoWidth, height: video.videoHeight };
  layout();
  shown();
});

again.addEventListener("click", connect);
byId("leave").addEventListener("click", () => {
  attempt++;
  hangUp();
  location.href = "/power/#" + target.address;
});
document.addEventListener("visibilitychange", () => {
  if (document.hidden) send({ t: "release" });
  else if (retryWhenVisible) connect();
});
window.addEventListener("pagehide", hangUp);
// Coming back from the page cache after `pagehide`.
window.addEventListener("pageshow", event => { if (event.persisted) connect(); });

// ------------------------------------------------------------- View and zoom

let remote = { width: 1920, height: 1080 };
let zoom = 1;
const view = { x: 0, y: 0, w: 0, h: 0 };
const cursor = { x: 0.5, y: 0.5 };

function layout() {
  app.style.setProperty("--aspect", remote.width / remote.height);
  const width = stage.clientWidth;
  const height = stage.clientHeight;
  const scale = Math.min(width / remote.width, height / remote.height) * zoom;
  view.w = remote.width * scale;
  view.h = remote.height * scale;
  view.x = view.w <= width ? (width - view.w) / 2 : clamp(view.x, width - view.w, 0);
  // Upright, a phone has room to spare: leave it under the picture, for the thumb.
  const above = height > width && height < 800 ? 0.25 : 0.5;
  view.y = view.h <= height ? (height - view.h) * above : clamp(view.y, height - view.h, 0);
  video.style.width = view.w + "px";
  video.style.height = view.h + "px";
  video.style.transform = `translate(${view.x}px, ${view.y}px)`;
  byId("fit").hidden = zoom === 1;
  placePointer();
}

function zoomAt(factor, x, y) {
  const next = clamp(zoom * factor, 1, 6);
  const ratio = next / zoom;
  zoom = next;
  view.x = x - (x - view.x) * ratio;
  view.y = y - (y - view.y) * ratio;
  layout();
}

function pan(dx, dy) {
  view.x += dx;
  view.y += dy;
  layout();
}

byId("fit").addEventListener("click", () => { zoom = 1; layout(); });

/** When zoomed in, keeps the pointer in view. */
function followPointer() {
  if (zoom <= 1) return;
  const margin = 48;
  const x = view.x + cursor.x * view.w;
  const y = view.y + cursor.y * view.h;
  const dx = x < margin ? margin - x : Math.min(0, stage.clientWidth - margin - x);
  const dy = y < margin ? margin - y : Math.min(0, stage.clientHeight - margin - y);
  if (dx || dy) pan(dx, dy);
}

// iOS covers the page with its keyboard instead of resizing it.
function fitViewport() {
  const area = window.visualViewport;
  if (area) {
    app.classList.toggle("covered", window.innerHeight - area.height > 100);
    app.style.height = area.height + "px";
    app.style.top = area.offsetTop + "px";
  }
  window.scrollTo(0, 0);
  layout();
  followPointer();
}
window.visualViewport?.addEventListener("resize", fitViewport);
window.visualViewport?.addEventListener("scroll", fitViewport);
window.addEventListener("resize", fitViewport);
new ResizeObserver(layout).observe(stage);
for (const type of ["gesturestart", "dblclick", "contextmenu"]) {
  document.addEventListener(type, event => event.preventDefault());
}

// ------------------------------------------------------------------ Pointer

// The computer sends its pointer's shape and leaves it out of the picture, so
// it moves here at once. One that can't keeps it in the picture instead.
const shapes = new Map();
let shape = null;

function showPointer(data) {
  const id = data.getBigUint64(1, true);
  if (data.getUint8(0) === 0) {
    const width = data.getUint16(9, true);
    const height = data.getUint16(11, true);
    const pixels = new Uint8ClampedArray(data.buffer, 17);
    shapes.set(id, {
      hotX: data.getUint16(13, true),
      hotY: data.getUint16(15, true),
      image: new ImageData(pixels, width, height),
    });
  }
  shape = shapes.get(id) ?? arrow();
  pointer.width = shape.image.width;
  pointer.height = shape.image.height;
  pointer.getContext("2d").putImageData(shape.image, 0, 0);
  pointer.hidden = false;
  placePointer();
}

function arrow() {
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 24;
  const g = canvas.getContext("2d");
  g.beginPath();
  for (const [x, y] of [[1, 1], [1, 18], [5, 14], [8, 21], [11, 20], [8, 13], [14, 13]]) g.lineTo(x, y);
  g.closePath();
  g.fillStyle = "#000";
  g.strokeStyle = "#fff";
  g.fill();
  g.stroke();
  return { hotX: 1, hotY: 1, image: g.getImageData(0, 0, 24, 24) };
}

function placePointer() {
  if (!shape) return;
  // True to size would be too small to see on a phone.
  const scale = Math.max(view.w / remote.width, 0.6);
  const x = view.x + cursor.x * view.w - shape.hotX * scale;
  const y = view.y + cursor.y * view.h - shape.hotY * scale;
  pointer.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
}

let moveQueued = false;
function moveTo(x, y) {
  cursor.x = clamp(x, 0, 1);
  cursor.y = clamp(y, 0, 1);
  placePointer();
  if (moveQueued) return;
  moveQueued = true;
  requestAnimationFrame(flushMove);
}

function flushMove() {
  if (!moveQueued) return;
  moveQueued = false;
  send({ t: "move", x: cursor.x, y: cursor.y });
}

function button(b, down) {
  flushMove();
  if (down) modifiersDown();
  send({ t: "button", b, down });
  if (!down) modifiersUp();
}

function click(b) {
  button(b, true);
  button(b, false);
}

// ----------------------------------------------------------------- Trackpad

const TAP_MS = 260;
const TAP_SLOP = 10;
const SCROLL_STEP = 28;

const touches = new Map();
let gesture = null;

// An iPad starts with direct touch; a phone's screen is too small for it.
const GESTURES = {
  trackpad: [
    ["Drag", "Move the pointer"],
    ["Tap", "Click"],
    ["Tap, then drag", "Drag something"],
    ["Two-finger tap", "Right-click"],
    ["Two-finger drag", "Scroll"],
    ["Pinch", "Zoom"],
  ],
  touch: [
    ["Tap", "Click there"],
    ["Swipe", "Scroll"],
    ["Hold, then drag", "Drag something"],
    ["Hold, then let go", "Right-click"],
    ["Pinch", "Zoom"],
  ],
};
let mode = null;
try {
  mode = localStorage.getItem("ord-touch-mode");
} catch {
  // Choosing still works without browser storage.
}

// The trackpad shows while it's in use. Hiding it makes the picture take touches.
function setMode(next) {
  mode = next;
  byId("gestures").replaceChildren(...GESTURES[mode].map(([gesture, does]) => {
    const row = document.createElement("div");
    const term = document.createElement("dt");
    term.textContent = gesture;
    const meaning = document.createElement("dd");
    meaning.textContent = does;
    row.append(term, meaning);
    return row;
  }));
  showPad();
}

/** The trackpad makes way for the keyboard. */
function showPad() {
  const pad = mode === "trackpad" && !app.classList.contains("typing");
  app.classList.toggle("pad", pad);
  app.classList.toggle("bare", !pad);
  byId("mode").setAttribute("aria-pressed", pad);
}
byId("mode").addEventListener("click", () => {
  // With the keyboard up, this brings the trackpad back.
  const next = app.classList.contains("typing") || mode === "touch" ? "trackpad" : "touch";
  typing.blur();
  setMode(next);
  try {
    localStorage.setItem("ord-touch-mode", mode);
  } catch {
    // See above.
  }
});
let lastTap = { time: 0, x: 0, y: 0 };

function point(touch) {
  const box = stage.getBoundingClientRect();
  return { x: touch.clientX - box.left, y: touch.clientY - box.top };
}

function middle() {
  let x = 0;
  let y = 0;
  for (const touch of touches.values()) { x += touch.x; y += touch.y; }
  return { x: x / touches.size, y: y / touches.size };
}

function spread() {
  const [a, b] = [...touches.values()];
  return a && b ? Math.hypot(a.x - b.x, a.y - b.y) : 0;
}

for (const surface of [stage, pad]) {
  surface.addEventListener("touchstart", touchStarted, { passive: false });
  surface.addEventListener("touchmove", touchMoved, { passive: false });
  surface.addEventListener("touchend", touchEnded, { passive: false });
  surface.addEventListener("touchcancel", touchEnded, { passive: false });
}

function touchStarted(event) {
  if (event.target.closest("button")) return;
  event.preventDefault();
  pad.toggleAttribute("data-down", event.currentTarget === pad);
  // Sound and, in Low Power Mode, video may only start from a touch.
  if (audio.srcObject && audio.paused) audio.play().catch(() => {});
  if (video.srcObject && video.paused) video.play().catch(() => {});
  for (const touch of event.changedTouches) touches.set(touch.identifier, point(touch));
  if (touches.size === 1 && !gesture) {
    const p = point(event.changedTouches[0]);
    const now = performance.now();
    gesture = { kind: "one", start: now, origin: p, last: p, lastTime: event.timeStamp, moved: false, dragging: false };
    if (mode === "touch") startDirect(event.changedTouches[0].touchType === "stylus");
    // Tap, then touch again and hold, to drag.
    else if (now - lastTap.time < 300 && Math.hypot(p.x - lastTap.x, p.y - lastTap.y) < 48) {
      gesture.dragging = true;
      button("Left", true);
    }
  } else if (touches.size >= 2) {
    if (gesture?.dragging) button("Left", false);
    stopHold();
    if (gesture?.kind !== "many") gesture = { kind: "many", count: 0, start: performance.now(), mode: null };
    gesture.count = Math.max(gesture.count, touches.size);
    const at = middle();
    Object.assign(gesture, { origin: at, last: at, startSpread: spread(), lastSpread: spread(), scrollX: 0, scrollY: 0, pad: event.currentTarget === pad });
  }
}

function touchMoved(event) {
  event.preventDefault();
  for (const touch of event.changedTouches) {
    if (touches.has(touch.identifier)) touches.set(touch.identifier, point(touch));
  }
  if (gesture?.kind === "one") moveOne(point(event.changedTouches[0]), event.timeStamp);
  else if (gesture?.kind === "many" && touches.size >= 2) moveMany();
}

function touchEnded(event) {
  if (event.target.closest("button")) return;
  event.preventDefault();
  for (const touch of event.changedTouches) touches.delete(touch.identifier);
  if (touches.size) return;
  pad.removeAttribute("data-down");
  if (!gesture) return;
  const done = gesture;
  gesture = null;
  stopHold();
  const took = performance.now() - done.start;
  const cancelled = event.type === "touchcancel";
  if (done.kind === "one") {
    if (done.dragging) button("Left", false);
    else if (cancelled) return;
    else if (done.direct) endDirect(done);
    else if (!done.moved && took < TAP_MS) {
      click("Left");
      lastTap = { time: performance.now(), x: done.origin.x, y: done.origin.y };
    }
  } else if (!cancelled && !done.mode && took < 350) {
    if (mode === "touch") pointAt(done.origin);
    click(done.count >= 3 ? "Middle" : "Right");
  }
}

function moveOne(p, time) {
  const g = gesture;
  if (g.direct) return moveDirect(p);
  const dx = p.x - g.last.x;
  const dy = p.y - g.last.y;
  const speed = Math.hypot(dx, dy) / Math.max(1, time - g.lastTime);
  g.last = p;
  g.lastTime = time;
  if (Math.hypot(p.x - g.origin.x, p.y - g.origin.y) > TAP_SLOP) g.moved = true;
  if (!g.moved) return;
  // Faster swipes travel further, like a laptop's trackpad.
  const gain = 1 + clamp((speed - 0.25) * 1.2, 0, 2);
  moveTo(cursor.x + dx * gain / view.w, cursor.y + dy * gain / view.h);
  followPointer();
}

function moveMany() {
  const g = gesture;
  const at = middle();
  const wide = spread();
  if (!g.mode) {
    if (g.count === 2 && Math.abs(wide - g.startSpread) > 24) g.mode = "pinch";
    else if (Math.hypot(at.x - g.origin.x, at.y - g.origin.y) > TAP_SLOP) {
      g.mode = "scroll";
      if (mode === "touch") pointAt(g.origin);
    }
  }
  const dx = at.x - g.last.x;
  const dy = at.y - g.last.y;
  if (g.mode === "pinch" && g.lastSpread > 0) {
    // Pinching on the trackpad zooms in on the pointer.
    if (g.pad) zoomAt(wide / g.lastSpread, view.x + cursor.x * view.w, view.y + cursor.y * view.h);
    else zoomAt(wide / g.lastSpread, at.x, at.y);
    pan(dx, dy);
  } else if (g.mode === "scroll") {
    scroll(g, dx, dy);
  }
  g.last = at;
  g.lastSpread = wide;
}

/** The content follows the fingers. */
function scroll(g, dx, dy) {
  g.scrollX -= dx;
  g.scrollY -= dy;
  const nx = Math.trunc(g.scrollX / SCROLL_STEP);
  const ny = Math.trunc(g.scrollY / SCROLL_STEP);
  if (!nx && !ny) return;
  flushMove();
  send({ t: "scroll", dx: nx, dy: ny });
  g.scrollX -= nx * SCROLL_STEP;
  g.scrollY -= ny * SCROLL_STEP;
}

// ------------------------------------------------------------- Direct touch

// Tap to click there, swipe to scroll, hold to right-click or drag. An Apple
// Pencil presses as soon as it lands, to draw.
const HOLD_MS = 450;
const ring = byId("ring");
let holdTimer = 0;

function pointAt(p) {
  moveTo((p.x - view.x) / view.w, (p.y - view.y) / view.h);
}

function onPicture(p) {
  return p.x >= view.x && p.x <= view.x + view.w && p.y >= view.y && p.y <= view.y + view.h;
}

function startDirect(pencil) {
  const g = gesture;
  Object.assign(g, { direct: true, held: false, scrollX: 0, scrollY: 0, on: onPicture(g.origin) });
  if (!g.on) return;
  if (pencil) {
    g.dragging = true;
    pointAt(g.origin);
    button("Left", true);
    return;
  }
  holdTimer = setTimeout(() => {
    g.held = true;
    pointAt(g.origin);
    ring.style.transform = `translate(${g.origin.x}px, ${g.origin.y}px)`;
    ring.hidden = false;
  }, HOLD_MS);
}

function stopHold() {
  clearTimeout(holdTimer);
  ring.hidden = true;
}

function moveDirect(p) {
  const g = gesture;
  const dx = p.x - g.last.x;
  const dy = p.y - g.last.y;
  g.last = p;
  if (!g.on) return;
  if (g.dragging) return pointAt(p);
  if (!g.moved) {
    if (Math.hypot(p.x - g.origin.x, p.y - g.origin.y) <= TAP_SLOP) return;
    g.moved = true;
    stopHold();
    pointAt(g.origin);
    if (g.held) {
      g.dragging = true;
      button("Left", true);
      return pointAt(p);
    }
  }
  scroll(g, dx, dy);
}

function endDirect(g) {
  if (!g.on || g.moved) return;
  if (g.held) return click("Right");
  // The second tap of a double-click lands exactly where the first did.
  const now = performance.now();
  const twice = now - lastTap.time < 400 && Math.hypot(g.origin.x - lastTap.x, g.origin.y - lastTap.y) < 30;
  const at = twice ? lastTap : g.origin;
  pointAt(at);
  click("Left");
  lastTap = twice ? { time: 0, x: 0, y: 0 } : { time: now, x: at.x, y: at.y };
}

// A mouse or trackpad attached to an iPad points where it is.
const MOUSE = ["Left", "Middle", "Right", "Back", "Forward"];
stage.addEventListener("pointermove", event => {
  if (event.pointerType !== "mouse") return;
  const p = point(event);
  moveTo((p.x - view.x) / view.w, (p.y - view.y) / view.h);
});
stage.addEventListener("pointerdown", event => {
  if (event.pointerType !== "mouse" || event.target.closest("button")) return;
  stage.setPointerCapture(event.pointerId);
  if (audio.srcObject && audio.paused) audio.play().catch(() => {});
  if (MOUSE[event.button]) button(MOUSE[event.button], true);
});
stage.addEventListener("pointerup", event => {
  if (event.pointerType === "mouse" && !event.target.closest("button") && MOUSE[event.button]) button(MOUSE[event.button], false);
});
const wheel = { x: 0, y: 0 };
stage.addEventListener("wheel", event => {
  event.preventDefault();
  const unit = event.deltaMode === 1 ? 33 : 1;
  wheel.x += event.deltaX * unit;
  wheel.y += event.deltaY * unit;
  const dx = Math.trunc(wheel.x / 60);
  const dy = Math.trunc(wheel.y / 60);
  if (dx || dy) send({ t: "scroll", dx, dy });
  wheel.x -= dx * 60;
  wheel.y -= dy * 60;
}, { passive: false });

// ----------------------------------------------------------------- Keyboard

// Tap a modifier for the next key or click; tap it again to keep it held.
const modifiers = new Map();
const pressed = [];

function modifiersDown() {
  for (const code of modifiers.keys()) {
    send({ t: "key", code, down: true });
    pressed.push(code);
  }
}

function modifiersUp() {
  while (pressed.length) send({ t: "key", code: pressed.pop(), down: false });
  for (const [code, held] of modifiers) if (held === "armed") modifiers.delete(code);
  showModifiers();
}

function showModifiers() {
  for (const key of keys.querySelectorAll("[data-mod]")) key.dataset.state = modifiers.get(key.dataset.mod) ?? "";
}

function tapKey(code, extra = []) {
  modifiersDown();
  for (const mod of extra) send({ t: "key", code: mod, down: true });
  send({ t: "key", code, down: true });
  send({ t: "key", code, down: false });
  for (const mod of extra) send({ t: "key", code: mod, down: false });
  modifiersUp();
}

function letterCode(ch) {
  if (/^[a-z]$/i.test(ch)) return "Key" + ch.toUpperCase();
  if (/^[0-9]$/.test(ch)) return "Digit" + ch;
  return { " ": "Space", "-": "Minus", "=": "Equal", ",": "Comma", ".": "Period", "/": "Slash", "`": "Backquote", "[": "BracketLeft", "]": "BracketRight" }[ch];
}

function typeText(text) {
  let run = "";
  const flush = () => {
    if (run) send({ t: "text", text: run });
    run = "";
  };
  for (const ch of text) {
    // Ctrl+C and the like need the key, not the character.
    const code = ch === "\n" ? "Enter" : ch === "\t" ? "Tab" : modifiers.size ? letterCode(ch) : null;
    if (code) {
      flush();
      tapKey(code);
    } else run += ch;
    if (run.length > 1000) flush();
  }
  flush();
}

// The field always holds something, so Backspace has something to delete.
const SENTINEL = " ";
let typed = SENTINEL;
function resetTyping() {
  typing.value = typed = SENTINEL;
  typing.setSelectionRange(1, 1);
}

byId("keyboard").addEventListener("click", () => {
  if (document.activeElement === typing) return typing.blur();
  resetTyping();
  typing.focus({ preventScroll: true });
});
byId("done").addEventListener("click", () => typing.blur());
// Without this, touching a button closes the on-screen keyboard.
for (const buttons of [keys, byId("bar")]) buttons.addEventListener("mousedown", event => event.preventDefault());
function showTyping(on) {
  keys.hidden = !on;
  app.classList.toggle("typing", on);
  byId("keyboard").setAttribute("aria-pressed", on);
  showPad();
}
typing.addEventListener("focus", () => showTyping(true));
typing.addEventListener("blur", () => {
  showTyping(false);
  modifiers.clear();
  showModifiers();
});

let composing = false;
typing.addEventListener("compositionstart", () => { composing = true; });
typing.addEventListener("compositionend", () => { composing = false; });

const NAMED = /^(Backspace|Enter|Tab|Escape|Delete|Home|End|PageUp|PageDown|Arrow(Left|Right|Up|Down)|F\d\d?)$/;
// On the page, so an iPad's hardware keyboard works without the field.
document.addEventListener("keydown", event => {
  if (!live || event.isComposing || event.keyCode === 229) return;
  if (document.querySelector("dialog[open]")) return;
  const extra = [];
  if (event.ctrlKey) extra.push("ControlLeft");
  if (event.altKey) extra.push("AltLeft");
  if (event.metaKey) extra.push(M);
  const combo = extra.length > 0;
  if (event.shiftKey) extra.push("ShiftLeft");
  if (NAMED.test(event.key)) {
    event.preventDefault();
    tapKey(event.key, extra);
  } else if (combo && event.key.length === 1) {
    // Let the browser paste into the field, which types it.
    if ((event.metaKey || event.ctrlKey) && event.key === "v" && event.target === typing) return;
    // Option makes symbols on Apple keyboards.
    if (event.altKey && !event.ctrlKey && !event.metaKey && !letterCode(event.key)) return;
    const code = event.code || letterCode(event.key);
    if (!code) return;
    event.preventDefault();
    tapKey(code, extra);
  } else if (event.target !== typing && event.key.length === 1) {
    event.preventDefault();
    typeText(event.key);
  }
});

// Everything else arrives as edits to the field: send what changed.
typing.addEventListener("input", () => {
  const value = typing.value;
  let same = 0;
  while (same < typed.length && same < value.length && typed[same] === value[same]) same++;
  for (let i = same; i < typed.length; i++) tapKey("Backspace");
  if (value.length > same) typeText(value.slice(same));
  typed = value;
  if (!composing && (value.length === 0 || value.length > 64)) resetTyping();
});

for (const key of keys.querySelectorAll("[data-mod]")) {
  key.addEventListener("click", () => {
    const code = key.dataset.mod;
    const held = modifiers.get(code);
    if (!held) modifiers.set(code, "armed");
    else if (held === "armed") modifiers.set(code, "locked");
    else modifiers.delete(code);
    showModifiers();
  });
}
for (const key of keys.querySelectorAll("[data-key]")) {
  key.addEventListener("click", () => tapKey(key.dataset.key));
}

// ------------------------------------------------------------------- Sheets

for (const [opener, id] of [["choose", "screens-sheet"], ["more", "more-sheet"]]) {
  const sheet = byId(id);
  byId(opener).addEventListener("click", () => {
    sheet.showModal();
    // Safari marks the first button as focused otherwise.
    document.activeElement?.blur();
  });
  sheet.addEventListener("click", event => {
    const box = sheet.getBoundingClientRect();
    const inside = event.clientX >= box.left && event.clientX <= box.right && event.clientY >= box.top && event.clientY <= box.bottom;
    if (event.target === sheet && !inside) sheet.close();
  });
}

const C = "ControlLeft";
const A = "AltLeft";
const S = "ShiftLeft";
// winit's name for what browsers call MetaLeft.
const M = "SuperLeft";
const COMMON = mod => [
  ["Copy", "KeyC", mod], ["Paste", "KeyV", mod], ["Cut", "KeyX", mod], ["Undo", "KeyZ", mod],
];
const SHORTCUTS = {
  macos: [
    ...COMMON(M),
    ["Switch app", "Tab", M], ["Spotlight", "Space", M], ["Mission Control", "ArrowUp", C],
    ["Close window", "KeyW", M], ["Quit app", "KeyQ", M], ["Force quit", "Escape", M, A], ["Lock", "KeyQ", C, M],
  ],
  windows: [
    ...COMMON(C),
    ["Switch window", "Tab", A], ["Close window", "F4", A], ["Show desktop", "KeyD", M], ["File Explorer", "KeyE", M],
    ["Task Manager", "Escape", C, S], ["Run", "KeyR", M], ["Snip", "KeyS", M, S],
  ],
  linux: [
    ...COMMON(C),
    ["Switch window", "Tab", A], ["Close window", "F4", A], ["Terminal", "KeyT", C, A],
    ["Show desktop", "KeyD", M], ["Find", "KeyF", C],
  ],
};

/** Names the keys and shortcuts for the computer's system. */
function setSystem(os) {
  const label = (mod, text) => { keys.querySelector(`[data-mod="${mod}"]`).textContent = text; };
  if (os === "macos") {
    label(A, "Option");
    label(M, "Cmd");
  } else if (os === "linux") label(M, "Super");
  byId("shortcuts").replaceChildren(...(SHORTCUTS[os] ?? COMMON(C)).map(([text, code, ...mods]) => {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = text;
    button.addEventListener("click", () => {
      byId("more-sheet").close();
      tapKey(code, mods);
    });
    return button;
  }));
}

// -------------------------------------------------------------------- Stats

let before = null;
let soundBefore = null;
async function showStats() {
  if (stats.hidden || !pc) return;
  let pair = null;
  let picture = null;
  let sound = null;
  for (const report of (await pc.getStats()).values()) {
    if (report.type === "candidate-pair" && report.nominated && report.state === "succeeded") pair = report;
    if (report.type === "inbound-rtp" && report.kind === "video") picture = report;
    if (report.type === "inbound-rtp" && report.kind === "audio") sound = report;
  }
  if (!picture) return;
  if (before && picture.timestamp > before.timestamp) {
    const seconds = (picture.timestamp - before.timestamp) / 1000;
    const since = field => (picture[field] ?? 0) - (before[field] ?? 0);
    const shownFrames = Math.max(1, since("framesDecoded"));
    const mean = (total, count) => Math.round(1000 * since(total) / Math.max(1, count));
    stats.textContent = [
      `${picture.frameWidth}×${picture.frameHeight}`,
      `${Math.round(since("framesDecoded") / seconds)} fps`,
      `${(since("bytesReceived") * 8 / seconds / 1e6).toFixed(1)} Mbit/s`,
      `rtt ${Math.round(1000 * (pair?.currentRoundTripTime ?? 0))} ms`,
      `buffer ${mean("jitterBufferDelay", since("jitterBufferEmittedCount"))} ms`,
      `decode ${mean("totalDecodeTime", shownFrames)} ms`,
      `lost ${since("packetsLost")}`,
      ...soundStats(sound),
    ].join(" · ");
  }
  before = picture;
  soundBefore = sound;
}

// How much of the sound the browser had to make up, and how long it waits.
function soundStats(sound) {
  if (!sound || !soundBefore) return [];
  const since = field => (sound[field] ?? 0) - (soundBefore[field] ?? 0);
  const samples = since("totalSamplesReceived");
  const madeUp = samples > 0 ? 100 * since("concealedSamples") / samples : 0;
  const buffer = 1000 * since("jitterBufferDelay") / Math.max(1, since("jitterBufferEmittedCount"));
  return [
    `sound made up ${madeUp.toFixed(1)}%`,
    `sound buffer ${Math.round(buffer)} ms`,
    `sound lost ${since("packetsLost")}`,
  ];
}

byId("info").addEventListener("click", () => {
  stats.hidden = !stats.hidden;
  byId("info").textContent = stats.hidden ? "Show connection stats" : "Hide connection stats";
  byId("more-sheet").close();
});
setInterval(showStats, 1000);

setMode(mode in GESTURES ? mode : Math.min(window.screen.width, window.screen.height) >= 700 ? "touch" : "trackpad");
fitViewport();
connect();
