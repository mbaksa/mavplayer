'use strict';

const get = id => document.getElementById(id);
const seek = get('seek');
const items = get('items');
const thumbnail = get('thumbnail');
const controls = Array.from(document.querySelectorAll('[data-command]'));
const fragment = location.hash.slice(1);
const pairing = get('pairing');
const pairingInput = get('pairing-key');
const tokenStorage = `navp-pairing:${location.pathname}`;
const validKey = key => /^[A-Za-z0-9_-]{4,128}$/.test(key);
let token = storedKey();
let saveKeyOnConnect = token !== null;
let pairingPending = false;
if (validKey(fragment)) {
  rememberKey(fragment);
  history.replaceState(null, '', location.pathname);
}
let state;
let page = 0;
let connected = false;
let actionPending = false;
let refreshPending = false;
let revision = 0;
let seekTarget;
let listSignature;
let thumbnailId;
let thumbnailUrl;
let thumbnailRequest;

function rememberKey(key) {
  token = key;
  pairingPending = true;
  saveKeyOnConnect = true;
  pairing.hidden = true;
}

function storedKey() {
  try {
    return localStorage.getItem(tokenStorage) ?? sessionStorage.getItem(tokenStorage);
  } catch {
    return null;
  }
}

function saveConnectedKey() {
  saveKeyOnConnect = false;
  try {
    localStorage.setItem(tokenStorage, token);
    sessionStorage.removeItem(tokenStorage);
  } catch {
    // Keep using the key in this tab when browser storage is disabled.
  }
}

function forgetRejectedKey() {
  try {
    if (localStorage.getItem(tokenStorage) === token) localStorage.removeItem(tokenStorage);
    if (sessionStorage.getItem(tokenStorage) === token) sessionStorage.removeItem(tokenStorage);
  } catch {
    // The connection can still be paired again without browser storage.
  }
  token = null;
  saveKeyOnConnect = false;
}

function clock(seconds) {
  const whole = Math.floor(seconds);
  const minutes = Math.floor(whole / 60);
  const padded = value => String(value).padStart(2, '0');
  return minutes >= 60
    ? `${Math.floor(minutes / 60)}:${padded(minutes % 60)}:${padded(whole % 60)}`
    : `${minutes}:${padded(whole % 60)}`;
}

function setConnected(value, label) {
  connected = value;
  get('connection').textContent = label;
  controls.forEach(button => {
    const command = button.dataset.command;
    const available = command === 'back' || command === 'forward'
      ? state?.seekable
      : command === 'fullscreen' || command.startsWith('volume-') || state?.total > 0;
    button.disabled = !connected || !available;
  });
  seek.disabled = !connected || !state?.seekable || !state?.current;
  items.querySelectorAll('button').forEach(button => { button.disabled = !connected; });
  get('page-back').disabled = !connected || !state || state.page === 0;
  get('page-next').disabled = !connected || !state || state.page + 1 >= state.pages;
}

function render(next) {
  state = next;
  page = next.page;
  const title = get('title-text');
  title.textContent = next.title ?? 'Nothing queued';
  title.title = next.title ?? '';
  updateThumbnail(next.thumbnail);
  get('toggle').textContent = next.playing ? 'Pause' : 'Play';
  const fullscreen = get('fullscreen');
  fullscreen.setAttribute('aria-pressed', String(next.fullscreen));
  fullscreen.setAttribute('aria-label', next.fullscreen ? 'Exit player fullscreen' : 'Enter player fullscreen');
  get('volume').textContent = `${next.volume}%`;
  get('duration').textContent = next.duration ? clock(next.duration) : '–:––';
  if (!seekTarget) {
    seek.value = next.duration ? Math.round(next.position / next.duration * 10000) : 0;
    get('position').textContent = clock(next.position);
    seek.setAttribute('aria-valuetext', clock(next.position));
  }
  get('count').textContent = `${next.total} ${next.total === 1 ? 'item' : 'items'}`;
  get('empty').hidden = next.total !== 0;
  get('pages').hidden = next.pages <= 1;
  get('page-label').textContent = `${next.page + 1} / ${next.pages}`;

  const signature = JSON.stringify([next.page, next.items]);
  if (listSignature !== signature) {
    listSignature = signature;
    const rows = next.items.map((item, index) => {
      const row = document.createElement('li');
      const button = document.createElement('button');
      const number = document.createElement('span');
      number.className = 'item-number';
      number.setAttribute('aria-hidden', 'true');
      number.textContent = next.offset + index + 1;
      button.dataset.item = item.id;
      button.append(number, document.createTextNode(item.title));
      row.append(button);
      return row;
    });
    items.replaceChildren(...rows);
  }
  items.querySelectorAll('button').forEach(button => {
    if (button.dataset.item === next.current) button.setAttribute('aria-current', 'true');
    else button.removeAttribute('aria-current');
  });
  setConnected(true, 'Connected');
}

