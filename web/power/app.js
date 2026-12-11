"use strict";

const byId = id => document.getElementById(id);
const app = byId("app");
const connect = byId("connect");
const confirm = byId("confirm");
const settingsDialog = byId("settings");
const toast = byId("toast");
const wide = matchMedia("(min-width: 700px)");

const READING_EVERY = 2000;
const LIST_EVERY = 15000;

let computers = [];
/** Address to the last reading of that computer. */
const readings = new Map();
let selected = null;
let busy = false;

let settings = {};
try {
  settings = JSON.parse(localStorage.getItem("ord-power-settings")) || {};
} catch {
  // Settings are optional when browser storage is unavailable.
}
function saveSettings() {
  try {
    localStorage.setItem("ord-power-settings", JSON.stringify(settings));
  } catch {
    // The controls still work without browser storage.
  }
}

async function fetchPanel(path, body) {
  const post = body !== undefined;
  const response = await fetch("/power/" + path, {
    method: post ? "POST" : "GET",
    headers: post ? { "Content-Type": "application/json" } : {},
    body: post ? JSON.stringify(body) : undefined,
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

let toastTimer = 0;
function say(message, error = false) {
  clearTimeout(toastTimer);
  toast.textContent = message;
  toast.dataset.error = error;
  toast.hidden = !message;
  if (message) toastTimer = setTimeout(() => { toast.hidden = true; }, error ? 12000 : 5000);
}
toast.addEventListener("click", () => say(""));

function icon(id) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", "#" + id);
  svg.append(use);
  return svg;
}

// --------------------------------------------------------------- Computers

const find = address => computers.find(computer => computer.address === address) ?? null;

function portOf(computer) {
  return computer.relay ? computer.port : Number(settings[computer.address]?.port) || computer.port;
}

/** A short word for what can be done with it, and the text for it. */
function stateOf(computer) {
  const reading = readings.get(computer.address);
  if (reading?.error) return ["unknown", reading.error];
  if (reading ? !reading.online : !computer.online) return ["offline", "Offline"];
  if (!reading) return ["checking", "Checking…"];
  if (!reading.reachable) return ["idle", "Not hosting"];
  return reading.busy ? ["busy", "In use"] : ["ready", "Ready"];
}

/** Sets only what changed, so a tap is never lost to a redraw. */
function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

function showState(element, computer) {
  const [state, text] = stateOf(computer);
  element.dataset.state = state;
  setText(element.querySelector("span"), text);
}

let rowsDrawn = "";
function showList() {
  const rows = byId("rows");
  const key = JSON.stringify(computers.map(c => [c.address, c.name]));
  if (key !== rowsDrawn) {
    rowsDrawn = key;
    rows.replaceChildren(...computers.map(computer => {
      const item = document.createElement("li");
      const row = document.createElement("button");
      row.type = "button";
      row.className = "row";
      row.dataset.address = computer.address;
      const words = document.createElement("span");
      const name = document.createElement("b");
      name.textContent = computer.name;
      const state = document.createElement("span");
      state.className = "state";
      state.append(document.createElement("i"), document.createElement("span"));
      words.append(name, state);
      row.append(words, icon("i-next"));
      row.addEventListener("click", () => open(computer.address));
      item.append(row);
      return item;
    }));
  }
  for (const row of rows.querySelectorAll(".row")) {
    const computer = find(row.dataset.address);
    showState(row.querySelector(".state"), computer);
    row.toggleAttribute("data-off", stateOf(computer)[0] === "offline");
    if (row.dataset.address === selected) row.setAttribute("aria-current", "true");
    else row.removeAttribute("aria-current");
  }
}

function formatBytes(bytes) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let unit = 0;
  while (bytes >= 1024 && unit < units.length - 1) {
    bytes /= 1024;
    unit++;
  }
  return bytes.toFixed(bytes >= 10 || unit === 0 ? 0 : 1) + " " + units[unit];
}

/** Label, value, smaller note and how full a bar is, for each reading. */
function hardwareOf({ load, hardware } = {}) {
  const rows = [];
  for (const [label, part] of [["CPU", "cpu"], ["GPU", "gpu"]]) {
    const percent = load?.[part + "_percent"];
    const celsius = load?.[part + "_celsius"];
    if (percent == null && celsius == null) continue;
    rows.push(percent == null ? [label, celsius + " °C", "", null]
      : [label, percent + "%", celsius == null ? "" : celsius + " °C", percent]);
  }
  const { memory_used: used, memory_total: total, power_watts: watts, power_note: note } = hardware ?? {};
  if (total) {
    rows.push(used == null ? ["Memory", formatBytes(total), "", null]
      : ["Memory", formatBytes(used), "of " + formatBytes(total), used / total * 100]);
  }
  if (watts != null) rows.push(["Power", Math.round(watts) + " W", note ?? "", null]);
  return rows;
}

function showHardware(reading) {
  const list = byId("readings");
  const rows = reading?.reachable ? hardwareOf(reading) : [];
  list.hidden = !rows.length;
  list.replaceChildren(...rows.map(([label, value, note, percent]) => {
    const box = document.createElement("div");
    const term = document.createElement("dt");
    term.textContent = label;
    const amount = document.createElement("dd");
    amount.append(value);
    if (note) {
      const small = document.createElement("small");
      small.textContent = note;
      amount.append(small);
    }
    if (percent != null) {
      const bar = document.createElement("progress");
      bar.max = 100;
      bar.value = percent;
      bar.toggleAttribute("data-hot", percent >= 90);
      bar.setAttribute("aria-label", label);
      amount.append(bar);
    }
    box.append(term, amount);
    return box;
  }));
}

let screensDrawn = "";
function showComputer() {
  const computer = find(selected);
  byId("computer").hidden = !computer;
  if (!computer) return;
  const reading = readings.get(selected);
  const [state] = stateOf(computer);
  setText(byId("name"), computer.name);
  showState(byId("state"), computer);

  const screens = reading?.reachable ? reading.displays?.screens ?? [] : [];
  const box = byId("screens");
  box.hidden = !screens.length;
  const key = JSON.stringify([selected, screens]);
  if (key !== screensDrawn) {
    screensDrawn = key;
    if (screens.length) drawScreens(box, screens, { label: "Connect to", pick: screen => connectTo(screen) });
  }

  // A sleeping computer can look online for a while, so waking it stays
  // available until it answers.
  const asleep = (state === "offline" || state === "idle") && !computer.relay;
  const hints = {
    offline: computer.relay ? "" : "It’s off, asleep or not connected to Tailscale.",
    idle: "It’s online, but Computer Link isn’t hosting there. Start hosting on that computer, or wake it if it’s asleep.",
    busy: "Someone is using this desktop. Connecting takes it over.",
    ready: screens.length > 1 ? "Tap a screen to connect to it." : "",
  };
  setText(byId("hint"), hints[state] ?? "");
  byId("hint").hidden = !hints[state];

  connect.hidden = !reading?.reachable && !asleep;
  setText(connect, asleep ? "Wake" : state === "busy" ? "Take over" : "Connect");
  connect.disabled = busy;
  for (const item of document.querySelectorAll("[data-power]")) {
    item.hidden = state === "offline";
    item.firstElementChild.disabled = busy;
  }
  byId("setup-group").hidden = computer.relay;
  byId("relay-note").hidden = !computer.relay;
  showHardware(reading);
}

function show() {
  app.dataset.view = selected ? "detail" : "list";
  showList();
  showComputer();
}

// ------------------------------------------------- Choosing (in the address)

function open(address) {
  if (selected === address) return;
  const url = "/power/#" + address;
  if (wide.matches) history.replaceState(null, "", url);
  else history.pushState(null, "", url);
  route();
}

function route() {
  const before = selected;
  selected = find(location.hash.slice(1))?.address ?? null;
  if (!selected && wide.matches && computers.length) {
    selected = find(settings.selected)?.address ?? (computers.find(c => c.online) ?? computers[0]).address;
  }
  if (selected && selected !== settings.selected) {
    settings.selected = selected;
    saveSettings();
  }
  if (selected !== before) {
    byId("detail").scrollTop = 0;
    readSelected();
  }
  show();
}

byId("back").addEventListener("click", () => {
  history.replaceState(null, "", "/power/");
  route();
});
window.addEventListener("popstate", route);
window.addEventListener("hashchange", route);
wide.addEventListener("change", route);

// ---------------------------------------------------------------- Readings

const reading = new Set();
async function read(computer) {
  const { address } = computer;
  if (reading.has(address)) return;
  reading.add(address);
  try {
    const port = portOf(computer);
    const result = await (await fetchPanel(`status?address=${encodeURIComponent(address)}&port=${port}`)).json();
    // Keep the last hardware readings when one is missed.
    if (result.reachable && !result.load) {
      const last = readings.get(address);
      result.load = last?.load;
      result.hardware ??= last?.hardware;
    }
    readings.set(address, result);
  } catch (error) {
    readings.set(address, { error: error.status ? error.message : "Can’t reach the panel" });
  } finally {
    reading.delete(address);
  }
  show();
}

let selectedTimer = 0;
async function readSelected() {
  clearTimeout(selectedTimer);
  const computer = find(selected);
  if (!computer || document.hidden) return;
  const { address } = computer;
  await read(computer);
  if (selected !== address) return;
  clearTimeout(selectedTimer);
  selectedTimer = setTimeout(readSelected, READING_EVERY);
}

let listTimer = 0;
let loading = 0;
async function loadComputers() {
  clearTimeout(listTimer);
  if (document.hidden) return;
  const mine = ++loading;
  const note = byId("list-note");
  try {
    const found = await (await fetchPanel("devices")).json();
    if (mine !== loading) return;
    found.sort((a, b) => b.online - a.online);
    const first = !computers.length;
    computers = found;
    for (const computer of computers) if (!computer.online) readings.delete(computer.address);
    note.hidden = computers.length > 1;
    note.textContent = "To see other computers here, install Computer Link on them and sign in to the same Tailscale account.";
    route();
    if (first) say("");
    // The selected one is read more often by `readSelected`.
    for (const computer of computers) {
      if (computer.online && computer.address !== selected) void read(computer);
    }
  } catch (error) {
    if (mine !== loading) return;
    const why = error.status ? error.message : "Can’t reach the panel. Check that Tailscale is on.";
    note.hidden = computers.length > 0;
    note.textContent = why;
    if (computers.length) say(why, true);
  }
  listTimer = setTimeout(loadComputers, LIST_EVERY);
}

byId("refresh").addEventListener("click", () => {
  say("");
  void loadComputers();
});
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  void loadComputers();
  void readSelected();
});

