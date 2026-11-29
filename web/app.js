"use strict";

// Open Remote Desktop: the phone and tablet web app. The host serves this page
// over HTTPS on its Tailscale name, and streams the desktop over a WebSocket.
// Messages from the host: JSON text (`accepted`, `refused`, `ended`) and
// binary packets [kind u8][timestamp u64 LE][keyframe u8][payload], where kind
// 1 is an H.264 access unit (Annex B) and 2 is one Opus packet.

const $ = (selector) => document.querySelector(selector);
const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

const store = {
  get(key, fallback) {
    try {
      const value = localStorage.getItem(`ord.${key}`);
      return value === null ? fallback : JSON.parse(value);
    } catch {
      return fallback;
    }
  },
  set(key, value) {
    try {
      localStorage.setItem(`ord.${key}`, JSON.stringify(value));
    } catch {
      // Private browsing: settings last for this visit only.
    }
  },
};

const settings = {
  mode: store.get("mode", "trackpad"),
  audio: store.get("audio", true),
  viewOnly: store.get("viewOnly", false),
  stats: store.get("stats", false),
  awake: store.get("awake", true),
};

function saveSetting(key, value) {
  settings[key] = value;
  store.set(key, value);
}

// ---------------------------------------------------------------- Home screen

const home = $("#home");
const notice = $("#notice");
const deviceList = $("#devices");
let hostName = location.hostname.split(".")[0];

function showNotice(text, error = false) {
  notice.textContent = text;
  notice.hidden = !text;
  notice.toggleAttribute("data-error", error);
}

function unsupported() {
  if (!window.isSecureContext) {
    return "Open this page through its https:// address, from the QR code in the ORD app.";
  }
  if (!("VideoDecoder" in window) || !("EncodedVideoChunk" in window)) {
    return "This browser can't decode the desktop video. Use an up-to-date Chrome. On iPhone and iPad, update iOS.";
  }
  return null;
}

const STATES = {
  this: ["Served this page", "Connect"],
  hosting: ["Hosting", "Connect"],
  busy: ["In a session", "Connect"],
  not_hosting: ["Not hosting", null],
  offline: ["Offline", null],
};

async function loadDevices() {
  const refresh = $("#refresh");
  refresh.disabled = true;
  try {
    const response = await fetch("/api/devices", { cache: "no-store" });
    if (!response.ok) throw new Error(`the host answered ${response.status}`);
    const list = await response.json();
    hostName = list.host || hostName;
    $("#host-line").textContent = `Paired with ${hostName} over Tailscale`;
    renderDevices(list.devices);
  } catch (error) {
    deviceList.replaceChildren();
    const row = document.createElement("li");
    row.className = "device placeholder";
    row.textContent = `Could not list your computers: ${error.message}`;
    deviceList.append(row);
  } finally {
    refresh.disabled = false;
  }
}

function renderDevices(devices) {
  const template = $("#device-template");
  deviceList.replaceChildren();
  for (const device of devices) {
    const row = template.content.firstElementChild.cloneNode(true);
    const [text, action] = STATES[device.state] || ["Unknown", null];
    row.dataset.state = device.state;
    row.querySelector(".device-name").textContent = device.name;
    row.querySelector(".device-text").textContent = `${text} · ${osName(device.os)}`;
    const button = row.querySelector(".device-action");
    button.textContent = action || text;
    button.disabled = !action;
    if (device.state === "this") {
      button.addEventListener("click", () => startSession());
    } else {
      button.classList.add("ghost");
      button.addEventListener("click", () => {
        // That host serves its own copy of this page. `connect` starts right away.
        location.href = `${device.url}?connect`;
      });
    }
    deviceList.append(row);
  }
}

function osName(os) {
  return { linux: "Linux", windows: "Windows", macos: "macOS", macOS: "macOS" }[os] || os || "";
}

function bindSettings() {
  for (const radio of document.querySelectorAll('input[name="mode"]')) {
    radio.checked = radio.value === settings.mode;
    radio.addEventListener("change", () => radio.checked && saveSetting("mode", radio.value));
  }
  const toggles = {
    "#set-audio": "audio",
    "#set-view-only": "viewOnly",
    "#set-stats": "stats",
    "#set-awake": "awake",
  };
  for (const [selector, key] of Object.entries(toggles)) {
    const box = $(selector);
    box.checked = settings[key];
    box.addEventListener("change", () => saveSetting(key, box.checked));
  }
}

function installed() {
  return matchMedia("(display-mode: standalone), (display-mode: fullscreen)").matches ||
    navigator.standalone === true;
}

function setupInstall() {
  if (installed()) return;
  const section = $("#install");
  const button = $("#install-button");
  const apple = /iPhone|iPad|iPod/.test(navigator.userAgent) ||
    (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);
  if (apple) {
    $("#install-text").textContent =
      "Tap Share, then Add to Home Screen, to open ORD like an app without the address bar.";
    section.hidden = false;
  }
  let prompt = null;
  window.addEventListener("beforeinstallprompt", (event) => {
    event.preventDefault();
    prompt = event;
    section.hidden = false;
    button.hidden = false;
  });
  button.addEventListener("click", async () => {
    if (!prompt) return;
    prompt.prompt();
    await prompt.userChoice.catch(() => null);
    prompt = null;
    section.hidden = true;
  });
  window.addEventListener("appinstalled", () => (section.hidden = true));
}

// ------------------------------------------------------------- Session state

