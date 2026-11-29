import { api, fill, h, icon, toast } from './lib.js';
import { emptyState, go, refreshLibraries, state } from './app.js';

const TABS = [
  ['libraries', 'Libraries', true],
  ['server', 'Conversion', true],
];

export async function settingsView({ params }) {
  const admin = state.me.isAdmin;
  const tab = params[0] ?? (admin ? 'libraries' : 'account');
  const visible = TABS.filter(([, , adminOnly]) => admin || !adminOnly);
  if (!visible.some(([k]) => k === tab)) {
    go(`/settings/${visible[0][0]}`);
    return {};
  }
  const view = { libraries: librariesTab, server: serverTab }[tab];
  const out = await view();
  const el = h('div',
    h('div.page-head', h('h1', admin ? 'Settings' : 'Your account')),
    visible.length > 1
      ? h('nav.tabs', { 'aria-label': 'Settings sections' },
          visible.map(([k, label]) => h('a', { href: `#/settings/${k}`, 'aria-current': k === tab ? 'page' : undefined }, label)))
      : null,
    out.el,
  );
  return { el, cleanup: out.cleanup };
}

// ---------- Libraries ----------
async function librariesTab() {
  const panel = h('div.panel');
  const status = h('div');
  let timer;

  const draw = async () => {
    const libs = await api('/videos/api/libraries');
    state.libraries = libs;
    refreshLibraries().catch(() => {});
    fill(panel, 
      h('div.form-row', { style: { justifyContent: 'space-between' } },
        h('p.muted', { style: { margin: 0, flex: '1 1 300px' } }, 'Each library is a set of folders on this server. Movies and TV shows are kept apart so episodes group into seasons.'),
        h('div.toolbar', { style: { flex: '0 0 auto' } },
          libs.length ? h('button.btn', { type: 'button', onclick: scanAll }, icon('refresh'), 'Scan all') : null,
          h('button.btn.primary', { type: 'button', onclick: () => editLibrary(null, draw) }, icon('plus'), 'Add library'),
        ),
      ),
      status,
      libs.length
        ? h('div.list', libs.map((l) =>
            h('div.list-item',
              h('div', { style: { color: 'var(--dim)' } }, icon(l.type === 'movies' ? 'film' : 'tv')),
              h('div.grow',
                h('div', { style: { fontWeight: 600 } }, l.name),
                h('div.paths', l.paths.join('\n')),
                h('div.muted.small', `${l.count} ${l.type === 'movies' ? 'movies' : 'shows'}, ${l.lastScanAt ? `last scanned ${new Date(l.lastScanAt * 1000).toLocaleString()}` : 'not scanned yet'}`),
              ),
              h('div.toolbar',
                h('button.btn.small', { type: 'button', onclick: () => scanOne(l) }, 'Scan'),
                h('button.btn.small', { type: 'button', onclick: () => editLibrary(l, draw) }, 'Edit'),
                h('button.btn.small.danger', { type: 'button', onclick: () => removeLibrary(l) }, 'Remove'),
              ),
            )))
        : emptyState('No libraries yet', 'Add a folder of movies or TV shows to get started. For shows, use one folder per show with season folders inside, like Shows/Severance/Season 1.'),
    );
  };

  const scanAll = async () => {
    await api('/videos/api/scan', { method: 'POST' });
    poll();
  };
  const scanOne = async (l) => {
    await api(`/videos/api/libraries/${l.id}/scan`, { method: 'POST' });
    poll();
  };
  const removeLibrary = async (l) => {
    if (!confirm(`Remove “${l.name}” from the server? Your files stay on disk, but watch history for this library is lost.`)) return;
    try {
      await api(`/videos/api/libraries/${l.id}`, { method: 'DELETE' });
      toast(`Removed ${l.name}`);
      draw();
    } catch (err) {
      toast(err.message, 'error');
    }
  };

  let wasRunning = false;
  const poll = async () => {
    clearTimeout(timer);
    let s;
    try {
      s = await api('/videos/api/scan');
    } catch {
      return;
    }
    fill(status, scanStatus(s));
    if (s.running) {
      wasRunning = true;
      timer = setTimeout(poll, 1500);
    } else if (wasRunning) {
      wasRunning = false;
      draw();
    }
  };

  await draw();
  poll();
  return { el: panel, cleanup: () => clearTimeout(timer) };
}

