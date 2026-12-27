'use strict';

// Haul's interface: plain DOM, no framework, no build step, no network access.
//
// Everything that comes from a server (file names, addresses, error texts, page titles) is
// inserted with textContent, never as HTML, so a hostile name cannot inject markup.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const SVG = 'http://www.w3.org/2000/svg';

function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === false || value == null) continue;
    if (key === 'class') el.className = value;
    else if (key === 'text') el.textContent = value;
    else if (key.startsWith('on')) el.addEventListener(key.slice(2), value);
    else el.setAttribute(key, value === true ? '' : value);
  }
  for (const child of children) if (child != null) el.append(child);
  return el;
}

function icon(id, cls = 'ico') {
  const svg = document.createElementNS(SVG, 'svg');
  svg.setAttribute('class', cls);
  const use = document.createElementNS(SVG, 'use');
  use.setAttribute('href', '#' + id);
  svg.append(use);
  return svg;
}

// ---------- formatting ----------

function fmtBytes(n) {
  if (n == null) return '?';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let v = n;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  const digits = u === 0 || v >= 100 ? 0 : v >= 10 ? 1 : 2;
  return `${v.toFixed(digits)} ${units[u]}`;
}

const fmtSpeed = (bps) => `${fmtBytes(bps)}/s`;