const session = $("#session");
const canvas = $("#screen");
const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true });
const overlay = $("#status-overlay");
const statusText = $("#status-text");
const statsBox = $("#stats");
const typing = $("#typing");
const keysBar = $("#keys");
const menu = $("#menu");
const help = $("#help");

let ws = null;
let remote = null; // the host's `accepted` message
let failure = null; // why the host ended the session
let leaving = false;
let established = false;
let reconnects = 0;
let hiddenTimer = null;
let wakeLock = null;
let statsTimer = null;
const stats = { frames: 0, bytes: 0 };

// Where the remote screen is drawn, in CSS pixels.
const view = { x: 0, y: 0, w: 0, h: 0 };
let zoom = 1;
let filling = false; // "Fill screen": keep the stream covering the screen across rotations
// The pointer, as a fraction of the remote screen. Used in trackpad mode.
const cursor = { x: 0.5, y: 0.5 };

function setStatus(text, { spinner = true, retry = false } = {}) {
  overlay.hidden = !text;
  if (!text) return;
  statusText.textContent = text;
  $("#spinner").hidden = !spinner;
  $("#retry").hidden = !retry;
}

let toastTimer = null;
function toast(text) {
  const box = $("#toast");
  box.textContent = text;
  box.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (box.hidden = true), 1800);
}

function startSession() {
  const problem = unsupported();
  if (problem) {
    showNotice(problem, true);
    return;
  }
  showNotice("");
  home.hidden = true;
  session.hidden = false;
  document.documentElement.classList.add("in-session");
  history.pushState({ session: true }, "");
  menu.hidden = true;
  help.hidden = true;
  keysPinned = false;
  updateKeysBar();
  $("#act-view-only").checked = settings.viewOnly;
  updateModeLabel();
  if (settings.audio) startAudioContext();
  filling = false;
  zoom = 1;
  updateFitLabel();
  resize();
  reconnects = 0;
  connect();
  if (landscape.matches) onRotate();
}

function connect() {
  leaving = false;
  failure = null;
  established = false;
  remote = null;
  setStatus(`Connecting to ${hostName}…`);
  ws = new WebSocket(`wss://${location.host}/ws`);
  ws.binaryType = "arraybuffer";
  const socket = ws;
  ws.onmessage = (event) => {
    if (socket !== ws) return;
    if (typeof event.data === "string") onText(JSON.parse(event.data));
    else onBinary(event.data);
  };
  ws.onclose = () => socket === ws && onClosed();
}

function onText(message) {
  switch (message.t) {
    case "accepted":
      remote = message;
      established = true;
      reconnects = 0;
      fit();
      setStatus("Starting video…");
      setupAudioDecoder();
      keepAwake();
      startStats();
      if (!store.get("seenHelp", false)) {
        store.set("seenHelp", true);
        showHelp();
      }
      break;
    case "refused":
    case "ended":
      failure = message.message;
      break;
  }
}

function onBinary(buffer) {
  if (buffer.byteLength < 10) return;
  const header = new DataView(buffer);
  const kind = header.getUint8(0);
  const timestamp = Number(header.getBigUint64(1, true));
  const keyframe = header.getUint8(9) === 1;
  const data = new Uint8Array(buffer, 10);
  stats.bytes += buffer.byteLength;
  if (kind === 1) onVideo(timestamp, keyframe, data);
  else if (kind === 2) onAudio(timestamp, data);
}

function onClosed() {
  stopMedia();
  if (leaving) return;
  if (failure) {
    setStatus(capitalize(failure), { spinner: false, retry: true });
    return;
  }
  if (established && reconnects < 3) {
    reconnects += 1;
    setStatus(`Connection lost. Reconnecting (${reconnects} of 3)…`);
    setTimeout(() => !leaving && connect(), 800 * reconnects);
    return;
  }
  setStatus(
    `Could not reach ORD on ${hostName}. Check that Tailscale is connected on this phone.`,
    { spinner: false, retry: true },
  );
}

function capitalize(text) {
  return text ? text[0].toUpperCase() + text.slice(1) : text;
}

function leave() {
  leaving = true;
  if (ws) {
    send({ t: "release" });
    ws.close();
    ws = null;
  }
  stopMedia();
  hideKeyboard();
  session.hidden = true;
  home.hidden = false;
  document.documentElement.classList.remove("in-session");
  fullscreenArmed = false;
  autoFullscreen = false;
  if (fullscreenElement()) exitFullscreen().catch(() => {});
  if (history.state?.session) history.back();
  loadDevices();
}

function send(message) {
  if (ws && ws.readyState === WebSocket.OPEN && remote) ws.send(JSON.stringify(message));
}

function input(message) {
  if (!settings.viewOnly) send(message);
}

// ------------------------------------------------------------------- Video

let decoder = null;
let configuring = false;
let waitingForKey = true;
let latestFrame = null;
let drawPending = false;
let decoderFailures = 0;

function codecFromKeyframe(data) {
  // Find the sequence parameter set: profile, constraints and level.
  for (let i = 0; i + 4 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1 && (data[i + 3] & 0x1f) === 7) {
      const hex = (b) => b.toString(16).padStart(2, "0");
      return `avc1.${hex(data[i + 4])}${hex(data[i + 5])}${hex(data[i + 6])}`;
    }
  }
  return null;
}