function scanStatus(s) {
  if (!s.running && !s.finishedAt) return h('div');
  const errors = s.errors.slice(-5);
  return h('div.status',
    s.running
      ? h('div', `Scanning ${s.libraryName ?? ''}: ${s.processed} of ${s.found} files checked`)
      : h('div', `Last scan finished ${new Date(s.finishedAt * 1000).toLocaleTimeString()}: ${s.added} added, ${s.removed} removed`),
    s.running ? h('progress', { max: Math.max(1, s.found), value: s.processed }) : null,
    errors.length ? h('div.err', `${s.errors.length} problem${s.errors.length === 1 ? '' : 's'}. Latest:`, h('br'), errors.join('\n')) : null,
  );
}

function editLibrary(lib, onSaved) {
  const name = h('input', { type: 'text', value: lib?.name ?? '', required: true, placeholder: 'Movies' });
  const type = h('select', { disabled: !!lib },
    h('option', { value: 'movies', selected: lib?.type === 'movies' }, 'Movies'),
    h('option', { value: 'shows', selected: lib?.type === 'shows' }, 'TV shows'),
  );
  const paths = h('div.path-list');
  const addPath = (value = '') => {
    const input = h('input', { type: 'text', value, placeholder: navigator.platform.startsWith('Win') ? 'D:\\Media\\Movies' : '/srv/media/movies', 'aria-label': 'Folder path' });
    const row = h('div.form-row',
      input,
      h('button.btn', { type: 'button', onclick: async () => { const p = await pickFolder(input.value); if (p) input.value = p; } }, icon('folder'), 'Browse'),
      h('button.btn.ghost', { type: 'button', 'aria-label': 'Remove folder', onclick: () => { row.remove(); if (!paths.children.length) addPath(); } }, 'Remove'),
    );
    paths.append(row);
  };
  (lib?.paths?.length ? lib.paths : ['']).forEach(addPath);

  const error = h('p.error-text', { role: 'alert' });
  const dialog = h('dialog', { 'aria-label': lib ? 'Edit library' : 'Add library' });
  const form = h('form.form', {
    method: 'dialog',
    async onsubmit(e) {
      e.preventDefault();
      error.textContent = '';
      const body = {
        name: name.value,
        type: type.value,
        paths: [...paths.querySelectorAll('input')].map((i) => i.value.trim()).filter(Boolean),
      };
      try {
        if (lib) await api(`/videos/api/libraries/${lib.id}`, { method: 'PUT', body });
        else await api('/videos/api/libraries', { method: 'POST', body });
        dialog.close();
        toast(lib ? 'Library saved. Scanning now.' : 'Library added. Scanning now.');
        onSaved();
      } catch (err) {
        error.textContent = err.message;
      }
    },
  },
    h('h2', lib ? `Edit ${lib.name}` : 'Add library'),
    h('div.form-row', h('label.field', 'Name', name), h('label.field', 'Contains', type)),
    h('div.field', h('span.muted.small', 'Folders'), paths,
      h('button.btn.small.ghost', { type: 'button', onclick: () => addPath(), style: { justifySelf: 'start' } }, icon('plus'), 'Add another folder')),
    error,
    h('div.dialog-actions',
      h('button.btn.ghost', { type: 'button', onclick: () => dialog.close() }, 'Cancel'),
      h('button.btn.primary', { type: 'submit' }, lib ? 'Save library' : 'Add library'),
    ),
  );
  dialog.append(form);
  dialog.addEventListener('close', () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  name.focus();
}

/** Browse the server's folders. Resolves with the chosen path or null. */
function pickFolder(startPath) {
  return new Promise((resolve) => {
    const dialog = h('dialog', { 'aria-label': 'Choose a folder' });
    const where = h('div.picker-path');
    const list = h('div.picker-list');
    const error = h('p.error-text', { role: 'alert' });
    let current = '';
    let chosen = null;
    const useBtn = h('button.btn.primary', { type: 'button', onclick: () => { chosen = current; dialog.close(); } }, 'Use this folder');

    const open = async (p) => {
      error.textContent = '';
      try {
        const data = await api(`/videos/api/fs?path=${encodeURIComponent(p)}`);
        current = data.path;
        where.textContent = data.path || 'This computer';
        useBtn.disabled = !data.path;
        fill(list, 
          data.parent !== null && data.parent !== undefined
            ? h('button', { type: 'button', onclick: () => open(data.parent) }, icon('up'), 'Up one level')
            : null,
          ...data.dirs.map((d) => h('button', { type: 'button', onclick: () => open(d.path) }, icon('folder'), d.name)),
          data.dirs.length ? null : h('div.muted.small', { style: { padding: '10px 12px' } }, 'No folders inside.'),
        );
        list.querySelector('button')?.focus();
      } catch (err) {
        error.textContent = err.message;
        if (p) open('');
      }
    };
    dialog.append(
      h('div.picker',
        h('h2', 'Choose a folder'),
        where,
        list,
        error,
        h('div.dialog-actions', h('button.btn.ghost', { type: 'button', onclick: () => dialog.close() }, 'Cancel'), useBtn),
      ),
    );
    dialog.addEventListener('close', () => {
      dialog.remove();
      resolve(chosen);
    });
    document.body.append(dialog);
    dialog.showModal();
    open(startPath || '');
  });
}

// ---------- Server ----------
async function serverTab() {
  const s = await api('/videos/api/settings');
  const c = s.config;
  const ffmpegPath = h('input', { type: 'text', value: c.ffmpegPath, placeholder: s.ffmpegResolved.ffmpeg });
  const ffprobePath = h('input', { type: 'text', value: c.ffprobePath, placeholder: s.ffmpegResolved.ffprobe });
  const hw = h('select', s.hwAccelOptions.map((o) => h('option', { value: o, selected: o === c.hwAccel }, HW_LABELS[o] ?? o)));
  const vaapi = h('input', { type: 'text', value: c.vaapiDevice });
  const maxT = h('input', { type: 'number', min: 1, max: 64, value: c.maxTranscodes });
  const interval = h('input', { type: 'number', min: 0, value: c.scanIntervalMinutes });
  const error = h('p.error-text', { role: 'alert' });
  const vaapiRow = h('label.field', 'VAAPI device', vaapi);
  const syncVaapi = () => (vaapiRow.hidden = hw.value !== 'vaapi');
  hw.addEventListener('change', syncVaapi);
  syncVaapi();

  const el = h('div.panel',
    h('section', { style: { display: 'grid', gap: '12px' } },
      h('h2', 'Status'),
      h('dl.kv',
        h('dt', 'ffmpeg'), h('dd', s.versions.ffmpeg ? h('span.ok', s.versions.ffmpeg) : h('span.bad', `Not found at “${s.ffmpegResolved.ffmpeg}”`)),
        h('dt', 'ffprobe'), h('dd', s.versions.ffprobe ? h('span.ok', s.versions.ffprobe) : h('span.bad', `Not found at “${s.ffmpegResolved.ffprobe}”`)),
        h('dt', 'Streams converting now'), h('dd', `${s.activeTranscodes} of ${c.maxTranscodes}`),
        h('dt', 'Platform'), h('dd', `${s.platform}, ORD ${s.version}`),
        h('dt', 'Data folder'), h('dd', s.dataDir),
      ),
    ),
    h('form.form', {
      async onsubmit(e) {
        e.preventDefault();
        error.textContent = '';
        try {
          await api('/videos/api/settings', {
            method: 'PUT',
            body: {
              ffmpegPath: ffmpegPath.value.trim(),
              ffprobePath: ffprobePath.value.trim(),
              hwAccel: hw.value,
              vaapiDevice: vaapi.value.trim(),
              maxTranscodes: Number(maxT.value),
              scanIntervalMinutes: Number(interval.value),
            },
          });
          toast('Server settings saved');
          go('/settings/server');
          window.dispatchEvent(new HashChangeEvent('hashchange'));
        } catch (err) { error.textContent = err.message; }
      },
    },
      h('h2', 'Conversion'),
      h('p.muted', { style: { margin: 0 } }, 'Videos the browser cannot play as they are get converted on the fly. A graphics card makes this much lighter on the processor. Test playback after changing it; if videos fail to start, switch back to Processor.'),
      h('div.form-row', h('label.field', 'Convert with', hw), vaapiRow),
      h('div.form-row', h('label.field', 'Most streams converting at once', maxT), h('label.field', 'Rescan libraries every (minutes, 0 = never)', interval)),
      h('h2', { style: { marginTop: '10px' } }, 'ffmpeg location'),
      h('p.muted', { style: { margin: 0 } }, 'Leave empty to use the copy in the app’s bin folder or the one on PATH.'),
      h('div.form-row', h('label.field', 'ffmpeg', ffmpegPath), h('label.field', 'ffprobe', ffprobePath)),
      error,
      h('div', h('button.btn.primary', { type: 'submit' }, 'Save settings')),
    ),
  );
  return { el };
}

const HW_LABELS = {
  none: 'Processor (works everywhere)',
  nvenc: 'NVIDIA graphics (NVENC)',
  qsv: 'Intel graphics (Quick Sync)',
  vaapi: 'VAAPI (Linux, Intel or AMD)',
  amf: 'AMD graphics (AMF, Windows)',
  videotoolbox: 'Apple VideoToolbox (macOS)',
};