function fmtEta(s) {
  if (s < 60) return `${s} s left`;
  if (s < 3600) return `${Math.floor(s / 60)} min ${s % 60} s left`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min left`;
}

function fmtWhen(unix) {
  const d = new Date(unix * 1000);
  const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  return d.toDateString() === new Date().toDateString() ? `today ${time}` : `${d.toLocaleDateString()} ${time}`;
}

const plural = (n, one, many = one + 's') => `${n} ${n === 1 ? one : many}`;

const ALGO_NAMES = { md5: 'MD5', sha1: 'SHA-1', sha256: 'SHA-256', sha512: 'SHA-512' };
const algoName = (a) => ALGO_NAMES[a] || String(a).toUpperCase();

// ---------- state ----------

const state = {
  items: new Map(), // id -> view
  order: [], // ids in queue order
  rows: new Map(), // id -> row parts
  filter: 'all',
  query: '',
  selected: new Set(),
  anchor: null,
  settings: null,
};

const GROUPS = {
  all: () => true,
  active: (v) => v.status === 'running',
  waiting: (v) => v.status === 'queued' || v.status === 'paused',
  finished: (v) => v.status === 'completed',
  failed: (v) => v.status === 'failed',
};

const CATEGORY_ICONS = new Set(['video', 'audio', 'image', 'archive', 'document', 'program']);

const isVisible = (v) =>
  GROUPS[state.filter](v) && (!state.query || v.filename.toLowerCase().includes(state.query));

const visibleIds = () => state.order.filter((id) => isVisible(state.items.get(id)));

async function call(command, args) {
  try {
    return await invoke(command, args);
  } catch (err) {
    toast(String(err), { bad: true });
    throw err;
  }
}

// ---------- rows ----------

function makeRow(id) {
  const row = { id, segs: [] };
  row.catUse = document.createElementNS(SVG, 'use');
  const catSvg = document.createElementNS(SVG, 'svg');
  catSvg.append(row.catUse);
  row.name = h('span', { class: 'name' });
  row.badges = h('span', { class: 'row' });
  row.meta = h('div', { class: 'meta' });
  row.fill = h('div', { class: 'fill' });
  row.bar = h('div', { class: 'bar' }, row.fill);
  row.primaryUse = document.createElementNS(SVG, 'use');
  const primarySvg = document.createElementNS(SVG, 'svg');
  primarySvg.setAttribute('class', 'ico');
  primarySvg.append(row.primaryUse);
  row.primary = h('button', { class: 'btn ghost', onclick: (e) => (e.stopPropagation(), primaryAction(id)) }, primarySvg);
  const folder = h(
    'button',
    { class: 'btn ghost', title: 'Show in folder', 'aria-label': 'Show in folder', onclick: (e) => (e.stopPropagation(), call('reveal', { id })) },
    icon('i-folder'),
  );
  const more = h(
    'button',
    {
      class: 'btn ghost',
      title: 'More',
      'aria-label': 'More actions',
      onclick: (e) => {
        e.stopPropagation();
        const r = e.currentTarget.getBoundingClientRect();
        openMenu(id, r.left, r.bottom + 4);
      },
    },
    icon('i-more'),
  );
  row.el = h(
    'div',
    { class: 'item', role: 'option' },
    h('div', { class: 'cat' }, catSvg),
    h('div', { class: 'name-line' }, row.name, row.badges),
    h('div', { class: 'actions' }, row.primary, folder, more),
    row.meta,
    row.bar,
  );
  row.el.addEventListener('click', (e) => selectRow(id, e));
  row.el.addEventListener('dblclick', () => primaryAction(id, true));
  row.el.addEventListener('contextmenu', (e) => {
    e.preventDefault();
    if (!state.selected.has(id)) selectRow(id, {});
    openMenu(id, e.clientX, e.clientY);
  });
  return row;
}

function metaText(v) {
  const size =
    v.total != null
      ? `${fmtBytes(v.downloaded)} of ${v.total_estimated ? 'about ' : ''}${fmtBytes(v.total)}`
      : fmtBytes(v.downloaded);
  switch (v.status) {
    case 'running': {
      if (v.phase === 'connecting') return v.note || `Connecting to ${v.host}…`;
      if (v.phase === 'verifying') return 'Verifying checksum…';
      if (v.phase === 'assembling') return 'Joining the stream into one file…';
      const parts = [size, fmtSpeed(v.speed)];
      if (v.eta_secs != null) parts.push(fmtEta(v.eta_secs));
      if (v.connections) parts.push(plural(v.connections, 'connection'));
      return parts.join(' · ');
    }
    case 'queued':
      return v.downloaded ? `Waiting · ${size}` : `Waiting · ${v.host}`;
    case 'paused':
      return v.downloaded ? `Paused · ${size}` : `Paused · ${v.host}`;
    case 'completed': {
      const parts = [fmtBytes(v.total ?? v.downloaded), v.host];
      if (v.finished_at) parts.push(`finished ${fmtWhen(v.finished_at)}`);
      if (v.note) parts.push(v.note);
      return parts.join(' · ');
    }
    default:
      return v.error || 'Failed';
  }
}

const PRIMARY = {
  running: ['i-pause', 'Pause'],
  queued: ['i-pause', 'Pause'],
  paused: ['i-play', 'Resume'],
  failed: ['i-retry', 'Try again'],
  completed: ['i-open', 'Open'],
};

function updateRow(row, v) {
  row.el.dataset.status = v.status;
  row.el.classList.toggle('is-selected', state.selected.has(v.id));
  row.el.setAttribute('aria-selected', state.selected.has(v.id) ? 'true' : 'false');
  row.catUse.setAttribute('href', `#c-${CATEGORY_ICONS.has(v.category) ? v.category : 'other'}`);
  row.name.textContent = v.filename;
  row.name.title = v.url;
  row.meta.textContent = metaText(v);
  row.meta.title = v.status === 'failed' ? '' : v.path || v.dir;

  const badges = [];
  if (v.quality) badges.push(['', v.quality]);
  if (v.resumable === false && (v.status === 'running' || v.status === 'paused')) badges.push(['', "can't be resumed"]);
  if (v.checksum && v.checksum.ok === true) badges.push(['ok', `${algoName(v.checksum.algo)} verified`]);
  if (v.checksum && v.checksum.ok === false) badges.push(['bad', `${algoName(v.checksum.algo)} mismatch`]);
  const signature = badges.map((b) => b.join(':')).join('|');
  if (row.badgeSig !== signature) {
    row.badgeSig = signature;
    row.badges.replaceChildren(...badges.map(([cls, text]) => h('span', { class: `badge ${cls}`, text })));
  }

  const [glyph, label] = PRIMARY[v.status];
  row.primaryUse.setAttribute('href', `#${glyph}`);
  row.primary.title = label;
  row.primary.setAttribute('aria-label', label);

  // Progress: one block per byte range when the file is split, else a single bar.
  const bar = row.bar;
  bar.hidden = v.status === 'completed' || (v.status === 'failed' && !v.downloaded);
  const segments = v.segments || [];
  const unknown = v.status === 'running' && v.progress == null && !segments.length;
  bar.classList.toggle('unknown', unknown);
  while (row.segs.length < segments.length) {
    const el = h('div', { class: 'seg' });
    bar.append(el);
    row.segs.push(el);
  }
  row.segs.forEach((el, i) => {
    const s = segments[i];
    el.hidden = !s;
    if (s) {
      el.style.left = `${s[0] * 100}%`;
      el.style.width = `${Math.max(0, s[1] - s[0]) * 100}%`;
    }
  });
  row.fill.hidden = segments.length > 0;
  row.fill.style.width = unknown ? '' : `${(v.progress ?? 0) * 100}%`;
}

