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
const keys = byId("keys");
const stats = byId("stats");

const query = new URLSearchParams(location.search);
const target = { address: query.get("address"), port: Number(query.get("port")) };
const name = query.get("name") || "the computer";
document.title = name;

const PREF_KEY = "ord-desktop-prefs:" + (target.address || "");
let prefs = { profile: "work", fps: "auto", viewOnly: false, muted: false, contrast: false, color: false, strength: "subtle" };
try {
  prefs = { ...prefs, ...(JSON.parse(localStorage.getItem(PREF_KEY)) || {}) };
} catch {}
function savePrefs() {
  try { localStorage.setItem(PREF_KEY, JSON.stringify(prefs)); } catch {}
}

let toastTimer = 0;
function deskToast(msg) {
  const el = byId("desk-toast");
  clearTimeout(toastTimer);
  el.textContent = msg;
  el.hidden = !msg;
  if (msg) toastTimer = setTimeout(() => { el.hidden = true; }, 3500);
}

function applyPictureFilter() {
  const parts = [];
  if (prefs.contrast) parts.push(prefs.strength === "strong" ? "contrast(1.08)" : "contrast(1.025)");
  if (prefs.color) parts.push(prefs.strength === "strong" ? "saturate(1.12)" : "saturate(1.04)");
  video.style.filter = parts.join(" ");
}

function applyMute() {
  audio.muted = !!prefs.muted;
  const btn = byId("opt-sound");
  if (btn) {
    btn.textContent = prefs.muted ? "Muted" : "On";
    btn.setAttribute("aria-pressed", String(!prefs.muted));
  }
  const barBtn = byId("bar-mute");
  if (barBtn) barBtn.setAttribute("aria-pressed", String(!!prefs.muted));
}

// Covers the uneven gaps between a computer's sound packets.
const SOUND_BUFFER_MS = 60;

const clamp = (n, low, high) => Math.min(high, Math.max(low, n));

// -------------------------------------------------------------- Connection

const RETRY_DELAYS = [1000, 2000, 4000, 8000, 15_000];
const START_WITHIN = 45_000;
const DISCONNECTED_FOR = 6_000;
const STALLED_FOR = 10_000;
const REPAIR_WITHIN = 5_000;
const MAX_BUFFERED_INPUT = 64 * 1024;

let session = null;
let live = false;
let pendingRetry = false;
let retryTimer;
let retries = 0;
let pageSuspended = false;

function show(text, action) {
  state.textContent = text;
  again.hidden = !action;
  if (action) again.textContent = action;
  overlay.hidden = false;
}

function send(message) {
  if (live && !document.hidden && !prefs.viewOnly) sendControl(message);
}

function sendControl(message) {
  const input = session?.channel;
  if (input?.readyState !== "open") return false;
  try {
    if (input.bufferedAmount >= MAX_BUFFERED_INPUT) throw new Error("Input is backed up.");
    input.send(JSON.stringify(message));
    return true;
  } catch {
    failSession("The connection to " + name + " was lost.", true);
    return false;
  }
}

function hangUp() {
  const current = session;
  session = null;
  live = false;
  if (!current) return;
  resetInput();
  current.controller.abort();
  if (current.frameCallback !== null) video.cancelVideoFrameCallback?.(current.frameCallback);
  current.pc?.close();
  video.srcObject = audio.srcObject = null;
  shapes.clear();
  shape = null;
  pointer.hidden = true;
  before = soundBefore = null;
  stats.textContent = "";
}

function failSession(why, retry = false) {
  hangUp();
  pendingRetry = retry && retries < RETRY_DELAYS.length;
  show(pendingRetry ? "Reconnecting to " + name + "…" : why, "Reconnect");
  scheduleRetry();
}

