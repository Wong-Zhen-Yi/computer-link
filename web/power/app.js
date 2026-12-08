"use strict";

const byId = id => document.getElementById(id);
const enrollment = byId("enrollment");
const controls = byId("controls");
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

let code = location.hash.slice(1);
if (location.hash) history.replaceState(null, "", location.pathname);

let computers = [];
let busy = false;
let settings = {};
const sessionKey = "ord-power-session";
let session = "";
try {
  // Session tokens stay in sessionStorage so closing the tab drops them.
  // Migrate any leftover localStorage token from older builds.
  session = sessionStorage.getItem(sessionKey) || "";
  if (!session) {
    session = localStorage.getItem(sessionKey) || "";
    if (session) {
      sessionStorage.setItem(sessionKey, session);
      localStorage.removeItem(sessionKey);
    }
  }
  settings = JSON.parse(localStorage.getItem("ord-power-settings")) || {};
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

function showDevice() {
  const target = computers[device.selectedIndex];
  if (!target) return;
  const saved = settings[target.address];
  mac.value = saved?.mac ?? "";
  port.value = saved?.port || target.port;
  byId("wake-note").textContent = target.relay
    ? "This computer serves the panel. To wake it, pair with another awake computer running Computer Link on its LAN."
    : "Wake sends a packet from the relay. The relay must share this computer’s LAN, and Wake-on-LAN must be enabled.";
  updateButtons();
}

function updateButtons() {
  const target = computers[device.selectedIndex];
  for (const element of [device, sleep, restart, shutdown, refresh]) {
    element.disabled = busy;
  }
  mac.disabled = port.disabled = wake.disabled = busy || !target || target.relay;
}

async function fetchPanel(path, body) {
  const headers = {};
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (session && path !== "pair") headers.Authorization = "Bearer " + session;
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

async function loadComputers() {
  refresh.hidden = true;
  showStatus("Loading computers…");
  try {
    computers = await (await fetchPanel("devices")).json();
    device.replaceChildren(...computers.map(target => new Option(
      target.name + (target.relay ? " (relay)" : ""), target.address,
    )));
    if (computers.some(target => target.address === settings.selected)) {
      device.value = settings.selected;
    }
    const relay = computers.find(target => target.relay);
    byId("relay").textContent = relay ? "Relay · " + relay.name : "";
    showDevice();
    controls.hidden = false;
    showStatus("");
  } catch (error) {
    controls.hidden = true;
    showStatus(error.message, true);
    refresh.hidden = error.status === 401;
  }
}

byId("pair").addEventListener("click", async event => {
  const button = event.currentTarget;
  button.disabled = true;
  showStatus("Pairing…");
  try {
    const response = await fetchPanel("pair", { code });
    session = await response.text();
    try {
      sessionStorage.setItem(sessionKey, session);
      localStorage.removeItem(sessionKey);
    } catch {
      // Keep the session in memory when browser storage is unavailable.
    }
    code = "";
    enrollment.hidden = true;
    await loadComputers();
  } catch (error) {
    // Drop a spent or invalid code so it cannot linger in memory or be retried.
    if (error.status === 401) code = "";
    showStatus(error.message, true);
    button.disabled = error.status === 401;
  }
});

async function send(action) {
  const target = computers[device.selectedIndex];
  if (busy || !target || (action === "wake" && target.relay)) return;
  const address = target.address;
  const macAddress = mac.value.trim();
  const targetPort = action === "wake" || target.relay ? target.port : port.valueAsNumber;
  if (action === "wake" && !/^[\da-f]{2}([:-])(?:[\da-f]{2}\1){4}[\da-f]{2}$/i.test(macAddress)) {
    showStatus("Enter the wired adapter’s MAC address in Connection settings.", true);
    mac.closest("details").open = true;
    mac.focus();
    return;
  }
  if (!Number.isInteger(targetPort) || targetPort < 1 || targetPort > 65535) {
    showStatus("Enter a Computer Link port from 1 to 65535.", true);
    port.closest("details").open = true;
    port.focus();
    return;
  }
  saveSettings();
  busy = true;
  updateButtons();
  showStatus("Sending request…");
  try {
    const response = await fetchPanel("request", { action, address, port: targetPort, mac: macAddress });
    showStatus(await response.text());
  } catch (error) {
    if (error.status === 401) controls.hidden = true;
    showStatus(error.status ? error.message
      : "The connection dropped. The request may have taken effect. Check the computer before trying again.", true);
  } finally {
    busy = false;
    updateButtons();
  }
}

function ask(action, label) {
  const target = computers[device.selectedIndex];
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
port.addEventListener("change", saveSettings);
wake.addEventListener("click", () => void send("wake"));
sleep.addEventListener("click", () => ask("sleep", "Sleep"));
restart.addEventListener("click", () => ask("restart", "Restart"));
shutdown.addEventListener("click", () => ask("shutdown", "Shut down"));
refresh.addEventListener("click", () => void loadComputers());

if (code) {
  enrollment.hidden = false;
  showStatus("");
} else {
  void loadComputers();
}
