"use strict";

const byId = id => document.getElementById(id);
const app = byId("app");
const deck = byId("deck");
const confirm = byId("confirm");
const settingsDialog = byId("settings");
const toast = byId("toast");

const READING_EVERY = 2000;
const LIST_EVERY = 15000;
const PICTURE_EVERY = 20000;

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

let cardsDrawn = "";
/** Adds a tab and a page for each computer. */
function drawCards() {
  const key = JSON.stringify(computers.map(c => [c.address, c.name]));
  if (key === cardsDrawn) return;
  cardsDrawn = key;
  byId("tabs").replaceChildren(...computers.map(({ address, name }) => {
    const tab = document.createElement("button");
    tab.type = "button";
    tab.role = "tab";
    tab.dataset.address = address;
    tab.append(document.createElement("i"), name);
    tab.addEventListener("click", () => select(address, "smooth"));
    return tab;
  }));
  deck.replaceChildren(...computers.map(({ address, name }) => {
    const card = byId("card").content.firstElementChild.cloneNode(true);
    card.dataset.address = address;
    card.setAttribute("aria-label", name);
    card.querySelector("h1").textContent = name;
    // A tap on the edge of the next computer goes to it.
    card.addEventListener("click", event => {
      if (address === selected) return;
      event.stopPropagation();
      select(address, "smooth");
    }, true);
    card.querySelector(".connect").addEventListener("click", () => {
      if (readings.get(address)?.reachable) connectTo();
      else void send(find(address), "wake");
    });
    for (const button of card.querySelectorAll("[data-action]")) {
      const { action } = button.dataset;
      button.addEventListener("click", () => {
        if (action === "settings") editSettings(find(address));
        else ask(action, button.textContent);
      });
    }
    return card;
  }));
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

/** Label, value, smaller note, how full a bar is and what it covers. */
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
      : ["Memory", Math.round(used / total * 100) + "%", "of " + formatBytes(total), used / total * 100]);
  }
  if (watts != null) rows.push(["Power", Math.round(watts) + " W", "", null, note]);
  return rows;
}

