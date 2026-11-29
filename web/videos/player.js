import { api, fill, clock, episodeCode, h, icon, languageName, store, toast } from './lib.js';
import { go } from './app.js';

const QUALITIES = [
  [0, 'Original'],
  [1080, '1080p'],
  [720, '720p'],
  [480, '480p'],
  [360, '360p'],
];

/** What this browser can decode, so the server only converts what it must. */
function capabilities() {
  const v = document.createElement('video');
  const can = (t) => {
    try {
      return v.canPlayType(t) !== '';
    } catch {
      return false;
    }
  };
  const vc = [['h264', 'avc1.640028'], ['hevc', 'hvc1.1.6.L120.90'], ['vp9', 'vp09.00.40.08'], ['av1', 'av01.0.08M.08']]
    .filter(([, c]) => can(`video/mp4; codecs="${c}"`))
    .map(([n]) => n);
  if (!vc.includes('h264')) vc.unshift('h264');
  const ac = [['aac', 'mp4a.40.2'], ['mp3', 'mp4a.6B'], ['opus', 'opus'], ['flac', 'flac'], ['ac3', 'ac-3'], ['eac3', 'ec-3']]
    .filter(([, c]) => can(`audio/mp4; codecs="${c}"`))
    .map(([n]) => n);
  if (!ac.includes('aac')) ac.unshift('aac');
  const containers = ['mp4'];
  if (can('video/webm; codecs="vp9, opus"')) containers.push('webm');
  return { vc, ac, containers };
}