function render() {
  const list = $('list');
  for (const [id, row] of state.rows) {
    if (!state.items.has(id)) {
      row.el.remove();
      state.rows.delete(id);
    }
  }
  const ids = visibleIds();
  const shown = new Set(ids);
  for (const [id, row] of state.rows) if (!shown.has(id)) row.el.remove();
  let previous = null;
  for (const id of ids) {
    let row = state.rows.get(id);
    if (!row) {
      row = makeRow(id);
      state.rows.set(id, row);
    }
    updateRow(row, state.items.get(id));
    const expected = previous ? previous.nextSibling : list.firstChild;
    if (row.el !== expected) list.insertBefore(row.el, expected);
    previous = row.el;
  }

  const all = [...state.items.values()];
  for (const [group, test] of Object.entries(GROUPS)) {
    document.querySelector(`[data-count="${group}"]`).textContent = all.filter(test).length;
  }
  const empty = $('empty');
  empty.hidden = ids.length > 0;
  if (!ids.length) {
    const nothingAtAll = all.length === 0;
    $('empty-title').textContent = nothingAtAll ? 'No downloads yet' : 'Nothing to show here';
    $('empty-text').textContent = nothingAtAll
      ? 'Paste a link anywhere in this window, drop one here, or choose Add links.'
      : 'No download matches this tab or filter.';
  }
  renderStatus();
}

function renderStatus() {
  const all = [...state.items.values()];
  const running = all.filter(GROUPS.active);
  const speed = running.reduce((sum, v) => sum + v.speed, 0);
  $('stat-speed').textContent = running.length ? `↓ ${fmtSpeed(speed)}` : 'Idle';
  const waiting = all.filter((v) => v.status === 'queued').length;
  const paused = all.filter((v) => v.status === 'paused').length;
  const parts = [];
  if (running.length) parts.push(`${running.length} downloading`);
  if (waiting) parts.push(`${waiting} waiting`);
  if (paused) parts.push(`${paused} paused`);
  $('stat-counts').textContent = parts.join(' · ');
  const limit = state.settings ? state.settings.speed_limit : 0;
  $('stat-limit').textContent = limit > 0 ? `Limit ${fmtSpeed(limit)}` : 'No speed limit';
}

function applySnapshot(views) {
  state.items = new Map(views.map((v) => [v.id, v]));
  state.order = views.map((v) => v.id);
  for (const id of [...state.selected]) if (!state.items.has(id)) state.selected.delete(id);
  render();
}

function applyProgress(views) {
  for (const v of views) {
    if (!state.items.has(v.id)) continue;
    state.items.set(v.id, v);
    const row = state.rows.get(v.id);
    if (row && row.el.isConnected) updateRow(row, v);
  }
  renderStatus();
}

// ---------- selection and actions ----------

function selectRow(id, e) {
  closeMenu();
  const ids = visibleIds();
  if (e.shiftKey && state.anchor != null && ids.includes(state.anchor)) {
    const [a, b] = [ids.indexOf(state.anchor), ids.indexOf(id)].sort((x, y) => x - y);
    state.selected = new Set(ids.slice(a, b + 1));
  } else if (e.metaKey || e.ctrlKey) {
    if (state.selected.has(id)) state.selected.delete(id);
    else state.selected.add(id);
    state.anchor = id;
  } else {
    state.selected = new Set([id]);
    state.anchor = id;
  }
  for (const [rowId, row] of state.rows) row.el.classList.toggle('is-selected', state.selected.has(rowId));
}

/** Ask a yes/no question in a dialog of our own; resolves to true only on an explicit yes. */
function ask(title, text, okLabel) {
  return new Promise((resolve) => {
    const dialog = $('dlg-ask');
    $('ask-title').textContent = title;
    $('ask-text').textContent = text;
    $('ask-ok').textContent = okLabel;
    let yes = false;
    const onSubmit = (e) => {
      e.preventDefault();
      yes = true;
      dialog.close();
    };
    const onCancel = () => dialog.close();
    const onClose = () => {
      $('ask-form').removeEventListener('submit', onSubmit);
      $('ask-cancel').removeEventListener('click', onCancel);
      dialog.removeEventListener('close', onClose);
      resolve(yes);
    };
    $('ask-form').addEventListener('submit', onSubmit);
    $('ask-cancel').addEventListener('click', onCancel);
    dialog.addEventListener('close', onClose);
    dialog.showModal();
    // The safe answer is the default one.
    $('ask-cancel').focus();
  });
}

async function openFile(id) {
  const v = state.items.get(id);
  if (!v) return;
  // Programs are never opened without asking, however they were clicked.
  if (v.category === 'program') {
    const sure = await ask(
      `Open “${v.filename}”?`,
      'This file is a program or installer. Open it only if you trust where it came from.',
      'Open',
    );
    if (!sure) return;
  }
  await call('open_file', { id });
}

