"use strict";

(() => {
  const byId = id => document.getElementById(id);
  const P = () => window.Panel;

  // --------------------------------------------------- Dialog light-dismiss
  const dialogs = [...document.querySelectorAll("dialog")];
  for (const dialog of dialogs) {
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

  function el(tag, attrs = {}, ...children) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (v == null || v === false) continue;
      if (k === "class") node.className = v;
      else if (k === "on") for (const [ev, fn] of Object.entries(v)) node.addEventListener(ev, fn);
      else node.setAttribute(k, v === true ? "" : String(v));
    }
    node.append(...children);
    return node;
  }

  function formatAgo(unixSecs) {
    if (!unixSecs) return "";
    const diff = Math.max(0, Math.floor(Date.now() / 1000 - unixSecs));
    if (diff < 60) return "just now";
    if (diff < 3600) return Math.floor(diff / 60) + "m ago";
    if (diff < 86400) return Math.floor(diff / 3600) + "h ago";
    return Math.floor(diff / 86400) + "d ago";
  }

  function formatElapsed(secs) {
    const s = Math.max(0, Math.floor(secs || 0));
    if (s < 60) return `${s}s`;
    const m = Math.floor(s / 60);
    if (m < 60) return `${m}m ${s % 60}s`;
    const h = Math.floor(m / 60);
    return `${h}h ${m % 60}m`;
  }

  function formatRate(bps) {
    if (bps == null || !isFinite(bps)) return "–";
    return P().formatBytes(Math.max(0, bps)) + "/s";
  }

  function activeComputer(override) {
    return override || P().getSelected();
  }

  // --------------------------------------------------------- Find computer
  const findSheet = byId("find-sheet");
  const findQuery = byId("find-query");
  const findGroups = byId("find-groups");

  function renderFind() {
    const q = findQuery.value.trim().toLowerCase();
    const list = P().getComputers().filter(c => {
      if (!q) return true;
      return c.name.toLowerCase().includes(q)
        || c.address.toLowerCase().includes(q)
        || (c.os || "").toLowerCase().includes(q)
        || (c.dns || "").toLowerCase().includes(q);
    });
    const groups = [
      ["Hosting", []],
      ["Online, not hosting", []],
      ["Offline", []],
    ];
    for (const c of list) {
      const [st] = P().stateOf(c);
      if (st === "ready" || st === "busy") groups[0][1].push(c);
      else if (c.online) groups[1][1].push(c);
      else groups[2][1].push(c);
    }
    const nodes = [];
    for (const [label, items] of groups) {
      if (!items.length) continue;
      const box = el("div", {}, el("div", { class: "group-label" }, label));
      const rows = el("div", { class: "list" });
      for (const c of items) {
        const [st, stText] = P().stateOf(c);
        const subParts = [c.address];
        if (c.os) subParts.push(c.os);
        if (c.relayed) subParts.push(c.relay_region ? `Relay (${c.relay_region})` : "Relay");
        if (!c.online && c.last_seen) subParts.push("Last seen " + formatAgo(c.last_seen));
        else subParts.push(stText);

        const actions = el("div", { class: "row-actions" });
        if ((st === "offline" || st === "idle") && !c.relay) {
          actions.append(el("button", {
            type: "button",
            class: "sm-btn",
            on: { click: e => { e.stopPropagation(); findSheet.close(); void P().wake(c); } },
          }, "Wake"));
        }
        actions.append(el("button", {
          type: "button",
          class: "sm-btn primary",
          on: { click: () => { findSheet.close(); P().select(c.address, "smooth"); } },
        }, "Select"));

        rows.append(el("div", { class: "row" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title" }, c.name),
            el("div", { class: "row-sub" }, subParts.join(" · "))
          ),
          actions
        ));
      }
      box.append(rows);
      nodes.push(box);
    }
    findGroups.replaceChildren(...(nodes.length ? nodes : [el("p", { class: "empty-note" }, "No matching computers.")]));
  }

  findQuery.addEventListener("input", renderFind);
  byId("manual-form").addEventListener("submit", async e => {
    e.preventDefault();
    const target = byId("manual-target").value.trim();
    const errEl = byId("manual-error");
    errEl.textContent = "";
    if (!target) { errEl.textContent = "Enter a Tailscale name or IP."; return; }
    try {
      const dev = await panelRequest("resolve?" + new URLSearchParams({ target }), r => r.json());
      byId("manual-target").value = "";
      findSheet.close();
      P().addManualComputer(dev);
      P().say(`Opened ${dev.name} (${dev.address}).`);
    } catch (err) {
      errEl.textContent = err.message || "Could not resolve that address.";
    }
  });

  // ------------------------------------------------ Files, Sync & Backups
  const filesSheet = byId("files-sheet");
  let filesComp = null;
  let browsePath = "";
  let browseParent = null;
  let browseRequest;
  let uploadXhr = null;
  let syncPull = false;

  function openFiles(target) {
    const { address, name } = target;
    const port = P().portOf(target);
    if (filesComp?.address !== address || filesComp.port !== port) {
      // Never carry a destination, file selection or destructive sync option to a new host.
      byId("upload-folder").value = "";
      byId("upload-input").value = "";
      byId("sync-form").reset();
      setSyncDirection(false);
      browsePath = "";
    }
    filesComp = { address, port, name };
    byId("files-title").textContent = `Files · ${name}`;
    if (!uploadXhr) byId("upload-status").textContent = "";
    if (!byId("sync-run").disabled) byId("sync-status").textContent = "";
    switchFilesTab("send");
    filesSheet.showModal();
    filesSheet.scrollTop = 0;
    filesSheet.querySelector(".subtabs").scrollLeft = 0;
  }

  function switchFilesTab(tab) {
    for (const btn of filesSheet.querySelectorAll("[data-files-tab]")) {
      const active = btn.dataset.filesTab === tab;
      btn.setAttribute("aria-selected", active);
      btn.tabIndex = active ? 0 : -1;
    }
    for (const name of ["send", "browse", "received", "sync"]) {
      byId(`files-${name}-pane`).hidden = name !== tab;
    }
    if (tab === "browse") void loadRemoteDir(browsePath || null);
    if (tab === "received") void loadReceived();
    if (tab === "sync") void loadBackups();
  }

  for (const btn of filesSheet.querySelectorAll("[data-files-tab]")) {
    btn.addEventListener("click", () => switchFilesTab(btn.dataset.filesTab));
  }

  byId("upload-go").addEventListener("click", async () => {
    const input = byId("upload-input");
    const list = [...(input.files || [])];
    if (!list.length || !filesComp) {
      byId("upload-status").textContent = "Choose at least one file first.";
      return;
    }
    // A batch can outlive its sheet, even while another computer's files are open.
    const { address, port, name } = filesComp;
    const folder = byId("upload-folder").value.trim();
    const prog = byId("upload-progress");
    const cancelBtn = byId("upload-cancel");
    const status = byId("upload-status");
    prog.hidden = false;
    cancelBtn.hidden = false;
    input.disabled = true;
    byId("upload-go").disabled = true;
    let sent = 0;
    try {
      for (const file of list) {
        status.textContent = `Sending ${file.name} to ${name} (${sent + 1}/${list.length})…`;
        prog.value = 0;
        const q = new URLSearchParams({ address, port, name: file.name });
        if (folder) q.set("folder", folder);
        await new Promise((resolve, reject) => {
          const xhr = uploadXhr = new XMLHttpRequest();
          xhr.open("POST", "/power/files/upload?" + q);
          xhr.setRequestHeader("Content-Type", "application/octet-stream");
          xhr.upload.onprogress = ev => {
            if (ev.lengthComputable) prog.value = Math.round((ev.loaded / ev.total) * 100);
          };
          xhr.onload = () => {
            if (xhr.status >= 200 && xhr.status < 300) resolve(xhr.responseText);
            else reject(new Error(xhr.responseText || `Upload failed (${xhr.status})`));
          };
          xhr.onerror = () => reject(new Error("Connection lost during upload."));
          xhr.onabort = () => reject(new Error("Upload cancelled."));
          xhr.send(file);
        });
        sent++;
      }
      status.textContent = `Sent ${sent} file${sent === 1 ? "" : "s"} to ${name}.`;
      P().logEvent(status.textContent);
      input.value = "";
    } catch (err) {
      status.textContent = `${name} · ${sent}/${list.length} sent. ${err.message || "Upload failed."}`;
      P().logEvent(status.textContent, true);
    } finally {
      uploadXhr = null;
      prog.hidden = true;
      cancelBtn.hidden = true;
      input.disabled = false;
      byId("upload-go").disabled = false;
    }
  });

  byId("upload-cancel").addEventListener("click", () => uploadXhr?.abort());

  function joinRemotePath(folder, name) {
    const sep = folder.includes("\\") && !folder.includes("/") ? "\\" : "/";
    return folder.endsWith(sep) ? folder + name : folder + sep + name;
  }

  filesSheet.addEventListener("close", () => {
    if (!filesSheet.open) browseRequest?.abort();
  });

  async function loadRemoteDir(path) {
    if (!filesComp) return;
    browseRequest?.abort();
    browseRequest = new AbortController();
    const { signal } = browseRequest;
    const { address, port } = filesComp;
    browseParent = null;
    byId("browse-up").disabled = true;
    byId("browse-use-dest").disabled = true;
    byId("browse-path").textContent = path || "";
    byId("browse-places").replaceChildren();
    const listEl = byId("browse-list");
    listEl.replaceChildren(el("p", { class: "empty-note" }, "Loading…"));
    try {
      const q = new URLSearchParams({ address, port });
      if (path) q.set("path", path);
      const data = await panelRequest("files/list?" + q, r => r.json(), { signal });
      if (signal.aborted) return;
      browsePath = data.path;
      browseParent = data.parent || null;
      byId("browse-path").textContent = data.path;
      byId("browse-up").disabled = !browseParent;
      byId("browse-use-dest").disabled = !browsePath;

      byId("browse-places").replaceChildren(...(data.places || []).map(place =>
        el("button", {
          type: "button",
          "aria-current": place === data.path ? "true" : null,
          on: { click: () => void loadRemoteDir(place) },
        }, place.split(/[/\\]/).filter(Boolean).pop() || place)
      ));

      const rows = [];
      for (const dir of data.folders || []) {
        const nextPath = joinRemotePath(data.path, dir);
        rows.push(el("div", { class: "row" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title" }, "📁 " + dir),
            el("div", { class: "row-sub" }, "Folder")
          ),
          el("div", { class: "row-actions" },
            el("button", { type: "button", class: "sm-btn", on: { click: () => void loadRemoteDir(nextPath) } }, "Open")
          )
        ));
      }
      for (const f of data.files || []) {
        const filePath = joinRemotePath(data.path, f.name);
        const dlQuery = new URLSearchParams({ address, port, path: filePath });
        rows.push(el("div", { class: "row" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title" }, f.name),
            el("div", { class: "row-sub" }, P().formatBytes(f.bytes) + (f.modified ? " · " + formatAgo(f.modified) : ""))
          ),
          el("div", { class: "row-actions" },
            el("a", {
              class: "sm-btn primary",
              href: "/power/files/download?" + dlQuery,
              download: f.name,
            }, "Download")
          )
        ));
      }
      listEl.replaceChildren(...(rows.length ? rows : [el("p", { class: "empty-note" }, "This folder is empty.")]));
    } catch (err) {
      if (signal.aborted) return;
      listEl.replaceChildren(el("p", { class: "err-text" }, err.message || "Could not list folder."));
    }
  }

  byId("browse-up").addEventListener("click", () => { if (browseParent) void loadRemoteDir(browseParent); });
  byId("browse-use-dest").addEventListener("click", () => {
    if (browsePath) {
      byId("upload-folder").value = browsePath;
      switchFilesTab("send");
      filesSheet.querySelector('[data-files-tab="send"]').focus();
    }
  });

  async function loadReceived() {
    const listEl = byId("received-list");
    listEl.replaceChildren(el("p", { class: "empty-note" }, "Loading…"));
    try {
      const data = await panelRequest("files/received", r => r.json());
      byId("received-folder").textContent = data.folder;
      const rows = (data.files || []).map(f => el("div", { class: "row" },
        el("div", { class: "row-main" },
          el("div", { class: "row-title" }, f.name),
          el("div", { class: "row-sub" }, P().formatBytes(f.bytes) + (f.modified ? " · " + formatAgo(f.modified) : ""))
        ),
        el("div", { class: "row-actions" },
          el("a", {
            class: "sm-btn primary",
            href: "/power/files/received/get?" + new URLSearchParams({ name: f.name }),
            download: f.name,
          }, "Download")
        )
      ));
      listEl.replaceChildren(...(rows.length ? rows : [el("p", { class: "empty-note" }, "No received files on this computer yet.")]));
    } catch (err) {
      listEl.replaceChildren(el("p", { class: "err-text" }, err.message || "Could not list received files."));
    }
  }

  function setSyncDirection(pull) {
    syncPull = pull;
    for (const btn of byId("sync-dir").querySelectorAll("button")) {
      btn.setAttribute("aria-pressed", String((btn.dataset.pull === "1") === pull));
    }
  }
  for (const btn of byId("sync-dir").querySelectorAll("button")) {
    btn.addEventListener("click", () => setSyncDirection(btn.dataset.pull === "1"));
  }

  byId("sync-form").addEventListener("submit", async e => {
    e.preventDefault();
    if (!filesComp) return;
    const { address, port, name } = filesComp;
    const status = byId("sync-status");
    const runBtn = byId("sync-run");
    const local_folder = byId("sync-local").value.trim();
    const remote_folder = byId("sync-remote").value.trim() || null;
    if (!local_folder) { status.textContent = "Enter a local folder path."; return; }
    runBtn.disabled = true;
    status.textContent = `Syncing with ${name}…`;
    try {
      const res = await panelRequest("sync", r => r.json(), {
        body: {
          address, port,
          local_folder,
          remote_folder,
          pull: syncPull,
          delete: byId("sync-delete").checked,
          verify: byId("sync-verify").checked,
        },
      });
      status.textContent = `Sync with ${name}: ${res.summary}` + (res.failed?.length ? ` (${res.failed.length} failed)` : "");
      P().logEvent(status.textContent);
    } catch (err) {
      status.textContent = `Sync with ${name}: ${err.message || "Sync failed."}`;
      P().logEvent(status.textContent, true);
    } finally {
      runBtn.disabled = false;
    }
  });

  async function loadBackups() {
    const listEl = byId("backups-list");
    listEl.replaceChildren(el("p", { class: "empty-note" }, "Loading…"));
    try {
      const backups = await panelRequest("backups", r => r.json());
      const rows = backups.map(b => el("div", { class: "row" },
        el("div", { class: "row-main" },
          el("div", { class: "row-title" }, `${b.name} → ${b.device}`),
          el("div", { class: "row-sub" }, [b.every, b.last_ok ? "Last OK " + formatAgo(b.last_ok) : "Not run yet", b.last_status].filter(Boolean).join(" · "))
        ),
        el("div", { class: "row-actions" },
          el("button", {
            type: "button",
            class: "sm-btn primary",
            on: {
              click: async ev => {
                const btn = ev.currentTarget;
                btn.disabled = true;
                btn.textContent = "Running…";
                try {
                  const res = await panelRequest("backups/run", r => r.json(), { body: { id: b.id } });
                  P().say(`Backup ${b.name}: ${res.summary}`);
                  void loadBackups();
                } catch (err) {
                  P().say(err.message || "Backup failed.", true);
                  btn.disabled = false;
                  btn.textContent = "Run now";
                }
              },
            },
          }, "Run now")
        )
      ));
      listEl.replaceChildren(...(rows.length ? rows : [el("p", { class: "empty-note" }, "No scheduled backups configured on this computer.")]));
    } catch (err) {
      listEl.replaceChildren(el("p", { class: "err-text" }, err.message || "Could not load backups."));
    }
  }

  // --------------------------------------------------------------- Terminal
  const termSheet = byId("terminal-sheet");
  const termOut = byId("term-out");
  const termUser = byId("term-user");
  let termComp = null;
  let termId = null;
  let termPollTimer = 0;

  function stripAnsi(text) {
    return text.replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "").replace(/\x1b\][^\x07]*\x07/g, "");
  }

  function appendTerm(text) {
    if (!text) return;
    const clean = stripAnsi(text).replace(/\r\n/g, "\n");
    termOut.textContent += clean;
    if (termOut.textContent.length > 60000) {
      termOut.textContent = termOut.textContent.slice(-45000);
    }
    termOut.scrollTop = termOut.scrollHeight;
  }

  async function closeTerminal(quiet = false) {
    clearTimeout(termPollTimer);
    const id = termId;
    termId = null;
    byId("term-disconnect").hidden = true;
    byId("term-connect").textContent = "Connect";
    if (id) {
      panelRequest("terminal/close", r => r.text(), { body: { id } }).catch(() => {});
    }
    if (!quiet) byId("term-status").textContent = "Disconnected.";
  }

  async function pollTerminal() {
    if (!termId) return;
    const mine = termId;
    try {
      const res = await panelRequest("terminal/poll?" + new URLSearchParams({ id: mine }), r => r.json());
      if (termId !== mine) return;
      if (res.output) appendTerm(res.output);
      if (res.closed) {
        const msg = res.error || (res.exit_code != null ? `Session exited (${res.exit_code}).` : "Session ended.");
        byId("term-status").textContent = msg;
        termId = null;
        byId("term-disconnect").hidden = true;
        byId("term-connect").textContent = "Reconnect";
        return;
      }
      termPollTimer = setTimeout(pollTerminal, res.output ? 80 : 220);
    } catch (err) {
      if (termId === mine) {
        byId("term-status").textContent = err.message || "Terminal disconnected.";
        termId = null;
        byId("term-disconnect").hidden = true;
      }
    }
  }

  async function sendTermData(data) {
    if (!termId) return;
    try {
      await panelRequest("terminal/input", r => r.text(), { body: { id: termId, data } });
    } catch (err) {
      byId("term-status").textContent = err.message || "Could not send input.";
    }
  }

  byId("term-connect").addEventListener("click", async () => {
    if (!termComp) return;
    await closeTerminal(true);
    const user = termUser.value.trim();
    try { localStorage.setItem("ord-term-user:" + termComp.address, user); } catch {}
    termOut.textContent = "";
    byId("term-status").textContent = `Connecting SSH to ${termComp.name} (${termComp.address})…`;
    try {
      const cols = Math.max(40, Math.min(140, Math.floor((termOut.clientWidth || 320) / 8)));
      const res = await panelRequest("terminal/open", r => r.json(), {
        body: { address: termComp.address, user: user || null, cols, rows: 24 },
      });
      termId = res.id;
      byId("term-disconnect").hidden = false;
      byId("term-connect").textContent = "Reconnect";
      byId("term-status").textContent = `Connected to ${termComp.name}`;
      void pollTerminal();
    } catch (err) {
      byId("term-status").textContent = err.message || "Could not open SSH terminal.";
    }
  });

  byId("term-disconnect").addEventListener("click", () => void closeTerminal(false));
  byId("term-clear").addEventListener("click", () => { termOut.textContent = ""; });
  for (const btn of termSheet.querySelectorAll("[data-tk]")) {
    btn.addEventListener("click", () => {
      const val = JSON.parse(`"${btn.dataset.tk}"`);
      void sendTermData(val);
    });
  }
  byId("term-send-form").addEventListener("submit", e => {
    e.preventDefault();
    const input = byId("term-input");
    const line = input.value;
    input.value = "";
    void sendTermData(line + "\r");
  });
  termSheet.addEventListener("close", () => void closeTerminal(true));

  // ------------------------------------------------ Display Topology / Monitors
  const displaysSheet = byId("displays-sheet");
  let dispComp = null;
  let dispState = null;
  let dispPollTimer = 0;

  async function sendDisplayCmd(command) {
    if (!dispComp) return;
    try {
      dispState = await panelRequest("displays", r => r.json(), {
        body: { address: dispComp.address, port: P().portOf(dispComp), command },
      });
      renderDisplays();
    } catch (err) {
      byId("displays-msg").textContent = err.message || "Display command failed.";
    }
  }

  async function loadDisplays() {
    if (!dispComp) return;
    byId("displays-msg").textContent = "Loading display layout…";
    try {
      dispState = await panelRequest("displays?" + new URLSearchParams({
        address: dispComp.address,
        port: P().portOf(dispComp),
      }), r => r.json());
      renderDisplays();
    } catch (err) {
      byId("displays-msg").textContent = err.message || "Could not read display topology.";
      byId("displays-list").replaceChildren();
    }
  }

  function renderDisplays() {
    clearTimeout(dispPollTimer);
    const st = dispState;
    if (!st) return;
    const pendingBox = byId("displays-pending");
    if (st.pending) {
      pendingBox.hidden = false;
      byId("displays-pending-text").textContent = `${st.pending.detail} (${st.pending.seconds}s)`;
      byId("displays-keep").textContent = st.pending.delayed ? "Apply now" : "Keep";
      byId("displays-revert").textContent = st.pending.delayed ? "Cancel" : "Revert";
      if (displaysSheet.open) dispPollTimer = setTimeout(() => void sendDisplayCmd("Status"), 1000);
    } else {
      pendingBox.hidden = true;
    }

    byId("displays-msg").textContent = st.message || (!st.mutable ? "Read-only display list on this host." : "");

    const presetsEl = byId("displays-presets");
    presetsEl.replaceChildren(...(st.presets || []).map(p =>
      el("button", {
        type: "button",
        "aria-current": p.name === st.active_preset ? "true" : null,
        on: { click: () => void sendDisplayCmd({ Preset: { name: p.name } }) },
      }, p.name)
    ));

    const activeScreens = (st.monitors || []).filter(m => m.active).map((m, i) => ({
      index: i,
      name: m.label || `Display ${m.number}`,
      x: m.x,
      y: m.y,
      width: m.width || 1920,
      height: m.height || 1080,
      primary: m.primary,
    }));
    const canvas = byId("displays-canvas");
    if (activeScreens.length) drawScreens(canvas, activeScreens, { label: "Display", pick: () => {} });
    else canvas.replaceChildren();

    const list = byId("displays-list");
    const rows = (st.monitors || []).map(m => {
      const card = el("div", { class: "hw-card" });
      const head = el("h3", {},
        el("span", {}, `${m.number}. ${m.label || m.capture_name || m.path}`),
        el("span", { class: "badge" + (m.primary ? " accent" : m.active ? " ok" : "") },
          m.primary ? "Primary" : m.active ? "Active" : "Off")
      );
      card.append(head);
      card.append(el("div", { class: "row-sub" },
        `${m.width}×${m.height}${m.hz ? " @ " + m.hz + " Hz" : ""} · pos (${m.x}, ${m.y})${m.connection ? " · " + m.connection : ""}`
      ));

      if (st.mutable) {
        const controls = el("div", { class: "inline-actions" });
        const activePaths = st.monitors.filter(x => x.active).map(x => x.path);
        const toggleBtn = el("button", {
          type: "button",
          class: "sm-btn",
          disabled: m.active && activePaths.length <= 1,
          on: {
            click: () => {
              const next = m.active
                ? activePaths.filter(p => p !== m.path)
                : [...activePaths, m.path];
              void sendDisplayCmd({ Selection: { paths: next } });
            },
          },
        }, m.active ? "Turn off" : "Turn on");
        controls.append(toggleBtn);

        if (m.active && activeScreens.length > 1) {
          const nudge = (dx, dy) => {
            const positions = st.monitors.filter(x => x.active).map(x => ({
              path: x.path,
              x: x.path === m.path ? x.x + dx : x.x,
              y: x.path === m.path ? x.y + dy : x.y,
            }));
            void sendDisplayCmd({ Arrange: { positions } });
          };
          controls.append(
            el("button", { type: "button", class: "sm-btn", on: { click: () => nudge(-200, 0) } }, "←"),
            el("button", { type: "button", class: "sm-btn", on: { click: () => nudge(200, 0) } }, "→"),
            el("button", { type: "button", class: "sm-btn", on: { click: () => nudge(0, -200) } }, "↑"),
            el("button", { type: "button", class: "sm-btn", on: { click: () => nudge(0, 200) } }, "↓")
          );
        }
        card.append(controls);

        if (m.active && m.modes && m.modes.length > 1) {
          const sel = el("select", { class: "box" });
          for (const mode of m.modes) {
            const label = `${mode.width}×${mode.height} @ ${mode.hz} Hz${mode.interlaced ? "i" : ""}`;
            const opt = el("option", { value: JSON.stringify(mode) }, label);
            if (mode.width === m.width && mode.height === m.height && mode.hz === m.hz) opt.selected = true;
            sel.append(opt);
          }
          sel.addEventListener("change", () => {
            const chosen = JSON.parse(sel.value);
            void sendDisplayCmd({
              Mode: {
                path: m.path,
                width: chosen.width,
                height: chosen.height,
                hz: chosen.hz,
                interlaced: chosen.interlaced,
              },
            });
          });
          card.append(sel);
        }
      }
      return card;
    });
    list.replaceChildren(...(rows.length ? rows : [el("p", { class: "empty-note" }, "No displays reported.")]));
  }

  byId("displays-identify").addEventListener("click", () => void sendDisplayCmd("Identify"));
  byId("displays-refresh").addEventListener("click", () => void sendDisplayCmd("Refresh"));
  byId("displays-keep").addEventListener("click", () => void sendDisplayCmd("Keep"));
  byId("displays-revert").addEventListener("click", () => void sendDisplayCmd("Revert"));
  displaysSheet.addEventListener("close", () => clearTimeout(dispPollTimer));

  // --------------------------------------------------- Hardware & Activity
  const hwSheet = byId("hardware-sheet");
  let hwComp = null;
  let hwTimer = 0;
  let hwRound = 0;

  function barEl(pct, hot = false) {
    const fill = el("i", { class: hot ? "hot" : "" });
    fill.style.width = `${Math.max(0, Math.min(100, pct || 0))}%`;
    return el("div", { class: "hw-bar" }, fill);
  }

  async function pollHardware() {
    clearTimeout(hwTimer);
    if (!hwSheet.open || !hwComp) return;
    const round = ++hwRound;
    const current = () => hwSheet.open && round === hwRound;
    try {
      const q = new URLSearchParams({
        address: hwComp.address,
        port: P().portOf(hwComp),
        detail: "1",
      });
      const st = await panelRequest("status?" + q, r => r.json());
      if (!current()) return;
      renderHardware(st);
    } catch (err) {
      if (!current()) return;
      byId("hw-uptime").textContent = "";
      byId("hw-sections").replaceChildren(el("p", { class: "err-text" }, err.message || "Could not read hardware."));
    }
    if (current()) hwTimer = setTimeout(pollHardware, 2000);
  }

  function renderHardware(st) {
    const d = st.detail;
    const l = st.load || {};
    const h = st.hardware || {};
    byId("hw-uptime").textContent = d?.uptime_label ? `Uptime: ${d.uptime_label}` : "";
    const sections = [];

    // Active render / encode / build / compute jobs
    const activeJobs = st.jobs || [];
    if (activeJobs.length) {
      const jobsCard = el("div", { class: "hw-card" },
        el("h3", {},
          el("span", {}, "Running Jobs"),
          el("span", { class: "badge accent" }, `${activeJobs.length} active`)
        )
      );
      const jobList = el("div", { class: "list" });
      for (const job of activeJobs) {
        const cpuStr = job.cpu_tenths != null ? `${(job.cpu_tenths / 10).toFixed(1)}% CPU` : "– CPU";
        const subParts = [];
        if (job.elapsed_secs != null) subParts.push(formatElapsed(job.elapsed_secs));
        subParts.push(cpuStr);
        if (job.memory) subParts.push(P().formatBytes(job.memory));
        subParts.push(`pid ${job.pid}`);
        jobList.append(el("div", { class: "row" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title" },
              el("span", {}, job.name + " "),
              el("span", { class: "job-kind" }, job.kind)
            ),
            el("div", { class: "row-sub mono" }, subParts.join(" · "))
          ),
          el("div", { class: "row-actions" },
            el("button", {
              type: "button",
              class: "sm-btn danger",
              on: {
                click: () => {
                  P().askConfirm(
                    `Stop ${job.name}?`,
                    `Asks ${job.name} (pid ${job.pid}) to exit on ${hwComp.name}. Unsaved work in it is lost.`,
                    "Stop",
                    true,
                    async () => {
                      try {
                        const msg = await panelRequest("process/stop", r => r.text(), {
                          body: { address: hwComp.address, port: P().portOf(hwComp), pid: job.pid, name: job.name },
                        });
                        P().say(msg);
                        void pollHardware();
                      } catch (err) {
                        P().say(err.message || "Could not stop process.", true);
                      }
                    }
                  );
                },
              },
            }, "Stop")
          )
        ));
      }
      jobsCard.append(jobList);
      sections.push(jobsCard);
    }

    // CPU
    const cpuCard = el("div", { class: "hw-card" },
      el("h3", {}, el("span", {}, "CPU"), el("span", { class: "muted" }, l.cpu_celsius != null ? `${l.cpu_celsius} °C` : "")),
      el("div", { class: "hw-kv" },
        el("span", {}, l.cpu_percent != null ? `${l.cpu_percent}%` : "–"),
        el("span", { class: "muted" }, [d?.cpu_ghz ? d.cpu_ghz.toFixed(2) + " GHz" : "", d?.load_1 != null ? `load ${d.load_1.toFixed(2)}` : ""].filter(Boolean).join(" · "))
      )
    );
    if (l.cpu_percent != null) cpuCard.append(barEl(l.cpu_percent, l.cpu_percent >= 85));
    sections.push(cpuCard);

    // GPUs
    for (const gpu of d?.gpus || []) {
      const vram = gpu.memory_used != null && gpu.memory_total > 0
        ? `${P().formatBytes(gpu.memory_used)} / ${P().formatBytes(gpu.memory_total)} · ${Math.min(100, Math.round(gpu.memory_used * 100 / gpu.memory_total))}%`
        : gpu.memory_used != null ? P().formatBytes(gpu.memory_used) : "";
      const gpuCard = el("div", { class: "hw-card" },
        el("h3", {}, el("span", {}, gpu.name || "GPU"), el("span", { class: "muted" }, gpu.celsius != null ? `${gpu.celsius} °C` : "")),
        el("div", { class: "hw-kv" },
          el("span", {}, gpu.percent != null ? `${gpu.percent}%` : "–"),
          el("span", { class: "muted" }, [vram, gpu.watts != null ? `${Math.round(gpu.watts)} W` : ""].filter(Boolean).join(" · "))
        )
      );
      if (gpu.percent != null) gpuCard.append(barEl(gpu.percent, gpu.percent >= 85));
      sections.push(gpuCard);
    }

    // Memory & Swap
    if (h.memory_total) {
      const memPct = h.memory_used != null ? Math.round((h.memory_used / h.memory_total) * 100) : null;
      const memCard = el("div", { class: "hw-card" },
        el("h3", {}, el("span", {}, "Memory"), el("span", { class: "muted" }, memPct != null ? `${memPct}%` : "")),
        el("div", { class: "hw-kv" },
          el("span", {}, h.memory_used != null ? `${P().formatBytes(h.memory_used)} / ${P().formatBytes(h.memory_total)}` : P().formatBytes(h.memory_total)),
          el("span", { class: "muted" }, d?.swap_total > 0 && d.swap_used != null ? `Swap ${P().formatBytes(d.swap_used)} / ${P().formatBytes(d.swap_total)} · ${Math.round(d.swap_used * 100 / d.swap_total)}%` : "")
        )
      );
      if (memPct != null) memCard.append(barEl(memPct, memPct >= 90));
      sections.push(memCard);
    }

    // Drives
    if (d?.drives?.length) {
      const drvCard = el("div", { class: "hw-card" }, el("h3", {}, "Drives"));
      for (const drv of d.drives) {
        const pct = drv.total ? Math.round((drv.used / drv.total) * 100) : 0;
        drvCard.append(
          el("div", { class: "hw-kv" },
            el("span", { class: "mono" }, drv.mount),
            el("span", { class: "muted" }, [`${P().formatBytes(drv.used)} / ${P().formatBytes(drv.total)}`, drv.celsius != null ? `${drv.celsius} °C` : ""].filter(Boolean).join(" · "))
          ),
          barEl(pct, pct >= 90)
        );
      }
      sections.push(drvCard);
    }

    // Network & Power
    const netPower = el("div", { class: "hw-card" }, el("h3", {}, "Network & Power"));
    netPower.append(
      el("div", { class: "hw-kv" }, el("span", {}, "Network"), el("span", { class: "mono" }, `↓ ${formatRate(d?.net_down)} · ↑ ${formatRate(d?.net_up)}`))
    );
    if (h.power_watts != null) {
      netPower.append(
        el("div", { class: "hw-kv" },
          el("span", {}, "Power"),
          el("span", {}, `${Math.round(h.power_watts)} W` + (d?.power_cost_hour ? ` · ${d.power_cost_hour}` : ""))
        )
      );
    }
    if (h.power_note || d?.power_detail) {
      netPower.append(el("div", { class: "row-sub" }, d?.power_detail || h.power_note));
    }
    if (!d?.fan_controls?.length && d?.fans?.length) {
      netPower.append(el("div", { class: "row-sub" },
        "Fans: " + d.fans.map(f => `${f.label} ${f.rpm} RPM`).join(" · ")
      ));
    }
    sections.push(netPower);

    // Activity / Processes
    const procCard = el("div", { class: "hw-card" }, el("h3", {}, "Activity (Top Processes)"));
    const procs = d?.processes || [];
    if (!procs.length) {
      procCard.append(el("p", { class: "empty-note" }, "Nothing is using much right now."));
    } else {
      const list = el("div", { class: "list" });
      for (const proc of procs) {
        const actions = el("div", { class: "row-actions" });
        if (!proc.own) {
          actions.append(el("button", {
            type: "button",
            class: "sm-btn danger",
            on: {
              click: () => {
                P().askConfirm(
                  `Stop ${proc.name}?`,
                  `Asks ${proc.name} (pid ${proc.pid}) to exit on ${hwComp.name}. Unsaved work in it is lost.`,
                  "Stop",
                  true,
                  async () => {
                    try {
                      const msg = await panelRequest("process/stop", r => r.text(), {
                        body: { address: hwComp.address, port: P().portOf(hwComp), pid: proc.pid, name: proc.name },
                      });
                      P().say(msg);
                      void pollHardware();
                    } catch (err) {
                      P().say(err.message || "Could not stop process.", true);
                    }
                  }
                );
              },
            },
          }, "Stop"));
        }
        const cpuStr = proc.cpu_tenths != null
          ? `${(proc.cpu_tenths / 10).toFixed(1)}% CPU`
          : (proc.cpu_percent != null ? `${proc.cpu_percent.toFixed(1)}% CPU` : "– CPU");
        list.append(el("div", { class: "row" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title" }, proc.name),
            el("div", { class: "row-sub mono" }, `${cpuStr} · ${P().formatBytes(proc.memory)} · pid ${proc.pid}`)
          ),
          actions
        ));
      }
      procCard.append(list);
    }
    sections.push(procCard);

    // Fans
    const fanControls = d?.fan_controls || [];
    if (fanControls.length) {
      const hasRpm = f => f.rpm != null && f.rpm > 0;
      const anyCtrl = fanControls.some(f => f.controllable && hasRpm(f));
      const sendFan = async (id, mode, percent) => {
        try {
          const body = { address: hwComp.address, port: P().portOf(hwComp), mode };
          if (id != null) body.id = id;
          if (percent != null) body.percent = percent;
          const msg = await panelRequest("fan", r => r.text(), { body });
          P().say(msg);
          void pollHardware();
        } catch (err) {
          P().say(err.message || "Could not change fan speed.", true);
        }
      };
      const fanHeader = el("div", { class: "fan-header" }, el("h3", {}, "Fans"));
      if (anyCtrl) {
        fanHeader.append(el("div", { class: "row-actions" },
          el("button", { type: "button", class: "sm-btn", on: { click: () => void sendFan(null, "auto", null) } }, "All Auto"),
          el("button", { type: "button", class: "sm-btn", on: { click: () => void sendFan(null, "full", null) } }, "All Max")
        ));
      }
      const fanCard = el("div", { class: "hw-card" }, fanHeader);
      const fanList = el("div", { class: "list" });
      for (const fan of fanControls) {
        const parts = [];
        if (fan.rpm != null) parts.push(`${fan.rpm} RPM`);
        if (fan.percent != null) parts.push(`${fan.percent}%`);
        if (fan.controllable && fan.mode) parts.push(fan.mode === "Full" ? "Max" : fan.mode);
        const sub = parts.length ? parts.join(" · ") : "–";
        const item = el("div", { class: "row fan" },
          el("div", { class: "row-title" }, fan.label),
          el("div", { class: "row-sub mono" }, sub)
        );
        if (fan.controllable && hasRpm(fan)) {
          const curPct = fan.target_percent ?? fan.percent ?? (fan.mode === "Full" ? 100 : 50);
          const pctLabel = el("span", { class: "row-sub mono" }, `${curPct}%`);
          const slider = el("input", {
            type: "range",
            min: "0",
            max: "100",
            value: String(curPct),
            "aria-label": fan.label + " speed",
            on: {
              input: e => { pctLabel.textContent = `${e.target.value}%`; },
              change: e => { void sendFan(fan.id, "percent", Number(e.target.value)); },
            },
          });
          item.append(el("div", { class: "fan-controls" },
            el("button", {
              type: "button",
              class: fan.mode === "Auto" ? "sm-btn primary" : "sm-btn",
              on: { click: () => void sendFan(fan.id, "auto", null) },
            }, "Auto"),
            slider,
            pctLabel,
            el("button", {
              type: "button",
              class: fan.mode === "Full" ? "sm-btn primary" : "sm-btn",
              on: { click: () => void sendFan(fan.id, "full", null) },
            }, "Max")
          ));
        }
        fanList.append(item);
      }
      fanCard.append(fanList);
      sections.push(fanCard);
    }

    byId("hw-sections").replaceChildren(...sections);
  }
  hwSheet.addEventListener("close", () => {
    if (hwSheet.open) return;
    ++hwRound;
    clearTimeout(hwTimer);
  });

  // --------------------------------------------------------- Coding Agents
  const agentsSheet = byId("agents-sheet");

  function renderCallList(title, calls) {
    const card = el("div", { class: "hw-card" }, el("h3", {}, title));
    if (!calls || !calls.length) {
      card.append(el("p", { class: "empty-note" }, "No recent tool calls."));
      return card;
    }
    const list = el("div", { class: "list" });
    for (const c of calls.slice(0, 30)) {
      let badgeText = "Running";
      let badgeCls = "badge accent";
      if (c.outcome && typeof c.outcome === "object") {
        if ("Done" in c.outcome) { badgeText = `${c.outcome.Done.ms}ms`; badgeCls = "badge ok"; }
        else if ("Failed" in c.outcome) { badgeText = "Failed"; badgeCls = "badge err"; }
      } else if (c.outcome === "NoAnswer") {
        badgeText = "No answer";
        badgeCls = "badge warn";
      }
      const argsEl = el("pre", { class: "call-args mono", hidden: true },
        (c.arguments || "{}") + (c.outcome?.Failed?.error ? `\nError: ${c.outcome.Failed.error}` : "")
      );
      const row = el("div", { class: "row agent-call", on: { click: () => { argsEl.hidden = !argsEl.hidden; } } },
        el("div", { class: "call-summary" },
          el("div", { class: "row-main" },
            el("div", { class: "row-title mono" }, c.tool + (c.device ? ` → ${c.device}` : "")),
            el("div", { class: "row-sub" }, `${c.client || "agent"} · ${formatAgo(Math.floor(c.at_ms / 1000))}`)
          ),
          el("span", { class: badgeCls }, badgeText)
        ),
        argsEl
      );
      list.append(row);
    }
    card.append(list);
    return card;
  }

  async function loadAgents(comp) {
    byId("agents-note").textContent = "Loading…";
    byId("agents-body").replaceChildren();
    try {
      const data = await panelRequest("agents?" + new URLSearchParams({
        address: comp.address,
        port: P().portOf(comp),
      }), r => r.json());
      byId("agents-note").textContent = data.note || "";
      const sections = [];
      if (data.registrations?.length) {
        const regCard = el("div", { class: "hw-card" }, el("h3", {}, "MCP Setup (This Relay)"));
        for (const r of data.registrations) {
          regCard.append(el("div", { class: "hw-kv" },
            el("span", {}, r.name),
            el("span", { class: "badge" + (r.status === "Set up" ? " ok" : "") }, r.status)
          ));
        }
        sections.push(regCard);
      }
      const sessCard = el("div", { class: "hw-card" }, el("h3", {}, "Active Agents"));
      if (!data.sessions?.length) {
        sessCard.append(el("p", { class: "empty-note" }, "No coding agents currently connected."));
      } else {
        for (const s of data.sessions) {
          sessCard.append(el("div", { class: "hw-kv" },
            el("span", {}, s.client || "cl mcp"),
            el("span", { class: "muted mono" }, `pid ${s.pid} · ${formatAgo(Math.floor(s.started_ms / 1000))}`)
          ));
        }
      }
      sections.push(sessCard);
      sections.push(renderCallList("Outgoing Calls", data.outgoing));
      if (data.incoming?.length) sections.push(renderCallList("Incoming Calls (from Relay)", data.incoming));
      byId("agents-body").replaceChildren(...sections);
    } catch (err) {
      byId("agents-note").textContent = err.message || "Could not load agent activity.";
    }
  }

  // ------------------------------------------------------- Quick Clipboard
  const clipSheet = byId("clipboard-sheet");
  let clipComp = null;
  byId("clip-send").addEventListener("click", async () => {
    const text = byId("clip-text").value;
    if (!clipComp || !text) return;
    try {
      const msg = await panelRequest("clipboard", r => r.text(), {
        body: { address: clipComp.address, port: P().portOf(clipComp), text },
      });
      clipSheet.close();
      byId("clip-text").value = "";
      P().say(msg);
    } catch (err) {
      P().say(err.message || "Could not copy to computer.", true);
    }
  });

  // ------------------------------------------------------- Active Sessions
  const sessionsSheet = byId("sessions-sheet");
  async function renderSessions() {
    await P().refreshSessions();
    const list = P().getSessions();
    const box = byId("sessions-list");
    if (!list.length) {
      box.replaceChildren(el("p", { class: "empty-note" }, "No active browser desktop sessions."));
      return;
    }
    box.replaceChildren(...list.map(s => el("div", { class: "row" },
      el("div", { class: "row-main" },
        el("div", { class: "row-title" }, s.name),
        el("div", { class: "row-sub" }, `${s.address} · ${s.profile}${s.view_only ? " · view only" : ""} · ${formatAgo(s.started_unix)}`)
      ),
      el("div", { class: "row-actions" },
        el("button", {
          type: "button",
          class: "sm-btn danger",
          on: {
            click: async () => {
              await panelRequest("sessions/close", r => r.text(), { body: { id: s.id } });
              P().say(`Ended browser session on ${s.name}.`);
              void renderSessions();
            },
          },
        }, "End")
      )
    )));
  }

  // ----------------------------------------------------------- Activity Log
  const logSheet = byId("log-sheet");
  function renderLog() {
    const items = P().getLog();
    const box = byId("log-list");
    if (!items.length) {
      box.replaceChildren(el("p", { class: "empty-note" }, "No activity recorded yet."));
      return;
    }
    box.replaceChildren(...items.map(entry => el("div", { class: "row" },
      el("div", { class: "row-main" },
        el("div", { class: entry.error ? "err-text" : "" }, entry.text),
        el("div", { class: "row-sub" }, entry.time)
      )
    )));
  }
  byId("log-clear").addEventListener("click", () => { P().clearLog(); renderLog(); });
  window.addEventListener("panel-log", () => { if (logSheet.open) renderLog(); });

  // ------------------------------------------------------------- Dispatcher
  window.PanelTools = {
    open(tool, comp) {
      const target = activeComputer(comp);
      if (tool === "find") {
        findQuery.value = "";
        byId("manual-error").textContent = "";
        renderFind();
        findSheet.showModal();
      } else if (tool === "log") {
        renderLog();
        logSheet.showModal();
      } else if (tool === "sessions") {
        sessionsSheet.showModal();
        void renderSessions();
      } else if (!target) {
        P().say("Select a computer first.");
      } else if (tool === "files") {
        openFiles(target);
      } else if (tool === "terminal") {
        termComp = target;
        byId("terminal-title").textContent = `Terminal · ${target.name}`;
        try { termUser.value = localStorage.getItem("ord-term-user:" + target.address) || ""; } catch {}
        byId("term-status").textContent = `Ready to connect to ${target.address}.`;
        termSheet.showModal();
      } else if (tool === "displays") {
        dispComp = target;
        byId("displays-title").textContent = `Monitors · ${target.name}`;
        displaysSheet.showModal();
        void loadDisplays();
      } else if (tool === "hardware") {
        hwComp = target;
        byId("hw-uptime").textContent = "";
        byId("hardware-title").textContent = `Hardware & Activity · ${target.name}`;
        byId("hw-sections").replaceChildren(el("p", { class: "empty-note" }, "Reading hardware…"));
        hwSheet.showModal();
        void pollHardware();
      } else if (tool === "agents") {
        byId("agents-title").textContent = `Agents · ${target.name}`;
        agentsSheet.showModal();
        void loadAgents(target);
      } else if (tool === "clipboard") {
        clipComp = target;
        byId("clip-title").textContent = `Clipboard · ${target.name}`;
        byId("clip-text").value = "";
        clipSheet.showModal();
      }
    },
  };
})();
