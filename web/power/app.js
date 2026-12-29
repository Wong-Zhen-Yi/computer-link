"use strict";

const byId = id => document.getElementById(id);
const app = byId("app");
const deck = byId("deck");
const confirmDialog = byId("confirm");
const settingsDialog = byId("settings");
const toast = byId("toast");

const READING_EVERY = 2000;
const STALE_AFTER = 7000; // Match the desktop load watcher.
const LIST_EVERY = 15000;
const LIVE_PREVIEW_EVERY = 2000;
const IDLE_PREVIEW_EVERY = 20000;

let computers = [];
const manualComputers = new Map();
/** Address to the last reading of that computer. */
const readings = new Map();
let activeSessions = [];
let selected = null;
let busy = false;
let livePreview = true;
const powerWatch = new Map();
const activityLog = [];

let settings = {};
try {
  settings = JSON.parse(localStorage.getItem("ord-power-settings")) || {};
} catch {
  // Settings are optional when browser storage is unavailable.
}
if (typeof settings.livePreview === "boolean") livePreview = settings.livePreview;

function saveSettings() {
  try {
    localStorage.setItem("ord-power-settings", JSON.stringify(settings));
  } catch {
    // The controls still work without browser storage.
  }
}

function logEvent(text, error = false) {
  if (!text) return;
  const now = new Date();
  const time = now.toTimeString().slice(0, 8);
  activityLog.unshift({ time, text, error });
  if (activityLog.length > 200) activityLog.length = 200;
  window.dispatchEvent(new CustomEvent("panel-log"));
}