function primaryAction(id, fromDoubleClick = false) {
  const v = state.items.get(id);
  if (!v) return;
  if (v.status === 'completed') return openFile(id);
  if (v.status === 'running' || v.status === 'queued') return fromDoubleClick ? undefined : call('pause', { ids: [id] });
  return call('resume', { ids: [id] });
}

function targetIds(id) {
  return state.selected.has(id) && state.selected.size > 1 ? [...state.selected] : [id];
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const area = h('textarea', { class: 'sprite' });
    area.value = text;
    document.body.append(area);
    area.select();
    document.execCommand('copy');
    area.remove();
  }
  toast('Copied');
}

// ---------- context menu ----------

function closeMenu() {
  $('menu').hidden = true;
}

function openMenu(id, x, y) {
  const ids = targetIds(id);
  const views = ids.map((i) => state.items.get(i)).filter(Boolean);
  if (!views.length) return;
  const single = views.length === 1 ? views[0] : null;
  const any = (test) => views.some(test);
  const menu = $('menu');
  const entries = [];
  const item = (label, fn, cls = '') => entries.push(h('button', { role: 'menuitem', class: cls, text: label, onclick: () => (closeMenu(), fn()) }));
  const rule = () => entries.length && entries[entries.length - 1].tagName !== 'HR' && entries.push(h('hr'));

  if (single && single.status === 'completed') item('Open', () => openFile(single.id));
  if (single) item('Show in folder', () => call('reveal', { id: single.id }));
  rule();
  if (any((v) => v.status === 'running' || v.status === 'queued')) item('Pause', () => call('pause', { ids }));
  if (any((v) => v.status === 'paused')) item('Resume', () => call('resume', { ids }));
  if (any((v) => v.status === 'failed')) item('Try again', () => call('resume', { ids }));
  item(any((v) => v.status === 'completed') ? 'Download again' : 'Restart from the beginning', () => call('restart', { ids }));
  rule();
  if (single && single.status !== 'completed') {
    item('Move to top of queue', () => call('reorder', { id: single.id, to: 'top' }));
    item('Move up', () => call('reorder', { id: single.id, to: 'up' }));
    item('Move down', () => call('reorder', { id: single.id, to: 'down' }));
    rule();
  }
  item(views.length > 1 ? 'Copy links' : 'Copy link', () => copyText(views.map((v) => v.url).join('\n')));
  if (single && single.status === 'completed') item('Verify file…', () => openChecksum(single.id));
  rule();
  item('Remove…', () => openRemove(ids), 'danger');

  menu.replaceChildren(...entries);
  menu.hidden = false;
  const { offsetWidth: w, offsetHeight: ht } = menu;
  menu.style.left = `${Math.max(6, Math.min(x, window.innerWidth - w - 6))}px`;
  menu.style.top = `${Math.max(6, Math.min(y, window.innerHeight - ht - 6))}px`;
}

// ---------- toasts ----------

function toast(message, { bad = false, action = null, ms = 4500 } = {}) {
  const el = h('div', { class: `toast${bad ? ' bad' : ''}` }, h('span', { text: message }));
  if (action) el.append(h('button', { text: action.label, onclick: () => (el.remove(), action.run()) }));
  $('toasts').append(el);
  setTimeout(() => el.remove(), bad ? 9000 : ms);
}

// ---------- remove ----------

let removing = [];

function openRemove(ids) {
  removing = ids.filter((id) => state.items.has(id));
  if (!removing.length) return;
  const views = removing.map((id) => state.items.get(id));
  const finished = views.filter((v) => v.status === 'completed').length;
  const unfinished = views.length - finished;
  $('rm-title').textContent = views.length === 1 ? `Remove “${views[0].filename}”?` : `Remove ${views.length} downloads?`;
  $('rm-text').textContent =
    (unfinished ? `${plural(unfinished, 'unfinished download')} will be stopped and the partial data deleted. ` : '') +
    (finished ? 'Finished files stay on disk unless you tick the box.' : '');
  $('rm-files-row').hidden = finished === 0;
  $('rm-files').checked = false;
  $('dlg-remove').showModal();
}

$('rm-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  $('dlg-remove').close();
  await call('remove', { ids: removing, deleteFiles: $('rm-files').checked });
});
$('rm-cancel').addEventListener('click', () => $('dlg-remove').close());

// ---------- checksum ----------

let checking = null;

function openChecksum(id) {
  const v = state.items.get(id);
  if (!v) return;
  checking = id;
  $('sum-file').textContent = v.path || v.filename;
  $('sum-expected').value = '';
  $('sum-error').hidden = true;
  $('sum-result').hidden = true;
  $('dlg-sum').showModal();
}

