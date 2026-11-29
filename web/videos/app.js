import { ApiError, api, fill, clock, episodeCode, h, icon, languageName, resolutionLabel, runtime, bytes, toast } from './lib.js';
import { playerView } from './player.js';
import { settingsView } from './settings.js';

const app = document.getElementById('app');
export const state = { me: null, libraries: [] };

// ---------- Routing ----------
const routes = [
  [/^\/$/, homeView],
  [/^\/library\/(\d+)$/, libraryView],
  [/^\/series\/(\d+)$/, seriesView],
  [/^\/item\/(\d+)$/, itemView],
  [/^\/watch\/(\d+)$/, playerView],
  [/^\/search$/, searchView],
  [/^\/settings(?:\/(\w+))?$/, settingsView],
];

let cleanup = null;
let renderSeq = 0;

export function go(path) {
  location.hash = '#' + path;
}

function currentRoute() {
  const raw = location.hash.slice(1) || '/';
  const [path, qs] = raw.split('?');
  return { path, query: new URLSearchParams(qs ?? '') };
}

async function render() {
  const seq = ++renderSeq;
  if (cleanup) {
    try {
      cleanup();
    } catch {}
    cleanup = null;
  }
  if (!state.me) return;
  const { path, query } = currentRoute();
  const hit = routes.map(([re, view]) => [path.match(re), view]).find(([m]) => m);
  ensureShell();
  markRail(path);
  const main = document.querySelector('.main');
  fill(main, h('p.muted', 'Loading…'));
  window.scrollTo(0, 0);
  if (!hit) {
    fill(main, emptyState('This page does not exist', 'Head back to your library.', h('a.btn', { href: '#/' }, 'Go home')));
    return;
  }
  const [m, view] = hit;
  try {
    const out = await view({ params: m.slice(1), query, main });
    if (seq !== renderSeq) {
      out?.cleanup?.();
      return;
    }
    if (out?.el) fill(main, out.el);
    cleanup = out?.cleanup ?? null;
    const heading = main.querySelector('h1');
    if (heading) document.title = `${heading.textContent} – ORD Videos`;
  } catch (err) {
    if (seq !== renderSeq) return;
    if (err instanceof ApiError && err.status === 401) return;
    fill(main, emptyState('Something went wrong', err.message, h('button.btn', { onclick: render }, 'Try again')));
  }
}

window.addEventListener('hashchange', render);

// ---------- Shell ----------
function ensureShell() {
  if (document.querySelector('.shell')) return;
  fill(app, 
    h('div.shell',
      h('nav.rail', { 'aria-label': 'Main' }),
      h('main.main', { id: 'main' }),
    ),
  );
  renderRail();
}

export async function refreshLibraries() {
  state.libraries = await api('/videos/api/libraries');
  renderRail();
}

function renderRail() {
  const rail = document.querySelector('.rail');
  if (!rail) return;
  fill(rail, 
    h('a.brand', { href: '#/' }, h('img', { src: '/videos/icon.svg', alt: '' }), 'ORD Videos'),
    h('a', { href: '#/', 'data-path': '/' }, icon('home'), 'Home'),
    h('a', { href: '#/search', 'data-path': '/search' }, icon('search'), 'Search'),
    state.libraries.length ? h('div.rail-group', 'Libraries') : null,
    state.libraries.map((l) =>
      h('a', { href: `#/library/${l.id}`, 'data-path': `/library/${l.id}` }, icon(l.type === 'movies' ? 'film' : 'tv'), l.name, h('span.count', String(l.count))),
    ),
    h('div.spacer'),
    h('a', { href: '#/settings', 'data-path': '/settings' }, icon('gear'), 'Settings'),
    h('a', { href: '/' }, icon('out'), 'Remote desktop'),
  );
  markRail(currentRoute().path);
}