async function configureDecoder(timestamp, keyframe) {
  configuring = true;
  const codec = codecFromKeyframe(keyframe);
  const candidates = [];
  for (const name of [codec, "avc1.640033", "avc1.4d0033", "avc1.42e01f"]) {
    if (!name) continue;
    for (const hardwareAcceleration of ["prefer-hardware", "no-preference"]) {
      candidates.push({ codec: name, optimizeForLatency: true, hardwareAcceleration });
    }
  }
  try {
    for (const config of candidates) {
      const support = await VideoDecoder.isConfigSupported(config).catch(() => null);
      if (!support?.supported) continue;
      decoder = new VideoDecoder({ output: onFrame, error: onDecoderError });
      decoder.configure(config);
      decoder.decode(new EncodedVideoChunk({ type: "key", timestamp, data: keyframe }));
      waitingForKey = false;
      return;
    }
    failure = `this device can't decode the host's video (${codec || "H.264"})`;
    ws?.close();
  } finally {
    configuring = false;
  }
}

function onVideo(timestamp, keyframe, data) {
  if (!decoder || decoder.state !== "configured") {
    if (keyframe && !configuring && remote) configureDecoder(timestamp, data.slice());
    return;
  }
  if (waitingForKey && !keyframe) return;
  // Too far behind: skip to the next keyframe instead of building up delay.
  if (decoder.decodeQueueSize > 3) {
    if (!waitingForKey) send({ t: "keyframe" });
    waitingForKey = true;
    return;
  }
  waitingForKey = false;
  try {
    decoder.decode(new EncodedVideoChunk({ type: keyframe ? "key" : "delta", timestamp, data }));
  } catch (error) {
    onDecoderError(error);
  }
}

function onDecoderError(error) {
  console.warn("video decoder", error);
  try {
    decoder?.close();
  } catch {
    // Already closed.
  }
  decoder = null;
  waitingForKey = true;
  decoderFailures += 1;
  if (decoderFailures > 5) {
    failure = "the video decoder keeps failing on this device";
    ws?.close();
    return;
  }
  send({ t: "keyframe" });
}

function onFrame(frame) {
  latestFrame?.close();
  latestFrame = frame;
  stats.frames += 1;
  if (!overlay.hidden && remote && !failure) setStatus(null);
  scheduleDraw();
}

function scheduleDraw() {
  if (drawPending) return;
  drawPending = true;
  requestAnimationFrame(draw);
}

function draw() {
  drawPending = false;
  const dpr = window.devicePixelRatio || 1;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.fillStyle = "#000";
  ctx.fillRect(0, 0, canvas.clientWidth, canvas.clientHeight);
  if (!latestFrame) return;
  ctx.imageSmoothingQuality = zoom > 1.5 ? "low" : "high";
  ctx.drawImage(latestFrame, view.x, view.y, view.w, view.h);
  if (settings.mode === "trackpad") drawCursor();
}

function drawCursor() {
  const { x, y } = toScreen(cursor.x, cursor.y);
  ctx.save();
  ctx.translate(x, y);
  ctx.beginPath();
  ctx.moveTo(0, 0);
  ctx.lineTo(0, 17);
  ctx.lineTo(4.5, 13);
  ctx.lineTo(8, 20);
  ctx.lineTo(10.5, 19);
  ctx.lineTo(7, 12);
  ctx.lineTo(12.5, 12);
  ctx.closePath();
  ctx.fillStyle = "rgba(255,255,255,0.92)";
  ctx.strokeStyle = "rgba(0,0,0,0.85)";
  ctx.lineWidth = 1.2;
  ctx.fill();
  ctx.stroke();
  ctx.restore();
}

function stopMedia() {
  try {
    if (decoder && decoder.state !== "closed") decoder.close();
  } catch {
    // Already closed.
  }
  decoder = null;
  waitingForKey = true;
  decoderFailures = 0;
  try {
    if (audioDecoder && audioDecoder.state !== "closed") audioDecoder.close();
  } catch {
    // Already closed.
  }
  audioDecoder = null;
  clearInterval(statsTimer);
  statsBox.hidden = true;
  releaseWakeLock();
}

// ------------------------------------------------------------------- Audio

let audioContext = null;
let audioDecoder = null;
let playhead = 0;

function startAudioContext() {
  // Must happen during a tap, or the browser keeps the audio muted.
  try {
    audioContext ??= new AudioContext({ latencyHint: "interactive", sampleRate: 48000 });
    audioContext.resume().catch(() => {});
  } catch {
    audioContext = null;
  }
}

function setupAudioDecoder() {
  if (!settings.audio || !remote?.audio || !("AudioDecoder" in window)) return;
  startAudioContext();
  if (!audioContext) return;
  audioDecoder = new AudioDecoder({
    output: playAudio,
    error: (error) => {
      console.warn("audio decoder", error);
      audioDecoder = null;
    },
  });
  audioDecoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });
  playhead = 0;
}

function onAudio(timestamp, data) {
  if (!audioDecoder || audioDecoder.state !== "configured") return;
  try {
    audioDecoder.decode(new EncodedAudioChunk({ type: "key", timestamp, data }));
  } catch (error) {
    console.warn("audio packet", error);
  }
}

function playAudio(audio) {
  try {
    const frames = audio.numberOfFrames;
    const buffer = audioContext.createBuffer(audio.numberOfChannels, frames, audio.sampleRate);
    for (let channel = 0; channel < audio.numberOfChannels; channel++) {
      const plane = new Float32Array(frames);
      audio.copyTo(plane, { planeIndex: channel, format: "f32-planar" });
      buffer.copyToChannel(plane, channel);
    }
    const now = audioContext.currentTime;
    // Keep a small cushion. If audio fell behind or ran ahead, start over.
    if (playhead < now + 0.01 || playhead > now + 0.25) playhead = now + 0.04;
    const source = audioContext.createBufferSource();
    source.buffer = buffer;
    source.connect(audioContext.destination);
    source.start(playhead);
    playhead += buffer.duration;
  } finally {
    audio.close();
  }
}