function showHardware(list, reading) {
  const rows = reading?.reachable ? hardwareOf(reading) : [];
  list.hidden = !rows.length;
  list.replaceChildren(...rows.map(([label, value, note, percent, about]) => {
    const box = document.createElement("div");
    if (about) box.title = about;
    const term = document.createElement("dt");
    term.textContent = label;
    const amount = document.createElement("dd");
    amount.append(value);
    if (note) {
      const small = document.createElement("small");
      small.textContent = note;
      // On a phone there's only room for a temperature.
      small.classList.toggle("long", !note.endsWith("°C"));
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

/** Address to what its card's screens were last drawn from. */
const screensDrawn = new WeakMap();

function showCard(card) {
  const { address } = card.dataset;
  const computer = find(address);
  const reading = readings.get(address);
  const [state] = stateOf(computer);
  const part = selector => card.querySelector(selector);
  card.toggleAttribute("data-on", address === selected);
  showState(part(".state"), computer);

  const screens = reading?.reachable ? reading.displays?.screens ?? [] : [];
  const key = JSON.stringify(screens);
  if (key !== screensDrawn.get(card)) {
    screensDrawn.set(card, key);
    const box = part(".screens");
    if (screens.length) drawScreens(box, screens, { label: "Connect to", pick: connectTo });
    else box.replaceChildren();
    box.classList.toggle("off", !screens.length);
  }

  // A sleeping computer can look online for a while, so waking it stays
  // available until it answers.
  const asleep = (state === "offline" || state === "idle") && !computer.relay;
  const hint = computer.relay && state === "offline" ? "" : {
    offline: "It’s off, asleep or not connected to Tailscale.",
    idle: "It’s online, but Computer Link isn’t hosting there. Start hosting on that computer, or wake it if it’s asleep.",
    busy: "Someone is using this desktop. Connecting takes it over.",
  }[state] ?? "";
  setText(part(".hint"), hint);
  part(".hint").hidden = !hint;

  const connect = part(".connect");
  connect.hidden = !reading?.reachable && !asleep;
  setText(connect, asleep ? "Wake" : state === "busy" ? "Take over" : "Connect");
  connect.disabled = busy;
  for (const button of card.querySelectorAll("[data-action]")) {
    button.hidden = button.dataset.action === "settings" ? computer.relay : state === "offline";
    button.disabled = busy;
  }
  showHardware(part(".readings"), reading);
}

function show() {
  drawCards();
  for (const tab of byId("tabs").children) {
    tab.setAttribute("aria-selected", tab.dataset.address === selected);
    tab.dataset.state = stateOf(find(tab.dataset.address))[0];
  }
  for (const card of deck.children) showCard(card);
}

// ------------------------------------------------- Choosing (in the address)

/** Brings the chosen computer's page and name to the middle. */
function centre(behavior = "instant") {
  for (const [box, sideways] of [[deck, behavior], [byId("tabs"), "smooth"]]) {
    const item = [...box.children].find(child => child.dataset.address === selected);
    if (item) box.scrollTo({ left: item.offsetLeft - box.offsetLeft + (item.offsetWidth - box.clientWidth) / 2, behavior: sideways });
  }
}

/** `scroll`: how to move to its page, or nothing when it is there already. */
function select(address, scroll) {
  const changed = address !== selected;
  selected = address;
  if (changed) {
    history.replaceState(null, "", "/power/#" + address);
    settings.selected = address;
    saveSettings();
    void readSelected();
    void loadPictures();
  }
  show();
  centre(scroll ?? "instant");
}

function route() {
  if (!computers.length) return;
  const wanted = find(location.hash.slice(1)) ?? find(selected) ?? find(settings.selected)
    ?? computers.find(c => c.online) ?? computers[0];
  select(wanted.address);
}
window.addEventListener("hashchange", route);

let settled = 0;
deck.addEventListener("scroll", () => {
  clearTimeout(settled);
  settled = setTimeout(() => {
    const middle = deck.scrollLeft + deck.clientWidth / 2;
    const off = card => Math.abs(card.offsetLeft - deck.offsetLeft + card.offsetWidth / 2 - middle);
    const nearest = [...deck.children].sort((a, b) => off(a) - off(b))[0];
    if (nearest && nearest.dataset.address !== selected) select(nearest.dataset.address, "smooth");
  }, 90);
}, { passive: true });
// Turning the device changes the width of every page.
new ResizeObserver(() => centre()).observe(deck);

// ---------------------------------------------------------------- Pictures

let pictureTimer = 0;
let pictureRound = 0;
/** Puts a picture of each of the chosen computer's screens on its page. */
async function loadPictures() {
  clearTimeout(pictureTimer);
  const mine = ++pictureRound;
  const address = selected;
  const computer = find(address);
  const reading = readings.get(address);
  if (document.hidden || !computer) return;
  // A desktop in use isn't shown.
  if (reading?.reachable && !reading.busy) {
    const screens = reading.displays?.screens ?? [];
    for (const [i, screen] of screens.entries()) {
      const query = new URLSearchParams({ address, port: portOf(computer), at: Date.now() });
      if (screens.length > 1) query.set("screen", screen.index);
      const image = new Image();
      image.alt = "";
      image.src = "/power/picture?" + query;
      try {
        await image.decode();
      } catch {
        if (mine !== pictureRound) return;
        continue;
      }
      if (mine !== pictureRound) return;
      const card = [...deck.children].find(card => card.dataset.address === address);
      const button = card?.querySelectorAll(".screen")[i];
      if (!button) continue;
      button.querySelector("img")?.remove();
      button.append(image);
    }
  }
  if (mine === pictureRound) pictureTimer = setTimeout(loadPictures, PICTURE_EVERY);
}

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
    const ready = result.reachable && !readings.get(address)?.reachable;
    readings.set(address, result);
    if (ready && address === selected) void loadPictures();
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
    // Those online come first, but keep their places once shown.
    const place = ({ address }) => computers.findIndex(c => c.address === address) >>> 0;
    found.sort((a, b) => place(a) - place(b) || b.online - a.online);
    const first = !computers.length;
    const before = cardsDrawn;
    computers = found;
    for (const computer of computers) if (!computer.online) readings.delete(computer.address);
    note.hidden = computers.length > 1;
    note.textContent = "To see other computers here, install Computer Link on them and sign in to the same Tailscale account.";
    if (!first && find(selected)) show();
    else route();
    if (before !== cardsDrawn) centre();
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

document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  void loadComputers();
  void readSelected();
  void loadPictures();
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

void loadComputers();