$('sum-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const expected = $('sum-expected').value.trim();
  const go = $('sum-go');
  $('sum-error').hidden = true;
  go.disabled = true;
  go.textContent = 'Working…';
  try {
    const sum = await invoke('checksum', { id: checking, spec: expected || $('sum-algo').value });
    const verdict =
      sum.ok === true
        ? h('div', { class: 'verdict ok', text: 'Match: the file is exactly what the source published.' })
        : sum.ok === false
          ? h('div', { class: 'verdict bad', text: 'No match: this file differs from the published one. Do not trust it.' })
          : h('div', { class: 'verdict', text: `${algoName(sum.algo)} of this file` });
    $('sum-result').replaceChildren(verdict, h('div', { class: 'mono', text: sum.actual }));
    $('sum-result').hidden = false;
  } catch (err) {
    $('sum-error').textContent = String(err);
    $('sum-error').hidden = false;
  } finally {
    go.disabled = false;
    go.textContent = 'Verify';
  }
});
$('sum-close').addEventListener('click', () => $('dlg-sum').close());

// ---------- settings ----------

function openSettings(focus) {
  const s = state.settings;
  if (!s) return;
  $('set-dir').value = s.download_dir;
  $('set-active').value = s.max_active;
  $('set-conns').value = s.connections;
  $('set-limit').value = Math.round(s.speed_limit / 1024);
  $('set-retries').value = s.retries;
  $('set-height').value = String(s.stream_max_height);
  if ($('set-height').selectedIndex < 0) $('set-height').value = '0';
  $('set-agent').value = s.user_agent;
  $('set-clip').checked = s.clipboard_watch;
  $('set-error').hidden = true;
  $('dlg-settings').showModal();
  if (focus) $(focus).select();
  invoke('accounts').then(renderAccounts, () => {});
}

// Sign-in to hosting sites. This works on its own, apart from the Save button: the password
// goes straight to the engine for one request and is cleared from the field afterwards.
function renderAccounts(list) {
  $('accounts').replaceChildren(
    ...list.map((account) => {
      const title = h('div', {}, h('strong', { text: account.name }));
      if (account.signed_in) {
        title.append(h('span', { class: 'hint', text: ` signed in as ${account.login}` }));
        const out = h('button', { type: 'button', class: 'btn', text: 'Sign out' });
        out.addEventListener('click', async () => renderAccounts(await call('sign_out', { site: account.site })));
        return h('div', { class: 'account is-in' }, title, out);
      }
      title.append(h('span', { class: 'hint', text: ` ${account.host}` }));
      const login = h('input', { class: 'field', type: 'text', placeholder: 'Login', autocomplete: 'off', spellcheck: 'false', 'aria-label': `${account.name} login` });
      const password = h('input', { class: 'field', type: 'password', placeholder: 'Password', autocomplete: 'off', 'aria-label': `${account.name} password` });
      const button = h('button', { type: 'button', class: 'btn', text: 'Sign in' });
      const error = h('p', { class: 'error', hidden: true });
      const signIn = async () => {
        error.hidden = true;
        button.disabled = true;
        button.textContent = 'Signing in…';
        try {
          const view = await invoke('sign_in', { site: account.site, login: login.value, password: password.value });
          password.value = '';
          renderAccounts(list.map((a) => (a.site === view.site ? view : a)));
        } catch (err) {
          password.value = '';
          error.textContent = String(err);
          error.hidden = false;
          button.disabled = false;
          button.textContent = 'Sign in';
        }
      };
      button.addEventListener('click', signIn);
      for (const field of [login, password]) {
        // Enter signs in; it must not submit (and close) the settings form around it.
        field.addEventListener('keydown', (e) => {
          if (e.key === 'Enter') {
            e.preventDefault();
            signIn();
          }
        });
      }
      return h('div', { class: 'account' }, title, h('div', { class: 'row' }, login, password, button), error);
    }),
  );
}

const wholeNumber = (id, fallback) => {
  const n = Math.floor(Number($(id).value));
  return Number.isFinite(n) && n >= 0 ? n : fallback;
};

$('set-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const s = state.settings;
  const next = {
    ...s,
    download_dir: $('set-dir').value.trim(),
    max_active: wholeNumber('set-active', s.max_active),
    connections: wholeNumber('set-conns', s.connections),
    speed_limit: wholeNumber('set-limit', 0) * 1024,
    retries: wholeNumber('set-retries', s.retries),
    stream_max_height: Number($('set-height').value) || 0,
    user_agent: $('set-agent').value,
    clipboard_watch: $('set-clip').checked,
  };
  try {
    state.settings = await invoke('set_settings', { settings: next });
    $('dlg-settings').close();
    renderStatus();
  } catch (err) {
    $('set-error').textContent = String(err);
    $('set-error').hidden = false;
  }
});
$('set-cancel').addEventListener('click', () => $('dlg-settings').close());