// ------------------------------------------------------------ View and zoom

function resize() {
  const dpr = window.devicePixelRatio || 1;
  canvas.width = Math.round(canvas.clientWidth * dpr);
  canvas.height = Math.round(canvas.clientHeight * dpr);
  if (filling) centreFill();
  else clampView();
  scheduleDraw();
}

function fitted() {
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  const rw = remote?.width || 16;
  const rh = remote?.height || 9;
  const scale = Math.min(width / rw, height / rh);
  return { w: rw * scale, h: rh * scale, width, height };
}

function clampView() {
  const { w, h, width, height } = fitted();
  view.w = w * zoom;
  view.h = h * zoom;
  view.x = view.w <= width ? (width - view.w) / 2 : clamp(view.x, width - view.w, 0);
  view.y = view.h <= height ? (height - view.h) / 2 : clamp(view.y, height - view.h, 0);
}

function fit() {
  filling = false;
  zoom = 1;
  clampView();
  scheduleDraw();
  updateFitLabel();
}

/** The zoom at which the stream covers the whole screen, cropping the overflow. */
function fillZoom() {
  const { w, h, width, height } = fitted();
  return clamp(Math.max(width / w, height / h), 1, 6);
}

/** Zoom so the stream covers the screen, centred, like a video set to fill. */
function fill() {
  filling = true;
  centreFill();
  scheduleDraw();
  updateFitLabel();
}

function centreFill() {
  zoom = fillZoom();
  const { w, h, width, height } = fitted();
  view.x = (width - w * zoom) / 2;
  view.y = (height - h * zoom) / 2;
  clampView();
}

function updateFitLabel() {
  const zoomed = zoom > 1.01;
  $("#fit-label").textContent = zoomed ? "Fit screen" : "Fill screen";
}

function zoomAt(factor, px, py) {
  filling = false;
  const next = clamp(zoom * factor, 1, 6);
  const f = next / zoom;
  zoom = next;
  view.x = px - (px - view.x) * f;
  view.y = py - (py - view.y) * f;
  clampView();
  scheduleDraw();
}

function pan(dx, dy) {
  view.x += dx;
  view.y += dy;
  clampView();
  scheduleDraw();
}

function toRemote(px, py) {
  return {
    x: clamp((px - view.x) / view.w, 0, 1),
    y: clamp((py - view.y) / view.h, 0, 1),
  };
}

function toScreen(x, y) {
  return { x: view.x + x * view.w, y: view.y + y * view.h };
}

/** When zoomed in, scroll the view so the pointer stays on screen. */
function followCursor() {
  if (zoom <= 1) return;
  const margin = 48;
  const { x, y } = toScreen(cursor.x, cursor.y);
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  let dx = 0;
  let dy = 0;
  if (x < margin) dx = margin - x;
  else if (x > width - margin) dx = width - margin - x;
  if (y < margin) dy = margin - y;
  else if (y > height - margin) dy = height - margin - y;
  if (dx || dy) pan(dx, dy);
}

// -------------------------------------------------------------- Mouse input

const held = new Set(); // modifier codes pressed for a held mouse button

function moveTo(x, y) {
  cursor.x = clamp(x, 0, 1);
  cursor.y = clamp(y, 0, 1);
  input({ t: "move", x: cursor.x, y: cursor.y });
  scheduleDraw();
}

function button(name, down) {
  if (down) {
    for (const code of activeModifiers()) {
      held.add(code);
      input({ t: "key", code, down: true });
    }
    input({ t: "button", button: name, down: true });
  } else {
    input({ t: "button", button: name, down: false });
    for (const code of held) input({ t: "key", code, down: false });
    if (held.size) consumeModifiers();
    held.clear();
  }
}

function click(name = "Left") {
  button(name, true);
  button(name, false);
}

function buzz() {
  navigator.vibrate?.(15);
}

// ------------------------------------------------------------ Touch gestures

const TAP_MS = 260;
const TAP_SLOP = 10;
const LONG_PRESS_MS = 550;
const SCROLL_STEP = 28;

const touches = new Map();
let gesture = null;
let lastTap = { time: 0, x: 0, y: 0 };

function centroid() {
  let x = 0;
  let y = 0;
  for (const t of touches.values()) {
    x += t.x;
    y += t.y;
  }
  return { x: x / touches.size, y: y / touches.size };
}

function spread() {
  const [a, b] = [...touches.values()];
  return a && b ? Math.hypot(a.x - b.x, a.y - b.y) : 0;
}

function point(touch) {
  const rect = canvas.getBoundingClientRect();
  return { x: touch.clientX - rect.left, y: touch.clientY - rect.top };
}

canvas.addEventListener("touchstart", (event) => {
  event.preventDefault();
  closeSheets();
  if (settings.audio) audioContext?.resume().catch(() => {});
  for (const touch of event.changedTouches) {
    const p = point(touch);
    touches.set(touch.identifier, { x: p.x, y: p.y });
  }
  if (touches.size === 1 && !gesture) {
    beginOne(point(event.changedTouches[0]));
  } else if (touches.size >= 2) {
    if (gesture?.kind === "one") cancelOne();
    if (gesture?.kind !== "multi") {
      gesture = { kind: "multi", count: 0, start: performance.now(), mode: null };
    }
    gesture.count = Math.max(gesture.count, touches.size);
    const c = centroid();
    Object.assign(gesture, {
      origin: c,
      last: c,
      startSpread: spread(),
      lastSpread: spread(),
      scrollX: 0,
      scrollY: 0,
    });
  }
}, { passive: false });