function markRail(path) {
  for (const a of document.querySelectorAll('.rail a[data-path]')) {
    const p = a.dataset.path;
    const on = p === '/' ? path === '/' : path === p || path.startsWith(p + '/');
    if (on) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
}

async function start(me) {
  state.me = me;
  fill(app, );
  await refreshLibraries();
  render();
}

async function boot() {
  try {
    // Your Tailscale identity is checked before this page loads, so there is
    // no sign-in. Everyone who gets this far owns the host.
    await start({ isAdmin: true });
  } catch (err) {
    document.title = 'ORD Videos';
    fill(app, h('div.auth', h('div.auth-card', h('h1', 'Cannot reach the host'), h('p', err.message), h('button.btn', { onclick: boot }, 'Try again'))));
  }
}

// ---------- Shared pieces ----------
export function emptyState(title, text, ...actions) {
  return h('div.empty', h('h2', title), text ? h('p', { style: { margin: 0 } }, text) : null, ...actions);
}

function art(src, label, { wide = false, progress = 0, watched = false, badge = null } = {}) {
  const img = h('img', { src, alt: '', loading: 'lazy', decoding: 'async' });
  img.addEventListener('error', () => img.remove(), { once: true });
  return h('div.art', { class: wide ? 'wide' : undefined },
    h('div.fallback', label),
    img,
    watched ? h('span.seen', { title: 'Watched' }, icon('check')) : null,
    badge ? h('span.badge-count', { title: `${badge} unwatched` }, String(badge)) : null,
    progress > 0 && progress < 1 ? h('div.bar', h('i', { style: { width: `${(progress * 100).toFixed(1)}%` } })) : null,
  );
}

export function movieCard(m) {
  return h('a.card', { href: `#/item/${m.id}` },
    art(m.image, m.title, { progress: m.duration ? m.position / m.duration : 0, watched: m.watched }),
    h('div.card-title', { title: m.title }, m.title),
    h('div.card-meta', m.year ?? '\u00a0'),
  );
}

export function seriesCard(s) {
  const left = s.episodes - s.watched;
  return h('a.card', { href: `#/series/${s.id}` },
    art(s.image, s.title, { watched: left === 0 && s.episodes > 0, badge: left > 0 && s.watched > 0 ? left : null }),
    h('div.card-title', { title: s.title }, s.title),
    h('div.card-meta', [s.year, `${s.episodes} episode${s.episodes === 1 ? '' : 's'}`].filter(Boolean).join(', ')),
  );
}

/** 16:9 card that plays straight away: used for continue watching, next up and episodes. */
export function frameCard(it, { play = true } = {}) {
  const isEp = it.kind === 'episode';
  const title = isEp ? it.seriesTitle ?? it.title : it.title;
  const meta = isEp ? [episodeCode(it), it.title].filter(Boolean).join('  ') : [it.year, runtime(it.duration)].filter(Boolean).join(', ');
  const left = it.duration && it.position ? `${clock(it.duration - it.position)} left` : null;
  return h('a.card', { href: play ? `#/watch/${it.id}${it.position ? `?t=${Math.floor(it.position)}` : ''}` : `#/item/${it.id}` },
    art(it.image, title, { wide: true, progress: it.duration ? it.position / it.duration : 0, watched: it.watched }),
    h('div.card-title', { title }, title),
    h('div.card-meta', [meta, left].filter(Boolean).join(', ')),
  );
}

function shelf(title, link, cards, frames = false) {
  return h('section.shelf',
    h('div.shelf-head', h('h2', title), link ? h('a', { href: link }, 'See all') : null),
    h('div.row', { class: frames ? 'frames' : undefined }, cards),
  );
}

// ---------- Home ----------
async function homeView() {
  const data = await api('/videos/api/home');
  const el = h('div');
  el.append(h('div.page-head', h('h1', 'Home')));

  if (!state.libraries.length) {
    el.append(
      state.me.isAdmin
        ? emptyState('Add your first library', 'Point the server at a folder of movies or TV shows and it will index them.', h('a.btn.primary', { href: '#/settings/libraries' }, 'Add a library'))
        : emptyState('Nothing to watch yet', 'An administrator needs to add a library before anything shows up here.'),
    );
    return { el };
  }

  if (data.continueWatching.length) el.append(shelf('Continue watching', null, data.continueWatching.map((x) => frameCard(x)), true));
  if (data.nextUp.length) el.append(shelf('Next up', null, data.nextUp.map((x) => frameCard(x)), true));
  for (const r of data.recent) {
    const cards = r.items ? r.items.map(movieCard) : r.series.map(seriesCard);
    if (!cards.length) continue;
    el.append(shelf(`Recently added to ${r.library.name}`, `#/library/${r.library.id}?sort=added`, cards));
  }
  if (el.children.length === 1) {
    el.append(emptyState('Your libraries are empty', 'Scanning may still be running. Check Settings → Libraries for progress.', state.me.isAdmin ? h('a.btn', { href: '#/settings/libraries' }, 'Open libraries') : null));
  }
  return { el };
}

// ---------- Library ----------
async function libraryView({ params, query }) {
  const sort = query.get('sort') ?? 'title';
  const data = await api(`/videos/api/libraries/${params[0]}?sort=${encodeURIComponent(sort)}`);
  const lib = data.library;
  const all = data.items ?? data.series;
  const isMovies = lib.type === 'movies';

  const grid = h('div.grid');
  const count = h('div.sub');
  const filter = h('input', { type: 'search', placeholder: `Filter ${lib.name}`, 'aria-label': `Filter ${lib.name}` });
  const draw = () => {
    const q = filter.value.trim().toLowerCase();
    const shown = q ? all.filter((x) => x.title.toLowerCase().includes(q)) : all;
    fill(grid, ...shown.map(isMovies ? movieCard : seriesCard));
    count.textContent = `${shown.length} ${isMovies ? (shown.length === 1 ? 'movie' : 'movies') : shown.length === 1 ? 'show' : 'shows'}`;
  };
  filter.addEventListener('input', draw);
  const sorter = h('select', { 'aria-label': 'Sort by', onchange: (e) => go(`/library/${lib.id}?sort=${e.target.value}`) },
    [['title', 'Title'], ['added', 'Recently added'], ['year', 'Year']].map(([v, label]) => h('option', { value: v, selected: v === sort }, label)),
  );
  draw();

  const el = h('div',
    h('div.page-head', h('div', h('h1', lib.name), count), h('div.toolbar', filter, sorter)),
    all.length
      ? grid
      : emptyState('This library is empty', lib.lastScanAt ? 'No videos were found in its folders.' : 'The first scan has not finished yet.', state.me.isAdmin ? h('a.btn', { href: '#/settings/libraries' }, 'Check library folders') : null),
  );
  return { el };
}

// ---------- Series ----------
async function seriesView({ params, query }) {
  const data = await api(`/videos/api/series/${params[0]}`);
  const s = data.series;
  const seasons = [...new Set(data.episodes.map((e) => e.season))];
  let current = query.has('season') ? Number(query.get('season')) : (data.nextUp?.season ?? seasons[0]);
  if (!seasons.includes(current)) current = seasons[0];

  const list = h('div.episodes');
  const tabs = h('div.seasons', { role: 'group', 'aria-label': 'Seasons' });
  const drawSeason = () => {
    fill(tabs, 
      ...seasons.map((n) =>
        h('button', { type: 'button', 'aria-pressed': String(n === current), onclick: () => { current = n; drawSeason(); } }, seasonName(n)),
      ),
    );
    fill(list, ...data.episodes.filter((e) => e.season === current).map((e) => episodeRow(e, () => refresh())));
  };
  const refresh = async () => {
    const fresh = await api(`/videos/api/series/${s.id}`);
    data.episodes = fresh.episodes;
    data.nextUp = fresh.nextUp;
    drawSeason();
    drawActions();
  };

  const actions = h('div.actions');
  const drawActions = () => {
    const n = data.nextUp;
    const allWatched = data.episodes.every((e) => e.watched);
    fill(actions, 
      n
        ? h('a.btn.primary', { href: `#/watch/${n.id}${n.position ? `?t=${Math.floor(n.position)}` : ''}` }, icon('play'),
            `${n.position ? 'Resume' : 'Play'} ${episodeCode(n)}`.trim())
        : null,
      h('button.btn', {
        type: 'button',
        async onclick() {
          await api(`/videos/api/series/${s.id}/watched`, { method: 'POST', body: { watched: !allWatched } });
          toast(allWatched ? 'Marked as unwatched' : 'Marked as watched');
          refresh();
        },
      }, icon('check'), allWatched ? 'Mark unwatched' : 'Mark all watched'),
    );
  };
  drawSeason();
  drawActions();

  const watchedCount = data.episodes.filter((e) => e.watched).length;
  const el = h('div',
    h('section.title-page',
      h('div.backdrop', h('img', { src: s.image, alt: '' })),
      h('div.title-layout',
        art(s.image, s.title),
        h('div.title-info',
          h('a.crumb', { href: `#/library/${s.libraryId}` }, libraryName(s.libraryId)),
          h('h1', s.title),
          h('div.facts',
            s.year ? h('span', String(s.year)) : null,
            h('span', `${seasons.length} season${seasons.length === 1 ? '' : 's'}`),
            h('span', `${data.episodes.length} episodes`),
            watchedCount ? h('span', `${watchedCount} watched`) : null,
          ),
          actions,
        ),
      ),
    ),
    seasons.length > 1 ? tabs : h('div', { style: { height: '28px' } }),
    list,
  );
  return { el };
}

function seasonName(n) {
  if (n === 0) return 'Specials';
  if (n === null || n === undefined) return 'Other';
  return `Season ${n}`;
}

function episodeRow(e, onChange) {
  const toggle = h('button.icon-btn', {
    type: 'button',
    title: e.watched ? 'Mark unwatched' : 'Mark watched',
    'aria-label': `${e.watched ? 'Mark unwatched' : 'Mark watched'}: ${e.title}`,
    style: { color: e.watched ? 'var(--lamp)' : 'var(--dim)' },
    async onclick(ev) {
      ev.preventDefault();
      await api(`/videos/api/items/${e.id}/watched`, { method: 'POST', body: { watched: !e.watched } });
      onChange();
    },
  }, icon('check'));
  return h('div.episode',
    h('div.num', e.episode ?? '–'),
    h('a', { href: `#/watch/${e.id}${e.position ? `?t=${Math.floor(e.position)}` : ''}`, 'aria-label': `Play ${e.title}` },
      art(e.image, episodeCode(e) || e.title, { wide: true, progress: e.duration ? e.position / e.duration : 0, watched: false })),
    h('a', { href: `#/item/${e.id}` },
      h('div.ep-title', e.title),
      h('div.muted.small', [episodeCode(e), runtime(e.duration), e.position && !e.watched ? `${clock(e.duration - e.position)} left` : null].filter(Boolean).join(', ')),
    ),
    toggle,
  );
}

function libraryName(id) {
  return state.libraries.find((l) => l.id === id)?.name ?? 'Library';
}

// ---------- Item ----------
async function itemView({ params }) {
  const it = await api(`/videos/api/items/${params[0]}`);
  const m = it.media;
  const isEp = it.kind === 'episode';
  const watchBtn = h('button.btn', {
    type: 'button',
    async onclick() {
      await api(`/videos/api/items/${it.id}/watched`, { method: 'POST', body: { watched: !it.watched } });
      toast(it.watched ? 'Marked as unwatched' : 'Marked as watched');
      render();
    },
  }, icon('check'), it.watched ? 'Mark unwatched' : 'Mark watched');

  const resume = it.position > 0 && !it.watched;
  const actions = h('div.actions',
    resume ? h('a.btn.primary', { href: `#/watch/${it.id}?t=${Math.floor(it.position)}` }, icon('play'), `Resume from ${clock(it.position)}`) : null,
    h(resume ? 'a.btn' : 'a.btn.primary', { href: `#/watch/${it.id}` }, icon('play'), resume ? 'Play from start' : 'Play'),
    watchBtn,
  );

  const audio = m.audio.map((a) => [languageName(a.language), a.title, a.codec?.toUpperCase(), a.channels ? channels(a.channels) : null].filter(Boolean).join(', '));
  const subs = m.subtitles.map((s) => [languageName(s.language) ?? 'Unknown', s.title, s.forced ? 'forced' : null, s.external ? 'file' : null, s.kind === 'bitmap' ? 'picture' : null].filter(Boolean).join(', '));
  const el = h('div',
    h('section.title-page',
      h('div.backdrop', h('img', { src: it.image, alt: '' })),
      h('div.title-layout', { class: isEp ? 'wide-art' : undefined },
        art(it.image, it.title, { wide: isEp }),
        h('div.title-info',
          isEp
            ? h('a.crumb', { href: `#/series/${it.seriesId}?season=${it.season ?? ''}` }, [it.seriesTitle, episodeCode(it)].filter(Boolean).join('  '))
            : h('a.crumb', { href: `#/library/${it.libraryId}` }, libraryName(it.libraryId)),
          h('h1', it.title),
          h('div.facts',
            it.year ? h('span', String(it.year)) : null,
            runtime(it.duration) ? h('span', runtime(it.duration)) : null,
            resolutionLabel(m.video?.height) ? h('span', resolutionLabel(m.video?.height)) : null,
            it.watched ? h('span', 'Watched') : null,
          ),
          actions,
          isEp && it.next ? h('a.muted.small', { href: `#/item/${it.next.id}` }, `Next: ${episodeCode(it.next)} ${it.next.title}`) : null,
        ),
      ),
    ),
    h('section.tech',
      h('h2', 'File details'),
      h('dl',
        h('dt', 'File'), h('dd', it.path ?? it.fileName),
        h('dt', 'Size'), h('dd', bytes(m.size)),
        h('dt', 'Video'), h('dd', m.video ? [m.video.codec?.toUpperCase(), m.video.width && `${m.video.width}×${m.video.height}`, m.video.pixFmt?.includes('10') ? '10-bit' : null].filter(Boolean).join(', ') : 'None'),
        h('dt', 'Audio'), h('dd', audio.length ? audio.join(' / ') : 'None'),
        h('dt', 'Subtitles'), h('dd', subs.length ? subs.join(' / ') : 'None'),
      ),
    ),
  );
  return { el };
}

function channels(n) {
  return { 1: 'mono', 2: 'stereo', 6: '5.1', 8: '7.1' }[n] ?? `${n} ch`;
}

// ---------- Search ----------
async function searchView({ query }) {
  const q = query.get('q') ?? '';
  const input = h('input', { type: 'search', value: q, placeholder: 'Movies, shows or episodes', 'aria-label': 'Search', style: { maxWidth: '520px' } });
  const results = h('div');
  let timer;
  const run = async () => {
    const term = input.value.trim();
    history.replaceState(null, '', `#/search${term ? `?q=${encodeURIComponent(term)}` : ''}`);
    if (!term) return fill(results, );
    const data = await api(`/videos/api/search?q=${encodeURIComponent(term)}`);
    if (term !== input.value.trim()) return;
    const parts = [];
    if (data.movies.length) parts.push(shelf('Movies', null, data.movies.map(movieCard)));
    if (data.series.length) parts.push(shelf('Shows', null, data.series.map(seriesCard)));
    if (data.episodes.length) parts.push(shelf('Episodes', null, data.episodes.map((e) => frameCard(e, { play: false })), true));
    fill(results, ...(parts.length ? parts : [h('p.muted', `Nothing matches “${term}”.`)]));
  };
  input.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(run, 200);
  });
  const el = h('div', h('div.page-head', h('h1', 'Search')), h('div', { style: { marginBottom: '28px' } }, input), results);
  if (q) run();
  queueMicrotask(() => input.focus());
  return { el, cleanup: () => clearTimeout(timer) };
}

boot();