async function chooseFolder(inputId) {
  const picked = await call('pick_folder', { start: $(inputId).value });
  if (picked) $(inputId).value = picked;
}
$('set-choose').addEventListener('click', () => chooseFolder('set-dir'));
$('add-choose').addEventListener('click', () => chooseFolder('add-dir'));

// ---------- add links / link grabber ----------

const CATEGORY_LABELS = [
  ['video', 'Video'],
  ['stream', 'Streams'],
  ['audio', 'Audio'],
  ['image', 'Images'],
  ['archive', 'Archives'],
  ['document', 'Documents'],
  ['program', 'Programs'],
  ['other', 'Other files'],
  ['page', 'Web pages'],
];

const grab = { links: [], on: new Set(), picked: new Set(), sizes: new Map(), filter: '' };

function addError(message) {
  $('add-error').textContent = message || '';
  $('add-error').hidden = !message;
}

function showAddStep(results) {
  $('add-step-input').hidden = results;
  $('add-step-results').hidden = !results;
  $('add-back').hidden = !results;
  $('grab-sizes').hidden = !results;
  $('add-scan').hidden = results;
  $('add-title').textContent = results ? 'Choose what to download' : 'Add links';
  updateAddButton();
}

function updateAddButton() {
  const results = !$('add-step-results').hidden;
  const go = $('add-go');
  go.textContent = results ? `Download ${plural(grab.picked.size, 'file')}` : 'Download';
  go.disabled = results && grab.picked.size === 0;
}

function openAdd(text = '') {
  if ($('dlg-add').open) {
    if (text && $('add-step-results').hidden) $('add-text').value = [$('add-text').value.trim(), text].filter(Boolean).join('\n');
    return;
  }
  if (document.querySelector('dialog[open]')) return;
  $('add-text').value = text;
  $('add-dir').value = state.settings ? state.settings.download_dir : '';
  $('add-name').value = '';
  $('add-checksum').value = '';
  $('add-referer').value = '';
  addError('');
  showAddStep(false);
  $('dlg-add').showModal();
  $('add-text').focus();
}

function shownLinks() {
  return grab.links.filter(
    (l) => grab.on.has(l.category) && (!grab.filter || l.name.toLowerCase().includes(grab.filter) || l.url.toLowerCase().includes(grab.filter)),
  );
}

function renderGrab() {
  const counts = new Map();
  for (const l of grab.links) counts.set(l.category, (counts.get(l.category) || 0) + 1);
  $('grab-chips').replaceChildren(
    ...CATEGORY_LABELS.filter(([key]) => counts.has(key)).map(([key, label]) =>
      h('button', {
        type: 'button',
        class: `chip${grab.on.has(key) ? ' is-on' : ''}`,
        'aria-pressed': grab.on.has(key) ? 'true' : 'false',
        text: `${label} ${counts.get(key)}`,
        onclick: () => {
          if (grab.on.has(key)) grab.on.delete(key);
          else grab.on.add(key);
          renderGrab();
        },
      }),
    ),
  );
  const shown = shownLinks();
  const rows = shown.map((l) => {
    const box = h('input', { type: 'checkbox', tabindex: '-1' });
    box.checked = grab.picked.has(l.url);
    const info = grab.sizes.get(l.url);
    let host = '';
    try {
      host = new URL(l.url).host;
    } catch {
      host = '';
    }
    const row = h(
      'div',
      { class: 'grab-row', role: 'option', title: l.url },
      box,
      h('div', { class: 'g-name' }, h('span', { text: (info && info.filename) || l.name }), h('span', { class: 'g-host', text: host })),
      h('div', { class: 'g-type', text: l.ext ? l.ext.toUpperCase() : l.category }),
      h('div', { class: 'g-size', text: info ? (info.error ? 'unavailable' : info.size != null ? fmtBytes(info.size) : 'unknown') : '' }),
    );
    row.addEventListener('click', () => {
      if (grab.picked.has(l.url)) grab.picked.delete(l.url);
      else grab.picked.add(l.url);
      box.checked = grab.picked.has(l.url);
      updateAddButton();
    });
    return row;
  });
  $('grab-list').replaceChildren(
    ...(rows.length ? rows : [h('div', { class: 'grab-empty', text: grab.links.length ? 'No links in the selected types.' : 'No links were found.' })]),
  );
  updateAddButton();
}