function scheduleRetry() {
  if (!pendingRetry || retryTimer !== undefined || document.hidden || pageSuspended || !navigator.onLine) return;
  retryTimer = setTimeout(() => {
    retryTimer = undefined;
    if (!document.hidden && !pageSuspended && navigator.onLine) void connect(true);
  }, RETRY_DELAYS[retries]);
}

function gathered(connection, signal) {
  if (connection.iceGatheringState === "complete" || signal.aborted) return Promise.resolve();
  return new Promise(resolve => {
    const done = () => {
      clearTimeout(timer);
      connection.removeEventListener("icegatheringstatechange", check);
      signal.removeEventListener("abort", done);
      resolve();
    };
    const check = () => { if (connection.iceGatheringState === "complete") done(); };
    const timer = setTimeout(done, 1500);
    connection.addEventListener("icegatheringstatechange", check);
    signal.addEventListener("abort", done, { once: true });
  });
}

async function connect(retrying = false) {
  clearTimeout(retryTimer);
  retryTimer = undefined;
  pendingRetry = false;
  retries = retrying ? retries + 1 : 0;
  hangUp();
  if (document.hidden || pageSuspended) {
    pendingRetry = true;
    return;
  }
  if (!window.RTCPeerConnection) {
    show("This browser has WebRTC turned off.");
    return;
  }
  show((retrying ? "Reconnecting to " : "Connecting to ") + name + "…");
  const current = session = {
    controller: new AbortController(),
    startedAt: performance.now(),
    frameCallback: null,
    videoTime: 0,
  };
  const { signal } = current.controller;
  try {
    await loadMonitors(signal, retrying);
    if (signal.aborted) return;

    const connection = current.pc = new RTCPeerConnection();
    const input = current.channel = connection.createDataChannel("input");
    input.binaryType = "arraybuffer";
    input.onmessage = event => { if (session === current) received(current, event.data); };
    const disconnected = () => {
      if (session === current) failSession("Disconnected from " + name + ".", true);
    };
    input.onclose = disconnected;
    input.onerror = disconnected;
    connection.onconnectionstatechange = connection.oniceconnectionstatechange = () => {
      if (session === current) checkTransport(current, performance.now());
    };
    connection.ontrack = ({ track, receiver }) => {
      if (signal.aborted) return;
      // Hold sound long enough to cover uneven packet arrivals.
      const hold = track.kind === "video" ? 0 : SOUND_BUFFER_MS;
      receiver.jitterBufferTarget = hold;
      receiver.playoutDelayHint = hold / 1000;
      const element = track.kind === "video" ? video : audio;
      element.srcObject = new MediaStream([track]);
      if (element === video) {
        watchPicture(current);
        if (!document.hidden) playVideo(current);
      } else if (!document.hidden) audio.play().catch(() => {});
    };
    connection.addTransceiver("video", { direction: "recvonly" });
    connection.addTransceiver("audio", { direction: "recvonly" });
    const offer = await connection.createOffer();
    if (signal.aborted) return;
    offer.sdp = offer.sdp.replace(/useinbandfec=1/g, "useinbandfec=1;stereo=1");
    await connection.setLocalDescription(offer);
    await gathered(connection, signal);
    if (signal.aborted) return;

    const answer = await panelRequest("desktop/offer", response => response.text(), {
      signal,
      body: {
        ...target,
        name,
        monitor: chosen.index,
        profile: prefs.profile,
        fps: prefs.fps,
        view_only: prefs.viewOnly,
        sdp: connection.localDescription.sdp,
      },
    });
    if (!signal.aborted) await connection.setRemoteDescription({ type: "answer", sdp: answer });
  } catch (error) {
    if (signal.aborted) return;
    const retry = error.retry ?? (error.status >= 500 || error.status === 408 || error.status === 429 ||
      error.name === "AbortError" || error instanceof TypeError);
    failSession(error.name === "AbortError" ? "The panel took too long to answer."
      : error.message || "Could not connect.", retry);
  }
}