canvas.addEventListener("touchmove", (event) => {
  event.preventDefault();
  for (const touch of event.changedTouches) {
    if (touches.has(touch.identifier)) touches.set(touch.identifier, point(touch));
  }
  if (gesture?.kind === "one") moveOne(point(event.changedTouches[0]), event.timeStamp);
  else if (gesture?.kind === "multi" && touches.size >= 2) moveMulti();
}, { passive: false });

function touchEnded(event) {
  event.preventDefault();
  for (const touch of event.changedTouches) touches.delete(touch.identifier);
  if (touches.size > 0) return;
  if (gesture?.kind === "one") endOne(event.type === "touchcancel");
  else if (gesture?.kind === "multi") endMulti();
  gesture = null;
}
canvas.addEventListener("touchend", touchEnded, { passive: false });
canvas.addEventListener("touchcancel", touchEnded, { passive: false });

function beginOne(p) {
  const now = performance.now();
  gesture = { kind: "one", start: now, origin: p, last: p, lastTime: now, moved: false, dragging: false };
  if (settings.mode === "trackpad") {
    // Double-tap and hold: the second touch holds the button down.
    const nearLastTap = Math.hypot(p.x - lastTap.x, p.y - lastTap.y) < 48;
    if (now - lastTap.time < 300 && nearLastTap) {
      gesture.dragging = true;
      button("Left", true);
    }
  } else {
    const r = toRemote(p.x, p.y);
    moveTo(r.x, r.y);
    gesture.longTimer = setTimeout(() => {
      if (!gesture || gesture.kind !== "one" || gesture.moved) return;
      gesture.longPressed = true;
      buzz();
      click("Right");
    }, LONG_PRESS_MS);
  }
}

function moveOne(p, time) {
  const g = gesture;
  const dx = p.x - g.last.x;
  const dy = p.y - g.last.y;
  const dt = Math.max(1, time - g.lastTime);
  g.last = p;
  g.lastTime = time;
  if (!g.moved && Math.hypot(p.x - g.origin.x, p.y - g.origin.y) > TAP_SLOP) {
    g.moved = true;
    clearTimeout(g.longTimer);
  }
  if (!g.moved) return;
  if (settings.mode === "trackpad") {
    // Faster swipes travel further, like a laptop trackpad.
    const speed = Math.hypot(dx, dy) / dt;
    const gain = 1 + clamp((speed - 0.25) * 1.2, 0, 2);
    moveTo(cursor.x + (dx * gain) / view.w, cursor.y + (dy * gain) / view.h);
    followCursor();
  } else {
    if (!g.dragging && !g.longPressed) {
      g.dragging = true;
      button("Left", true);
    }
    const r = toRemote(p.x, p.y);
    moveTo(r.x, r.y);
  }
}

function endOne(cancelled) {
  const g = gesture;
  clearTimeout(g.longTimer);
  const quick = performance.now() - g.start < TAP_MS;
  if (g.dragging) {
    button("Left", false);
    if (!g.moved) lastTap.time = 0;
    return;
  }
  if (cancelled || g.moved || g.longPressed) return;
  if (settings.mode === "trackpad" && !quick) return;
  click("Left");
  lastTap = { time: performance.now(), x: g.origin.x, y: g.origin.y };
}

function cancelOne() {
  const g = gesture;
  clearTimeout(g.longTimer);
  if (g.dragging) button("Left", false);
}

function moveMulti() {
  const g = gesture;
  const c = centroid();
  const s = spread();
  const dx = c.x - g.last.x;
  const dy = c.y - g.last.y;
  if (!g.mode) {
    const travel = Math.hypot(c.x - g.origin.x, c.y - g.origin.y);
    if (g.count === 2 && Math.abs(s - g.startSpread) > 24) {
      g.mode = "pinch";
    } else if (travel > TAP_SLOP) {
      if (g.count >= 3) g.mode = "swipe";
      else g.mode = settings.mode === "touch" && zoom > 1 ? "pan" : "scroll";
    }
  }
  if (g.mode === "pinch" && g.lastSpread > 0 && s > 0) {
    zoomAt(s / g.lastSpread, c.x, c.y);
    pan(dx, dy);
  } else if (g.mode === "pan") {
    pan(dx, dy);
  } else if (g.mode === "scroll") {
    // Content follows the fingers, as in any phone app.
    g.scrollY -= dy;
    g.scrollX -= dx;
    const ny = Math.trunc(g.scrollY / SCROLL_STEP);
    const nx = Math.trunc(g.scrollX / SCROLL_STEP);
    if (nx || ny) {
      input({ t: "scroll", dx: nx, dy: ny });
      g.scrollY -= ny * SCROLL_STEP;
      g.scrollX -= nx * SCROLL_STEP;
    }
  } else if (g.mode === "swipe") {
    g.swipe = c.y - g.origin.y;
  }
  g.last = c;
  g.lastSpread = s;
}

function endMulti() {
  const g = gesture;
  if (g.mode === "swipe") {
    if (g.swipe < -60) showKeyboard();
    else if (g.swipe > 60) hideKeyboard();
    return;
  }
  if (g.mode || performance.now() - g.start > 350) return;
  if (settings.mode === "touch") {
    const r = toRemote(g.origin.x, g.origin.y);
    moveTo(r.x, r.y);
  }
  click(g.count >= 3 ? "Middle" : "Right");
}