async function scanPages() {
  const text = $('add-text').value.trim();
  if (!text) return addError('Paste a page address first.');
  addError('');
  const button = $('add-scan');
  button.disabled = true;
  button.textContent = 'Scanning…';
  try {
    const result = await invoke('grab', { text, scan: true });
    if (!result.pages.length) return addError('That does not contain a web address.');
    grab.links = result.links;
    grab.picked = new Set();
    grab.sizes = new Map();
    grab.filter = '';
    $('grab-filter').value = '';
    // Start with real files showing; pages and odd file types are one click away.
    const present = new Set(result.links.map((l) => l.category));
    const files = [...present].filter((c) => c !== 'page' && c !== 'other');
    grab.on = new Set(files.length ? files : present);
    $('grab-pages').replaceChildren(
      ...result.pages.map((p) =>
        h('div', {
          class: p.error ? 'bad' : '',
          text: p.error ? `${p.url}: ${p.error}` : `${p.title || p.url}: ${plural(p.found, 'link')} found`,
        }),
      ),
    );
    showAddStep(true);
    renderGrab();
  } catch (err) {
    addError(String(err));
  } finally {
    button.disabled = false;
    button.textContent = 'Scan pages for files';
  }
}

async function submitAdd() {
  addError('');
  const dir = $('add-dir').value.trim();
  let items;
  if (!$('add-step-results').hidden) {
    items = grab.links
      .filter((l) => grab.picked.has(l.url))
      .map((l) => ({
        url: l.url,
        dir,
        headers: l.referer ? [['Referer', l.referer]] : [],
        // A stream's own address rarely says what it is; the page title does.
        filename: l.category === 'stream' && l.page_title ? l.page_title : null,
      }));
  } else {
    const text = $('add-text').value.trim();
    if (!text) return addError('Paste at least one link.');
    const found = await invoke('grab', { text, scan: false });
    if (!found.links.length) return addError('No links found in that text. Links start with http:// or https://');
    const name = $('add-name').value.trim();
    const checksum = $('add-checksum').value.trim();
    const referer = $('add-referer').value.trim();
    if (found.links.length > 1 && (name || checksum)) {
      return addError('A file name or checksum only applies when adding a single link.');
    }
    items = found.links.map((l) => ({
      url: l.url,
      dir,
      filename: name || null,
      checksum: checksum || null,
      headers: referer ? [['Referer', referer]] : [],
    }));
  }
  const results = await invoke('add', { items });
  const failed = results.filter((r) => r.error);
  const added = results.length - failed.length;
  if (added === 0) return addError(failed.length === 1 ? failed[0].error : `${failed[0].error} (and ${failed.length - 1} more)`);
  $('dlg-add').close();
  if (failed.length) toast(`${plural(added, 'download')} added, ${failed.length} skipped: ${failed[0].error}`, { bad: true });
  setFilter('all');
}

$('add-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const go = $('add-go');
  go.disabled = true;
  try {
    await submitAdd();
  } catch (err) {
    addError(String(err));
  } finally {
    updateAddButton();
  }
});
$('add-scan').addEventListener('click', scanPages);
$('add-cancel').addEventListener('click', () => $('dlg-add').close());
$('add-back').addEventListener('click', () => (addError(''), showAddStep(false)));
$('grab-filter').addEventListener('input', (e) => {
  grab.filter = e.target.value.trim().toLowerCase();
  renderGrab();
});
$('grab-all').addEventListener('click', () => {
  for (const l of shownLinks()) grab.picked.add(l.url);
  renderGrab();
});
$('grab-none').addEventListener('click', () => {
  grab.picked.clear();
  renderGrab();
});
$('grab-sizes').addEventListener('click', async () => {
  const button = $('grab-sizes');
  const wanted = shownLinks().filter((l) => !grab.sizes.has(l.url)).slice(0, 200);
  if (!wanted.length) return;
  button.disabled = true;
  button.textContent = 'Asking servers…';
  try {
    const infos = await invoke('probe_links', { links: wanted.map((l) => [l.url, l.referer]) });
    for (const info of infos) grab.sizes.set(info.url, info);
    renderGrab();
  } catch (err) {
    addError(String(err));
  } finally {
    button.disabled = false;
    button.textContent = 'Get sizes';
  }
});
// Ctrl/⌘+Enter in the text box starts the download.
$('add-text').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) $('add-form').requestSubmit();
});

// ---------- toolbar, tabs, keyboard, paste, drop ----------

function setFilter(name) {
  state.filter = name;
  for (const tab of document.querySelectorAll('.tab')) tab.classList.toggle('is-on', tab.dataset.filter === name);
  render();
}