function checkTransport(current, now) {
  const states = [current.pc?.connectionState, current.pc?.iceConnectionState];
  if (states.includes("failed") || states.includes("closed")) {
    failSession("The connection to " + name + " was lost.", true);
    return false;
  }
  if (states.includes("disconnected")) {
    current.disconnectedAt ??= now;
    if (now - current.disconnectedAt >= DISCONNECTED_FOR) {
      failSession("The connection to " + name + " stopped answering.", true);
      return false;
    }
  } else current.disconnectedAt = null;
  return true;
}

let hostGamepadSupported = false;

function received(current, data) {
  if (typeof data !== "string") return showPointer(new DataView(data));
  const message = JSON.parse(data);
  if (message.t === "ready") {
    current.ready = true;
    current.lastFrame ??= performance.now();
    hostGamepadSupported = !!message.gamepad;
    remote = { width: message.width, height: message.height };
    layout();
    if (current.playBlocked) show("Tap to start the picture.", "Play video");
    else if (current.painted) pictureArrived(current);
    else show("Waiting for the picture…");
  } else if (message.t === "clipboard") {
    byId("clip-remote").value = message.text || "";
    deskToast("Copied on " + name);
  } else if (message.t === "ended") {
    const why = message.why.charAt(0).toUpperCase() + message.why.slice(1);
    failSession(why, message.retry === true);
  }
}

function playVideo(current) {
  if (!video.srcObject) return;
  video.play().then(() => {
    if (session !== current || !current.playBlocked) return;
    current.playBlocked = false;
    current.lastFrame = performance.now();
    if (current.ready && !live) show("Waiting for the picture…");
  }).catch(error => {
    if (session !== current || error.name !== "NotAllowedError" || document.hidden) return;
    current.playBlocked = true;
    live = false;
    if (current.ready) show("Tap to start the picture.", "Play video");
  });
}

function pictureArrived(current) {
  const now = performance.now();
  current.lastFrame = now;
  current.painted = true;
  current.repairAt = null;
  current.playBlocked = false;
  if (!current.ready || document.hidden || live) return;
  live = true;
  current.healthySince = now;
  overlay.hidden = true;
  layout();
  moveTo(cursor.x, cursor.y);
}

// Sample one presented frame each second. A connected peer or advancing audio
// alone can leave a stale desktop visible.
function watchPicture(current) {
  if (!video.srcObject || document.hidden) return;
  if (video.requestVideoFrameCallback) {
    if (current.frameCallback !== null) return;
    current.frameCallback = video.requestVideoFrameCallback(() => {
      current.frameCallback = null;
      if (session === current && !document.hidden) pictureArrived(current);
    });
  } else if (video.videoWidth && video.currentTime > current.videoTime) {
    current.videoTime = video.currentTime;
    pictureArrived(current);
  }
}

function checkSession() {
  const current = session;
  if (!current || document.hidden || pageSuspended) return;
  const now = performance.now();
  if (!checkTransport(current, now)) return;
  if (!current.ready && now - current.startedAt >= START_WITHIN) {
    failSession("The desktop took too long to start.", true);
    return;
  }
  watchPicture(current);
  if (!current.ready || current.playBlocked) return;
  if (retries && live && now - current.healthySince >= 15_000) retries = 0;
  if (current.repairAt != null && now - current.repairAt >= REPAIR_WITHIN) {
    failSession("The picture stopped updating.", true);
  } else if (current.repairAt == null && now - current.lastFrame >= STALLED_FOR) {
    live = false;
    current.repairAt = now;
    show("Recovering the picture…");
    releaseInput();
    if (session !== current) return;
    playVideo(current);
    sendControl({ t: "keyframe" });
  }
}

// The screen showing: `index` is what the host is asked for, and null its
// default. `screen` is the one it shows, unless it shows them all.
let chosen = null;