async function updateThumbnail(id) {
  if (id !== thumbnailId) {
    thumbnailId = id;
    thumbnailRequest = undefined;
    thumbnail.hidden = true;
    thumbnail.removeAttribute('src');
    if (thumbnailUrl) URL.revokeObjectURL(thumbnailUrl);
    thumbnailUrl = undefined;
  }
  if (!id || thumbnailUrl || thumbnailRequest) return;

  const pending = request(`thumbnail/${id}`);
  thumbnailRequest = pending;
  try {
    const response = await pending;
    if (!response.ok) return;
    const image = await response.blob();
    if (thumbnailRequest !== pending) return;
    thumbnailUrl = URL.createObjectURL(image);
    thumbnail.src = thumbnailUrl;
    thumbnail.hidden = false;
  } catch {
    // The next player state update can retry an interrupted image download.
  } finally {
    if (thumbnailRequest === pending) thumbnailRequest = undefined;
  }
}

function request(path, method = 'GET') {
  return fetch(`./api/${path}`, {
    method,
    headers: { Authorization: `Bearer ${token}` },
    cache: 'no-store',
    signal: AbortSignal.timeout(5500),
  });
}

function connectionError(response) {
  if (response?.status === 401) {
    forgetRejectedKey();
    pairingPending = false;
    pairing.hidden = false;
    updateThumbnail(null);
    setConnected(false, 'Pairing key rejected');
  } else {
    setConnected(false, 'Player unavailable');
  }
}

async function refresh() {
  if (!token || document.hidden || actionPending || refreshPending) return;
  refreshPending = true;
  const requestedRevision = revision;
  try {
    const response = await request(`state/${page}`);
    const next = response.ok ? await response.json() : null;
    if (requestedRevision !== revision) return;
    if (next) {
      if (saveKeyOnConnect) saveConnectedKey();
      render(next);
      if (pairingPending) {
        const paired = await request('pair', 'POST');
        pairingPending = !paired.ok;
      }
    } else {
      connectionError(response);
    }
  } catch {
    if (requestedRevision === revision) connectionError();
  } finally {
    refreshPending = false;
    if (requestedRevision !== revision) refresh();
  }
}

async function send(command) {
  if (!connected || actionPending) return;
  actionPending = true;
  revision++;
  try {
    const response = await request(command, 'POST');
    if (!response.ok && response.status !== 409) connectionError(response);
  } catch {
    connectionError();
  } finally {
    actionPending = false;
    refresh();
  }
}

controls.forEach(button => button.addEventListener('click', () => send(button.dataset.command)));
items.addEventListener('click', event => {
  const button = event.target.closest('button[data-item]');
  if (button) send(`play/${button.dataset.item}`);
});
seek.addEventListener('input', () => {
  seekTarget ??= { id: state.current, duration: state.duration };
  const time = clock(seekTarget.duration * Number(seek.value) / 10000);
  get('position').textContent = time;
  seek.setAttribute('aria-valuetext', time);
});
seek.addEventListener('change', () => {
  const id = seekTarget?.id ?? state.current;
  seekTarget = undefined;
  send(`seek/${id}/${Number(seek.value) / 10000}`);
});
seek.addEventListener('pointercancel', () => { seekTarget = undefined; });

function goToPage(offset) {
  page = Math.max(0, Math.min(state.page + offset, state.pages - 1));
  revision++;
  refresh();
}
get('page-back').addEventListener('click', () => goToPage(-1));
get('page-next').addEventListener('click', () => goToPage(1));
document.addEventListener('visibilitychange', refresh);
pairing.addEventListener('submit', event => {
  event.preventDefault();
  const key = pairingInput.value.trim();
  if (!validKey(key)) return;
  rememberKey(key);
  pairingInput.value = '';
  setConnected(false, 'Connecting…');
  refresh();
});
if (!token) {
  pairing.hidden = false;
  setConnected(false, 'Pairing required');
}
refresh();
setInterval(refresh, 1000);
