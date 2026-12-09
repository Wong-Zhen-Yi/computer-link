"use strict";

const byId = id => document.getElementById(id);
const device = byId("device");
const mac = byId("mac");
const port = byId("port");
const wake = byId("wake");
const sleep = byId("sleep");
const restart = byId("restart");
const shutdown = byId("shutdown");
const status = byId("status");
const refresh = byId("refresh");
const confirm = byId("confirm");
const computerStatus = byId("computer-status");
const hardware = byId("hardware");
const pageTitle = byId("page-title");
const monitorTarget = byId("monitor-target");
const monitorStatus = byId("monitor-status");
const monitorLayout = byId("monitor-layout");
const monitorChips = byId("monitor-chips");
const virtualNote = byId("virtual-note");
const virtualCountLabel = byId("virtual-count-label");
const virtualMinus = byId("virtual-minus");
const virtualPlus = byId("virtual-plus");
const virtualInstall = byId("virtual-install");
const virtualList = byId("virtual-list");
const settingsTarget = byId("settings-target");
const wakeNote = byId("wake-note");

const PAGE_TITLES = { power: "Power", monitors: "Monitors", settings: "Settings" };

let computers = [];
let busy = false;
let settings = {};
let statusGeneration = 0;
let statusTimer = 0;
let lastHardware = null;
let lastReading = null;
let virtualState = null;
let virtualBusy = false;
let currentPage = "power";

try {
  settings = JSON.parse(localStorage.getItem("ord-power-settings")) || {};
  localStorage.removeItem("ord-power-session");
  sessionStorage.removeItem("ord-power-session");
} catch {
  // Settings are optional when browser storage is unavailable.
}

function saveSettings() {
  const target = computers[device.selectedIndex];
  if (!target) return;
  settings.selected = target.address;
  settings[target.address] = { mac: mac.value.trim(), port: port.value };
  try {
    localStorage.setItem("ord-power-settings", JSON.stringify(settings));
  } catch {
    // The controls still work without browser storage.
  }
}

function showStatus(message, error = false) {
  status.textContent = message;
  status.dataset.error = error;
}

function selectedTarget() {
  return computers[device.selectedIndex] || null;
}

function targetPort(target) {
  if (!target) return 47820;
  if (target.relay) return target.port;
  return port.valueAsNumber || target.port;
}

function updateButtons() {
  const target = selectedTarget();
  for (const element of [device, sleep, restart, shutdown, refresh]) {
    element.disabled = busy;
  }
  mac.disabled = port.disabled = wake.disabled = busy || !target || target.relay;
  updateVirtualButtons();
}

function updateVirtualButtons() {
  const target = selectedTarget();
  const capable = !!(lastReading && lastReading.reachable && lastReading.virtual_display);
  const state = virtualState;
  const count = state?.count ?? 0;
  const max = state?.max ?? 4;
  virtualMinus.disabled = virtualBusy || busy || !capable || !state || count <= 0;
  virtualPlus.disabled = virtualBusy || busy || !capable || !state || count >= max;
  virtualInstall.hidden = !capable || !state || state.installed || !state.supported;
  virtualInstall.disabled = virtualBusy || busy || !capable;
}