// ----------------------------------------------------------------- Actions

function connectTo(screen) {
  const computer = find(selected);
  if (!computer) return;
  const query = new URLSearchParams({ address: computer.address, port: portOf(computer), name: computer.name });
  if (screen) query.set("screen", screen.index);
  location.href = "/power/desktop?" + query;
}

const MAC = /^[\da-f]{2}([:-])(?:[\da-f]{2}\1){4}[\da-f]{2}$/i;

async function send(computer, action) {
  if (busy) return;
  const mac = settings[computer.address]?.mac ?? "";
  if (action === "wake" && !MAC.test(mac)) return editSettings(computer, true);
  busy = true;
  show();
  say("Sending…");
  try {
    const port = action === "wake" ? computer.port : portOf(computer);
    const response = await fetchPanel("request", { action, address: computer.address, port, mac });
    say(await response.text());
  } catch (error) {
    say(error.status ? error.message
      : "The connection dropped. The request may have taken effect. Check the computer before trying again.", true);
  } finally {
    busy = false;
    show();
  }
}

let confirmed = null;
function ask(action, label) {
  const computer = find(selected);
  if (busy || !computer) return;
  byId("confirm-title").textContent = `${label} ${computer.name}?`;
  byId("confirm-note").textContent = computer.relay
    ? "Save your work first. The panel won’t work until this computer is back."
    : "Save your work first. Open desktops and file transfers will end.";
  const button = byId("confirm-action");
  button.textContent = label;
  button.className = action === "sleep" ? "primary" : "danger";
  confirmed = () => send(computer, action);
  confirm.showModal();
}
byId("confirm-action").addEventListener("click", () => {
  confirm.close();
  void confirmed();
});