async function loadMonitors(signal, retrying) {
  if (chosen) return;
  const params = new URLSearchParams(target);
  const reading = await panelRequest("status?" + params, response => response.json(), { signal });
  if (signal.aborted) return;
  if (!reading.reachable) {
    const error = new Error(name + " isn't hosting. Check that it is awake and Computer Link is running.");
    error.retry = retrying || reading.reason === "timeout";
    throw error;
  }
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
    void connect();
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

video.addEventListener("resize", () => {
  if (video.videoWidth) remote = { width: video.videoWidth, height: video.videoHeight };
  layout();
});

again.addEventListener("click", () => {
  if (session?.playBlocked) {
    playVideo(session);
    if (audio.srcObject) audio.play().catch(() => {});
  } else void connect();
});
byId("leave").addEventListener("click", () => {
  releaseInput();
  hangUp();
  pendingRetry = false;
  clearTimeout(retryTimer);
  retryTimer = undefined;
  location.href = "/power/#" + target.address;
});

function resume() {
  if (document.hidden || pageSuspended) return;
  if (session) {
    // Give Safari time to present a new frame after restoring the page.
    session.lastFrame = performance.now();
    session.repairAt = null;
    playVideo(session);
    if (audio.srcObject) audio.play().catch(() => {});
    checkSession();
  } else scheduleRetry();
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    live = false;
    releaseInput();
    clearTimeout(retryTimer);
    retryTimer = undefined;
  } else resume();
});
window.addEventListener("online", () => {
  if (!session) scheduleRetry();
});
window.addEventListener("pagehide", () => {
  pageSuspended = true;
  if (session) {
    pendingRetry = true;
    retries = 0;
  }
  clearTimeout(retryTimer);
  retryTimer = undefined;
  releaseInput();
  hangUp();
});
window.addEventListener("pageshow", event => {
  if (!event.persisted) return;
  pageSuspended = false;
  resume();
});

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
  view.y = view.h <= height ? (height - view.h) / 2 : clamp(view.y, height - view.h, 0);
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
const MAX_POINTER_SHAPES = 128;
let shape = null;
let defaultShape;