// A mouse, for tablets with one or for trying the page on a computer.
canvas.addEventListener("pointermove", (event) => {
  if (event.pointerType !== "mouse") return;
  const r = toRemote(event.offsetX, event.offsetY);
  moveTo(r.x, r.y);
});
const MOUSE_BUTTONS = ["Left", "Middle", "Right", "Back", "Forward"];
canvas.addEventListener("pointerdown", (event) => {
  if (event.pointerType !== "mouse") return;
  closeSheets();
  canvas.setPointerCapture(event.pointerId);
  if (MOUSE_BUTTONS[event.button]) button(MOUSE_BUTTONS[event.button], true);
});
canvas.addEventListener("pointerup", (event) => {
  if (event.pointerType !== "mouse") return;
  if (MOUSE_BUTTONS[event.button]) button(MOUSE_BUTTONS[event.button], false);
});
let wheel = { x: 0, y: 0 };
canvas.addEventListener("wheel", (event) => {
  event.preventDefault();
  const unit = event.deltaMode === 1 ? 33 : event.deltaMode === 2 ? 400 : 1;
  wheel.x += event.deltaX * unit;
  wheel.y += event.deltaY * unit;
  const nx = Math.trunc(wheel.x / 100);
  const ny = Math.trunc(wheel.y / 100);
  if (nx || ny) {
    input({ t: "scroll", dx: nx, dy: ny });
    wheel.x -= nx * 100;
    wheel.y -= ny * 100;
  }
}, { passive: false });
canvas.addEventListener("contextmenu", (event) => event.preventDefault());

// ----------------------------------------------------------------- Keyboard

const SENTINEL = " ";
let typed = SENTINEL;
let composing = false;
let keyboardOpen = false;
let keysPinned = false;

// Tap a modifier once for the next key, twice quickly to keep it held.
const modifiers = new Map(); // code -> "armed" | "locked"
const MODIFIER_CODES = new Set(["ControlLeft", "ControlRight", "AltLeft", "AltRight",
  "ShiftLeft", "ShiftRight", "MetaLeft", "MetaRight"]);

function activeModifiers() {
  return [...modifiers.keys()];
}

function consumeModifiers() {
  for (const [code, state] of modifiers) if (state === "armed") modifiers.delete(code);
  renderModifiers();
}

function renderModifiers() {
  for (const el of keysBar.querySelectorAll("[data-mod]")) {
    const state = modifiers.get(el.dataset.mod);
    if (state) el.dataset.state = state;
    else delete el.dataset.state;
  }
}

function keyDown(code) {
  for (const mod of activeModifiers()) input({ t: "key", code: mod, down: true });
  input({ t: "key", code, down: true });
}

function keyUp(code) {
  input({ t: "key", code, down: false });
  const mods = activeModifiers();
  for (const mod of mods.reverse()) input({ t: "key", code: mod, down: false });
  if (mods.length) consumeModifiers();
}

function tapKey(code) {
  keyDown(code);
  keyUp(code);
}

function charCode(ch) {
  if (/^[a-z]$/i.test(ch)) return `Key${ch.toUpperCase()}`;
  if (/^[0-9]$/.test(ch)) return `Digit${ch}`;
  if (ch === " ") return "Space";
  return null;
}

function typeText(text) {
  let run = "";
  const flush = () => {
    if (run) input({ t: "text", text: run });
    run = "";
  };
  for (const ch of text) {
    if (ch === "\n" || ch === "\r") {
      flush();
      tapKey("Enter");
    } else if (ch === "\t") {
      flush();
      tapKey("Tab");
    } else if (modifiers.size && charCode(ch)) {
      // Ctrl+C and friends need the physical key, not the character.
      flush();
      const shift = ch !== ch.toLowerCase() && !modifiers.has("ShiftLeft");
      if (shift) input({ t: "key", code: "ShiftLeft", down: true });
      tapKey(charCode(ch));
      if (shift) input({ t: "key", code: "ShiftLeft", down: false });
    } else {
      run += ch;
    }
  }
  flush();
}

function resetTyping() {
  typing.value = SENTINEL;
  typed = SENTINEL;
  typing.setSelectionRange(SENTINEL.length, SENTINEL.length);
}

function showKeyboard() {
  closeSheets();
  resetTyping();
  // Blurring first reopens the keyboard after the system back button hid it.
  typing.blur();
  typing.focus({ preventScroll: true });
}

function hideKeyboard() {
  typing.blur();
}

function updateKeysBar() {
  keysBar.hidden = !(keyboardOpen || keysPinned);
}

typing.addEventListener("focus", () => {
  keyboardOpen = true;
  updateKeysBar();
});
typing.addEventListener("blur", () => {
  keyboardOpen = false;
  updateKeysBar();
});
typing.addEventListener("compositionstart", () => (composing = true));
typing.addEventListener("compositionend", () => {
  composing = false;
  if (typing.value.length === 0 || typing.value.length > 64) resetTyping();
});

const NAMED_KEYS = new Set(["Backspace", "Enter", "Tab", "Escape", "Delete", "Insert", "Home",
  "End", "PageUp", "PageDown", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
  ...Array.from({ length: 12 }, (_, i) => `F${i + 1}`)]);
const pressedKeys = new Set();