let toastTimer = 0;
function say(message, error = false) {
  clearTimeout(toastTimer);
  toast.textContent = message;
  toast.dataset.error = error;
  toast.hidden = !message;
  if (message) {
    logEvent(message, error);
    toastTimer = setTimeout(() => { toast.hidden = true; }, error ? 12000 : 5000);
  }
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

function setText(element, text) {
  if (element && element.textContent !== text) element.textContent = text;
}

function showState(element, computer) {
  const [state, text] = stateOf(computer);
  element.dataset.state = state;
  setText(element.querySelector("span"), text);
}

let cardsDrawn = "";
function drawCards() {
  const key = JSON.stringify(computers.map(c => [c.address, c.name]));
  if (key === cardsDrawn) return;
  cardsDrawn = key;
  byId("tabs").replaceChildren(...computers.map(({ address, name }) => {
    const tab = document.createElement("button");
    tab.type = "button";
    tab.role = "tab";
    tab.dataset.address = address;
    const label = document.createElement("span");
    label.textContent = name;
    const count = document.createElement("span");
    count.className = "tab-jobs";
    count.hidden = true;
    tab.append(document.createElement("i"), label, count);
    tab.addEventListener("click", () => select(address, "smooth"));
    return tab;
  }));
  deck.replaceChildren(...computers.map(({ address, name }) => {
    const card = byId("card").content.firstElementChild.cloneNode(true);
    card.dataset.address = address;
    card.setAttribute("aria-label", name);
    card.querySelector("h1").textContent = name;
    card.addEventListener("click", event => {
      if (address === selected) return;
      event.stopPropagation();
      select(address, "smooth");
    }, true);
    card.querySelector(".preview-pill").addEventListener("click", () => {
      livePreview = !livePreview;
      settings.livePreview = livePreview;
      saveSettings();
      show();
      void loadPictures();
    });
    card.querySelector(".connect").addEventListener("click", () => {
      if (readings.get(address)?.reachable) connectTo();
      else void send(find(address), "wake");
    });
    card.querySelector(".disconnect-btn").addEventListener("click", () => {
      const computer = find(address);
      if (!computer) return;
      askConfirm(
        `Disconnect session on ${computer.name}?`,
        "Ends whoever is currently viewing this desktop.",
        "Disconnect",
        true,
        () => endHostSession(computer)
      );
    });
    card.querySelector(".hosting-btn").addEventListener("click", () => {
      const computer = find(address);
      const reading = readings.get(address);
      if (!computer) return;
      const enable = !reading?.reachable;
      if (enable) {
        void setRemoteHosting(computer, true);
      } else {
        askConfirm(
          `Stop hosting on ${computer.name}?`,
          "Open desktops and file transfers on that computer will end.",
          "Stop hosting",
          true,
          () => setRemoteHosting(computer, false)
        );
      }
    });
    card.querySelector(".sessions-btn").addEventListener("click", () => {
      window.PanelTools?.open("sessions");
    });
    card.querySelector(".jobs-banner").addEventListener("click", () => {
      window.PanelTools?.open("hardware", find(address));
    });
    for (const btn of card.querySelectorAll("[data-tool]")) {
      btn.addEventListener("click", () => {
        window.PanelTools?.open(btn.dataset.tool, find(address));
      });
    }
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

function formatDuration(secs) {
  const s = Math.max(0, Math.floor(secs || 0));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}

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
      : ["Memory", formatBytes(used), "/ " + formatBytes(total), used / total * 100]);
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
      small.classList.toggle("long", !note.endsWith("°C") && !note.startsWith("/ "));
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

const screensDrawn = new WeakMap();

function showCard(card) {
  const { address } = card.dataset;
  const computer = find(address);
  if (!computer) return;
  const reading = readings.get(address);
  const [state] = stateOf(computer);
  const part = selector => card.querySelector(selector);
  const active = address === selected;
  card.toggleAttribute("data-on", active);
  card.dataset.state = state;
  // Neighbouring cards are still tap targets on tablets, but their controls are not.
  for (const section of card.children) section.inert = !active;
  showState(part(".state"), computer);

  // Path badge (Direct vs Relay)
  const pathBadge = part(".path-badge");
  if (computer.online && !computer.relay) {
    pathBadge.hidden = false;
    if (computer.relayed) {
      setText(pathBadge, computer.relay_region ? `Relay (${computer.relay_region})` : "Relay");
      pathBadge.className = "badge path-badge warn";
    } else {
      setText(pathBadge, "Direct");
      pathBadge.className = "badge path-badge";
    }
  } else {
    pathBadge.hidden = true;
  }

  // Commit / build badge
  const commitBadge = part(".commit-badge");
  if (reading?.reachable && reading.commit) {
    const short = reading.commit.slice(0, 7);
    const differs = reading.our_commit && reading.our_commit !== reading.commit;
    commitBadge.hidden = false;
    setText(commitBadge, short);
    commitBadge.className = "badge commit-badge mono" + (differs ? " warn" : "");
    commitBadge.title = differs
      ? `Runs ${short}; this relay runs ${reading.our_commit.slice(0, 7)}`
      : `Same build (${short})`;
  } else {
    commitBadge.hidden = true;
  }

  // Running jobs badge & summary banner
  const jobs = reading?.reachable ? (reading.jobs ?? []) : [];
  const jobsBadge = part(".jobs-badge");
  if (jobs.length) {
    jobsBadge.hidden = false;
    setText(
      jobsBadge.querySelector("span"),
      jobs.length === 1 ? "1 job running" : `${jobs.length} jobs running`
    );
  } else {
    jobsBadge.hidden = true;
  }
  const jobsBanner = part(".jobs-banner");
  if (jobs.length) {
    jobsBanner.hidden = false;
    const head = document.createElement("div");
    head.className = "jobs-banner-head";
    const headTitle = document.createElement("span");
    headTitle.textContent = jobs.length === 1 ? "Running job" : `Running jobs (${jobs.length})`;
    const headHint = document.createElement("small");
    headHint.textContent = "Tap for Activity";
    head.append(headTitle, headHint);
    const lines = jobs.slice(0, 3).map(job => {
      const row = document.createElement("div");
      row.className = "job-line";
      const main = document.createElement("span");
      main.className = "job-main";
      const nameEl = document.createElement("span");
      nameEl.className = "job-name";
      nameEl.textContent = job.name;
      const kindEl = document.createElement("span");
      kindEl.className = "job-kind";
      kindEl.textContent = job.kind;
      main.append(nameEl, kindEl);
      const stats = document.createElement("span");
      stats.className = "job-stats mono";
      const parts = [];
      if (job.elapsed_secs != null) parts.push(formatDuration(job.elapsed_secs));
      if (job.cpu_tenths != null) parts.push(`${(job.cpu_tenths / 10).toFixed(1)}%`);
      if (job.memory) parts.push(formatBytes(job.memory));
      stats.textContent = parts.join(" · ");
      row.append(main, stats);
      return row;
    });
    if (jobs.length > 3) {
      const more = document.createElement("div");
      more.className = "job-stats";
      more.textContent = `+${jobs.length - 3} more in Activity`;
      lines.push(more);
    }
    jobsBanner.replaceChildren(head, ...lines);
  } else {
    jobsBanner.hidden = true;
    jobsBanner.replaceChildren();
  }

  const screens = reading?.reachable ? reading.displays?.screens ?? [] : [];
  const key = JSON.stringify(screens);
  if (key !== screensDrawn.get(card)) {
    screensDrawn.set(card, key);
    const box = part(".screens");
    if (screens.length) drawScreens(box, screens, { label: "Connect to", pick: connectTo });
    else box.replaceChildren();
    part(".view").hidden = !screens.length;
  }

  const pill = part(".preview-pill");
  pill.hidden = !(reading?.reachable && !reading.busy && screens.length);
  pill.dataset.live = String(livePreview);
  pill.setAttribute("aria-pressed", livePreview);
  setText(pill, livePreview ? "Live preview · 2s" : "Live preview · Off");

  const asleep = (state === "offline" || state === "idle") && !computer.relay;
  const watch = powerWatch.get(address);
  let hint = computer.relay && state === "offline" ? "" : {
    offline: "It’s off, asleep or not connected to Tailscale.",
    idle: "It’s online, but Computer Link isn’t hosting there. Start hosting, or wake it if it’s asleep.",
    busy: "Someone is using this desktop. Connecting takes it over.",
  }[state] ?? "";
  if (watch) hint = watch.note;
  setText(part(".hint"), hint);
  part(".hint").hidden = !hint;

  const connect = part(".connect");
  connect.hidden = !reading?.reachable && !asleep;
  setText(connect, asleep ? "Wake" : state === "busy" ? "Take over" : "Connect");
  connect.disabled = busy;

  const disc = part(".disconnect-btn");
  disc.hidden = state !== "busy";
  disc.disabled = busy;

  const hostBtn = part(".hosting-btn");
  if (state === "ready" || state === "busy" || state === "idle") {
    hostBtn.hidden = false;
    setText(hostBtn, state === "idle" ? "Start hosting" : "Stop hosting");
    hostBtn.disabled = busy;
  } else {
    hostBtn.hidden = true;
  }

  const sessBtn = part(".sessions-btn");
  if (activeSessions.length > 0) {
    sessBtn.hidden = false;
    setText(sessBtn, `Browser sessions (${activeSessions.length})`);
  } else {
    sessBtn.hidden = true;
  }

  for (const btn of card.querySelectorAll("[data-tool]")) {
    const tool = btn.dataset.tool;
    if (tool === "terminal") btn.disabled = !computer.online;
    else btn.disabled = !reading?.reachable;
  }

  for (const button of card.querySelectorAll("[data-action]")) {
    button.hidden = button.dataset.action === "settings" ? computer.relay : state === "offline";
    button.disabled = busy;
  }
  showHardware(part(".readings"), reading);
}

function show() {
  drawCards();
  for (const tab of byId("tabs").children) {
    const active = tab.dataset.address === selected;
    tab.setAttribute("aria-selected", active);
    tab.tabIndex = active ? 0 : -1;
    const comp = find(tab.dataset.address);
    if (comp) tab.dataset.state = stateOf(comp)[0];
    const countEl = tab.querySelector(".tab-jobs");
    const r = readings.get(tab.dataset.address);
    const jobCount = r?.reachable ? (r.jobs?.length ?? 0) : 0;
    if (countEl) {
      countEl.hidden = !jobCount;
      if (jobCount) setText(countEl, String(jobCount));
    }
  }
  for (const card of deck.children) showCard(card);
}

// ------------------------------------------------- Choosing (in the address)

// Selecting a tab can start network requests. Arrows move focus, Enter or Space selects.
for (const list of document.querySelectorAll('[role="tablist"]')) {
  list.addEventListener("keydown", event => {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const tabs = [...list.children];
    const index = tabs.indexOf(event.target);
    if (index < 0) return;
    let next;
    switch (event.key) {
      case "ArrowLeft": next = (index + tabs.length - 1) % tabs.length; break;
      case "ArrowRight": next = (index + 1) % tabs.length; break;
      case "Home": next = 0; break;
      case "End": next = tabs.length - 1; break;
      default: return;
    }
    event.preventDefault();
    tabs[next].focus();
  });
}

const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
function centre(behavior = "instant") {
  for (const [box, sideways] of [[deck, behavior], [byId("tabs"), "smooth"]]) {
    const item = [...box.children].find(child => child.dataset.address === selected);
    if (item) box.scrollTo({
      left: item.offsetLeft - box.offsetLeft + (item.offsetWidth - box.clientWidth) / 2,
      behavior: reducedMotion.matches ? "instant" : sideways,
    });
  }
}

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

function addManualComputer(device) {
  manualComputers.set(device.address, device);
  if (!find(device.address)) {
    computers = [...computers, device];
  }
  select(device.address, "smooth");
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
new ResizeObserver(() => centre()).observe(deck);

// ---------------------------------------------------------------- Pictures

let pictureTimer;
let pictures;
async function loadPictures() {
  clearTimeout(pictureTimer);
  pictures?.abort();
  const computer = find(selected);
  if (!polling || !computer) return;
  const { address } = computer;
  const reading = readings.get(address);
  const { signal } = pictures = new AbortController();
  if (reading?.reachable && !reading.busy) {
    const screens = reading.displays?.screens ?? [];
    for (const screen of screens) {
      const query = new URLSearchParams({ address, port: portOf(computer) });
      if (screens.length > 1) query.set("screen", screen.index);
      let url;
      try {
        const blob = await panelRequest("picture?" + query, response => response.blob(), { signal });
        if (signal.aborted) return;
        url = URL.createObjectURL(blob);
        const image = new Image();
        image.alt = "";
        image.src = url;
        await image.decode();
        if (signal.aborted) return;
        if (readings.get(address)?.busy) break;
        const card = [...deck.children].find(card => card.dataset.address === address);
        const button = card?.querySelector(`.screen[data-screen="${screen.index}"]`);
        if (!button) continue;
        button.querySelector("img")?.remove();
        button.append(image);
      } catch {
        if (signal.aborted) return;
      } finally {
        if (url) URL.revokeObjectURL(url);
      }
    }
  }
  if (!signal.aborted) {
    pictureTimer = setTimeout(loadPictures, livePreview ? LIVE_PREVIEW_EVERY : IDLE_PREVIEW_EVERY);
  }
}

// ---------------------------------------------------------------- Readings

function checkPowerWatch(address, computer, result) {
  const watch = powerWatch.get(address);
  if (!watch) return;
  if (Date.now() > watch.until) {
    powerWatch.delete(address);
    return;
  }
  if (watch.expect === "online" && result.reachable) {
    powerWatch.delete(address);
    say(`${computer.name} is awake and ready.`);
  } else if (watch.expect === "offline" && (!result.online || !result.reachable)) {
    powerWatch.delete(address);
    say(`${computer.name} went offline.`);
  }
}

const reading = new Map();
function read(computer, signal) {
  const { address } = computer;
  const port = portOf(computer);
  const previous = reading.get(address);
  if (previous?.port === port && previous.signal === signal) return previous.task;
  const request = { port, signal };
  reading.set(address, request);
  const current = () => {
    const latest = find(address);
    return !signal.aborted && reading.get(address) === request && latest && portOf(latest) === port
      && (!computer.online || latest.online);
  };
  request.task = (async () => {
    try {
      const query = new URLSearchParams({ address, port });
      const result = await panelRequest("status?" + query, response => response.json(), { signal });
      if (!current()) return;
      const last = readings.get(address);
      if (result.load) {
        result.sampledAt = Date.now();
        result.sampledPort = port;
      } else if (result.reachable && last?.sampledPort === port && Date.now() - last.sampledAt < STALE_AFTER) {
        // A missed poll must not renew the previous sample's lifetime.
        result.sampledAt = last.sampledAt;
        result.sampledPort = port;
        result.load = last.load;
        result.hardware ??= last.hardware;
        result.jobs ??= last.jobs;
      }
      const ready = result.reachable && !result.busy && (!last?.reachable || last.busy);
      readings.set(address, result);
      checkPowerWatch(address, computer, result);
      if (ready && address === selected) void loadPictures();
    } catch (error) {
      if (!current()) return;
      readings.set(address, { error: error.status ? error.message : "Can’t reach the panel" });
    } finally {
      if (reading.get(address) === request) reading.delete(address);
    }
    show();
  })();
  return request.task;
}

let selectedTimer;
let selectedRound = 0;
async function readSelected() {
  clearTimeout(selectedTimer);
  if (!polling) return;
  const mine = ++selectedRound;
  const { signal } = polling;
  const computer = find(selected);
  if (computer) await read(computer, signal);
  if (!signal.aborted && mine === selectedRound) selectedTimer = setTimeout(readSelected, READING_EVERY);
}

let listTimer;
let listSignal;
let polling;

async function loadSessions(signal) {
  try {
    activeSessions = await panelRequest("sessions", r => r.json(), { signal });
  } catch {
    // Non-fatal
  }
}

async function loadComputers(forceRefresh = false) {
  clearTimeout(listTimer);
  if (!polling || (!forceRefresh && listSignal === polling.signal)) return;
  const { signal } = polling;
  listSignal = signal;
  const note = byId("list-note");
  try {
    const path = forceRefresh ? "devices?refresh=1" : "devices";
    const found = await panelRequest(path, response => response.json(), { signal });
    if (signal.aborted) return;
    await loadSessions(signal);
    if (signal.aborted) return;
    for (const [addr, dev] of manualComputers) {
      if (!found.some(c => c.address === addr)) found.push(dev);
    }
    const place = ({ address }) => computers.findIndex(c => c.address === address) >>> 0;
    found.sort((a, b) => place(a) - place(b) || b.online - a.online);
    const first = !computers.length;
    const before = cardsDrawn;
    computers = found;
    for (const address of readings.keys()) {
      if (!find(address)?.online) readings.delete(address);
    }
    note.hidden = computers.length > 1;
    note.textContent = "To see other computers here, install Computer Link on them and sign in to the same Tailscale account.";
    if (!computers.length) {
      selected = null;
      show();
    } else if (find(selected)) show();
    else route();
    if (before !== cardsDrawn) centre();
    if (first) say("");
    for (const computer of computers) {
      if (computer.online && computer.address !== selected) void read(computer, signal);
    }
    if (forceRefresh) {
      logEvent("Refreshed computer list.");
      void readSelected();
    }
  } catch (error) {
    if (signal.aborted) return;
    const why = error.status ? error.message : "Can’t reach the panel. Check that Tailscale is on.";
    note.hidden = computers.length > 0;
    note.textContent = why;
    if (computers.length) say(why, true);
  }
  listSignal = undefined;
  listTimer = setTimeout(() => loadComputers(false), LIST_EVERY);
}

function syncPolling() {
  if (document.hidden || !navigator.onLine) {
    stopPolling();
  } else if (!polling) {
    polling = new AbortController();
    void loadComputers();
    void readSelected();
    void loadPictures();
  }
}

function stopPolling() {
  polling?.abort();
  polling = undefined;
  listSignal = undefined;
  pictures?.abort();
  clearTimeout(listTimer);
  clearTimeout(selectedTimer);
  clearTimeout(pictureTimer);
}

document.addEventListener("visibilitychange", syncPolling);
window.addEventListener("online", syncPolling);
window.addEventListener("offline", syncPolling);
window.addEventListener("pagehide", stopPolling);
window.addEventListener("pageshow", syncPolling);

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
  if (busy || !computer) return;
  const mac = settings[computer.address]?.mac ?? "";
  if (action === "wake" && !MAC.test(mac)) return editSettings(computer, true);
  busy = true;
  show();
  say("Sending…");
  try {
    const port = action === "wake" ? computer.port : portOf(computer);
    const reply = await panelRequest("request", response => response.text(), {
      body: { action, address: computer.address, port, mac },
    });
    const expect = action === "wake" ? "online" : "offline";
    const note = action === "wake"
      ? "Wake packet sent — watching for this computer to come online…"
      : `Sent ${action} — watching for this computer to go offline…`;
    powerWatch.set(computer.address, { expect, note, until: Date.now() + 90_000 });
    say(reply);
    void loadComputers(true);
  } catch (error) {
    say(error.status ? error.message
      : "The connection dropped. The request may have taken effect. Check the computer before trying again.", true);
  } finally {
    busy = false;
    show();
  }
}

async function setRemoteHosting(computer, enable) {
  if (busy || !computer) return;
  busy = true;
  show();
  say(enable ? `Starting hosting on ${computer.name}…` : `Stopping hosting on ${computer.name}…`);
  try {
    const reply = await panelRequest("hosting", r => r.text(), {
      body: { address: computer.address, port: portOf(computer), enable },
    });
    say(reply);
    void readSelected();
  } catch (error) {
    say(error.message || "Could not change hosting state.", true);
  } finally {
    busy = false;
    show();
  }
}

async function endHostSession(computer) {
  if (busy || !computer) return;
  busy = true;
  show();
  say(`Disconnecting session on ${computer.name}…`);
  try {
    const reply = await panelRequest("session/end", r => r.text(), {
      body: { address: computer.address, port: portOf(computer) },
    });
    say(reply);
    void readSelected();
  } catch (error) {
    say(error.message || "Could not end session.", true);
  } finally {
    busy = false;
    show();
  }
}

let confirmed = null;
function askConfirm(title, note, label, danger, onConfirm) {
  if (busy) return;
  byId("confirm-title").textContent = title;
  byId("confirm-note").textContent = note;
  const button = byId("confirm-action");
  button.textContent = label;
  button.className = danger ? "danger" : "primary";
  confirmed = onConfirm;
  confirmDialog.showModal();
}

function ask(action, label) {
  const computer = find(selected);
  if (busy || !computer) return;
  const note = computer.relay
    ? "Save your work first. The panel won’t work until this computer is back."
    : "Save your work first. Open desktops and file transfers will end.";
  askConfirm(`${label} ${computer.name}?`, note, label, action !== "sleep", () => send(computer, action));
}
byId("confirm-action").addEventListener("click", () => {
  confirmDialog.close();
  void confirmed?.();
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

byId("refresh-btn").addEventListener("click", () => void loadComputers(true));
byId("find-btn").addEventListener("click", () => window.PanelTools?.open("find"));
byId("log-btn").addEventListener("click", () => window.PanelTools?.open("log"));

// Expose clean API for tools.js
window.Panel = {
  getComputers: () => computers,
  getReadings: () => readings,
  getSelected: () => find(selected),
  getSessions: () => activeSessions,
  getLog: () => activityLog,
  clearLog: () => { activityLog.length = 0; window.dispatchEvent(new CustomEvent("panel-log")); },
  portOf,
  stateOf,
  formatBytes,
  say,
  logEvent,
  askConfirm,
  select,
  addManualComputer,
  wake: computer => send(computer, "wake"),
  refreshSessions: async () => {
    await loadSessions();
    show();
  },
};

syncPolling();