export async function playerView({ params, query }) {
  const it = await api(`/videos/api/items/${params[0]}`);
  const caps = capabilities();
  const duration = it.duration || 0;
  const audioTracks = it.media.audio;
  const subTracks = it.media.subtitles;

  const opts = {
    audio: pickAudio(audioTracks),
    maxHeight: store.get('maxHeight', 0),
    noDirect: false,
    force: false,
    burn: null,
  };
  let plan = null;
  let offset = 0;
  let subCues = [];
  let subKey = null;
  let destroyed = false;
  let retries = 0;
  let lastReport = 0;
  let wanted = Math.max(0, Number(query.get('t')) || 0);
  let pendingSeek = null;

  // ---------- DOM ----------
  const video = h('video', { playsInline: true, preload: 'auto' });
  video.volume = store.get('volume', 1);
  video.muted = store.get('muted', false);
  const subs = h('div.subs', { 'aria-live': 'off' });
  const spinner = h('div.spinner', { role: 'status', 'aria-label': 'Loading' });
  const center = h('div.p-center', spinner);
  const errorBox = h('div.player-error', { hidden: true });

  const title = it.kind === 'episode'
    ? h('div.t', h('div.series', [it.seriesTitle, episodeCode(it)].filter(Boolean).join('  ')), h('div.name', it.title))
    : h('div.t', h('div.name', it.title));
  const top = h('div.p-top',
    h('button.icon-btn', { type: 'button', 'aria-label': 'Back', onclick: leave }, icon('back')),
    title,
  );

  const fillBar = h('div.fill');
  const buf = h('div.buf');
  const knob = h('div.knob');
  const hoverTime = h('div.hover-time', { hidden: true });
  const seek = h('div.seek', { role: 'slider', tabIndex: 0, 'aria-label': 'Seek', 'aria-valuemin': '0', 'aria-valuemax': String(Math.floor(duration)) },
    h('div.track', buf, fillBar), knob, hoverTime);
  const timeLabel = h('span.time', '0:00 / ' + clock(duration));
  const modeLabel = h('span.p-mode');
  const playBtn = h('button.icon-btn', { type: 'button', 'aria-label': 'Play', onclick: togglePlay }, icon('play'));
  const muteBtn = h('button.icon-btn', { type: 'button', 'aria-label': 'Mute', onclick: () => { video.muted = !video.muted; } }, icon(video.muted ? 'mute' : 'vol'));
  const vol = h('input.p-vol', { type: 'range', min: 0, max: 1, step: 0.05, value: video.volume, 'aria-label': 'Volume' });
  vol.addEventListener('input', () => {
    video.volume = Number(vol.value);
    video.muted = video.volume === 0;
  });
  const fsBtn = h('button.icon-btn', { type: 'button', 'aria-label': 'Full screen', onclick: toggleFullscreen }, icon('full'));
  const menuBtns = {
    audio: audioTracks.length > 1 ? h('button.icon-btn', { type: 'button', 'aria-label': 'Audio track', onclick: () => openMenu('audio') }, icon('audio')) : null,
    subs: subTracks.length ? h('button.icon-btn', { type: 'button', 'aria-label': 'Subtitles', onclick: () => openMenu('subs') }, icon('cc')) : null,
    quality: h('button.icon-btn', { type: 'button', 'aria-label': 'Quality', onclick: () => openMenu('quality') }, icon('quality')),
  };
  const nextBtn = it.next
    ? h('button.icon-btn', { type: 'button', 'aria-label': `Next episode: ${it.next.title}`, title: 'Next episode', onclick: () => playNext() }, icon('next'))
    : null;

  const bottom = h('div.p-bottom',
    seek,
    h('div.p-controls',
      playBtn,
      h('button.icon-btn', { type: 'button', 'aria-label': 'Back 10 seconds', onclick: () => seekTo(position() - 10) }, icon('rew')),
      h('button.icon-btn', { type: 'button', 'aria-label': 'Forward 30 seconds', onclick: () => seekTo(position() + 30) }, icon('fwd')),
      nextBtn,
      muteBtn, vol,
      timeLabel,
      h('span.spacer'),
      modeLabel,
      menuBtns.audio, menuBtns.subs, menuBtns.quality,
      fsBtn,
    ),
  );
  const menuHost = h('div');
  const upNextHost = h('div');
  const root = h('div.player', video, subs, center, errorBox, top, bottom, menuHost, upNextHost);

  // ---------- Playback ----------
  function position() {
    if (pendingSeek !== null) return pendingSeek;
    const t = plan?.mode === 'transcode' ? offset + video.currentTime : video.currentTime;
    return duration ? Math.min(t, duration) : t;
  }

  async function load(at) {
    at = Math.max(0, Math.min(at, Math.max(0, duration - 2)));
    pendingSeek = at;
    spinner.hidden = false;
    errorBox.hidden = true;
    const q = new URLSearchParams({
      vc: caps.vc.join(','),
      ac: caps.ac.join(','),
      containers: opts.noDirect ? '' : caps.containers.join(','),
      maxHeight: String(opts.maxHeight || 4320),
      start: at.toFixed(2),
    });
    if (opts.audio !== null) q.set('audio', String(opts.audio));
    if (opts.burn) q.set('burn', opts.burn);
    if (opts.force) q.set('forceTranscode', '1');
    let next;
    try {
      next = await api(`/videos/api/items/${it.id}/plan?${q}`);
    } catch (err) {
      return fail(err.message);
    }
    if (destroyed) return;
    plan = next;
    offset = plan.start;
    modeLabel.textContent = describeMode(plan);
    // Drop the old stream first so the server can stop its conversion.
    video.removeAttribute('src');
    video.load();
    video.src = plan.url;
    if (plan.mode === 'direct' && at > 0) {
      video.addEventListener('loadedmetadata', () => { video.currentTime = at; }, { once: true });
    }
    video.play().catch(() => {});
  }

  function seekTo(t) {
    t = Math.max(0, Math.min(t, duration || Infinity));
    if (!plan) return;
    if (plan.mode === 'direct') {
      video.currentTime = t;
      return;
    }
    // Inside what has already arrived: seek locally instead of restarting the conversion.
    const rel = t - offset;
    for (let i = 0; i < video.buffered.length; i++) {
      if (rel >= video.buffered.start(i) && rel <= video.buffered.end(i) - 1) {
        video.currentTime = rel;
        return;
      }
    }
    load(t);
  }

  function togglePlay() {
    if (!plan) return;
    if (video.paused) video.play().catch(() => {});
    else video.pause();
  }

  function fail(message) {
    spinner.hidden = true;
    errorBox.hidden = false;
    fill(errorBox, 
      h('div',
        h('h2', 'This video will not play'),
        h('p.muted', { style: { margin: 0 } }, message),
        h('div.actions',
          h('button.btn.primary', { type: 'button', onclick: () => { opts.force = true; opts.noDirect = true; load(position()); } }, 'Try converting it'),
          h('button.btn', { type: 'button', onclick: leave }, 'Go back'),
        ),
      ),
    );
    showControls();
  }

  video.addEventListener('playing', () => {
    pendingSeek = null;
    spinner.hidden = true;
    retries = 0;
    fill(playBtn, icon('pause'));
    playBtn.setAttribute('aria-label', 'Pause');
    kickIdle();
  });
  video.addEventListener('pause', () => {
    fill(playBtn, icon('play'));
    playBtn.setAttribute('aria-label', 'Play');
    showControls();
    report();
  });
  video.addEventListener('waiting', () => (spinner.hidden = false));
  video.addEventListener('canplay', () => (spinner.hidden = true));
  video.addEventListener('seeked', () => {
    pendingSeek = null;
    report();
  });
  video.addEventListener('volumechange', () => {
    fill(muteBtn, icon(video.muted ? 'mute' : 'vol'));
    vol.value = video.muted ? 0 : video.volume;
    store.set('volume', video.volume);
    store.set('muted', video.muted);
  });
  video.addEventListener('error', () => {
    if (destroyed || !video.getAttribute('src')) return;
    const at = position();
    if (plan?.mode === 'direct') {
      opts.noDirect = true;
      return load(at);
    }
    if (plan?.copyVideo && !opts.force) {
      opts.force = true;
      return load(at);
    }
    fail('The browser could not decode the stream. Check the server log for ffmpeg errors, or set Conversion to Processor in Settings → Server.');
  });
  video.addEventListener('ended', () => {
    const at = position();
    // A converted stream that ends early means ffmpeg stopped; pick up where it left off.
    if (plan?.mode === 'transcode' && duration && at < duration - 5 && retries < 3) {
      retries++;
      return load(at);
    }
    report(duration || at, true);
    if (it.next) showUpNext();
    else showControls();
  });

  // ---------- Time, seek bar, progress ----------
  let raf = 0;
  const tick = () => {
    const t = position();
    const pct = duration ? Math.min(100, (t / duration) * 100) : 0;
    if (!seek.classList.contains('dragging')) {
      fillBar.style.width = pct + '%';
      knob.style.left = pct + '%';
    }
    timeLabel.textContent = `${clock(t)} / ${clock(duration)}`;
    seek.setAttribute('aria-valuenow', String(Math.floor(t)));
    seek.setAttribute('aria-valuetext', `${clock(t)} of ${clock(duration)}`);
    let end = 0;
    for (let i = 0; i < video.buffered.length; i++) end = Math.max(end, video.buffered.end(i));
    const bufAbs = plan?.mode === 'transcode' ? offset + end : end;
    const startPct = plan?.mode === 'transcode' && duration ? (offset / duration) * 100 : 0;
    buf.style.left = startPct + '%';
    buf.style.width = duration ? Math.max(0, (bufAbs / duration) * 100 - startPct) + '%' : '0';
    drawSubs(t);
    if (!video.paused && Date.now() - lastReport > 10000) report();
    raf = requestAnimationFrame(tick);
  };
  raf = requestAnimationFrame(tick);

  function report(at = position(), final = false) {
    if (!plan || (!final && at < 10 && !it.position)) return;
    lastReport = Date.now();
    api(`/videos/api/items/${it.id}/progress`, { method: 'POST', body: { position: at, duration }, keepalive: true }).catch(() => {});
  }

  const ratioAt = (e) => {
    const r = seek.getBoundingClientRect();
    return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
  };
  seek.addEventListener('pointermove', (e) => {
    hoverTime.hidden = false;
    hoverTime.style.left = ratioAt(e) * 100 + '%';
    hoverTime.textContent = clock(ratioAt(e) * duration);
    if (seek.classList.contains('dragging')) {
      fillBar.style.width = knob.style.left = ratioAt(e) * 100 + '%';
    }
  });
  seek.addEventListener('pointerleave', () => (hoverTime.hidden = true));
  seek.addEventListener('pointerdown', (e) => {
    seek.setPointerCapture(e.pointerId);
    seek.classList.add('dragging');
    fillBar.style.width = knob.style.left = ratioAt(e) * 100 + '%';
  });
  seek.addEventListener('pointerup', (e) => {
    if (!seek.classList.contains('dragging')) return;
    seek.classList.remove('dragging');
    seekTo(ratioAt(e) * duration);
  });
  seek.addEventListener('keydown', (e) => {
    const step = { ArrowLeft: -10, ArrowRight: 10, PageDown: -60, PageUp: 60 }[e.key];
    if (step) {
      e.preventDefault();
      e.stopPropagation();
      seekTo(position() + step);
    } else if (e.key === 'Home') seekTo(0);
    else if (e.key === 'End') seekTo(duration - 5);
  });

  // ---------- Subtitles ----------
  async function selectSubtitle(key) {
    const track = subTracks.find((s) => s.key === key) ?? null;
    store.set('subLang', track ? track.language ?? 'und' : null);
    const wasBurning = opts.burn;
    subKey = key;
    subCues = [];
    fill(subs, );
    if (track?.kind === 'bitmap') {
      opts.burn = key;
      load(position());
      return;
    }
    if (wasBurning) {
      opts.burn = null;
      load(position());
    }
    if (!track) return;
    try {
      const res = await fetch(`/videos/api/items/${it.id}/subtitles/${key}.vtt`, { credentials: 'same-origin' });
      if (!res.ok) throw new Error((await res.json().catch(() => null))?.error ?? `HTTP ${res.status}`);
      const text = await res.text();
      if (subKey === key) subCues = parseVtt(text);
    } catch (err) {
      toast(`Subtitles could not load: ${err.message}`, 'error');
    }
  }

  let lastCueText = '';
  function drawSubs(t) {
    if (!subCues.length) {
      if (lastCueText) fill(subs, );
      lastCueText = '';
      return;
    }
    const active = subCues.filter((c) => t >= c.start && t <= c.end);
    const key = active.map((c) => c.text).join('\n');
    if (key === lastCueText) return;
    lastCueText = key;
    fill(subs, ...active.map((c) => cueElement(c.text)));
  }

  // ---------- Menus ----------
  let menuOpen = null;
  function openMenu(kind) {
    if (menuOpen === kind) return closeMenu();
    menuOpen = kind;
    const choice = (selected, label, sub, onPick) =>
      h('button', { type: 'button', role: 'menuitemradio', 'aria-checked': String(selected), onclick: () => { closeMenu(); onPick(); } },
        h('span.tick', selected ? icon('check') : ''),
        h('span', label, sub ? h('small', sub) : null));
    let items = [];
    let heading = '';
    if (kind === 'audio') {
      heading = 'Audio';
      items = audioTracks.map((a, i) =>
        choice(opts.audio === a.index || (opts.audio === null && i === 0), trackLabel(a, i), [a.codec?.toUpperCase(), a.channels ? `${a.channels} ch` : null].filter(Boolean).join(', '), () => {
          opts.audio = a.index;
          store.set('audioLang', a.language ?? null);
          load(position());
        }));
    } else if (kind === 'subs') {
      heading = 'Subtitles';
      items = [
        choice(subKey === null, 'Off', null, () => selectSubtitle(null)),
        ...subTracks.map((s, i) =>
          choice(subKey === s.key, trackLabel(s, i), [s.forced ? 'Forced' : null, s.external ? 'From file' : null, s.kind === 'bitmap' ? 'Picture-based, converts the video' : null].filter(Boolean).join(', '), () => selectSubtitle(s.key))),
      ];
    } else {
      heading = 'Quality';
      const srcH = it.media.video?.height ?? 0;
      items = QUALITIES.filter(([q]) => q === 0 || q < srcH).map(([q, label]) =>
        choice(opts.maxHeight === q, label, q === 0 ? 'Plays the file as it is when possible' : 'Converts to a smaller stream', () => {
          opts.maxHeight = q;
          store.set('maxHeight', q);
          load(position());
        }));
    }
    fill(menuHost, h('div.menu', { role: 'menu', 'aria-label': heading }, h('h3', heading), items));
    menuHost.querySelector('button[aria-checked="true"]')?.focus();
    showControls();
  }
  function closeMenu() {
    menuOpen = null;
    fill(menuHost, );
    kickIdle();
  }

  // ---------- Up next ----------
  let upNextTimer;
  function showUpNext() {
    const n = it.next;
    let left = 10;
    const count = h('span');
    const draw = () => (count.textContent = `Starts in ${left} s`);
    draw();
    fill(upNextHost, 
      h('div.up-next', { role: 'dialog', 'aria-label': 'Up next' },
        h('div.muted.small', 'Up next'),
        h('div', { style: { fontWeight: 600 } }, [episodeCode(n), n.title].filter(Boolean).join('  ')),
        h('div.actions',
          h('button.btn.primary', { type: 'button', onclick: playNext }, icon('play'), 'Play now'),
          h('button.btn', { type: 'button', onclick: () => { clearInterval(upNextTimer); fill(upNextHost, ); } }, 'Cancel'),
        ),
        h('div.muted.small', count),
      ),
    );
    upNextHost.querySelector('.btn.primary')?.focus();
    showControls();
    upNextTimer = setInterval(() => {
      left--;
      if (left <= 0) playNext();
      else draw();
    }, 1000);
  }
  function playNext() {
    clearInterval(upNextTimer);
    report();
    location.replace(`#/watch/${it.next.id}${it.next.position && !it.next.watched ? `?t=${Math.floor(it.next.position)}` : ''}`);
  }

  // ---------- Chrome: idle hiding, full screen, keys ----------
  let idleTimer;
  function showControls() {
    root.classList.remove('idle');
    clearTimeout(idleTimer);
  }
  function kickIdle() {
    showControls();
    idleTimer = setTimeout(() => {
      if (!video.paused && !menuOpen && !seek.classList.contains('dragging')) root.classList.add('idle');
    }, 3000);
  }
  root.addEventListener('pointermove', kickIdle);
  root.addEventListener('touchstart', kickIdle, { passive: true });
  video.addEventListener('click', () => {
    if (menuOpen) return closeMenu();
    togglePlay();
  });
  video.addEventListener('dblclick', toggleFullscreen);

  function toggleFullscreen() {
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    else root.requestFullscreen?.().catch(() => {});
  }
  const onFs = () => {
    const on = !!document.fullscreenElement;
    fill(fsBtn, icon(on ? 'exitfull' : 'full'));
    fsBtn.setAttribute('aria-label', on ? 'Exit full screen' : 'Full screen');
  };
  document.addEventListener('fullscreenchange', onFs);

  const onKey = (e) => {
    if (e.target instanceof HTMLInputElement && e.target.type !== 'range') return;
    if (e.altKey || e.ctrlKey || e.metaKey) return;
    const k = e.key;
    if (k === ' ' || k === 'k') {
      if (e.target instanceof HTMLButtonElement && k === ' ') return;
      e.preventDefault();
      togglePlay();
    } else if (k === 'ArrowLeft' || k === 'j') {
      e.preventDefault();
      seekTo(position() - 10);
    } else if (k === 'ArrowRight' || k === 'l') {
      e.preventDefault();
      seekTo(position() + (k === 'l' ? 30 : 10));
    } else if (k === 'ArrowUp' && !(e.target instanceof HTMLButtonElement)) {
      e.preventDefault();
      video.volume = Math.min(1, video.volume + 0.1);
      video.muted = false;
    } else if (k === 'ArrowDown' && !(e.target instanceof HTMLButtonElement)) {
      e.preventDefault();
      video.volume = Math.max(0, video.volume - 0.1);
    } else if (k === 'f') toggleFullscreen();
    else if (k === 'm') video.muted = !video.muted;
    else if (k === 'n' && it.next) playNext();
    else if (k === 'Escape') {
      if (menuOpen) closeMenu();
      else if (!document.fullscreenElement) leave();
      return;
    } else return;
    kickIdle();
  };
  document.addEventListener('keydown', onKey);

  function leave() {
    if (history.length > 1) history.back();
    else go(it.kind === 'episode' ? `/series/${it.seriesId}` : `/item/${it.id}`);
  }

  // ---------- Start ----------
  const preferredSub = store.get('subLang', null);
  const autoSub = preferredSub ? subTracks.find((s) => s.kind === 'text' && (s.language ?? 'und') === preferredSub && !s.forced) : null;
  load(wanted);
  if (autoSub) selectSubtitle(autoSub.key);
  kickIdle();

  const cleanup = () => {
    destroyed = true;
    report();
    cancelAnimationFrame(raf);
    clearTimeout(idleTimer);
    clearInterval(upNextTimer);
    document.removeEventListener('keydown', onKey);
    document.removeEventListener('fullscreenchange', onFs);
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    video.pause();
    video.removeAttribute('src');
    video.load();
  };
  document.title = `${it.title} – ORD Videos`;
  return { el: root, cleanup };
}