function keyEventCode(event) {
  if (event.isComposing || event.keyCode === 229) return null;
  // A hardware keyboard reports the physical key. On-screen keyboards often
  // don't; their characters arrive through `input` instead.
  if (event.code && event.code !== "Unidentified") return event.code;
  return NAMED_KEYS.has(event.key) ? event.key : null;
}

typing.addEventListener("keydown", (event) => {
  const code = keyEventCode(event);
  if (!code) return;
  event.preventDefault();
  pressedKeys.add(code);
  if (MODIFIER_CODES.has(code)) input({ t: "key", code, down: true });
  else keyDown(code);
});

typing.addEventListener("keyup", (event) => {
  const code = keyEventCode(event);
  if (!code || !pressedKeys.has(code)) return;
  event.preventDefault();
  pressedKeys.delete(code);
  if (MODIFIER_CODES.has(code)) input({ t: "key", code, down: false });
  else keyUp(code);
});

// On-screen keyboards edit the text field. Send the difference: backspaces for
// what was removed, then the new text. Autocorrect replacing a word works too.
typing.addEventListener("input", () => {
  const value = typing.value;
  let same = 0;
  while (same < typed.length && same < value.length && typed[same] === value[same]) same++;
  for (let i = same; i < typed.length; i++) tapKey("Backspace");
  const added = value.slice(same);
  if (added) typeText(added);
  typed = value;
  if (!composing && (value.length === 0 || value.length > 64)) resetTyping();
});

// Extra keys stay usable while the on-screen keyboard is open.
keysBar.addEventListener("mousedown", (event) => event.preventDefault());

for (const el of keysBar.querySelectorAll("[data-mod]")) {
  let armedAt = 0;
  el.addEventListener("click", () => {
    const code = el.dataset.mod;
    const state = modifiers.get(code);
    if (!state) {
      modifiers.set(code, "armed");
      armedAt = performance.now();
    } else if (state === "armed" && performance.now() - armedAt < 400) {
      modifiers.set(code, "locked");
    } else {
      modifiers.delete(code);
    }
    renderModifiers();
    refocusTyping();
  });
}

for (const el of keysBar.querySelectorAll("[data-key]")) {
  let repeat = null;
  let repeated = false;
  const stop = () => {
    clearTimeout(repeat);
    clearInterval(repeat);
    repeat = null;
  };
  el.addEventListener("pointerdown", () => {
    repeated = false;
    stop();
    // Hold an arrow or Backspace-like key to repeat it.
    repeat = setTimeout(() => {
      repeated = true;
      tapKey(el.dataset.key);
      repeat = setInterval(() => tapKey(el.dataset.key), 70);
    }, 450);
  });
  for (const type of ["pointerup", "pointercancel", "pointerleave"]) el.addEventListener(type, stop);
  el.addEventListener("click", () => {
    if (!repeated) tapKey(el.dataset.key);
    repeated = false;
    refocusTyping();
  });
}

function refocusTyping() {
  if (keyboardOpen && document.activeElement !== typing) typing.focus({ preventScroll: true });
}

// ---------------------------------------------------------- Full screen

// Turning the phone sideways during a session goes full screen, and turning
// it back leaves. Browsers only allow full screen from a tap, so rotating
// arms it and the next touch on the screen enters it. iPhone Safari has no
// full screen for pages at all; there the Home screen app is the way.
const landscape = matchMedia("(orientation: landscape)");
let fullscreenArmed = false;
let autoFullscreen = false; // entered by rotating, so rotating back leaves
let rotateHintShown = false;

function fullscreenElement() {
  return document.fullscreenElement || document.webkitFullscreenElement || null;
}

function fullscreenSupported() {
  return Boolean(document.fullscreenEnabled || document.webkitFullscreenEnabled);
}

function enterFullscreen() {
  const root = document.documentElement;
  if (root.requestFullscreen) return root.requestFullscreen({ navigationUI: "hide" });
  if (root.webkitRequestFullscreen) return Promise.resolve(root.webkitRequestFullscreen());
  return Promise.reject(new Error("full screen is not supported"));
}

function exitFullscreen() {
  if (document.exitFullscreen) return document.exitFullscreen();
  if (document.webkitExitFullscreen) return Promise.resolve(document.webkitExitFullscreen());
  return Promise.resolve();
}

function onRotate() {
  if (session.hidden) return;
  if (!landscape.matches) {
    fullscreenArmed = false;
    if (autoFullscreen && fullscreenElement()) exitFullscreen().catch(() => {});
    autoFullscreen = false;
    return;
  }
  if (installed() || fullscreenElement()) return;
  if (fullscreenSupported()) {
    fullscreenArmed = true;
    // Works when the rotation came with a tap (Connect while sideways), and
    // otherwise waits for the next touch.
    tryArmedFullscreen();
  } else if (!rotateHintShown) {
    rotateHintShown = true;
    toast("Add ORD to your Home screen to use it full screen");
  }
}

function tryArmedFullscreen() {
  if (!fullscreenArmed || !landscape.matches || session.hidden) return;
  if (navigator.userActivation && !navigator.userActivation.isActive) return;
  fullscreenArmed = false;
  enterFullscreen()
    .then(() => { autoFullscreen = true; })
    .catch(() => {});
}

landscape.addEventListener("change", onRotate);
// Touches on the picture only, so the menu's own Full screen button can't race it.
canvas.addEventListener("touchend", tryArmedFullscreen);
canvas.addEventListener("pointerup", tryArmedFullscreen);
document.addEventListener("fullscreenchange", () => {
  if (!fullscreenElement()) autoFullscreen = false;
  resize();
});
document.addEventListener("webkitfullscreenchange", resize);