function showPointer(data) {
  if (data.byteLength < 9) return;
  const id = data.getBigUint64(1, true);
  if (data.getUint8(0) === 0) {
    if (data.byteLength < 17) return;
    const width = data.getUint16(9, true);
    const height = data.getUint16(11, true);
    if (!width || !height || data.byteLength !== 17 + width * height * 4) return;
    const pixels = new Uint8ClampedArray(data.buffer, 17);
    shapes.set(id, {
      hotX: data.getUint16(13, true),
      hotY: data.getUint16(15, true),
      image: new ImageData(pixels, width, height),
    });
  }
  shape = shapes.get(id);
  if (shape) {
    shapes.delete(id);
    shapes.set(id, shape);
    if (shapes.size > MAX_POINTER_SHAPES) shapes.delete(shapes.keys().next().value);
  } else shape = defaultShape ??= arrow();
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

// The whole picture is a trackpad, so nothing takes room from it. An Apple
// Pencil presses where it lands instead, to draw.
const TAP_MS = 260;
const TAP_SLOP = 10;
const SCROLL_STEP = 28;

const touches = new Map();
let gesture = null;

const GESTURES = [
  ["Drag", "Move the pointer"],
  ["Tap", "Click"],
  ["Tap, then drag", "Drag something"],
  ["Two-finger tap", "Right-click"],
  ["Three-finger tap", "Middle-click"],
  ["Two-finger drag", "Scroll"],
  ["Pinch", "Zoom"],
  ["Apple Pencil", "Click and drag where it touches"],
];
byId("gestures").replaceChildren(...GESTURES.map(([gesture, does]) => {
  const row = document.createElement("div");
  const term = document.createElement("dt");
  term.textContent = gesture;
  const meaning = document.createElement("dd");
  meaning.textContent = does;
  row.append(term, meaning);
  return row;
}));
let lastTap = null;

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

stage.addEventListener("touchstart", touchStarted, { passive: false });
stage.addEventListener("touchmove", touchMoved, { passive: false });
stage.addEventListener("touchend", touchEnded, { passive: false });
stage.addEventListener("touchcancel", touchEnded, { passive: false });

function touchStarted(event) {
  if (event.target.closest("button")) return;
  event.preventDefault();
  // Sound and, in Low Power Mode, video may only start from a touch.
  if (audio.srcObject && audio.paused) audio.play().catch(() => {});
  if (session && video.paused) playVideo(session);
  if (!live) return;
  for (const touch of event.changedTouches) touches.set(touch.identifier, point(touch));
  if (touches.size === 1 && !gesture) {
    const p = point(event.changedTouches[0]);
    const now = performance.now();
    gesture = { kind: "one", start: now, origin: p, last: p, lastTime: event.timeStamp, moved: false, dragging: false };
    if (event.changedTouches[0].touchType === "stylus") startPencil();
    // Tap, then touch again and hold, to drag.
    else if (lastTap && now - lastTap.time < 300 && Math.hypot(p.x - lastTap.x, p.y - lastTap.y) < 48) {
      gesture.dragging = true;
      button("Left", true);
    }
  } else if (touches.size >= 2) {
    if (gesture?.dragging) button("Left", false);
    if (gesture?.kind !== "many") gesture = { kind: "many", count: 0, start: performance.now(), mode: null };
    gesture.count = Math.max(gesture.count, touches.size);
    const at = middle();
    Object.assign(gesture, { origin: at, last: at, startSpread: spread(), lastSpread: spread(), scrollX: 0, scrollY: 0 });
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
  if (!gesture) return;
  const done = gesture;
  gesture = null;
  const took = performance.now() - done.start;
  const cancelled = event.type === "touchcancel";
  if (done.kind === "one") {
    if (done.dragging) button("Left", false);
    else if (cancelled) return;
    else if (done.pencil) return;
    else if (!done.moved && took < TAP_MS) {
      click("Left");
      lastTap = { time: performance.now(), x: done.origin.x, y: done.origin.y };
    }
  } else if (!cancelled && !done.mode && took < 350) {
    click(done.count >= 3 ? "Middle" : "Right");
  }
}

function moveOne(p, time) {
  const g = gesture;
  if (g.pencil) {
    if (g.dragging) pointAt(p);
    return;
  }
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
    else if (Math.hypot(at.x - g.origin.x, at.y - g.origin.y) > TAP_SLOP) g.mode = "scroll";
  }
  const dx = at.x - g.last.x;
  const dy = at.y - g.last.y;
  if (g.mode === "pinch" && g.lastSpread > 0) {
    zoomAt(wide / g.lastSpread, at.x, at.y);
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

// ------------------------------------------------------------------ Pencil

function pointAt(p) {
  moveTo((p.x - view.x) / view.w, (p.y - view.y) / view.h);
}

function onPicture(p) {
  return p.x >= view.x && p.x <= view.x + view.w && p.y >= view.y && p.y <= view.y + view.h;
}

function startPencil() {
  const g = gesture;
  g.pencil = true;
  if (!onPicture(g.origin)) return;
  g.dragging = true;
  pointAt(g.origin);
  button("Left", true);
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
  if (audio.srcObject && audio.paused) audio.play().catch(() => {});
  if (session && video.paused) playVideo(session);
  if (!live) return;
  stage.setPointerCapture(event.pointerId);
  if (MOUSE[event.button]) button(MOUSE[event.button], true);
});
stage.addEventListener("pointerup", event => {
  if (event.pointerType === "mouse" && !event.target.closest("button") && MOUSE[event.button]) button(MOUSE[event.button], false);
});
stage.addEventListener("pointercancel", event => {
  if (event.pointerType === "mouse") releaseInput();
});
const wheel = { x: 0, y: 0 };
stage.addEventListener("wheel", event => {
  event.preventDefault();
  if (!live) return;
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

function resetInput() {
  touches.clear();
  gesture = lastTap = null;
  moveQueued = false;
  wheel.x = wheel.y = 0;
  pressed.length = 0;
  modifiers.clear();
  showModifiers();
  composing = false;
  resetTyping();
}

function releaseInput() {
  resetInput();
  sendControl({ t: "release" });
}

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
  if (!live || prefs.viewOnly || event.isComposing || event.keyCode === 229) return;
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

for (const dialog of document.querySelectorAll("dialog")) {
  for (const btn of dialog.querySelectorAll("[data-close]")) {
    btn.addEventListener("click", () => dialog.close());
  }
  if (!("closedBy" in HTMLDialogElement.prototype)) {
    const outside = e => {
      const r = dialog.getBoundingClientRect();
      return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
    };
    let downOutside = false;
    dialog.addEventListener("pointerdown", e => { downOutside = outside(e); });
    dialog.addEventListener("pointerup", e => { if (downOutside && outside(e)) dialog.close(); });
  }
}

for (const [opener, id] of [
  ["choose", "screens-sheet"],
  ["more", "more-sheet"],
  ["view-only", "more-sheet"],
  ["bar-clip", "clip-sheet"],
  ["bar-files", "desk-files-sheet"],
]) {
  const sheet = byId(id);
  byId(opener)?.addEventListener("click", () => {
    sheet.showModal();
  });
}

// Session options wiring
function syncSessionUi() {
  for (const btn of byId("opt-profile").querySelectorAll("button")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.val === prefs.profile));
  }
  for (const btn of byId("opt-fps").querySelectorAll("button")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.val === prefs.fps));
  }
  byId("view-only").hidden = byId("view-note").hidden = !prefs.viewOnly;
  for (const id of ["keyboard", "bar-clip", "open-clip", "shortcuts-title", "shortcuts", "gestures-title", "gestures"]) {
    byId(id).hidden = prefs.viewOnly;
  }
  const vo = byId("opt-viewonly");
  vo.textContent = prefs.viewOnly ? "On" : "Off";
  vo.setAttribute("aria-pressed", String(prefs.viewOnly));
  byId("opt-contrast").setAttribute("aria-pressed", String(prefs.contrast));
  byId("opt-color").setAttribute("aria-pressed", String(prefs.color));
  byId("opt-strength").textContent = prefs.strength === "strong" ? "Strong" : "Subtle";
  applyPictureFilter();
  applyMute();
}