$('tabs').addEventListener('click', (e) => {
  const tab = e.target.closest('.tab');
  if (tab) setFilter(tab.dataset.filter);
});
$('search').addEventListener('input', (e) => {
  state.query = e.target.value.trim().toLowerCase();
  render();
});
$('btn-add').addEventListener('click', () => openAdd());
$('btn-pause-all').addEventListener('click', () => call('pause_all'));
$('btn-resume-all').addEventListener('click', () => call('resume_all'));
$('btn-clear').addEventListener('click', () => call('clear_completed'));
$('btn-settings').addEventListener('click', () => openSettings());
$('stat-limit').addEventListener('click', () => openSettings('set-limit'));
$('list').addEventListener('click', (e) => {
  if (e.target === $('list')) {
    state.selected.clear();
    render();
  }
});

document.addEventListener('click', (e) => {
  if (!e.target.closest('#menu')) closeMenu();
});
window.addEventListener('blur', closeMenu);
// The page has no use for the browser's own right-click menu outside text fields.
document.addEventListener('contextmenu', (e) => {
  if (!e.target.closest('input, textarea, .item')) e.preventDefault();
});

const typingIn = (el) => el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT' || el.isContentEditable);

document.addEventListener('keydown', (e) => {
  const mod = e.metaKey || e.ctrlKey;
  if (e.key === 'Escape') closeMenu();
  if (document.querySelector('dialog[open]')) return;
  if (mod && e.key.toLowerCase() === 'n') return e.preventDefault(), openAdd();
  if (mod && e.key === ',') return e.preventDefault(), openSettings();
  if (mod && e.key.toLowerCase() === 'f') return e.preventDefault(), $('search').focus();
  if (typingIn(e.target)) return;
  const ids = [...state.selected];
  if (mod && e.key.toLowerCase() === 'a') {
    e.preventDefault();
    state.selected = new Set(visibleIds());
    return render();
  }
  if (e.key === 'Escape') {
    state.selected.clear();
    return render();
  }
  if (!ids.length) return;
  if (e.key === 'Delete' || e.key === 'Backspace') return e.preventDefault(), openRemove(ids);
  if (e.key === ' ') {
    e.preventDefault();
    const views = ids.map((id) => state.items.get(id));
    const busy = views.some((v) => v.status === 'running' || v.status === 'queued');
    return call(busy ? 'pause' : 'resume', { ids });
  }
  if (e.key === 'Enter' && ids.length === 1) return primaryAction(ids[0], true);
});

// Paste anywhere (outside a text field) to start adding links.
document.addEventListener('paste', (e) => {
  if (typingIn(e.target) || document.querySelector('dialog[open]')) return;
  const text = (e.clipboardData && e.clipboardData.getData('text')) || '';
  if (text.trim()) {
    e.preventDefault();
    openAdd(text.trim());
  }
});

let dragDepth = 0;
window.addEventListener('dragenter', (e) => {
  e.preventDefault();
  dragDepth++;
  if (!document.querySelector('dialog[open]')) $('drop').hidden = false;
});
window.addEventListener('dragover', (e) => e.preventDefault());
window.addEventListener('dragleave', () => {
  dragDepth = Math.max(0, dragDepth - 1);
  if (!dragDepth) $('drop').hidden = true;
});
window.addEventListener('drop', (e) => {
  e.preventDefault();
  dragDepth = 0;
  $('drop').hidden = true;
  const data = e.dataTransfer;
  const text = (data && (data.getData('text/uri-list') || data.getData('text/plain'))) || '';
  if (text.trim()) openAdd(text.trim());
});

// ---------- start ----------

async function start() {
  await listen('snapshot', (e) => applySnapshot(e.payload));
  await listen('progress', (e) => applyProgress(e.payload));
  await listen('clipboard-links', (e) => {
    const links = e.payload || [];
    if (!links.length || document.querySelector('dialog[open]')) return;
    toast(`${plural(links.length, 'link')} copied`, { action: { label: 'Add', run: () => openAdd(links.join('\n')) }, ms: 9000 });
  });
  state.settings = await invoke('get_settings');
  applySnapshot(await invoke('list'));
  try {
    const about = await invoke('info');
    $('set-info').textContent =
      `Haul ${about.version}. It connects only to the addresses you give it: no telemetry and no update checks. ` +
      `Its list and settings are kept in ${about.state_dir}`;
  } catch {
    /* the note is optional */
  }
  // Keep "finished today 14:32"-style texts and the counters fresh.
  setInterval(() => document.hidden || render(), 60000);
}

start().catch((err) => toast(`Haul could not start its interface: ${err}`, { bad: true }));