function pickAudio(tracks) {
  const lang = store.get('audioLang', null);
  if (!lang || tracks.length < 2) return null;
  const hit = tracks.find((a) => a.language === lang);
  return hit && hit !== (tracks.find((a) => a.default) ?? tracks[0]) ? hit.index : null;
}

function trackLabel(t, i) {
  const lang = languageName(t.language);
  if (lang && t.title && !t.title.toLowerCase().includes(lang.toLowerCase())) return `${lang}: ${t.title}`;
  return t.title || lang || `Track ${i + 1}`;
}

function describeMode(plan) {
  if (plan.mode === 'direct') return 'Direct play';
  if (plan.copyVideo && plan.copyAudio) return 'Repackaging';
  if (plan.copyVideo) return 'Converting audio';
  return 'Converting video';
}

// ---------- WebVTT ----------
function parseTime(s) {
  const p = s.trim().replace(',', '.').split(':').map(Number);
  return p.length === 3 ? p[0] * 3600 + p[1] * 60 + p[2] : p[0] * 60 + p[1];
}

export function parseVtt(text) {
  const cues = [];
  for (const block of text.replace(/\r/g, '').split(/\n{2,}/)) {
    const lines = block.split('\n');
    const i = lines.findIndex((l) => l.includes('-->'));
    if (i < 0) continue;
    const [a, b] = lines[i].split('-->');
    const start = parseTime(a);
    const end = parseTime(b.trim().split(/\s+/)[0]);
    const body = lines.slice(i + 1).join('\n').trim();
    if (body && Number.isFinite(start) && Number.isFinite(end)) cues.push({ start, end, text: body });
  }
  return cues.sort((x, y) => x.start - y.start);
}

/** Render cue text, keeping only <i>, <b> and <u>. Everything else is shown as plain text. */
function cueElement(text) {
  const span = document.createElement('span');
  const clean = text.replace(/\{\\[^}]*\}/g, '').replace(/<(?!\/?[ibu]>)[^>]*>/g, '');
  let node = span;
  const stack = [span];
  for (const part of clean.split(/(<\/?[ibu]>)/)) {
    const m = /^<(\/?)([ibu])>$/.exec(part);
    if (!m) {
      node.append(part);
    } else if (!m[1]) {
      const child = document.createElement(m[2]);
      node.append(child);
      stack.push(child);
      node = child;
    } else if (stack.length > 1) {
      stack.pop();
      node = stack[stack.length - 1];
    }
  }
  return span;
}