async function fetchPanel(path, body) {
  const headers = {};
  if (body !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch("/power/" + path, {
    method: body === undefined ? "GET" : "POST",
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    mode: "same-origin",
    credentials: "omit",
    redirect: "error",
  });
  if (!response.ok) {
    const error = new Error(await response.text());
    error.status = response.status;
    throw error;
  }
  return response;
}

function formatBytes(bytes) {
  if (bytes == null) return null;
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = value >= 10 || unit === 0 ? 0 : 1;
  return value.toFixed(digits) + " " + units[unit];
}

function tile(label, value) {
  const el = document.createElement("div");
  el.className = "tile";
  const name = document.createElement("span");
  name.className = "label";
  name.textContent = label;
  const reading = document.createElement("span");
  reading.className = "value";
  reading.textContent = value;
  el.append(name, reading);
  return el;
}

function renderHardware(load, hw) {
  const tiles = [];
  if (load) {
    const cpu = [];
    if (load.cpu_percent != null) cpu.push(load.cpu_percent + "%");
    if (load.cpu_celsius != null) cpu.push(load.cpu_celsius + "°C");
    if (cpu.length) tiles.push(tile("CPU", cpu.join(" · ")));
    const gpu = [];
    if (load.gpu_percent != null) gpu.push(load.gpu_percent + "%");
    if (load.gpu_celsius != null) gpu.push(load.gpu_celsius + "°C");
    if (gpu.length) tiles.push(tile("GPU", gpu.join(" · ")));
  }
  if (hw) {
    const used = formatBytes(hw.memory_used);
    const total = formatBytes(hw.memory_total);
    if (used && total) tiles.push(tile("Memory", used + " / " + total));
    else if (total) tiles.push(tile("Memory", total));
    if (hw.power_watts != null) {
      const note = hw.power_note ? " · " + hw.power_note : "";
      tiles.push(tile("Power", Math.round(hw.power_watts) + " W" + note));
    }
  }
  hardware.replaceChildren(...tiles);
  hardware.hidden = tiles.length === 0;
}

function renderComputerStatus(reading, updating) {
  computerStatus.hidden = false;
  computerStatus.dataset.updating = updating ? "true" : "false";
  if (!reading) {
    computerStatus.textContent = updating ? "Updating…" : "";
    if (!updating) hardware.hidden = true;
    return;
  }
  let label;
  if (!reading.online || reading.reason === "offline") {
    label = "Offline";
  } else if (!reading.reachable) {
    label = "Online · Not hosting";
  } else if (reading.busy) {
    label = "Online · Hosting · Busy";
  } else {
    label = "Online · Hosting · Idle";
  }
  if (updating) label += " · Updating…";
  computerStatus.textContent = label;
  if (reading.load || reading.hardware) {
    lastHardware = { load: reading.load, hardware: reading.hardware };
    renderHardware(reading.load, reading.hardware);
  } else if (!reading.reachable) {
    lastHardware = null;
    hardware.hidden = true;
    hardware.replaceChildren();
  } else if (lastHardware) {
    renderHardware(lastHardware.load, lastHardware.hardware);
  } else if (!updating) {
    hardware.hidden = false;
    hardware.replaceChildren(tile("Hardware", "Readings unavailable"));
  }
}

function showDevice() {
  const target = selectedTarget();
  if (!target) return;
  const saved = settings[target.address];
  mac.value = saved?.mac ?? "";
  port.value = saved?.port || target.port;
  wakeNote.textContent = target.relay
    ? "Relay selected — open this panel on another awake LAN computer to wake it."
    : "";
  const name = target.name + (target.relay ? " (relay)" : "");
  monitorTarget.textContent = name;
  settingsTarget.textContent = name;
  updateButtons();
  lastHardware = null;
  lastReading = null;
  virtualState = null;
  void refreshComputerStatus();
  if (currentPage === "monitors") void refreshVirtualState();
}

function setPage(page) {
  currentPage = page;
  pageTitle.textContent = PAGE_TITLES[page] || page;
  for (const section of document.querySelectorAll(".page")) {
    section.hidden = section.dataset.page !== page;
  }
  for (const tab of document.querySelectorAll(".tab")) {
    tab.classList.toggle("active", tab.dataset.tab === page);
  }
  if (page === "monitors") void refreshVirtualState();
}

function paintMonitorLayout(screens) {
  monitorLayout.replaceChildren();
  if (!screens?.length) {
    monitorLayout.hidden = true;
    return;
  }
  monitorLayout.hidden = false;
  let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
  for (const screen of screens) {
    minX = Math.min(minX, screen.x);
    minY = Math.min(minY, screen.y);
    maxX = Math.max(maxX, screen.x + screen.width);
    maxY = Math.max(maxY, screen.y + screen.height);
  }
  const boundsW = Math.max(1, maxX - minX);
  const boundsH = Math.max(1, maxY - minY);
  const pad = 8;
  const box = monitorLayout.getBoundingClientRect();
  const innerW = Math.max(1, box.width - pad * 2);
  const innerH = Math.max(1, box.height - pad * 2);
  const scale = Math.min(innerW / boundsW, innerH / boundsH);
  const offsetX = pad + (innerW - boundsW * scale) / 2;
  const offsetY = pad + (innerH - boundsH * scale) / 2;
  for (const screen of screens) {
    const el = document.createElement("div");
    el.className = "screen" + (screen.primary ? " primary" : "");
    el.style.left = offsetX + (screen.x - minX) * scale + "px";
    el.style.top = offsetY + (screen.y - minY) * scale + "px";
    el.style.width = Math.max(24, screen.width * scale) + "px";
    el.style.height = Math.max(16, screen.height * scale) + "px";
    el.textContent = screen.name;
    monitorLayout.append(el);
  }
}

function renderMonitors(reading) {
  const screens = reading?.displays?.screens || [];
  if (!reading?.reachable) {
    monitorStatus.textContent = reading?.online === false
      ? "Computer is offline."
      : "Computer Link is not hosting — monitors unavailable.";
    monitorLayout.hidden = true;
    monitorChips.hidden = true;
    virtualNote.textContent = "Host must be online and hosting.";
    virtualCountLabel.textContent = "—";
    virtualList.hidden = true;
    updateVirtualButtons();
    return;
  }
  if (!screens.length) {
    monitorStatus.textContent = "Host has not reported monitors yet.";
    monitorLayout.hidden = true;
    monitorChips.hidden = true;
  } else {
    monitorStatus.textContent = screens.length + " display" + (screens.length === 1 ? "" : "s");
    paintMonitorLayout(screens);
    monitorChips.hidden = false;
    monitorChips.replaceChildren(...screens.slice(0, 4).map(screen => {
      const chip = document.createElement("span");
      chip.className = "chip";
      chip.textContent = screen.name
        + " " + screen.width + "×" + screen.height
        + (screen.primary ? " · primary" : "");
      return chip;
    }));
  }
  if (!reading.virtual_display) {
    virtualNote.textContent = "This host does not support virtual displays yet.";
    virtualCountLabel.textContent = "—";
    virtualList.hidden = true;
  } else if (virtualState) {
    renderVirtualState(virtualState);
  } else {
    virtualNote.textContent = "Loading virtual displays…";
    virtualCountLabel.textContent = "…";
  }
  updateVirtualButtons();
}

function renderVirtualState(state) {
  virtualState = state;
  virtualCountLabel.textContent = state.count + " / " + state.max;
  if (!state.supported) {
    virtualNote.textContent = state.message || "Virtual displays are not supported on this host.";
  } else if (!state.installed) {
    virtualNote.textContent = state.message || "Install the virtual display driver first.";
  } else {
    virtualNote.textContent = state.message || "GPU-backed dummy monitors for headless gaming.";
  }
  if (state.displays?.length) {
    virtualList.hidden = false;
    virtualList.replaceChildren(...state.displays.map(display => {
      const row = document.createElement("div");
      row.className = "row";
      row.textContent = "#" + display.index + " · "
        + display.width + "×" + display.height + " @" + display.hz + " Hz";
      return row;
    }));
  } else {
    virtualList.hidden = true;
    virtualList.replaceChildren();
  }
  updateVirtualButtons();
}

async function refreshVirtualState() {
  const target = selectedTarget();
  if (!target || currentPage !== "monitors") return;
  if (!lastReading?.reachable || !lastReading.virtual_display) {
    renderMonitors(lastReading);
    return;
  }
  virtualBusy = true;
  updateVirtualButtons();
  try {
    const response = await fetchPanel("virtual-display", {
      address: target.address,
      port: targetPort(target),
      action: "status",
    });
    renderVirtualState(await response.json());
  } catch (error) {
    virtualNote.textContent = error.message || "Virtual displays unavailable.";
    virtualState = null;
  } finally {
    virtualBusy = false;
    updateVirtualButtons();
  }
}

async function setVirtualCount(count) {
  const target = selectedTarget();
  if (!target || virtualBusy) return;
  virtualBusy = true;
  updateVirtualButtons();
  showStatus("Updating virtual displays…");
  try {
    const response = await fetchPanel("virtual-display", {
      address: target.address,
      port: targetPort(target),
      action: "set_count",
      count,
    });
    renderVirtualState(await response.json());
    showStatus("Virtual displays updated.");
    void refreshComputerStatus();
  } catch (error) {
    showStatus(error.message || "Could not update virtual displays.", true);
  } finally {
    virtualBusy = false;
    updateVirtualButtons();
  }
}

async function installVirtualDriver() {
  const target = selectedTarget();
  if (!target || virtualBusy) return;
  virtualBusy = true;
  updateVirtualButtons();
  showStatus("Installing virtual display driver…");
  try {
    const response = await fetchPanel("virtual-display", {
      address: target.address,
      port: targetPort(target),
      action: "install",
    });
    renderVirtualState(await response.json());
    showStatus("Driver install finished.");
  } catch (error) {
    showStatus(error.message || "Could not install driver.", true);
  } finally {
    virtualBusy = false;
    updateVirtualButtons();
  }
}

async function refreshComputerStatus() {
  const target = selectedTarget();
  if (!target || document.hidden) {
    computerStatus.hidden = true;
    hardware.hidden = true;
    return;
  }
  const generation = ++statusGeneration;
  renderComputerStatus(null, true);
  if (lastHardware) renderHardware(lastHardware.load, lastHardware.hardware);
  try {
    const path = "status?address=" + encodeURIComponent(target.address)
      + "&port=" + encodeURIComponent(String(targetPort(target)));
    const reading = await (await fetchPanel(path)).json();
    if (generation !== statusGeneration) return;
    lastReading = reading;
    renderComputerStatus(reading, false);
    if (currentPage === "monitors") renderMonitors(reading);
  } catch (error) {
    if (generation !== statusGeneration) return;
    computerStatus.hidden = false;
    computerStatus.dataset.updating = "false";
    computerStatus.textContent = error.message || "Status unavailable.";
  }
}

function stopStatusPolling() {
  if (statusTimer) {
    clearInterval(statusTimer);
    statusTimer = 0;
  }
}

function startStatusPolling() {
  stopStatusPolling();
  if (document.hidden) return;
  statusTimer = setInterval(() => void refreshComputerStatus(), 2000);
}

async function loadComputers() {
  showStatus("Loading computers…");
  try {
    computers = await (await fetchPanel("devices")).json();
    device.replaceChildren(...computers.map(target => new Option(
      target.name
        + (target.relay ? " (relay)" : "")
        + (target.online === false ? " · offline" : ""),
      target.address,
    )));
    if (computers.some(target => target.address === settings.selected)) {
      device.value = settings.selected;
    }
    const relay = computers.find(target => target.relay);
    byId("relay").textContent = relay ? "Relay · " + relay.name : "";
    showDevice();
    showStatus("");
    startStatusPolling();
  } catch (error) {
    stopStatusPolling();
    showStatus(error.message, true);
  }
}

async function send(action) {
  const target = selectedTarget();
  if (busy || !target || (action === "wake" && target.relay)) return;
  const address = target.address;
  const macAddress = mac.value.trim();
  const chosenPort = action === "wake" || target.relay ? target.port : port.valueAsNumber;
  if (action === "wake" && !/^[\da-f]{2}([:-])(?:[\da-f]{2}\1){4}[\da-f]{2}$/i.test(macAddress)) {
    showStatus("Enter the wired adapter’s MAC in Settings.", true);
    setPage("settings");
    mac.focus();
    return;
  }
  if (!Number.isInteger(chosenPort) || chosenPort < 1 || chosenPort > 65535) {
    showStatus("Enter a Computer Link port from 1 to 65535 in Settings.", true);
    setPage("settings");
    port.focus();
    return;
  }
  saveSettings();
  busy = true;
  updateButtons();
  showStatus("Sending request…");
  try {
    const response = await fetchPanel("request", {
      action,
      address,
      port: chosenPort,
      mac: macAddress,
    });
    showStatus(await response.text());
  } catch (error) {
    showStatus(error.status ? error.message
      : "The connection dropped. The request may have taken effect. Check the computer before trying again.", true);
  } finally {
    busy = false;
    updateButtons();
  }
}

function ask(action, label) {
  const target = selectedTarget();
  if (busy || !target) return;
  byId("confirm-title").textContent = label + " " + target.name + "?";
  byId("confirm-note").textContent = target.relay
    ? "Save your work first. The power panel will be unavailable while this relay is offline."
    : "Save your work first. Active sessions and file transfers will end.";
  const button = byId("confirm-action");
  button.onclick = () => confirm.close("confirm");
  button.textContent = label;
  button.className = action === "sleep" ? "primary" : "danger";
  confirm.returnValue = "cancel";
  confirm.addEventListener("close", () => {
    if (confirm.returnValue === "confirm") void send(action);
  }, { once: true });
  confirm.showModal();
}

byId("confirm-cancel").addEventListener("click", () => confirm.close("cancel"));
device.addEventListener("change", () => {
  showDevice();
  saveSettings();
  showStatus("");
});
mac.addEventListener("change", saveSettings);
port.addEventListener("change", () => {
  saveSettings();
  void refreshComputerStatus();
});
wake.addEventListener("click", () => void send("wake"));
sleep.addEventListener("click", () => ask("sleep", "Sleep"));
restart.addEventListener("click", () => ask("restart", "Restart"));
shutdown.addEventListener("click", () => ask("shutdown", "Shut down"));
refresh.addEventListener("click", () => void loadComputers());
virtualMinus.addEventListener("click", () => {
  const count = virtualState?.count ?? 0;
  if (count > 0) void setVirtualCount(count - 1);
});
virtualPlus.addEventListener("click", () => {
  const count = virtualState?.count ?? 0;
  const max = virtualState?.max ?? 4;
  if (count < max) void setVirtualCount(count + 1);
});
virtualInstall.addEventListener("click", () => void installVirtualDriver());

for (const tab of document.querySelectorAll(".tab")) {
  tab.addEventListener("click", () => setPage(tab.dataset.tab));
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) stopStatusPolling();
  else {
    startStatusPolling();
    void refreshComputerStatus();
  }
});

window.addEventListener("resize", () => {
  if (currentPage === "monitors" && lastReading?.displays?.screens) {
    paintMonitorLayout(lastReading.displays.screens);
  }
});

setPage("power");
void loadComputers();
