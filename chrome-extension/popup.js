const nativeHost = "com.open_remote_desktop.ord";
const defaultPort = 47820;

const statusMessage = document.querySelector("#status");
const list = document.querySelector("#device-list");
const template = document.querySelector("#device-template");
const refreshButton = document.querySelector("#refresh");
const openButton = document.querySelector("#open-app");
const port = document.querySelector("#port");
const viewOnly = document.querySelector("#view-only");

let busy = false;

function showStatus(message, error = false) {
  statusMessage.textContent = message;
  statusMessage.toggleAttribute("data-error", error);
}

async function send(request, expectedResult) {
  let reply;
  try {
    reply = await chrome.runtime.sendNativeMessage(nativeHost, request);
  } catch (error) {
    if (/not found|forbidden/i.test(error.message)) {
      const { os } = await chrome.runtime.getPlatformInfo();
      if (os === "win") {
        throw new Error("Double-click Setup ORD.cmd in the ORD folder, then click Refresh.");
      }
      throw new Error("Run `ord config` on this computer, then click Refresh.");
    }
    throw new Error("Chrome could not reach ORD. Check the companion installation and try again.");
  }
  if (reply?.result === "error") {
    throw new Error(reply.message);
  }
  if (reply?.result !== expectedResult) {
    throw new Error("Unexpected reply from ORD. Rebuild ORD and register the companion again.");
  }
  return reply;
}

async function runAction(action) {
  if (busy) return;
  busy = true;
  refreshButton.disabled = true;
  openButton.disabled = true;
  list.inert = true;
  try {
    await action();
  } catch (error) {
    showStatus(error.message, true);
  } finally {
    busy = false;
    refreshButton.disabled = false;
    openButton.disabled = false;
    list.inert = false;
  }
}

function refresh() {
  return runAction(async () => {
    showStatus("Finding your devices…");
    list.hidden = true;
    list.replaceChildren();
    const { devices } = await send({ action: "devices" }, "devices");
    if (devices.length === 0) {
      showStatus("No other devices on your Tailscale account have a Tailscale IPv4 address.");
      return;
    }
    for (const device of devices) list.append(deviceRow(device));
    list.hidden = false;
    showStatus("");
  });
}

function deviceRow(device) {
  const row = template.content.firstElementChild.cloneNode(true);
  const name = device.name || device.address;
  const title = row.querySelector(".device-name");
  title.textContent = name;
  title.title = name;
  row.toggleAttribute("data-online", device.online);
  row.querySelector(".device-address").textContent =
    `${device.online ? "Online" : "Offline"} · ${device.address}`;

  const connect = row.querySelector(".connect");
  const browse = row.querySelector(".browse");
  connect.setAttribute("aria-label", `Connect to ${name}`);
  browse.setAttribute("aria-label", `Open Videos on ${name}`);
  connect.disabled = !device.online;
  browse.disabled = !device.online || !device.dns;
  if (!device.dns) browse.title = "Turn on MagicDNS in the Tailscale admin console to use Videos.";
  connect.addEventListener("click", () => openSession("connect", device.address));
  browse.addEventListener("click", () => openVideos(device.dns));
  return row;
}

// Videos is a web page the device's host serves over HTTPS.
function openVideos(dns) {
  if (!port.reportValidity()) return;
  const suffix = port.valueAsNumber === 443 ? "" : `:${port.valueAsNumber}`;
  chrome.tabs.create({ url: `https://${dns}${suffix}/videos/` });
  window.close();
}

function openSession(action, address) {
  if (!port.reportValidity()) return;
  const request = { action, address, port: port.valueAsNumber, view_only: viewOnly.checked };
  return runAction(async () => {
    showStatus("Starting ORD…");
    await send(request, "launched");
    showStatus("Opening desktop session in ORD…");
  });
}

async function saveSettings() {
  const settings = { viewOnly: viewOnly.checked };
  if (port.validity.valid) settings.port = port.valueAsNumber;
  try {
    await chrome.storage.local.set(settings);
  } catch {
    showStatus("Could not save your session settings.", true);
  }
}

refreshButton.addEventListener("click", refresh);
openButton.addEventListener("click", () => runAction(async () => {
  showStatus("Starting ORD…");
  await send({ action: "open_app" }, "launched");
  showStatus("Opening the ORD launcher…");
}));
port.addEventListener("change", saveSettings);
viewOnly.addEventListener("change", saveSettings);

async function init() {
  try {
    const settings = await chrome.storage.local.get({ port: defaultPort, viewOnly: false });
    port.value = settings.port;
    viewOnly.checked = settings.viewOnly;
  } catch {
    port.value = defaultPort;
  }
  port.disabled = false;
  viewOnly.disabled = false;
  await refresh();
}

init();