// --------------------------------------------------------------- Toolbar

function closeSheets() {
  menu.hidden = true;
  help.hidden = true;
  $("#menu-button").setAttribute("aria-expanded", "false");
}

function showHelp() {
  menu.hidden = true;
  $("#help-trackpad").hidden = settings.mode !== "trackpad";
  $("#help-touch").hidden = settings.mode !== "touch";
  help.hidden = false;
}

function updateModeLabel() {
  $("#mode-label").textContent = settings.mode === "trackpad" ? "Trackpad" : "Touch";
  scheduleDraw();
}

$("#menu-button").addEventListener("click", () => {
  const open = menu.hidden;
  updateFitLabel();
  closeSheets();
  menu.hidden = !open;
  $("#menu-button").setAttribute("aria-expanded", String(open));
});
$("#act-keyboard").addEventListener("click", showKeyboard);
$("#act-mode").addEventListener("click", () => {
  saveSetting("mode", settings.mode === "trackpad" ? "touch" : "trackpad");
  updateModeLabel();
  closeSheets();
  toast(settings.mode === "trackpad" ? "Trackpad mode: drag to move the pointer" : "Touch mode: tap where you want to click");
});
$("#act-keys").addEventListener("click", () => {
  keysPinned = !keysPinned;
  updateKeysBar();
  closeSheets();
});
$("#act-fit").addEventListener("click", () => {
  if (zoom > 1.01) fit();
  else fill();
  closeSheets();
});
$("#act-cad").addEventListener("click", () => {
  for (const code of ["ControlLeft", "AltLeft", "Delete"]) input({ t: "key", code, down: true });
  for (const code of ["Delete", "AltLeft", "ControlLeft"]) input({ t: "key", code, down: false });
  closeSheets();
  toast("Sent Ctrl+Alt+Del");
});
$("#act-fullscreen").addEventListener("click", async () => {
  closeSheets();
  autoFullscreen = false;
  try {
    if (fullscreenElement()) await exitFullscreen();
    else await enterFullscreen();
  } catch {
    toast(installed() ? "Already full screen" : "Add ORD to your Home screen for full screen");
  }
});
$("#act-help").addEventListener("click", showHelp);
$("#help-close").addEventListener("click", closeSheets);
$("#act-disconnect").addEventListener("click", leave);
$("#act-view-only").addEventListener("change", (event) => {
  if (event.target.checked) send({ t: "release" });
  saveSetting("viewOnly", event.target.checked);
  toast(settings.viewOnly ? "View only: input is off" : "Input is on");
});
$("#retry").addEventListener("click", () => {
  reconnects = 0;
  if (settings.audio) startAudioContext();
  connect();
});
$("#leave").addEventListener("click", leave);

// --------------------------------------------------- Screen, stats, lifecycle

async function keepAwake() {
  if (!settings.awake || !("wakeLock" in navigator) || document.hidden) return;
  try {
    wakeLock = await navigator.wakeLock.request("screen");
  } catch {
    wakeLock = null;
  }
}

function releaseWakeLock() {
  wakeLock?.release().catch(() => {});
  wakeLock = null;
}

function startStats() {
  clearInterval(statsTimer);
  stats.frames = 0;
  stats.bytes = 0;
  statsBox.hidden = !settings.stats;
  let last = performance.now();
  statsTimer = setInterval(() => {
    const now = performance.now();
    const seconds = (now - last) / 1000;
    last = now;
    if (settings.stats && remote) {
      const fps = Math.round(stats.frames / seconds);
      const mbps = ((stats.bytes * 8) / seconds / 1e6).toFixed(1);
      statsBox.textContent = `${remote.width}×${remote.height} · ${fps} fps · ${mbps} Mb/s · ${remote.encoder}`;
    }
    stats.frames = 0;
    stats.bytes = 0;
  }, 1000);
}

document.addEventListener("visibilitychange", () => {
  if (session.hidden || !ws) return;
  if (document.hidden) {
    // Nothing stays pressed on the host while this phone is away.
    send({ t: "release" });
    hiddenTimer = setTimeout(() => {
      failure = "disconnected after two minutes in the background";
      ws?.close();
    }, 120000);
  } else {
    clearTimeout(hiddenTimer);
    send({ t: "keyframe" });
    keepAwake();
    audioContext?.resume().catch(() => {});
  }
});

window.addEventListener("popstate", () => {
  if (session.hidden) return;
  if (!menu.hidden || !help.hidden) {
    closeSheets();
    history.pushState({ session: true }, "");
    return;
  }
  history.replaceState(null, "");
  leave();
});

window.addEventListener("resize", resize);
window.visualViewport?.addEventListener("resize", resize);
// Rotating can fire "resize" before the layout settles, so also follow the
// canvas's own size.
new ResizeObserver(() => resize()).observe(canvas);
window.addEventListener("blur", () => send({ t: "release" }));

// --------------------------------------------------------------------- Start

function init() {
  bindSettings();
  setupInstall();
  $("#refresh").addEventListener("click", loadDevices);
  const params = new URLSearchParams(location.search);
  if (params.has("paired")) {
    store.set("paired", true);
    showNotice("This phone is paired. Bookmark this page or add it to your Home screen to come back.");
  }
  if (params.has("paired") || params.has("connect")) history.replaceState(null, "", "/");
  const problem = unsupported();
  if (problem) showNotice(problem, true);
  loadDevices();
  if (params.has("connect") && !problem) startSession();
}

init();