let editing = null;
function editSettings(computer, forWake = false) {
  editing = { computer, forWake };
  const saved = settings[computer.address];
  byId("settings-title").textContent = forWake ? `Set up waking ${computer.name}` : `${computer.name} settings`;
  byId("mac").value = saved?.mac ?? "";
  byId("port").value = portOf(computer);
  byId("port-note").textContent = `Normally ${computer.port}.`;
  byId("settings-save").textContent = forWake ? "Save and wake" : "Save";
  byId("settings-error").textContent = "";
  settingsDialog.showModal();
}
byId("settings-form").addEventListener("submit", event => {
  event.preventDefault();
  const { computer, forWake } = editing;
  const mac = byId("mac").value.trim();
  const port = Number(byId("port").value);
  const wrong = (id, text) => {
    byId("settings-error").textContent = text;
    byId(id).focus();
  };
  if ((mac || forWake) && !MAC.test(mac)) return wrong("mac", "Enter a MAC address like 00:11:22:33:44:55.");
  if (!Number.isInteger(port) || port < 1 || port > 65535) return wrong("port", "Enter a port from 1 to 65535.");
  settings[computer.address] = { mac, port };
  saveSettings();
  settingsDialog.close();
  if (forWake) void send(computer, "wake");
  else void readSelected();
});

for (const dialog of [confirm, settingsDialog]) {
  dialog.querySelector("[data-close]").addEventListener("click", () => dialog.close());
  // A tap outside lands on the dialog's backdrop.
  dialog.addEventListener("click", event => {
    const box = dialog.getBoundingClientRect();
    const inside = event.clientX >= box.left && event.clientX <= box.right && event.clientY >= box.top && event.clientY <= box.bottom;
    if (event.target === dialog && !inside) dialog.close();
  });
}

connect.addEventListener("click", () => {
  const computer = find(selected);
  if (!computer) return;
  if (readings.get(selected)?.reachable) connectTo();
  else void send(computer, "wake");
});
byId("sleep").addEventListener("click", () => ask("sleep", "Sleep"));
byId("restart").addEventListener("click", () => ask("restart", "Restart"));
byId("shutdown").addEventListener("click", () => ask("shutdown", "Shut down"));
byId("setup").addEventListener("click", () => editSettings(find(selected)));

void loadComputers();