for (const btn of byId("opt-profile").querySelectorAll("button")) {
  btn.addEventListener("click", () => {
    if (prefs.profile === btn.dataset.val) return;
    prefs.profile = btn.dataset.val;
    savePrefs();
    syncSessionUi();
    byId("more-sheet").close();
    void connect();
  });
}
for (const btn of byId("opt-fps").querySelectorAll("button")) {
  btn.addEventListener("click", () => {
    if (prefs.fps === btn.dataset.val) return;
    prefs.fps = btn.dataset.val;
    savePrefs();
    syncSessionUi();
    byId("more-sheet").close();
    void connect();
  });
}
byId("opt-viewonly").addEventListener("click", () => {
  prefs.viewOnly = !prefs.viewOnly;
  savePrefs();
  syncSessionUi();
  byId("more-sheet").close();
  void connect();
});
for (const id of ["opt-sound", "bar-mute"]) {
  byId(id)?.addEventListener("click", () => {
    prefs.muted = !prefs.muted;
    savePrefs();
    applyMute();
  });
}
byId("opt-contrast").addEventListener("click", () => {
  prefs.contrast = !prefs.contrast;
  savePrefs();
  syncSessionUi();
});
byId("opt-color").addEventListener("click", () => {
  prefs.color = !prefs.color;
  savePrefs();
  syncSessionUi();
});
byId("opt-strength").addEventListener("click", () => {
  prefs.strength = prefs.strength === "strong" ? "subtle" : "strong";
  savePrefs();
  syncSessionUi();
});
byId("open-clip").addEventListener("click", () => {
  byId("more-sheet").close();
  byId("clip-sheet").showModal();
});
byId("open-desk-files").addEventListener("click", () => {
  byId("more-sheet").close();
  byId("desk-files-sheet").showModal();
});
byId("disconnect-now").addEventListener("click", () => {
  byId("more-sheet").close();
  byId("leave").click();
});

// Clipboard sheet
const clipStatus = byId("clip-status");
byId("clip-sheet").addEventListener("close", () => { clipStatus.textContent = ""; });
byId("clip-copy-local").addEventListener("click", () => {
  const area = byId("clip-remote");
  if (!area.value) {
    clipStatus.textContent = "Nothing to copy yet.";
    return;
  }
  area.focus();
  area.select();
  let copied = false;
  try { copied = document.execCommand("copy"); } catch {}
  clipStatus.textContent = copied ? "Copied to this device." : "Use Copy on the selected text above.";
});
byId("clip-put").addEventListener("click", () => {
  const text = byId("clip-local").value;
  if (!text) return;
  if (!live || prefs.viewOnly || !sendControl({ t: "clipboard", text })) {
    clipStatus.textContent = "Wait for an interactive connection before sending.";
    return;
  }
  byId("clip-sheet").close();
  deskToast("Sent to " + name + "’s clipboard.");
});
byId("clip-type").addEventListener("click", () => {
  const text = byId("clip-local").value;
  if (!text) return;
  if (!live || prefs.viewOnly) {
    clipStatus.textContent = "Wait for an interactive connection before typing.";
    return;
  }
  byId("clip-sheet").close();
  typeText(text);
});

// In-session file upload
let deskUploadXhr = null;
byId("desk-upload-go").addEventListener("click", async () => {
  const input = byId("desk-upload-input");
  const files = [...(input.files || [])];
  const status = byId("desk-upload-status");
  const prog = byId("desk-upload-prog");
  const cancelBtn = byId("desk-upload-cancel");
  if (!files.length) { status.textContent = "Choose at least one file first."; return; }
  prog.hidden = false;
  cancelBtn.hidden = false;
  input.disabled = true;
  byId("desk-upload-go").disabled = true;
  let sent = 0;
  try {
    for (const file of files) {
      status.textContent = `Sending ${file.name} (${sent + 1}/${files.length})…`;
      prog.value = 0;
      const q = new URLSearchParams({ address: target.address, port: target.port, name: file.name });
      await new Promise((resolve, reject) => {
        const xhr = deskUploadXhr = new XMLHttpRequest();
        xhr.open("POST", "/power/files/upload?" + q);
        xhr.setRequestHeader("Content-Type", "application/octet-stream");
        xhr.upload.onprogress = ev => {
          if (ev.lengthComputable) prog.value = Math.round((ev.loaded / ev.total) * 100);
        };
        xhr.onload = () => xhr.status >= 200 && xhr.status < 300 ? resolve() : reject(new Error(xhr.responseText || "Upload failed"));
        xhr.onerror = () => reject(new Error("Connection lost during upload."));
        xhr.onabort = () => reject(new Error("Upload cancelled."));
        xhr.send(file);
      });
      sent++;
    }
    status.textContent = `Sent ${sent} file${sent === 1 ? "" : "s"}.`;
    input.value = "";
    deskToast(status.textContent);
  } catch (err) {
    status.textContent = err.message || "Upload failed.";
  } finally {
    deskUploadXhr = null;
    prog.hidden = true;
    cancelBtn.hidden = true;
    input.disabled = false;
    byId("desk-upload-go").disabled = false;
  }
});
byId("desk-upload-cancel").addEventListener("click", () => deskUploadXhr?.abort());

// Gamepad API polling (works when browser exposes navigator.getGamepads)
const activePads = new Map();
function pollGamepads() {
  if (typeof navigator.getGamepads !== "function") {
    byId("opt-pad-status").textContent = "Unavailable over HTTP";
    return;
  }
  const pads = navigator.getGamepads() || [];
  let count = 0;
  for (let i = 0; i < Math.min(4, pads.length); i++) {
    const pad = pads[i];
    if (!pad || !pad.connected) {
      if (activePads.has(i)) {
        activePads.delete(i);
        if (live && hostGamepadSupported) send({ t: "padoff", id: i });
      }
      continue;
    }
    count++;
    if (!activePads.has(i)) {
      activePads.set(i, "");
      deskToast("Controller connected");
    }
    if (!live || !hostGamepadSupported || prefs.viewOnly) continue;
    const b = pad.buttons || [];
    const pressed = idx => (b[idx]?.pressed ? 1 : 0);
    // Map Standard Gamepad indices to Xbox 360 bitmask (proto::gamepad_buttons)
    const buttons =
      (pressed(12) ? 0x0001 : 0) | // DPAD_UP
      (pressed(13) ? 0x0002 : 0) | // DPAD_DOWN
      (pressed(14) ? 0x0004 : 0) | // DPAD_LEFT
      (pressed(15) ? 0x0008 : 0) | // DPAD_RIGHT
      (pressed(9)  ? 0x0010 : 0) | // START
      (pressed(8)  ? 0x0020 : 0) | // BACK
      (pressed(10) ? 0x0040 : 0) | // LEFT_THUMB
      (pressed(11) ? 0x0080 : 0) | // RIGHT_THUMB
      (pressed(4)  ? 0x0100 : 0) | // LEFT_SHOULDER
      (pressed(5)  ? 0x0200 : 0) | // RIGHT_SHOULDER
      (pressed(16) ? 0x0400 : 0) | // GUIDE
      (pressed(0)  ? 0x1000 : 0) | // A
      (pressed(1)  ? 0x2000 : 0) | // B
      (pressed(2)  ? 0x4000 : 0) | // X
      (pressed(3)  ? 0x8000 : 0);  // Y
    const axis = v => Math.round(clamp(v || 0, -1, 1) * 32767);
    const trig = idx => Math.round(clamp(b[idx]?.value || 0, 0, 1) * 255);
    const payload = {
      t: "pad",
      id: i,
      buttons,
      lx: axis(pad.axes?.[0]),
      ly: axis(-(pad.axes?.[1] || 0)),
      rx: axis(pad.axes?.[2]),
      ry: axis(-(pad.axes?.[3] || 0)),
      lt: trig(6),
      rt: trig(7),
    };
    const sig = `${buttons},${payload.lx},${payload.ly},${payload.rx},${payload.ry},${payload.lt},${payload.rt}`;
    if (activePads.get(i) !== sig) {
      activePads.set(i, sig);
      send(payload);
    }
  }
  byId("opt-pad-status").textContent = count > 0
    ? (hostGamepadSupported ? `${count} active` : `${count} detected (host unsupported)`)
    : "None detected";
}
function padLoop() {
  if (!document.hidden) pollGamepads();
  requestAnimationFrame(padLoop);
}
requestAnimationFrame(padLoop);
syncSessionUi();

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
  const current = session;
  if (stats.hidden || !current?.pc || current.readingStats) return;
  current.readingStats = true;
  let reports;
  try {
    reports = await current.pc.getStats();
  } catch {
    return;
  } finally {
    current.readingStats = false;
  }
  if (current !== session || stats.hidden || document.hidden) return;
  let pair = null;
  let picture = null;
  let sound = null;
  for (const report of reports.values()) {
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
setInterval(() => {
  checkSession();
  if (!document.hidden) void showStats();
}, 1000);

fitViewport();
void connect();
