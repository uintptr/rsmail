'use strict';

// Theme: the saved choice, else the OS setting. Runs before the body renders (this script is
// not deferred), so the page never flashes the wrong theme.
const THEME_KEY = 'rsmail-theme';
const darkQuery = matchMedia('(prefers-color-scheme: dark)');

function applyTheme() {
  const saved = localStorage.getItem(THEME_KEY);
  document.documentElement.dataset.theme = saved ?? (darkQuery.matches ? 'dark' : 'light');
}

applyTheme();
darkQuery.addEventListener('change', applyTheme);

const ACTIVE_KEY = 'rsmail-active-account';
// Whether this browser shows an account's new mail: 'on' or 'off', under this key and the
// account's address (see desktopKey). The key alone is what older versions kept, for all
// accounts at once: it still decides for an account without its own.
const DESKTOP_KEY = 'rsmail-desktop-notifications';
// Unread counts in the account menu are refetched this long after the last mail change.
const ACCOUNTS_REFRESH_DELAY_MS = 1500;
// A 401 normally means the Authelia session expired, and a reload signs in again. A second
// 401 soon after that reload means the proxy is not passing Remote-User, and reloading
// again would loop forever.
const SIGN_IN_RELOAD_KEY = 'rsmail-sign-in-reload';
const SIGN_IN_RELOAD_GAP_MS = 60_000;
const SVG_NS = 'http://www.w3.org/2000/svg';
// Used until the saved settings arrive; the same defaults as the server's.
const DEFAULT_SETTINGS = {
  time_format: 'auto',
  layout: 'right',
  list_density: 'compact',
  min_font_px: null,
  mark_read_delay: 1,
  body_format: 'html',
  remote_images: 'ask',
  quote_levels: null,
  trusted_senders: [],
};
const GMAIL_DOMAINS = new Set(['gmail.com', 'googlemail.com']);
const LIVE_RETRY_MAX_MS = 30000;
// Live updates often come in bursts (one per batch of synced messages); they are applied
// together after this pause.
const REFRESH_DELAY_MS = 400;
// Below this scroll offset the message list counts as "at the top" and refreshes in place.
const NEAR_TOP_PX = 80;
const ROLE_ICONS = {
  inbox: 'inbox',
  flagged: 'star',
  drafts: 'file',
  sent: 'send',
  archive: 'archive',
  all: 'layers',
  junk: 'junk',
  trash: 'trash',
};

const state = {
  accounts: [],
  activeId: Number(localStorage.getItem(ACTIVE_KEY)) || null,
  editingId: null,
  // The active account's mail.
  folders: [],
  folderId: null,
  messages: [],
  // Cursor of the next page of messages, or null on the last page.
  next: null,
  loadingPage: false,
  messageId: null,
  message: null,
  showImages: false,
  // The search shown in place of the folder's list ({ text, top, messages, total, next }),
  // or null. The folder's own list stays in `messages` meanwhile.
  search: null,
  // What a search covers: 'all' folders of the account (but Trash and Junk), or the open
  // 'folder' only.
  searchScope: 'all',
  // Account id -> { state: 'syncing' | 'done' | 'failed', error, at } from live events.
  sync: new Map(),
  // The user's settings for all accounts (GET /api/settings).
  settings: { ...DEFAULT_SETTINGS },
};

// Element references, filled once the document has loaded.
let dom;
// The mail view's elements; rebuilt when another account is chosen.
let view = null;
// Incremented whenever the message list starts over, so late answers to an earlier
// request are ignored.
let listGeneration = 0;

function icon(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('class', 'icon');
  const use = document.createElementNS(SVG_NS, 'use');
  use.setAttribute('href', `#i-${name}`);
  svg.append(use);
  return svg;
}

// The Trash folder's icon: the trash can as two parts, so its lid can open as a deleted
// message is tossed in (see tossRow).
function trashIcon() {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('class', 'icon');
  for (const part of ['can', 'lid']) {
    const use = document.createElementNS(SVG_NS, 'use');
    use.setAttribute('href', `#i-trash-${part}`);
    use.setAttribute('class', `trash-${part}`);
    svg.append(use);
  }
  return svg;
}

function element(tag, attributes = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, value);
  node.append(...children.filter((child) => child !== null));
  return node;
}

function statusDot(status) {
  return element('span', { class: 'status-dot', 'data-state': status.state });
}

/** Reloads the page to go through Authelia again, unless that was just tried. */
function reloadToSignIn() {
  try {
    const last = Number(sessionStorage.getItem(SIGN_IN_RELOAD_KEY)) || 0;
    if (Date.now() - last < SIGN_IN_RELOAD_GAP_MS) return false;
    sessionStorage.setItem(SIGN_IN_RELOAD_KEY, String(Date.now()));
  } catch {
    // Storage can be unavailable (some private modes): never reload rather than loop.
    return false;
  }
  location.reload();
  return true;
}

// Calls the server. `body` is sent as JSON, or as it is when it is a file (a Blob), with
// `headers` saying what it is.
async function api(method, path, body, headers = {}, signal = undefined) {
  const options = { method, credentials: 'same-origin', headers, signal };
  if (body instanceof Blob) {
    options.body = body;
  } else if (body !== undefined) {
    options.headers = { ...headers, 'Content-Type': 'application/json' };
    options.body = JSON.stringify(body);
  }
  let response;
  try {
    response = await fetch(path, options);
  } catch {
    throw new Error('Cannot reach rsmail. Check your connection.');
  }
  if (response.status === 401) {
    if (reloadToSignIn()) throw new Error('Signed out');
    throw new Error(
      'rsmail did not receive your user name from the sign-in proxy. '
      + 'The proxy must pass on Authelia\'s Remote-User header.',
    );
  }
  if (!response.ok) {
    const problem = await response.json().catch(() => ({ error: response.statusText }));
    throw new Error(problem.error);
  }
  const type = response.headers.get('Content-Type') ?? '';
  return type.startsWith('application/json') ? response.json() : null;
}

// Formatting

function sameDay(a, b) {
  return a.toDateString() === b.toDateString();
}

// Intl options for the time-format setting; an empty object follows the browser's locale.
function clockOptions() {
  switch (state.settings.time_format) {
    case '12': return { hour12: true };
    case '24': return { hour12: false };
    default: return {};
  }
}

function formatTime(date) {
  return date.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit', ...clockOptions() });
}

function formatListDate(seconds) {
  const date = new Date(seconds * 1000);
  const now = new Date();
  if (sameDay(date, now)) return formatTime(date);
  if (date.getFullYear() === now.getFullYear()) {
    return date.toLocaleDateString([], { month: 'short', day: 'numeric' });
  }
  return date.toLocaleDateString([], { year: 'numeric', month: 'short', day: 'numeric' });
}

function formatFullDate(seconds) {
  // hour12 may be combined with the style options; other component options may not.
  return new Date(seconds * 1000).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short', ...clockOptions() });
}

function formatBytes(size) {
  if (size < 1024) return `${Math.round(size)} B`;
  if (size < 1024 * 1024) return `${Math.round(size / 1024)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}

// A mailbox size, in the same 1024-based units as formatBytes: one decimal below 100 of
// the unit ("6.3 GB", "15 GB"), none from there ("146 MB").
function formatStorage(bytes) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit > 0 && value < 100 ? 1 : 0;
  return `${value.toLocaleString([], { maximumFractionDigits: digits })} ${units[unit]}`;
}

// The size of a received attachment, which the server counts in base64, about 4/3 of the
// file itself.
function formatSize(bytes) {
  return formatBytes(bytes * 0.75);
}

function senderName(message) {
  return message.from_name || message.from_addr || '(unknown sender)';
}

function avatar(name, address) {
  const letter = (name || address || '?').trim().charAt(0).toUpperCase();
  let hash = 0;
  for (const character of address || name || '') hash = (hash * 31 + character.charCodeAt(0)) % 360;
  const badge = element('span', { class: 'avatar', 'aria-hidden': 'true' }, letter);
  // Set through the style object: the page's CSP forbids inline style attributes.
  badge.style.setProperty('--hue', String(hash));
  return badge;
}

// Accounts

function activeAccount() {
  return state.accounts.find((account) => account.id === state.activeId) ?? null;
}

function setActive(id) {
  state.activeId = id;
  if (id === null) localStorage.removeItem(ACTIVE_KEY);
  else localStorage.setItem(ACTIVE_KEY, String(id));
  render();
}

function renderSwitcher() {
  const active = activeAccount();
  dom.current.textContent = active?.label ?? 'No accounts';
  dom.menu.querySelectorAll('.account-item').forEach((item) => item.remove());
  const items = state.accounts.map((account) => {
    const isActive = account.id === state.activeId;
    const link = element('a', { href: '#', 'data-account-id': String(account.id) },
      icon(isActive ? 'check' : 'user'),
      element('span', {}, account.label),
      account.unread > 0
        ? element('span', { class: 'account-unread', title: `${account.unread} unread in the inbox` },
          String(account.unread))
        : null,
      statusDot(account.status));
    return element('li', { class: isActive ? 'account-item active' : 'account-item' }, link);
  });
  dom.accountsEnd.before(...items);
  dom.accountsEnd.hidden = items.length === 0;
  dom.editItem.hidden = active === null;
  dom.rulesItem.hidden = active === null;
  dom.notifyItem.hidden = active === null;
}

function renderEmptyState() {
  return element('section', { class: 'empty-state' },
    element('span', { class: 'badge' }, icon('mail')),
    element('h1', {}, 'Add your first mail account'),
    element('p', { class: 'muted' },
      'rsmail stores your accounts on the server and checks them in the background, '
      + 'so mail is waiting for you when you open the page.'),
    element('button', { type: 'button', 'data-action': 'add-account' }, 'Add account'));
}

function render() {
  renderSwitcher();
  const active = activeAccount();
  if (!active) {
    closeMailView();
    dom.content.replaceChildren(renderEmptyState());
  } else if (view?.accountId !== active.id) {
    openMailView(active);
  } else {
    view.title.textContent = active.label;
    renderStatus();
    renderQuota();
  }
}

function showLoadError(message) {
  closeMailView();
  dom.content.replaceChildren(element('p', { class: 'form-error page-error' },
    `Could not load your accounts: ${message}`));
}

async function loadAccounts() {
  try {
    state.accounts = await api('GET', '/api/accounts');
  } catch (error) {
    showLoadError(error.message);
    return;
  }
  adoptDesktopChoices();
  if (!activeAccount()) setActive(state.accounts[0]?.id ?? null);
  else render();
}

// Refetches the accounts for their unread counts, after mail changed in any of them.
let accountsRefreshTimer = null;

function scheduleAccountsRefresh() {
  clearTimeout(accountsRefreshTimer);
  accountsRefreshTimer = setTimeout(async () => {
    let accounts;
    try {
      accounts = await api('GET', '/api/accounts');
    } catch {
      return;
    }
    // Statuses come from live events too; keep whichever is newer than this answer.
    for (const account of accounts) {
      const current = state.accounts.find((candidate) => candidate.id === account.id);
      if (current) Object.assign(current, { unread: account.unread });
    }
    renderSwitcher();
  }, ACCOUNTS_REFRESH_DELAY_MS);
}

function upsertAccount(saved) {
  const index = state.accounts.findIndex((account) => account.id === saved.id);
  if (index === -1) state.accounts.push(saved);
  else state.accounts[index] = saved;
}

// Mail view: folders, message list and reader side by side. On narrow screens one pane is
// shown at a time, chosen by the view's data-view attribute.

function buildMailView(account) {
  const title = element('h2', {}, account.label);
  const refresh = element('button', {
    type: 'button', class: 'icon-button', 'data-action': 'refresh',
    title: 'Check for new mail', 'aria-label': 'Check for new mail',
  }, icon('refresh'));
  // Sync state lives on the refresh button, so nothing on screen moves when it changes. This
  // hidden live region only lets screen readers hear about problems.
  const status = element('p', { class: 'visually-hidden', role: 'status' });
  const folderList = element('ul', { class: 'folder-list' });
  // Below the list rather than its last line, as the list is drawn again with each change:
  // the button keeps the focus. renderFolders shows it once there are folders above it.
  const newFolder = element('button', {
    type: 'button', class: 'icon-button new-folder', 'data-action': 'new-folder', hidden: '',
  }, icon('plus'), element('span', {}, 'New folder'));
  // How full the mailbox is; filled by renderQuota, hidden until the server reports a quota.
  const quotaWords = element('span', {});
  const quotaShare = element('span', { class: 'quota-share' });
  const quotaFill = element('div', { class: 'quota-fill' });
  const quotaBar = element('div', {
    class: 'quota-bar', role: 'meter', 'aria-label': 'Mail storage',
    'aria-valuemin': '0', 'aria-valuemax': '100',
  }, quotaFill);
  const quota = element('div', { class: 'quota', hidden: '' },
    element('div', { class: 'quota-words' }, quotaWords, quotaShare), quotaBar);
  const foldersPane = element('div', { class: 'pane folders-pane', role: 'navigation', 'aria-label': 'Folders' },
    element('div', { class: 'pane-head' }, title, refresh), status, folderList, newFolder, quota);

  const listTitle = element('h2', {});
  // Only in Trash and Junk, disabled while empty. Right after the title, so the buttons
  // after it stay where they are from folder to folder. The trash can alone would read as
  // deleting one message; its word says it is the whole folder.
  const emptyFolder = element('button', {
    type: 'button', class: 'icon-button empty-folder', 'data-action': 'empty-folder', hidden: '',
  }, icon('trash'), element('span', {}, 'Empty'));
  const newMail = element('button', { type: 'button', class: 'new-mail', 'data-action': 'show-new', hidden: '' },
    'New mail');
  // Always there, and disabled while the folder has no unread mail, so the header never
  // shifts.
  const markRead = element('button', {
    type: 'button', class: 'icon-button', 'data-action': 'mark-folder-read',
    title: 'Mark all as read', 'aria-label': 'Mark all as read', disabled: '',
  }, icon('check-check'));
  // A toggle: aria-pressed says whether previews show, so its label stays the same. Off by
  // default (the compact list), so it only lights up when previews are on.
  const previews = element('button', {
    type: 'button', class: 'icon-button', 'data-action': 'toggle-previews',
    title: 'Show previews', 'aria-label': 'Show previews', 'aria-pressed': 'false',
  }, icon('unfold'));
  const compose = element('button', {
    type: 'button', class: 'icon-button', 'data-action': 'compose',
    title: 'New message (c)', 'aria-label': 'New message',
  }, icon('pen'));
  // Always there, on its own line of the list's header, so starting a search moves
  // nothing. Every keystroke searches; there is no button to press.
  const searchInput = element('input', {
    type: 'search', name: 'q', placeholder: `Search ${account.label}`,
    'aria-label': 'Search mail (/)', autocomplete: 'off', spellcheck: 'false',
    enterkeyhint: 'search',
  });
  const searchScope = element('button', {
    type: 'button', class: 'search-scope', 'data-action': 'search-scope', 'aria-pressed': 'false',
  }, icon('folder'), element('span', {}, 'All folders'));
  const searchForm = element('form', { class: 'list-search', role: 'search' }, searchInput, searchScope);
  searchInput.addEventListener('input', runSearch);
  searchInput.addEventListener('keydown', handleSearchKey);
  searchForm.addEventListener('submit', (event) => {
    event.preventDefault();
    // On a phone, Search closes the keyboard so the results can be seen.
    searchInput.blur();
  });
  const list = element('div', { class: 'message-list' });
  list.addEventListener('pointerdown', startSwipe);
  list.addEventListener('pointermove', moveSwipe);
  list.addEventListener('pointerup', endSwipe);
  list.addEventListener('pointercancel', endSwipe);
  list.addEventListener('click', ignoreSwipeClick, true);
  const sentinel = element('div', { class: 'list-sentinel' });
  const listPane = element('section', { class: 'pane list-pane', 'aria-label': 'Messages' },
    element('div', { class: 'pane-head list-head' },
      element('button', {
        type: 'button', class: 'icon-button narrow-only', 'data-action': 'show-folders',
        'aria-label': 'Folders',
      }, icon('menu')),
      listTitle, emptyFolder, newMail, markRead, previews, compose, searchForm),
    list, sentinel);

  const reader = element('section', { class: 'pane reader-pane', 'aria-label': 'Message' });
  const splitters = {
    folders: buildSplitter('folders', 'Resize the folder list'),
    list: buildSplitter('list', 'Resize the message list'),
  };
  const root = element('div', { class: 'mail', 'data-view': 'list', 'data-layout': state.settings.layout },
    foldersPane, listPane, reader, splitters.folders, splitters.list);

  // Loads the next page when the end of the list scrolls into view (or nearly).
  const observer = new IntersectionObserver((entries) => {
    if (entries.some((entry) => entry.isIntersecting)) loadMoreMessages();
  }, { root: listPane, rootMargin: '600px' });
  observer.observe(sentinel);

  // Keeps the splitters on the pane borders, and the saved sizes within the window.
  const resizeObserver = new ResizeObserver((entries) => {
    if (entries.some((entry) => entry.target === root)) applyPaneSizes();
    else placeSplitters();
  });
  for (const pane of [root, foldersPane, listPane]) resizeObserver.observe(pane);

  return {
    accountId: account.id, root, title, refresh, status, folderList, newFolder, foldersPane,
    quota, quotaWords, quotaShare, quotaBar, quotaFill,
    listPane, listTitle, emptyFolder, newMail, markRead, previews, list, sentinel, reader, observer, splitters,
    resizeObserver, searchInput, searchScope,
  };
}

function closeMailView() {
  const current = leaveComposer();
  if (current) finishDraft(current);
  view?.observer.disconnect();
  view?.resizeObserver.disconnect();
  view = null;
  document.title = 'rsmail';
  renderStatusBar();
}

function openMailView(account) {
  closeMailView();
  Object.assign(state, {
    folders: [], folderId: null, messages: [], next: null, messageId: null, message: null,
    search: null,
  });
  listGeneration += 1;
  view = buildMailView(account);
  applyDensity();
  dom.content.replaceChildren(view.root);
  applyPaneSizes();
  renderStatus();
  renderQuota();
  renderFolders();
  renderMessages();
  renderReader();
  loadFolders();
}

function setPane(name) {
  if (view) view.root.dataset.view = name;
  scheduleHistory();
}

// Back on a phone. Where one pane shows at a time, the browser's Back (a button or a swipe
// from the edge) closes what is on top, a dialog or menu, the composer, the message, the
// folders, and only leaves rsmail from the list. Each layer open has a history entry,
// numbered in its state; the page's address never changes.

// Must match the one-pane breakpoint in app.css.
const onePane = window.matchMedia('(max-width: 900px)');
const historySync = { timer: null, unwinding: false };

// What a dialog, a menu or the account switcher puts over the panes, if any.
function openOverlay() {
  const dialog = document.querySelector('dialog[open]');
  if (dialog) return () => dialog.close();
  if (toolMenu) return closeToolMenu;
  if (dom.switcher.open) return closeSwitcher;
  return null;
}

// How many layers Back has to close before it leaves the page.
function backDepth() {
  if (!onePane.matches || !view) return 0;
  const overlay = openOverlay() ? 1 : 0;
  if (composer) return overlay + (composer.from === 'reader' ? 2 : 1);
  return overlay + (view.root.dataset.view === 'list' ? 0 : 1);
}

// Gives the history as many entries as there are layers.
function syncHistory() {
  // The entries being dropped are on their way: handlePopState carries on from there.
  if (historySync.unwinding) return;
  const depth = backDepth();
  const current = history.state?.depth ?? 0;
  for (let next = current + 1; next <= depth; next += 1) history.pushState({ depth: next }, '');
  if (depth < current) {
    historySync.unwinding = true;
    history.go(depth - current);
  }
}

// Soon rather than now: one tap can close a layer and open another.
function scheduleHistory() {
  clearTimeout(historySync.timer);
  historySync.timer = setTimeout(syncHistory, 0);
}

function closeTopLayer() {
  const closeOverlay = openOverlay();
  if (closeOverlay) closeOverlay();
  else if (composer) closeComposer();
  else setPane('list');
}

function handlePopState() {
  if (historySync.unwinding) {
    historySync.unwinding = false;
  } else {
    const target = history.state?.depth ?? 0;
    for (let depth = backDepth(); depth > target; depth -= 1) closeTopLayer();
  }
  scheduleHistory();
}

// The on-screen keyboard covers the page's foot instead of shrinking the page: the page is
// made as tall as what is left, so the composer's last lines stay in sight.
function fitKeyboard() {
  const visible = window.visualViewport;
  // Zoomed in, the visible part is small for another reason.
  const open = onePane.matches && visible.scale < 1.05 && window.innerHeight - visible.height > 120;
  document.body.classList.toggle('keyboard-open', open && Boolean(composer));
  document.body.style.height = open ? `${visible.height}px` : '';
  if (open && !document.querySelector('dialog[open]')) window.scrollTo(0, 0);
}

// List density. Compact rows (the default) leave out the preview line and some padding, so
// more of them fit; the header's toggle adds the previews. A setting saved on the server,
// so it follows the user to every browser.

function applyDensity() {
  if (!view) return;
  const compact = state.settings.list_density === 'compact';
  // Search results always show the words around the match, so the toggle rests.
  view.list.classList.toggle('compact', compact && !state.search);
  view.previews.setAttribute('aria-pressed', String(!compact));
  view.previews.disabled = Boolean(state.search);
}

// Switches the list's density. Every row changes height, which would scroll the list away
// from what was on screen, so the first row in sight is put back where it was.
function setDensity(density) {
  if (!view) return;
  const pane = view.listPane;
  const below = pane.getBoundingClientRect().top + pane.querySelector('.pane-head').offsetHeight;
  const anchor = [...view.list.children].find((row) => row.getBoundingClientRect().bottom > below);
  const before = anchor?.getBoundingClientRect().top;
  state.settings.list_density = density;
  applyDensity();
  if (anchor && pane.scrollTop > 0) pane.scrollTop += anchor.getBoundingClientRect().top - before;
}

// The list header's toggle: switches at once, then saves. A refusal switches back.
async function togglePreviews() {
  const before = state.settings.list_density;
  const wanted = before === 'compact' ? 'comfortable' : 'compact';
  setDensity(wanted);
  try {
    await api('PUT', '/api/settings/list-density', { list_density: wanted });
  } catch (error) {
    // Unless a later click already changed it again.
    if (state.settings.list_density === wanted) setDensity(before);
    showToast(`Could not save the list's density: ${error.message}`, { failed: true });
  }
}

// Resizable panes. A splitter sits on each pane border; dragging it sets a CSS variable on the
// mail view, which the grid in app.css reads. With the reader below the list, the list's
// splitter sets its height instead of its width. Sizes are saved per browser (a phone and a
// desktop want different ones), and a pane with no saved size keeps the stylesheet's default.

const PANE_SIZES_KEY = 'rsmail-pane-sizes';
// Each pane's CSS variable, and the room kept for it and for the panes after it.
const PANE_SIZES = {
  folders: { variable: '--folders-width', min: 160, max: 480 },
  list: { variable: '--list-width', min: 260, rest: 320 },
  listHeight: { variable: '--list-height', min: 120, rest: 160 },
};
const PANE_STEP_PX = 16;
const PANE_BIG_STEP_PX = 64;

// The saved sizes in pixels, by pane name. Anything unexpected in storage is dropped.
const paneSizes = (() => {
  try {
    const saved = JSON.parse(localStorage.getItem(PANE_SIZES_KEY) ?? '{}');
    return Object.fromEntries(Object.entries(saved)
      .filter(([name, size]) => name in PANE_SIZES && Number.isFinite(size)));
  } catch {
    return {};
  }
})();

function savePaneSizes() {
  try {
    localStorage.setItem(PANE_SIZES_KEY, JSON.stringify(paneSizes));
  } catch {
    // Storage can be full or disabled: the size still applies until the page reloads.
  }
}

function buildSplitter(pane, label) {
  const splitter = element('div', {
    class: 'splitter', role: 'separator', tabindex: '0', 'aria-label': label,
    title: 'Drag to resize, double-click to reset',
  });
  splitter.addEventListener('pointerdown', startPaneResize);
  splitter.addEventListener('keydown', handleSplitterKey);
  splitter.addEventListener('dblclick', () => resetPaneSize(splitter));
  splitter.dataset.pane = pane;
  return splitter;
}

// The pane a splitter resizes: the list's splitter sets its height when the reader is below.
function splitterPane(splitter) {
  if (splitter.dataset.pane === 'folders') return 'folders';
  return view.root.dataset.layout === 'below' ? 'listHeight' : 'list';
}

// The smallest and largest size a pane can have in the window as it is now. The largest
// leaves room for the panes to its right (or below), and never drops under the smallest.
function paneLimits(name) {
  const { root, foldersPane } = view;
  const { min, max, rest } = PANE_SIZES[name];
  let room;
  if (name === 'folders') {
    // Beside the reader there is also the message list to leave room for.
    const after = PANE_SIZES.list.rest + (root.dataset.layout === 'right' ? PANE_SIZES.list.min : 0);
    room = Math.min(max, root.clientWidth - after);
  } else if (name === 'list') {
    room = root.clientWidth - foldersPane.offsetWidth - rest;
  } else {
    room = root.clientHeight - rest;
  }
  return { min, max: Math.max(min, room) };
}

function clampPaneSize(name, size) {
  const { min, max } = paneLimits(name);
  return Math.round(Math.min(max, Math.max(min, size)));
}

// Sets the saved sizes on the mail view, shrunk to fit the window. Folders go first: the
// list's room depends on their width.
function applyPaneSizes() {
  if (!view) return;
  for (const name of Object.keys(PANE_SIZES)) {
    const { variable } = PANE_SIZES[name];
    if (paneSizes[name] === undefined) view.root.style.removeProperty(variable);
    else view.root.style.setProperty(variable, `${clampPaneSize(name, paneSizes[name])}px`);
  }
  placeSplitters();
}

// Moves the splitters onto the borders they resize. They are laid over the grid rather than
// in it, so the panes keep their grid places in every layout.
function placeSplitters() {
  if (!view) return;
  const { root, foldersPane, listPane, splitters } = view;
  const layout = root.dataset.layout;
  splitters.folders.style.left = `${foldersPane.offsetLeft + foldersPane.offsetWidth}px`;
  const list = splitters.list;
  list.hidden = layout === 'off';
  list.classList.toggle('splitter-row', layout === 'below');
  if (layout === 'below') {
    list.style.left = `${listPane.offsetLeft}px`;
    list.style.top = `${listPane.offsetTop + listPane.offsetHeight}px`;
  } else {
    list.style.left = `${listPane.offsetLeft + listPane.offsetWidth}px`;
    list.style.top = '';
  }
  for (const splitter of Object.values(splitters)) {
    const name = splitterPane(splitter);
    const { min, max } = paneLimits(name);
    const pane = name === 'folders' ? foldersPane : listPane;
    splitter.setAttribute('aria-orientation', name === 'listHeight' ? 'horizontal' : 'vertical');
    splitter.setAttribute('aria-valuemin', String(min));
    splitter.setAttribute('aria-valuemax', String(max));
    splitter.setAttribute('aria-valuenow',
      String(name === 'listHeight' ? pane.offsetHeight : pane.offsetWidth));
  }
}

function setPaneSize(name, size) {
  paneSizes[name] = clampPaneSize(name, size);
  applyPaneSizes();
}

// Dragging a splitter. Pointer capture keeps the events coming while the pointer is over
// the message frame or outside the window.
function startPaneResize(event) {
  if (event.button !== 0 || !view) return;
  event.preventDefault();
  const splitter = event.currentTarget;
  const name = splitterPane(splitter);
  const rows = name === 'listHeight';
  const pane = name === 'folders' ? view.foldersPane : view.listPane;
  const box = pane.getBoundingClientRect();
  // Where on the splitter the pointer took hold, so the border does not jump under it.
  const grab = rows ? event.clientY - box.bottom : event.clientX - box.right;
  splitter.setPointerCapture(event.pointerId);
  splitter.classList.add('dragging');
  document.body.dataset.resizing = rows ? 'rows' : 'columns';

  const move = (moveEvent) => {
    const start = pane.getBoundingClientRect();
    setPaneSize(name, rows
      ? moveEvent.clientY - grab - start.top
      : moveEvent.clientX - grab - start.left);
  };
  const stop = () => {
    splitter.removeEventListener('pointermove', move);
    splitter.removeEventListener('lostpointercapture', stop);
    splitter.classList.remove('dragging');
    delete document.body.dataset.resizing;
    savePaneSizes();
  };
  splitter.addEventListener('pointermove', move);
  // Fires on release and on cancel, once the capture ends.
  splitter.addEventListener('lostpointercapture', stop);
}

// Arrow keys move a focused splitter; Shift moves it further.
function handleSplitterKey(event) {
  if (!view) return;
  const splitter = event.currentTarget;
  const name = splitterPane(splitter);
  const keys = name === 'listHeight'
    ? { ArrowUp: -1, ArrowDown: 1 }
    : { ArrowLeft: -1, ArrowRight: 1 };
  const direction = keys[event.key];
  if (!direction) return;
  event.preventDefault();
  const pane = name === 'folders' ? view.foldersPane : view.listPane;
  const current = name === 'listHeight' ? pane.offsetHeight : pane.offsetWidth;
  setPaneSize(name, current + direction * (event.shiftKey ? PANE_BIG_STEP_PX : PANE_STEP_PX));
  savePaneSizes();
}

function resetPaneSize(splitter) {
  delete paneSizes[splitterPane(splitter)];
  savePaneSizes();
  applyPaneSizes();
}

// Shows the sync state on the refresh button: it spins while checking, turns red after a
// failure, and its tooltip gives the details.
function renderStatus() {
  if (!view) return;
  const account = activeAccount();
  const sync = state.sync.get(account.id);
  const syncing = sync?.state === 'syncing';
  let problem = '';
  if (account.status.state === 'failed') problem = `Cannot connect: ${account.status.message}`;
  else if (sync?.state === 'failed') problem = `Sync failed: ${sync.error}`;

  let label = 'Check for new mail';
  if (syncing) label = 'Checking for new mail';
  else if (problem) label = `${problem}. Click to try again.`;
  else if (sync?.state === 'done') {
    label = `Check for new mail (last checked ${formatTime(sync.at)})`;
  }
  view.refresh.title = label;
  view.refresh.setAttribute('aria-label', label);
  view.refresh.dataset.state = problem ? 'failed' : '';
  view.refresh.classList.toggle('spinning', syncing);
  view.status.textContent = problem;
  renderStatusBar();
}

// The status bar: the active account's mail checks, as they start and end, whether the
// refresh button asked for them or they came on their own. A check that ends at once
// still shows "Checking" for a moment, so a click on refresh is seen to do something.
const CHECKING_SHOWN_MS = 800;
let checkingSince = 0;
let statusBarTimer = null;

function statusBarState() {
  const account = view ? activeAccount() : null;
  if (!account) return { text: '', state: '' };
  const sync = state.sync.get(account.id);
  if (account.status.state === 'failed') {
    return { text: `Cannot connect to ${account.label}: ${account.status.message}`, state: 'failed' };
  }
  if (sync?.state === 'syncing') return { text: `Checking ${account.label} for new mail...`, state: 'busy' };
  if (sync?.state === 'failed') return { text: `Checking ${account.label} failed: ${sync.error}`, state: 'failed' };
  if (sync?.state === 'done') return { text: `${account.label} checked at ${formatTime(sync.at)}`, state: '' };
  if (account.status.state === 'checking') return { text: `Connecting to ${account.label}...`, state: 'busy' };
  if (account.status.state === 'connected') return { text: `Connected to ${account.label}`, state: '' };
  return { text: '', state: '' };
}

function renderStatusBar() {
  clearTimeout(statusBarTimer);
  const next = statusBarState();
  if (next.state === 'busy') {
    if (!checkingSince) checkingSince = Date.now();
  } else if (checkingSince) {
    const left = CHECKING_SHOWN_MS - (Date.now() - checkingSince);
    if (left > 0) {
      statusBarTimer = setTimeout(renderStatusBar, left);
      return;
    }
    checkingSince = 0;
  }
  dom.statusBar.dataset.state = next.state;
  dom.statusBarText.title = next.text;
  dom.statusBarText.replaceChildren(
    next.state === 'busy' ? icon('refresh') : '',
    element('span', {}, next.text),
  );
}

// Work the server does for search in the background: catching up on the index, as after
// a start that rebuilds it, and reading the text of attachments. A small spinner turns in
// the status bar's corner while it lasts, and its tooltip says what it is.
// Each frame is a braille cell, two columns by three rows of dots, the dots going round.
const SPINNER_FRAMES = [0x0b, 0x19, 0x39, 0x38, 0x3c, 0x34, 0x26, 0x27, 0x07, 0x0f]
  .map((dots) => String.fromCharCode(0x2800 + dots));
const SPINNER_FRAME_MS = 80;
const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
const searchWork = {
  // The user's messages waiting for the index.
  indexing: 0,
  // Account id -> attachments left to read.
  reading: new Map(),
};
let spinnerTimer = null;
let spinnerFrame = 0;

function searchWorkText() {
  const parts = [];
  const { indexing } = searchWork;
  if (indexing > 0) {
    parts.push(`Indexing ${indexing.toLocaleString()} ${indexing === 1 ? 'message' : 'messages'} for search`);
  }
  let left = 0;
  for (const count of searchWork.reading.values()) left += count;
  if (left > 0) {
    parts.push(`Reading ${left.toLocaleString()} ${left === 1 ? 'attachment' : 'attachments'} for search`);
  }
  return parts.join('. ');
}

function renderSpinner() {
  const spinner = dom.statusBarWork;
  const text = searchWorkText();
  spinner.title = text;
  if (text) {
    spinner.removeAttribute('aria-hidden');
    spinner.setAttribute('role', 'img');
    spinner.setAttribute('aria-label', text);
  } else {
    spinner.setAttribute('aria-hidden', 'true');
    spinner.removeAttribute('role');
    spinner.removeAttribute('aria-label');
  }
  // With reduced motion it stands still on its first frame.
  const turning = Boolean(text) && !reducedMotion.matches;
  if (!turning) {
    clearInterval(spinnerTimer);
    spinnerTimer = null;
    spinnerFrame = 0;
  } else if (!spinnerTimer) {
    spinnerTimer = setInterval(() => {
      spinnerFrame = (spinnerFrame + 1) % SPINNER_FRAMES.length;
      spinner.textContent = SPINNER_FRAMES[spinnerFrame];
    }, SPINNER_FRAME_MS);
  }
  spinner.textContent = text ? SPINNER_FRAMES[spinnerFrame] : '';
}

// Without a connection nothing would say when the work ends: the server tells again,
// every few seconds, once the connection is back.
function forgetSearchWork() {
  searchWork.indexing = 0;
  searchWork.reading.clear();
  renderSpinner();
}

// The active account's quota, under its folders. The bar is grey until QUOTA_HIGH percent,
// then orange; from QUOTA_FULL it is red and the words say so.
const QUOTA_HIGH = 80;
const QUOTA_FULL = 95;

function renderQuota() {
  if (!view) return;
  const quota = activeAccount()?.quota;
  view.quota.hidden = !quota;
  if (!quota) return;
  const fraction = quota.used / quota.limit;
  const share = Math.round(fraction * 100);
  const words = `${formatStorage(quota.used)} of ${formatStorage(quota.limit)}`;
  let level = '';
  let shareText = `${share}%`;
  if (share >= 100) {
    level = 'full';
    shareText = 'Full';
  } else if (share >= QUOTA_FULL) {
    level = 'full';
    shareText = 'Almost full';
  } else if (share >= QUOTA_HIGH) {
    level = 'high';
  }
  view.quota.dataset.level = level;
  view.quota.title = `Mail storage on the server: ${words} (${share}%)`;
  view.quotaWords.textContent = words;
  view.quotaShare.textContent = shareText;
  // The exact share, so a little use still shows as a sliver.
  view.quotaFill.style.width = `${Math.min(fraction * 100, 100)}%`;
  view.quotaBar.setAttribute('aria-valuenow', String(Math.min(share, 100)));
  view.quotaBar.setAttribute('aria-valuetext', `${words}, ${shareText}`);
}

// A folder's line in the folders pane. An ordinary folder, unlike the special ones, has a
// button for its menu, which takes the unread count's place while the pointer is there. So
// the count has its room there also without a number, and the name never moves.
function folderItem(folder) {
  const ordinary = folder.role === null;
  const link = element('a', {
    href: '#', class: 'folder-link', 'data-folder-id': String(folder.id), 'data-color': folder.color,
    'aria-current': String(folder.id === state.folderId),
  },
  folder.role === 'trash' ? trashIcon() : icon(ROLE_ICONS[folder.role] ?? 'folder'),
  element('span', { class: 'folder-name' }, folder.name),
  ordinary || folder.unread > 0
    ? element('span', { class: 'folder-count' }, folder.unread > 0 ? String(folder.unread) : '') : null);
  link.style.setProperty('--depth', String(folder.depth));
  if (!ordinary) return element('li', {}, link);
  const label = `Actions for ${folder.name}`;
  return element('li', { class: 'folder-item' }, link, element('button', {
    type: 'button', class: 'icon-button folder-tool', 'data-action': 'folder-menu',
    'data-menu-folder': String(folder.id), title: label, 'aria-label': label,
    'aria-haspopup': 'menu', 'aria-expanded': 'false',
  }, icon('dots')));
}

function renderFolders() {
  if (!view) return;
  const items = state.folders.map(folderItem);
  if (items.length === 0) {
    items.push(element('li', { class: 'muted folder-placeholder' }, 'Loading folders...'));
  }
  view.folderList.replaceChildren(...items);
  view.newFolder.hidden = state.folders.length === 0;
  renderFolderTags();
  keepFolderMenu();
  renderFolderChoices();
  resumeLanding();
  renderListTitle();
  const inbox = state.folders.find((folder) => folder.role === 'inbox');
  document.title = inbox?.unread ? `(${inbox.unread}) rsmail` : 'rsmail';
}

// The colors of the folders named on search results, which are not drawn again with the pane.
function renderFolderTags() {
  for (const tag of view.list.querySelectorAll('.row-folder')) {
    const folder = state.folders.find((candidate) => candidate.id === Number(tag.dataset.inFolder));
    if (folder) tag.dataset.color = folder.color;
  }
}

// Gives `select` other options, and keeps its choice if that is still there. The same ones
// leave it alone: the user may have it open. Tells whether they changed.
function setOptions(select, options) {
  const spell = (list) => [...list].map((option) => `${option.value} ${option.textContent}`).join('\n');
  if (spell(options) === spell(select.options)) return false;
  const { value } = select;
  select.replaceChildren(...options);
  select.value = options.some((option) => option.value === value) ? value : '';
  return true;
}

// The lists of folders on screen: the open message's "Move to..." and the rule form's.
function renderFolderChoices() {
  const move = view.reader.querySelector('.move-select');
  // It is as wide as its longest name.
  if (move && fillMoveSelect(move)) fitToolbar(move.closest('.reader-toolbar'));
  if (dom.ruleDialog.open) {
    fillRuleTargets(Number(dom.ruleForm.elements.folder_id.dataset.chosen));
    renderRuleTarget();
  }
}

// The list header's title (the folder, or how many messages a search found) and what
// depends on it.
function renderListTitle() {
  if (!view) return;
  const current = state.folders.find((folder) => folder.id === state.folderId);
  const total = state.search?.total;
  // Results that only match words one typo away say so.
  const noun = state.search?.typos ? ['close match', 'close matches'] : ['result', 'results'];
  view.listTitle.textContent = state.search
    ? (total === 0 ? 'No results' : `${total} ${noun[total === 1 ? 0 : 1]}`)
    : current?.name ?? '';
  view.markRead.disabled = Boolean(state.search) || !(current?.unread > 0);
  const emptiable = !state.search && ['trash', 'junk'].includes(current?.role);
  view.emptyFolder.hidden = !emptiable;
  view.emptyFolder.disabled = !(current?.total > 0);
  if (emptiable) {
    view.emptyFolder.title = `Delete every message in ${current.name} for good`;
    view.emptyFolder.setAttribute('aria-label', `Empty ${current.name}`);
  }
  const scoped = state.searchScope === 'folder' && current;
  view.searchScope.setAttribute('aria-pressed', String(Boolean(scoped)));
  view.searchScope.lastChild.textContent = scoped ? current.name : 'All folders';
  view.searchScope.title = scoped
    ? `Searching ${current.name} only. Click to search all folders.`
    : 'Searching all folders but Trash and Junk. Click to search only the open folder.';
}

// Text split into parts that alternate between plain and matched (from a search), with
// the matched parts marked.
function marked(parts) {
  return parts.map((part, index) => (index % 2 ? element('mark', {}, part) : part));
}

// A mouse shortcut on a list row; the keyboard has its keys and the reader its buttons. A
// span, since a button may not sit inside a link, and hidden from screen readers so the
// link reads as the message alone.
function rowAction(name, idAttribute, message, iconName, title) {
  return element('span', {
    class: `row-action row-${name}`,
    [idAttribute]: String(message.id),
    title,
    'aria-hidden': 'true',
  }, icon(iconName));
}

// A row of the list. A search result also has its matched words marked (`marks`) and the
// folder it is in, named on the row when the search covers several.
function messageRow(message) {
  const classes = ['message-row'];
  if (!message.seen) classes.push('unread');
  if (message.id === state.messageId) classes.push('selected');
  const marks = message.marks;
  const folderId = message.folder_id ?? state.folderId;
  const folder = state.search && state.searchScope === 'all'
    ? state.folders.find((candidate) => candidate.id === folderId)
    : null;
  return element('a', { href: '#', class: classes.join(' '), 'data-message-id': String(message.id) },
    element('span', { class: 'row-top' },
      element('span', { class: 'row-sender' },
        ...(marks && (message.from_name || message.from_addr) ? marked(marks.sender) : [senderName(message)])),
      folder ? element('span', {
        class: 'row-folder', 'data-in-folder': String(folder.id), 'data-color': folder.color,
      }, folder.name) : null,
      message.has_attachments ? icon('paperclip') : null,
      message.flagged ? element('span', { class: 'row-flag', title: 'Flagged' }, icon('star')) : null,
      element('time', { class: 'row-date', datetime: new Date(message.date * 1000).toISOString() },
        formatListDate(message.date))),
    element('span', { class: 'row-subject' },
      ...(marks && message.subject ? marked(marks.subject) : [message.subject || '(no subject)'])),
    element('span', { class: 'row-bottom' },
      element('span', { class: 'row-snippet' }, ...(marks ? marked(marks.snippet) : [message.snippet])),
      element('span', { class: 'row-actions' },
        rowAction('seen', 'data-seen-id', message, message.seen ? 'mail-open' : 'mail',
          message.seen ? 'Mark unread' : 'Mark read'),
        rowAction('delete', 'data-delete-id', message, 'trash',
          deletesForGood(folderId) ? 'Delete forever' : 'Delete'))));
}

function listPlaceholder() {
  const sync = state.sync.get(state.activeId);
  if (state.folderId === null) {
    return sync?.state === 'syncing' || state.folders.length === 0
      ? 'Your mail is being downloaded. It shows up here as it arrives.'
      : 'Choose a folder.';
  }
  return 'No messages in this folder.';
}

function renderMessages() {
  if (!view) return;
  view.newMail.hidden = true;
  if (state.search) {
    renderSearchResults();
    return;
  }
  if (state.messages.length === 0) {
    view.list.replaceChildren(element('p', { class: 'muted list-placeholder' }, listPlaceholder()));
    return;
  }
  view.list.replaceChildren(...state.messages.map(messageRow));
}

// Search results: the best matches first when there are many, then every match, newest
// first.
function renderSearchResults() {
  const { top, messages } = state.search;
  if (top.length + messages.length === 0) {
    const hint = state.searchScope === 'all' ? ' Trash and Junk are searched only on their own.' : '';
    view.list.replaceChildren(element('p', { class: 'muted list-placeholder' }, `No messages match.${hint}`));
    return;
  }
  const rows = top.length
    ? [element('h3', { class: 'list-section' }, 'Top hits'), ...top.map(messageRow),
      element('h3', { class: 'list-section' }, 'Newest')]
    : [];
  view.list.replaceChildren(...rows, ...messages.map(messageRow));
}

// The messages the list shows: the search's, or the folder's.
function listedMessages() {
  return state.search ? [...state.search.top, ...state.search.messages] : state.messages;
}

// The folder a message is acted on in (moved from, deleted from): a search result's own
// folder, or the open folder. The open message may be in neither: a notification can open
// one that a rule filed elsewhere.
function folderOf(id) {
  const listed = listedMessages().find((message) => message.id === id);
  const holders = state.message?.id === id ? state.message.folders : [];
  if (listed || holders.length === 0 || holders.includes(state.folderId)) return listed?.folder_id ?? state.folderId;
  return holders[0];
}

function markSelected() {
  view?.list.querySelectorAll('.message-row').forEach((row) => {
    row.classList.toggle('selected', Number(row.dataset.messageId) === state.messageId);
  });
}

// The address of a message's HTML body, laid out to fit the screen on a phone.
function bodyUrl(message) {
  const query = [state.showImages ? 'images=1' : '', onePage.matches ? 'fit=1' : ''].filter(Boolean).join('&');
  return `/api/messages/${message.id}/body${query && `?${query}`}`;
}

// On a phone, either way up, the message and its header scroll as one page under the
// toolbar, so the header does not keep half of the screen. Must match app.css.
const onePage = window.matchMedia('(max-width: 576px), (max-width: 900px) and (max-height: 500px)');
// A page whose height follows its frame's could grow for ever; growing stops here.
const MAX_FRAME_FITS = 100;

// Keeps the message's frame as tall as its page: once loaded, then as quotes open and
// images arrive.
function fitFrame(frame) {
  let fits = 0;
  let observer = null;
  const fit = () => {
    const page = frame.contentDocument?.documentElement;
    if (!page || !frame.isConnected || fits >= MAX_FRAME_FITS) return;
    const height = `${Math.ceil(Math.max(page.getBoundingClientRect().height, page.ownerDocument.body?.scrollHeight ?? 0))}px`;
    if (frame.style.height === height) return;
    fits += 1;
    frame.style.height = height;
  };
  frame.addEventListener('load', () => {
    observer?.disconnect();
    fits = 0;
    fit();
    const page = frame.contentDocument?.documentElement;
    if (!page) return;
    observer = new ResizeObserver(fit);
    observer.observe(page);
  });
}

// A turned phone may cross the size where mail is one page with its header.
function refitBody() {
  if (state.message && !composer) renderReader();
}

function renderReader() {
  // While writing, the composer has the reader's place; it renders the reader when it closes.
  if (!view || composer) return;
  const message = state.message;
  if (!message) {
    const text = state.messageId === null ? 'Select a message to read it.' : 'Loading...';
    view.reader.replaceChildren(element('div', { class: 'reader-empty muted' }, icon('mail'), element('p', {}, text)));
    return;
  }
  const recipients = element('span', { class: 'muted reader-recipients' },
    message.to ? `To: ${message.to}` : '', message.cc ? ` Cc: ${message.cc}` : '');
  // On a phone each line is cut to the screen's width; a tap shows them whole.
  const sender = element('div', { class: 'reader-sender', 'data-action': 'expand-sender' },
    element('strong', {}, senderName(message)),
    message.from_name && message.from_addr ? element('span', { class: 'muted' }, ` <${message.from_addr}>`) : null,
    element('br'),
    recipients);
  const html = showsHtml(message);
  const attachments = message.attachments.length === 0 ? null : element('ul', { class: 'attachments' },
    ...message.attachments.map((attachment) => element('li', {}, attachmentButton(message, attachment))));
  const head = element('header', { class: 'reader-head' },
    element('h2', {}, message.subject || '(no subject)'),
    element('div', { class: 'reader-meta' },
      avatar(message.from_name, message.from_addr),
      sender,
      element('div', { class: 'reader-when' },
        element('time', { class: 'muted', datetime: new Date(message.date * 1000).toISOString() },
          formatFullDate(message.date)),
        element('button', {
          type: 'button', class: 'icon-button', 'data-action': 'show-headers',
          title: 'Show all headers', 'aria-label': 'Show all headers',
        }, icon('code')))),
    attachments);
  let body;
  if (html) {
    // The body is its own page with a strict CSP: no scripts, and no remote images until
    // the user asks. The sandbox keeps it away from this page as well.
    body = element('iframe', {
      class: 'mail-frame',
      title: 'Message body',
      // Its height can only be read with rsmail's origin; scripts stay blocked either way.
      sandbox: `allow-popups allow-popups-to-escape-sandbox${onePage.matches ? ' allow-same-origin' : ''}`,
      referrerpolicy: 'no-referrer',
      src: bodyUrl(message),
    });
    if (onePage.matches) fitFrame(body);
  } else {
    body = textBody(message.text_body ?? '');
  }
  closeToolMenu();
  const toolbar = readerToolbar(message);
  view.reader.replaceChildren(toolbar, head, body);
  watchToolbar(toolbar);
}

// The reader's toolbar. Every action is there on a wide reader; on a narrow one, those
// that do not fit fold into More (see fitToolbar).
function readerToolbar(message) {
  return element('div', { class: 'reader-toolbar', role: 'toolbar', 'aria-label': 'Message actions' },
    element('button', {
      type: 'button', class: 'icon-button narrow-only back-button', 'data-action': 'show-list', 'aria-label': 'Back',
    }, icon('back'), element('span', { class: 'back-label' }, 'Back')),
    toolButton('reply', 'reply', 'Reply', 'Reply (r)'),
    toolButton('reply-all', 'reply-all', 'Reply all', 'Reply to all (a)'),
    toolButton('forward', 'forward', 'Forward', 'Forward (f)'),
    element('span', { class: 'tool-separator', 'aria-hidden': 'true' }),
    ...moveActions(),
    element('span', { class: 'tool-group' },
      unsubscribeButton(message),
      imagesButton(message),
      seenButton(message),
      starButton(message),
      moreButton()));
}

// Builds the toolbar again in place, keeping the reader's body (and its frame) as it is.
function renderToolbar() {
  const old = view?.reader.querySelector('.reader-toolbar');
  if (!old || !state.message) return;
  closeToolMenu();
  const toolbar = readerToolbar(state.message);
  old.replaceWith(toolbar);
  watchToolbar(toolbar);
}

// Whether the open message's HTML has images from the web that are not shown.
function imagesHidden(message) {
  return showsHtml(message) && message.remote_images && !message.images_allowed && !state.showImages;
}

// Remote images: hidden (a crossed-out picture, tinted) or shown for this once (a
// picture). A click offers the choices. Absent when the message has none, or they always
// load (a trusted sender, or the setting).
function imagesButton(message) {
  if (!showsHtml(message) || !message.remote_images || message.images_allowed) return null;
  const hidden = imagesHidden(message);
  const label = hidden ? 'Remote images are hidden' : 'Remote images are shown';
  return element('button', {
    type: 'button', class: `icon-button tool images-tool${hidden ? ' attention' : ''}`, 'data-action': 'image-menu',
    title: label, 'aria-label': label, 'aria-haspopup': 'menu', 'aria-expanded': 'false',
  }, icon(hidden ? 'image-off' : 'image'));
}

// The image choices, for the images button's menu or More.
function imageItems(message) {
  const items = [];
  if (imagesHidden(message)) items.push({ action: 'show-images', icon: 'image', label: 'Show images this time' });
  items.push({
    action: 'trust-sender', icon: 'user', label: 'Always show images from this sender',
    title: `Always load images from ${message.from_addr}`,
  });
  return items;
}

// Messages whose unsubscribe request is running, with the sender's name for the outcome.
const unsubscribing = new Map();

// Unsubscribe, for a list's message: a label ("Unsubscribe", or "Unsubscribed" once the
// account asked the sender) next to an icon. A narrow reader drops the label first.
function unsubscribeButton(message) {
  if (!message.unsubscribe) return null;
  const busy = unsubscribing.has(message.id);
  const done = message.unsubscribed_at !== null && !busy;
  let tooltip = `Stop mail from ${senderName(message)}`;
  if (busy) tooltip = 'Unsubscribing...';
  else if (done) tooltip = `You asked ${senderName(message)} to stop on ${formatFullDate(message.unsubscribed_at)}`;
  const button = element('button', {
    type: 'button', class: `icon-button tool unsubscribe-tool${done ? ' done' : ''}`, 'data-action': 'unsubscribe',
    title: tooltip, 'aria-label': done ? 'Unsubscribed' : 'Unsubscribe', 'aria-busy': String(busy),
  }, icon(done ? 'check' : 'mail-x'), element('span', { class: 'unsubscribe-label' }, done ? 'Unsubscribed' : 'Unsubscribe'));
  button.disabled = busy;
  return button;
}

// More: the actions folded away for lack of room. Hidden while nothing is folded.
function moreButton() {
  const button = element('button', {
    type: 'button', class: 'icon-button tool more-tool', 'data-action': 'more-menu',
    title: 'More actions', 'aria-label': 'More actions', 'aria-haspopup': 'menu', 'aria-expanded': 'false',
  }, icon('dots'));
  button.hidden = true;
  return button;
}

// What folds into More when the reader is too narrow, least used first. Before anything
// folds, Unsubscribe drops its label, where a pointer can hover it for the tooltip; on a
// touch screen it folds first instead, so it always shows what it does.
const FOLD_ORDER = ['.rule-tool', '.move-select', '.star-toggle', '.seen-toggle', '.unsubscribe-tool', '.images-tool'];
const canHover = window.matchMedia('(hover: hover)');

// Fits the toolbar on its one row: drops Unsubscribe's label (see FOLD_ORDER), then folds
// actions into More one by one until the rest fit.
function fitToolbar(toolbar) {
  const more = toolbar.querySelector('.more-tool');
  const order = canHover.matches ? FOLD_ORDER
    : ['.unsubscribe-tool', ...FOLD_ORDER.filter((selector) => selector !== '.unsubscribe-tool')];
  const items = order.map((selector) => toolbar.querySelector(selector)).filter(Boolean);
  toolbar.classList.remove('compact');
  items.forEach((item) => item.classList.remove('folded'));
  more.hidden = true;
  more.classList.remove('attention');
  const overflows = () => toolbar.scrollWidth > toolbar.clientWidth;
  if (!overflows()) return;
  if (canHover.matches) {
    toolbar.classList.add('compact');
    if (!overflows()) return;
  }
  more.hidden = false;
  for (const item of items) {
    item.classList.add('folded');
    if (!overflows()) break;
  }
  // Hidden images are worth a look: More takes the tint the images button had.
  if (toolbar.querySelector('.images-tool.attention.folded')) more.classList.add('attention');
}

// Fits the reader's toolbar again whenever its width changes (the window, a splitter, the
// layout). It is observed alone: there is one reader.
const toolbarObserver = new ResizeObserver((entries) => {
  for (const entry of entries) {
    closeToolMenu();
    fitToolbar(entry.target);
  }
});

function watchToolbar(toolbar) {
  toolbarObserver.disconnect();
  toolbarObserver.observe(toolbar);
  fitToolbar(toolbar);
}

// The open toolbar menu ({ layer, menu, anchor }), if any. A menu closes on a pick, a click
// outside it, Escape, or when the toolbar is built again.
let toolMenu = null;
// Menus open as a sheet from the bottom on a phone, where a dropdown would be cramped.
const phoneScreen = window.matchMedia('(max-width: 576px)');

function closeToolMenu() {
  if (!toolMenu) return;
  const { layer, anchor } = toolMenu;
  toolMenu = null;
  layer.remove();
  anchor.setAttribute('aria-expanded', 'false');
  scheduleHistory();
}

// One entry of a toolbar menu: a separator ('-'), an element as is, or an action
// ({ action, icon, label, title, danger, refused }) as a button. `refused` says why the
// action cannot be used now.
function menuEntry(item) {
  if (item === '-') return element('div', { class: 'menu-separator', role: 'separator' });
  if (item instanceof Element) return item;
  const button = element('button', {
    type: 'button', role: 'menuitem', class: item.danger ? 'menu-item danger' : 'menu-item',
  }, icon(item.icon), element('span', {}, item.label));
  if (item.title) button.title = item.title;
  if (item.refused) {
    button.disabled = true;
    button.title = item.refused;
    // A phone has no tooltips.
    if (phoneScreen.matches) button.lastChild.append(element('small', {}, item.refused));
  } else {
    button.dataset.action = item.action;
  }
  return button;
}

// Opens a menu of `items` for the toolbar button `anchor`: under it, or on a phone as a
// sheet from the bottom. It ends where the button does, or with `side: 'left'` starts where
// it starts. A second click on the button closes it.
function toggleToolMenu(anchor, label, items, { side = 'right' } = {}) {
  if (toolMenu?.anchor === anchor) {
    closeToolMenu();
    return;
  }
  closeToolMenu();
  const menu = element('div', { class: 'tool-menu', role: 'menu', 'aria-label': label },
    ...items.map(menuEntry));
  const layer = element('div', { class: `tool-menu-layer${phoneScreen.matches ? ' sheet' : ''}` }, menu);
  document.body.append(layer);
  if (!phoneScreen.matches) {
    // Set through the style object: the page's CSP forbids inline style attributes.
    const box = anchor.getBoundingClientRect();
    const { clientWidth, clientHeight } = document.documentElement;
    // Above the button when there is no room under it.
    const fits = box.bottom + 4 + menu.offsetHeight <= clientHeight - 8;
    menu.style.top = `${fits ? box.bottom + 4 : Math.max(8, box.top - 4 - menu.offsetHeight)}px`;
    if (side === 'left') menu.style.left = `${Math.min(box.left, clientWidth - 8 - menu.offsetWidth)}px`;
    else menu.style.right = `${Math.max(8, clientWidth - box.right)}px`;
  }
  anchor.setAttribute('aria-expanded', 'true');
  toolMenu = { layer, menu, anchor };
  scheduleHistory();
  menu.querySelector('button, select')?.focus();
}

// More: the folded actions, in the toolbar's order.
function moreItems(toolbar) {
  const message = state.message;
  const folded = (selector) => toolbar.querySelector(`${selector}.folded`);
  const items = [];
  const select = folded('.move-select');
  if (select) {
    const copy = select.cloneNode(true);
    copy.value = '';
    copy.addEventListener('change', () => {
      if (!copy.value) return;
      closeToolMenu();
      relocate(Number(copy.value));
    });
    items.push(element('label', { class: 'menu-select' }, icon('folder'), copy));
  }
  if (folded('.rule-tool')) items.push({ action: 'make-rule', icon: 'rule', label: 'Make a rule from this message' });
  if (folded('.seen-toggle')) {
    items.push({
      action: 'toggle-seen', icon: message.seen ? 'mail-open' : 'mail', label: message.seen ? 'Mark unread' : 'Mark read',
    });
  }
  if (folded('.star-toggle')) {
    items.push({ action: 'toggle-star', icon: 'star', label: message.flagged ? 'Remove star' : 'Star' });
  }
  const tail = [];
  if (folded('.images-tool')) tail.push(...imageItems(message));
  if (folded('.unsubscribe-tool') && !unsubscribing.has(message.id)) {
    tail.push({
      action: 'unsubscribe', icon: 'mail-x',
      label: message.unsubscribed_at === null ? `Unsubscribe from ${senderName(message)}` : 'Unsubscribed: ask again',
    });
  }
  if (items.length && tail.length) items.push('-');
  return [...items, ...tail];
}

// Unsubscribing: a dialog says what will happen, then rsmail asks the sender (a one-click
// request or a mail, in the background), or the browser opens the sender's page.

// The message the dialog is about, while it is open.
let unsubscribeFor = null;

function accountEmail(message) {
  return state.accounts.find((account) => account.id === message.account_id)?.email ?? 'your address';
}

function openUnsubscribeDialog() {
  const message = state.message;
  const offer = message?.unsubscribe;
  if (!offer || unsubscribing.has(message.id)) return;
  unsubscribeFor = message;
  const name = senderName(message);
  let text;
  let confirm = 'Unsubscribe';
  if (offer.method === 'one_click') {
    text = `rsmail will ask ${offer.host} to stop sending mail to ${accountEmail(message)}.`;
  } else if (offer.method === 'mail') {
    text = `rsmail will send a request to ${offer.address} from ${accountEmail(message)} to stop this mail.`;
  } else {
    text = `${offer.host} takes unsubscribe requests on its own page, which opens in a new tab.`;
    confirm = 'Open page';
  }
  if (message.unsubscribed_at !== null && offer.method !== 'link') {
    text = `You asked on ${formatFullDate(message.unsubscribed_at)}. If mail still comes, you can ask again: ${text}`;
    confirm = 'Ask again';
  }
  dom.unsubscribeTitle.textContent = `Unsubscribe from ${name}?`;
  dom.unsubscribeText.textContent = text;
  dom.unsubscribeConfirm.textContent = confirm;
  dom.unsubscribeDialog.showModal();
}

async function confirmUnsubscribe() {
  const message = unsubscribeFor;
  dom.unsubscribeDialog.close();
  if (!message?.unsubscribe) return;
  if (message.unsubscribe.method === 'link') {
    window.open(message.unsubscribe.url, '_blank', 'noopener,noreferrer');
    return;
  }
  unsubscribing.set(message.id, senderName(message));
  if (state.message === message) renderToolbar();
  try {
    await api('POST', `/api/messages/${message.id}/unsubscribe`);
  } catch (error) {
    unsubscribing.delete(message.id);
    if (state.message === message) renderToolbar();
    showToast(`Could not unsubscribe: ${error.message}`, { failed: true });
  }
}

function applyUnsubscribeResult(event) {
  const name = unsubscribing.get(event.message_id) ?? 'the sender';
  unsubscribing.delete(event.message_id);
  if (event.error) showToast(`Could not unsubscribe from ${name}: ${event.error}`, { failed: true });
  else showToast(`Asked ${name} to stop sending you mail.`, { timeout: MARKED_TOAST_MS });
  if (state.message?.id === event.message_id) refreshListFields(event.message_id);
}

// Takes the open message's list fields from the server again (they were downloaded, or
// an unsubscribe was recorded) and shows them on the toolbar, leaving the body alone.
async function refreshListFields(id) {
  let message;
  try {
    message = await api('GET', `/api/messages/${id}`);
  } catch {
    return;
  }
  if (state.message?.id !== id) return;
  const { unsubscribe, unsubscribe_pending: pending, unsubscribed_at: at, folders } = message;
  Object.assign(state.message, { unsubscribe, unsubscribe_pending: pending, unsubscribed_at: at, folders });
  renderToolbar();
}

// All of the open message's headers, in a dialog, as the server sent them. The server
// downloads them the first time (a `headers_ready` event says when), then keeps them.

// The message the dialog shows, while it is open.
let headersFor = null;
const COPIED_MS = 1500;

function showHeaders() {
  const message = state.message;
  if (!message) return;
  headersFor = message.id;
  dom.headersSubject.textContent = message.subject || '(no subject)';
  setHeadersText('Loading...', false);
  dom.headersDialog.showModal();
  loadHeaders(message.id);
}

// The dialog's text: the headers (which can be copied), or a note about them.
function setHeadersText(text, isHeaders) {
  dom.headersText.textContent = text;
  dom.headersText.classList.toggle('muted', !isHeaders);
  dom.headersCopy.disabled = !isHeaders;
}

async function loadHeaders(id) {
  try {
    const found = await api('POST', `/api/messages/${id}/headers`);
    if (headersFor !== id) return;
    // Nothing yet (202): the server is asking the mail server for them.
    if (found) setHeadersText(found.headers.trimEnd(), true);
    else setHeadersText('Getting the headers from the mail server...', false);
  } catch (error) {
    if (headersFor === id) setHeadersText(`Could not get the headers: ${error.message}`, false);
  }
}

function applyHeadersReady(event) {
  // Opening a message stored before its list fields were kept downloads its headers too.
  if (!event.error && state.message?.id === event.message_id && state.message.unsubscribe_pending) {
    refreshListFields(event.message_id);
  }
  if (event.message_id !== headersFor) return;
  if (event.error) setHeadersText(`Could not get the headers: ${event.error}`, false);
  else loadHeaders(event.message_id);
}

async function copyHeaders() {
  try {
    await navigator.clipboard.writeText(dom.headersText.textContent);
    dom.headersCopy.textContent = 'Copied';
    setTimeout(() => { dom.headersCopy.textContent = 'Copy'; }, COPIED_MS);
  } catch {
    // Not allowed here (an insecure address, say): selecting the text still works.
    dom.headersCopy.textContent = 'Select and copy';
  }
}

// An attachment of the open message: a click downloads it. While the server sends it, the
// paperclip turns into a spinner.
function attachmentButton(message, attachment) {
  const name = attachment.filename ?? attachment.mime_type;
  const busy = pendingDownloads.has(downloadKey(message.id, attachment.section));
  return element('button', {
    type: 'button',
    class: `attachment${busy ? ' loading' : ''}`,
    'data-section': attachment.section,
    'aria-busy': String(busy),
    title: `Download ${name} (${attachment.mime_type})`,
  },
  icon('paperclip'),
  element('span', { class: 'attachment-busy' }, icon('refresh')),
  element('span', { class: 'attachment-name' }, name),
  element('span', { class: 'muted' }, formatSize(attachment.size)));
}

// HTML unless the user prefers plain text and the message has some.
function showsHtml(message) {
  if (!message.has_html) return false;
  return !(state.settings.body_format === 'text' && message.text_body);
}

// A reader toolbar button: an icon, with its label shown when the reader is wide enough.
// The tooltip names the keyboard shortcut.
function toolButton(action, iconName, label, tooltip, extraClass = '') {
  return element('button', {
    type: 'button', class: `icon-button tool ${extraClass}`.trim(), 'data-action': action,
    title: tooltip, 'aria-label': label,
  }, icon(iconName), element('span', { class: 'tool-label' }, label));
}

// The icon shows the message's state, as mail apps' lists do: a closed envelope while it is
// unread, an open one once read. A click turns it over; the label says which way.
function seenButton(message) {
  const label = message.seen ? 'Mark unread' : 'Mark read';
  return toolButton('toggle-seen', message.seen ? 'mail-open' : 'mail', label, `${label} (u)`, 'seen-toggle');
}

function starButton(message) {
  const button = toolButton('toggle-star', 'star', 'Star', message.flagged ? 'Remove star (s)' : 'Star (s)',
    `star-toggle${message.flagged ? ' on' : ''}`);
  button.setAttribute('aria-pressed', String(message.flagged));
  return button;
}

// Updates the reader's read and star buttons without rebuilding the reader (which would
// reload the message frame).
function renderFlagButtons() {
  if (!view || !state.message) return;
  view.reader.querySelector('.seen-toggle')?.replaceWith(seenButton(state.message));
  view.reader.querySelector('.star-toggle')?.replaceWith(starButton(state.message));
  // The new buttons are not folded: fold again what does not fit.
  const toolbar = view.reader.querySelector('.reader-toolbar');
  if (toolbar) fitToolbar(toolbar);
}

function folderWithRole(...roles) {
  for (const role of roles) {
    const folder = state.folders.find((candidate) => candidate.role === role);
    if (folder) return folder;
  }
  return null;
}

// Where Archive moves mail: the Archive folder, or Gmail's All Mail (which removes the
// Inbox label). None while viewing that folder itself.
function archiveTarget() {
  const target = folderWithRole('archive', 'all');
  return target && target.id !== folderOf(state.messageId) ? target : null;
}

// Delete moves to Trash; in Trash itself, or without one, it deletes for good. `folderId`
// is where the message is.
function deletesForGood(folderId) {
  const trash = folderWithRole('trash');
  return !trash || trash.id === folderId;
}

// Lists the folders the open message can move to. Tells whether the list changed.
function fillMoveSelect(select) {
  const from = folderOf(state.messageId);
  const others = state.folders.filter((folder) => folder.id !== from);
  select.disabled = others.length === 0;
  return setOptions(select, [element('option', { value: '' }, 'Move to...'), ...others.map(folderOption)]);
}

function moveActions() {
  const actions = [];
  if (archiveTarget()) actions.push(toolButton('archive', 'archive', 'Archive', 'Archive (e)'));
  const from = folderOf(state.messageId);
  const forever = deletesForGood(from);
  const label = forever ? 'Delete forever' : 'Delete';
  actions.push(toolButton('delete', 'trash', label, `${label} (#)`, forever ? 'delete-forever' : ''));
  const select = element('select', { class: 'move-select', 'aria-label': 'Move to folder' });
  fillMoveSelect(select);
  select.addEventListener('change', () => {
    if (select.value) relocate(Number(select.value));
  });
  actions.push(select);
  // Not for the user's own mail: rules look at what arrives.
  const holder = state.folders.find((folder) => folder.id === from);
  if (!['drafts', 'sent'].includes(holder?.role)) {
    actions.push(toolButton('make-rule', 'rule', 'Rule', 'Make a rule from this message', 'rule-tool'));
  }
  return actions;
}

// How deep a plain-text line is quoted: "> > text" is 2.
function quoteDepth(line) {
  let depth = 0;
  for (const character of line) {
    if (character === '>') depth += 1;
    else if (character !== ' ') break;
  }
  return depth;
}

// A plain-text body, with quotes deeper than the setting collapsed into <details>.
function textBody(text) {
  const container = element('div', { class: 'text-body' });
  const levels = state.settings.quote_levels;
  if (levels === null) {
    container.textContent = text;
    return container;
  }
  let shown = [];
  let hidden = [];
  const flushShown = () => {
    if (shown.length) container.append(`${shown.join('\n')}\n`);
    shown = [];
  };
  const flushHidden = () => {
    if (hidden.length) {
      container.append(element('details', { class: 'text-quote' },
        element('summary', {}, 'Quoted text'), `${hidden.join('\n')}\n`));
    }
    hidden = [];
  };
  for (const line of text.split('\n')) {
    if (quoteDepth(line) > levels) {
      flushShown();
      hidden.push(line);
    } else {
      flushHidden();
      shown.push(line);
    }
  }
  flushShown();
  flushHidden();
  return container;
}

async function loadFolders() {
  if (!view) return;
  const accountId = view.accountId;
  let folders;
  try {
    folders = await api('GET', `/api/accounts/${accountId}/folders`);
  } catch (error) {
    if (view?.accountId === accountId) {
      view.folderList.replaceChildren(element('li', { class: 'form-error folder-error' }, error.message));
    }
    return;
  }
  // The user may have switched accounts while this was loading.
  if (view?.accountId !== accountId) return;
  for (const folder of folders) folder.color = pickedColors.get(folder.id) ?? folder.color;
  state.folders = folders;
  if (!folders.some((folder) => folder.id === state.folderId)) {
    const inbox = folders.find((folder) => folder.role === 'inbox') ?? folders[0];
    if (inbox) {
      selectFolder(inbox.id, { stay: composer !== null });
      return;
    }
    state.folderId = null;
    renderMessages();
  }
  renderFolders();
}

// Opens a folder, and on a phone shows its list, unless the user is to `stay` where they are:
// a folder that goes away must not hide the message they are writing.
function selectFolder(id, { stay = false } = {}) {
  if (view) view.searchInput.value = '';
  Object.assign(state, {
    folderId: id, messages: [], next: null, messageId: null, message: null, search: null,
  });
  applyDensity();
  renderFolders();
  renderMessages();
  renderReader();
  if (!stay) setPane('list');
  view.listPane.scrollTop = 0;
  loadFirstPage();
}

async function loadFirstPage() {
  const folderId = state.folderId;
  if (folderId === null) return;
  listGeneration += 1;
  const generation = listGeneration;
  let page;
  try {
    page = await api('GET', `/api/folders/${folderId}/messages`);
  } catch (error) {
    if (generation === listGeneration) view?.list.replaceChildren(element('p', { class: 'form-error list-placeholder' }, error.message));
    return;
  }
  if (generation !== listGeneration) return;
  state.messages = page.messages;
  state.next = page.next;
  renderMessages();
  recheckSentinel();
}

async function loadMoreMessages() {
  if (state.search) {
    loadMoreResults();
    return;
  }
  if (!view || state.next === null || state.loadingPage) return;
  const generation = listGeneration;
  state.loadingPage = true;
  try {
    const page = await api('GET',
      `/api/folders/${state.folderId}/messages?before=${encodeURIComponent(state.next)}`);
    if (generation !== listGeneration) return;
    state.messages.push(...page.messages);
    state.next = page.next;
    view.list.append(...page.messages.map(messageRow));
  } catch {
    // The next scroll to the end tries again.
  } finally {
    state.loadingPage = false;
  }
  recheckSentinel();
}

// Search

// The search being fetched, so a newer keystroke can cancel it.
let searchRequest = null;

function searchPath(text, offset) {
  const params = new URLSearchParams({ account: String(view.accountId), q: text });
  if (state.folderId !== null) {
    // Results in the open folder are shown from it.
    params.set('open', String(state.folderId));
    if (state.searchScope === 'folder') params.set('folder', String(state.folderId));
  }
  if (offset) params.set('offset', String(offset));
  return `/api/search?${params}`;
}

// Searches for what the search box holds, as it is typed: each keystroke cancels the
// search before it, and the results replace the list once they arrive (the list stays as
// it was until then, so nothing flickers).
async function runSearch() {
  if (!view) return;
  const text = view.searchInput.value;
  if (!text.trim()) {
    endSearch();
    return;
  }
  searchRequest?.abort();
  const request = new AbortController();
  searchRequest = request;
  listGeneration += 1;
  const generation = listGeneration;
  let found;
  try {
    found = await api('GET', searchPath(text, 0), undefined, {}, request.signal);
  } catch (error) {
    if (generation === listGeneration && !request.signal.aborted) {
      view?.list.replaceChildren(element('p', { class: 'form-error list-placeholder' }, error.message));
    }
    return;
  }
  if (generation !== listGeneration || !view) return;
  const starting = !state.search;
  const top = new Set(found.top.map((message) => message.id));
  state.search = {
    text,
    top: found.top,
    messages: found.messages.filter((message) => !top.has(message.id)),
    total: found.total,
    next: found.next,
    typos: found.typos,
  };
  if (starting) applyDensity();
  renderListTitle();
  renderMessages();
  view.listPane.scrollTop = 0;
  recheckSentinel();
}

// Back to the folder's list, refreshed, since mail may have come meanwhile.
function endSearch() {
  searchRequest?.abort();
  if (!state.search) return;
  state.search = null;
  applyDensity();
  renderListTitle();
  renderMessages();
  view.listPane.scrollTop = 0;
  loadFirstPage();
}

async function loadMoreResults() {
  const search = state.search;
  if (!view || search.next === null || state.loadingPage) return;
  const generation = listGeneration;
  state.loadingPage = true;
  try {
    const found = await api('GET', searchPath(search.text, search.next));
    if (generation !== listGeneration || state.search !== search) return;
    const top = new Set(search.top.map((message) => message.id));
    const fresh = found.messages.filter((message) => !top.has(message.id));
    search.messages.push(...fresh);
    search.next = found.next;
    view.list.append(...fresh.map(messageRow));
  } catch {
    // The next scroll to the end tries again.
  } finally {
    state.loadingPage = false;
  }
  recheckSentinel();
}

// Escape clears the search box, and a second one leaves it.
function handleSearchKey(event) {
  if (event.key !== 'Escape') return;
  event.preventDefault();
  if (view.searchInput.value) {
    view.searchInput.value = '';
    endSearch();
  } else {
    view.searchInput.blur();
  }
}

// Switches between searching every folder and only the open one.
function toggleSearchScope() {
  state.searchScope = state.searchScope === 'all' ? 'folder' : 'all';
  renderListTitle();
  if (state.search) runSearch();
}

// The observer reports changes only. If the end of the list is still in view after a page
// was added, observing again makes it report the current state.
function recheckSentinel() {
  if (!view) return;
  view.observer.unobserve(view.sentinel);
  view.observer.observe(view.sentinel);
}

// Marks the open message read once it has been open for the configured delay.
let markReadTimer = null;

function scheduleMarkRead(message) {
  clearTimeout(markReadTimer);
  const delay = state.settings.mark_read_delay;
  if (message.seen || delay === null) return;
  markReadTimer = setTimeout(() => {
    if (state.message?.id === message.id && !state.message.seen) setFlag(message.id, 'seen', true);
  }, delay * 1000);
}

function showReaderError(text) {
  // On the toolbar, cut to one line (the tooltip has all of it), so nothing below moves.
  const toolbar = view?.reader.querySelector('.reader-toolbar');
  toolbar?.querySelector('.reader-error')?.remove();
  toolbar?.querySelector('.tool-group')
    ?.before(element('span', { class: 'form-error reader-error', role: 'alert', title: text }, text));
}

// Shows a flag ('seen' or 'flagged') set or cleared in the list and the reader, before the
// server confirms.
function applyFlagLocally(id, flag, on) {
  // A search may list a message twice (among the top hits, and the newest).
  const listed = listedMessages().filter((message) => message.id === id);
  for (const message of listed) message[flag] = on;
  if (listed.length) {
    view?.list.querySelectorAll(`.message-row[data-message-id="${id}"]`)
      .forEach((row) => row.replaceWith(messageRow(listed[0])));
  }
  if (state.message?.id === id) {
    state.message[flag] = on;
    renderFlagButtons();
  }
}

// Sets or clears a flag. Folder counts follow from the server's live event.
async function setFlag(id, flag, on) {
  if (flag === 'seen' && state.message?.id === id) clearTimeout(markReadTimer);
  applyFlagLocally(id, flag, on);
  try {
    await api('PUT', `/api/messages/${id}/flags`, { [flag]: on });
  } catch (error) {
    applyFlagLocally(id, flag, !on);
    if (state.message?.id === id) showReaderError(error.message);
    else if (flag === 'seen') markRowFailed(id, 'seen', `Could not mark ${on ? 'read' : 'unread'}: ${error.message}`);
  }
}

// Marks every message of the open folder read, loaded or not. The loaded rows and the
// folder's count change at once; other folders holding the same messages (Gmail labels)
// follow from the server's live event.
async function markFolderRead() {
  const folder = state.folders.find((candidate) => candidate.id === state.folderId);
  if (!view || !folder || folder.unread === 0) return;
  const unread = state.messages.filter((message) => !message.seen).map((message) => message.id);
  const before = folder.unread;
  for (const id of unread) applyFlagLocally(id, 'seen', true);
  folder.unread = 0;
  renderFolders();
  try {
    const { marked } = await api('POST', `/api/folders/${folder.id}/read`);
    if (marked > 0) {
      showToast(`Marked ${marked} ${marked === 1 ? 'message' : 'messages'} in ${folder.name} as read.`,
        { timeout: MARKED_TOAST_MS });
    }
  } catch (error) {
    for (const id of unread) applyFlagLocally(id, 'seen', false);
    folder.unread = before;
    renderFolders();
    showToast(`Could not mark ${folder.name} as read: ${error.message}`, { failed: true });
  }
}

// Deletes everything in Trash or Junk for good, after asking. The server takes it all out
// of the folder at once, and its mail server deletes it a moment later.
async function emptyFolder() {
  const folder = state.folders.find((candidate) => candidate.id === state.folderId);
  if (!view || !folder || folder.total === 0 || state.search) return;
  const count = folder.total;
  const what = count === 1 ? 'the message' : `the ${count.toLocaleString()} messages`;
  const question = `Delete ${what} in ${folder.name} for good? ${count === 1 ? 'It' : 'They'} cannot be recovered.`;
  // A plain confirmation, as for deleting one message for good: this cannot be undone.
  if (!window.confirm(question)) return;
  let deleted;
  try {
    ({ deleted } = await api('POST', `/api/folders/${folder.id}/empty`));
  } catch (error) {
    showToast(`Could not empty ${folder.name}: ${error.message}`, { failed: true });
    return;
  }
  if (state.folderId === folder.id) {
    for (const message of [...state.messages]) removeFromList(message.id);
  }
  Object.assign(folder, { total: 0, unread: 0 });
  renderFolders();
  showToast(`Deleted ${deleted.toLocaleString()} ${deleted === 1 ? 'message' : 'messages'} from ${folder.name}.`,
    { timeout: MARKED_TOAST_MS });
}

// The read toggle on a list row.
function toggleSeenById(id) {
  const listed = listedMessages().find((message) => message.id === id);
  if (listed) setFlag(id, 'seen', !listed.seen);
}

// How long a message's row takes to fly to the folder it was moved to, in milliseconds.
const TOSS_MS = 560;
// When the gap a tossed row leaves starts to close, and how long that takes: once the row
// has flown clear of the list.
const TOSS_GAP_DELAY_MS = 320;
const GAP_CLOSE_MS = 240;

// The link of folder `folderId` in the folders pane, if it can be seen: not on a phone
// showing another pane, not scrolled away, and not under the quota at the pane's foot.
function visibleFolderLink(folderId) {
  const link = view?.folderList.querySelector(`.folder-link[data-folder-id="${folderId}"]`);
  if (!link) return null;
  const box = link.getBoundingClientRect();
  const pane = view.foldersPane.getBoundingClientRect();
  const floor = view.quota.hidden ? pane.bottom : view.quota.getBoundingClientRect().top;
  return box.height > 0 && box.top >= pane.top && box.bottom <= floor ? link : null;
}

// Tosses a copy of a list row into the folder `link` stands for: it lifts, shrinks as it
// flies across, and drops into the folder's icon, which squashes as it lands (and, for
// Trash, opens its lid meanwhile). Three nested boxes move it: one across, one up and
// down (each with its own easing, which together make the arc) and one that shrinks.
function tossRow(row, link) {
  const from = row.getBoundingClientRect();
  const icon = link.querySelector('.icon').getBoundingClientRect();
  const ghost = row.cloneNode(true);
  ghost.classList.remove('leaving');
  ghost.querySelector('.row-actions')?.remove();
  // The list's own classes, so the copy keeps the list's density.
  const lift = element('div', { class: view.list.className }, ghost);
  const flight = element('div', { class: 'row-flight', 'aria-hidden': 'true' }, lift);
  Object.assign(flight.style, {
    left: `${from.left}px`, top: `${from.top}px`, width: `${from.width}px`, height: `${from.height}px`,
  });
  document.body.append(flight);
  const dx = icon.left + icon.width / 2 - (from.left + from.width / 2);
  const dy = icon.top + icon.height / 2 - (from.top + from.height / 2);
  // About as wide as the icon at the end; on the way, the share left shrinks evenly.
  const end = Math.min(0.2, (icon.width * 1.6) / from.width);
  const timing = { duration: TOSS_MS, fill: 'forwards' };
  const moves = [
    flight.animate([
      { transform: 'none', opacity: 1 }, { opacity: 1, offset: 0.94 }, { transform: `translateX(${dx}px)`, opacity: 0 },
    ], { ...timing, easing: 'cubic-bezier(0.45, 0, 0.6, 1)' }),
    // Down to the folder, it rises a little first, as a toss does; up to it, it only slows.
    lift.animate([{ transform: 'none' }, { transform: `translateY(${dy}px)` }], {
      ...timing, easing: dy >= 0 ? 'cubic-bezier(0.45, -0.45, 0.85, 0.55)' : 'cubic-bezier(0.2, 0.6, 0.4, 1)',
    }),
    ghost.animate([0, 0.25, 0.5, 0.75, 1].map((offset) => ({ offset, transform: `scale(${end ** offset})` })), timing),
  ];
  Promise.all(moves.map((move) => move.finished)).finally(() => flight.remove());
  tossTarget = { folderId: link.dataset.folderId, start: performance.now() };
  animateLanding(link, 0);
}

// The folder a row is being tossed into ({ folderId, start }), until its link is still.
let tossTarget = null;
// When the row reaches the folder's icon, and when the folder's link is still again.
const LANDING_AT_MS = TOSS_MS - 40;
const LANDING_END_MS = LANDING_AT_MS + 700;
// Trash's lid: it opens as the row takes off, stays open, and shuts with a little bounce.
const LID_KEYFRAMES = [
  { transform: 'none' },
  { offset: 0.22, transform: 'translateY(-1px) rotate(-38deg)' },
  { offset: 0.72, transform: 'translateY(-1px) rotate(-38deg)' },
  { offset: 0.86, transform: 'rotate(5deg)' },
  { transform: 'none' },
];

// The folder's part of a toss, `elapsed` milliseconds in: Trash's lid opens and shuts, and
// as the row lands the link flashes and its icon squashes.
function animateLanding(link, elapsed) {
  const soft = getComputedStyle(document.documentElement).getPropertyValue('--rs-accent-soft').trim();
  const moves = [
    link.animate([{ offset: 0.2, backgroundColor: soft }], { duration: 700, delay: LANDING_AT_MS, easing: 'ease-out' }),
    link.querySelector('.icon').animate([
      { offset: 0.4, transform: 'scale(1.14, 0.86)' }, { offset: 0.75, transform: 'scale(0.96, 1.05)' },
    ], { duration: 320, delay: LANDING_AT_MS, easing: 'ease-out' }),
  ];
  const lid = link.querySelector('.trash-lid');
  if (lid) moves.push(lid.animate(LID_KEYFRAMES, { duration: LANDING_AT_MS + 260, easing: 'ease-in-out' }));
  for (const move of moves) move.currentTime = elapsed;
}

// The folders drawn again during a toss (their counts change as mail moves): the new link
// of the folder carries on from where the old one was.
function resumeLanding() {
  if (!tossTarget) return;
  const elapsed = performance.now() - tossTarget.start;
  if (elapsed >= LANDING_END_MS) {
    tossTarget = null;
    return;
  }
  const link = view?.folderList.querySelector(`.folder-link[data-folder-id="${tossTarget.folderId}"]`);
  if (link) animateLanding(link, elapsed);
}

// Takes a row out of the list: tossed into the folder `toFolder` (an id) when it can be
// seen, else faded out; either way the rows below then close the gap. With Reduce Motion
// on, or a row out of sight, it goes at once. Returns when the row has gone.
function animateRowOut(row, toFolder) {
  // From now on it is only a picture: nothing may find it by its message, or click it.
  row.removeAttribute('data-message-id');
  row.inert = true;
  const pane = view.listPane.getBoundingClientRect();
  const box = row.getBoundingClientRect();
  if (reducedMotion.matches || box.bottom <= pane.top || box.top >= pane.bottom) {
    row.remove();
    return Promise.resolve();
  }
  const link = toFolder === null ? null : visibleFolderLink(toFolder);
  if (link) tossRow(row, link);
  row.classList.add('leaving');
  row.animate([{ opacity: 1 }, { opacity: 0 }], { duration: link ? 90 : 180, fill: 'forwards' });
  const style = getComputedStyle(row);
  const gap = row.animate([
    { height: `${box.height}px`, paddingTop: style.paddingTop, paddingBottom: style.paddingBottom },
    { height: '0px', paddingTop: '0px', paddingBottom: '0px', borderBottomWidth: '0px' },
  ], { duration: GAP_CLOSE_MS, delay: link ? TOSS_GAP_DELAY_MS : 120, easing: 'ease-in-out', fill: 'forwards' });
  return gap.finished.catch(() => {}).then(() => row.remove());
}

// Takes a message out of the list and closes it in the reader. `toFolder`, when given, is
// where the user just sent it (a folder id, or null when deleted for good), and its row
// leaves with an animation (see animateRowOut); otherwise it goes at once.
function removeFromList(id, toFolder) {
  const keep = (message) => message.id !== id;
  state.messages = state.messages.filter(keep);
  const search = state.search;
  if (search && listedMessages().some((message) => message.id === id)) {
    Object.assign(search, {
      top: search.top.filter(keep), messages: search.messages.filter(keep), total: search.total - 1,
    });
    renderListTitle();
  }
  const rows = [...(view?.list.querySelectorAll(`.message-row[data-message-id="${id}"]`) ?? [])];
  if (toFolder === undefined) {
    rows.forEach((row) => row.remove());
    if (listedMessages().length === 0) renderMessages();
  } else {
    // The placeholder for an empty list waits for the last row to have gone.
    Promise.all(rows.map((row) => animateRowOut(row, toFolder))).then(() => {
      if (listedMessages().length === 0) renderMessages();
    });
  }
  if (state.messageId === id) {
    clearTimeout(markReadTimer);
    Object.assign(state, { messageId: null, message: null });
    renderReader();
    setPane('list');
  }
}

// A list row action ('seen' or 'delete') that the server refused: the row is as it was,
// the action's icon turns red, and its tooltip says why. A touch screen has neither, so
// there a toast says it.
function markRowFailed(id, action, text) {
  if (!canHover.matches) {
    showToast(text, { failed: true });
    return;
  }
  const icon = view?.list.querySelector(`.message-row[data-message-id="${id}"] .row-${action}`);
  icon?.classList.add('failed');
  icon?.setAttribute('title', text);
}

// Moves a message of the current folder out of it (`to` a folder), or deletes it for good
// (`to` null). The local copy changes at once; the server follows in the background. Its
// row is tossed into the folder it went to, unless `toss` is false (it was dragged there).
// Returns whether the server took it.
async function relocateMessage(id, to, { toss = true } = {}) {
  const from = folderOf(id);
  if (from === null) return false;
  try {
    if (to === null) await api('POST', `/api/messages/${id}/delete`, { from });
    else await api('POST', `/api/messages/${id}/move`, { from, to });
  } catch (error) {
    if (state.message?.id === id) showReaderError(error.message);
    else markRowFailed(id, 'delete', `Could not ${to === null ? 'delete' : 'move'}: ${error.message}`);
    return false;
  }
  removeFromList(id, toss ? to : null);
  return true;
}

// The same, for the open message.
function relocate(to) {
  if (state.message) relocateMessage(state.message.id, to);
}

function archiveMessage() {
  const target = archiveTarget();
  if (target) relocate(target.id);
}

// Where deleting a message sends it: the Trash folder's id, or null for good (in Trash
// itself, or without one). Asks first in that case; undefined when the user says no.
function deleteTarget(id) {
  if (!deletesForGood(folderOf(id))) return folderWithRole('trash').id;
  // A plain confirmation: this step cannot be undone.
  return window.confirm('Delete this message for good? It cannot be recovered.') ? null : undefined;
}

function deleteById(id) {
  const target = deleteTarget(id);
  if (target !== undefined) relocateMessage(id, target);
}

// Swiping a row on a touch screen: left deletes it, right marks it read or unread. The row
// follows the finger, over a coloured strip with the action's icon, which grows once
// letting go will do it. A short quick flick counts too.

// How far a finger moves before it is a swipe, and how far a slow swipe has to go.
const SWIPE_START_PX = 10;
const SWIPE_COMMIT_PX = 80;
// A flick: at least this fast (pixels per millisecond) when let go, and this far.
const FLICK_SPEED = 0.4;
const FLICK_PX = 30;
// The left edge is the browser's own Back.
const SWIPE_EDGE_PX = 20;
const SWIPE_MS = 200;
const SWIPE_EASING = 'cubic-bezier(0.2, 0.8, 0.2, 1)';

// The touch being followed: { id, pointer, row, x, y, dx, speed, time, under }; `under`
// (the strip) is null until it is a swipe.
let swipe = null;
// A swipe ending on its row may still count as a tap; this one is ignored.
let swipedAt = -Infinity;

function slideRow(row, from, to) {
  return row.animate(
    [{ transform: `translateX(${from}px)` }, { transform: `translateX(${to}px)` }],
    { duration: reducedMotion.matches ? 0 : SWIPE_MS, easing: SWIPE_EASING, fill: 'forwards' },
  );
}

function startSwipe(event) {
  if (event.pointerType !== 'touch' || !event.isPrimary || swipe) return;
  const row = event.target.closest('.message-row[data-message-id]');
  if (!row || row.classList.contains('swiping') || event.clientX < SWIPE_EDGE_PX) return;
  swipe = {
    id: Number(row.dataset.messageId), pointer: event.pointerId, row,
    x: event.clientX, y: event.clientY, dx: 0, speed: 0, time: event.timeStamp, under: null,
  };
}

// Whether letting go now does the action: far enough, or flicked, and not on its way back.
function swipeCounts({ dx, speed }) {
  const outward = speed * Math.sign(dx);
  if (outward < -FLICK_SPEED) return false;
  return Math.abs(dx) >= SWIPE_COMMIT_PX || (Math.abs(dx) >= FLICK_PX && outward >= FLICK_SPEED);
}

function drawSwipe() {
  const { id, row, dx, under } = swipe;
  const side = dx < 0 ? 'delete' : 'seen';
  if (under.dataset.side !== side) {
    const seen = listedMessages().find((message) => message.id === id)?.seen;
    under.dataset.side = side;
    under.replaceChildren(icon(side === 'delete' ? 'trash' : (seen ? 'mail' : 'mail-open')));
  }
  const ready = Math.abs(dx) >= SWIPE_COMMIT_PX;
  // A tick under the finger as it becomes ready, on phones that have one for web pages.
  if (ready && !under.classList.contains('ready')) navigator.vibrate?.(8);
  under.classList.toggle('ready', ready);
  row.style.transform = `translateX(${dx}px)`;
}

function moveSwipe(event) {
  if (swipe?.pointer !== event.pointerId) return;
  // The list was drawn again under the finger.
  if (!swipe.row.isConnected) {
    swipe = null;
    return;
  }
  if (!swipe.under) {
    const across = Math.abs(event.clientX - swipe.x);
    const along = Math.abs(event.clientY - swipe.y);
    if (along > SWIPE_START_PX && along > across) swipe = null;
    if (!swipe || across < SWIPE_START_PX || across < along) return;
    // The row starts from where it is, not from under the finger.
    swipe.x = event.clientX;
    swipe.time = event.timeStamp;
    swipe.under = element('div', { class: 'swipe-under', 'aria-hidden': 'true' });
    swipe.under.style.top = `${swipe.row.offsetTop}px`;
    swipe.under.style.height = `${swipe.row.offsetHeight}px`;
    swipe.row.before(swipe.under);
    swipe.row.classList.add('swiping');
    swipe.row.setPointerCapture(event.pointerId);
    return;
  }
  const dx = event.clientX - swipe.x;
  const elapsed = event.timeStamp - swipe.time;
  // Smoothed, since single steps are uneven.
  if (elapsed > 0) swipe.speed = 0.4 * swipe.speed + 0.6 * ((dx - swipe.dx) / elapsed);
  swipe.dx = dx;
  swipe.time = event.timeStamp;
  drawSwipe();
}

// Slides a swiped row back over its strip.
async function returnRow(row, under, from) {
  const back = slideRow(row, from, 0);
  await back.finished;
  back.cancel();
  under.remove();
  row.classList.remove('swiping');
}

// Closes the gap of a row swiped away: its strip shrinks as the rows below move up.
async function closeSwipedRow(row, under) {
  // From now on it is only a picture: nothing may find it by its message, or click it. A
  // refresh waits for it (see applyRefresh).
  row.removeAttribute('data-message-id');
  row.inert = true;
  row.classList.add('leaving');
  const height = `${row.offsetHeight}px`;
  const { paddingTop, paddingBottom } = getComputedStyle(row);
  const timing = { duration: reducedMotion.matches ? 0 : SWIPE_MS, easing: 'ease-in-out', fill: 'forwards' };
  under.animate([{ height }, { height: '0px' }], timing);
  await row.animate([
    { height, paddingTop, paddingBottom },
    { height: '0px', paddingTop: '0px', paddingBottom: '0px', borderBottomWidth: '0px' },
  ], timing).finished;
  under.remove();
  row.remove();
}

async function endSwipe(event) {
  if (swipe?.pointer !== event.pointerId) return;
  const ended = swipe;
  const { id, row, dx, under } = ended;
  swipe = null;
  if (!under) return;
  swipedAt = event.timeStamp;
  row.style.transform = '';
  // A finger that stopped before letting go is not flicking.
  if (event.timeStamp - ended.time > 80) ended.speed = 0;
  const commit = event.type === 'pointerup' && row.isConnected && swipeCounts(ended);
  if (!commit || dx > 0) {
    await returnRow(row, under, dx);
    if (commit) toggleSeenById(id);
    return;
  }
  under.classList.add('ready');
  await slideRow(row, dx, -row.offsetWidth).finished;
  const target = deleteTarget(id);
  if (target === undefined) {
    await returnRow(row, under, -row.offsetWidth);
    return;
  }
  // The gap closes at once; the server is told meanwhile, and a refusal (which shows a
  // toast) puts the row back.
  const [deleted] = await Promise.all([
    relocateMessage(id, target, { toss: false }), closeSwipedRow(row, under),
  ]);
  if (!deleted) renderMessages();
}

function ignoreSwipeClick(event) {
  if (event.timeStamp - swipedAt > 400) return;
  event.preventDefault();
  event.stopPropagation();
}

function deleteMessage() {
  if (state.message) deleteById(state.message.id);
}

async function trustSender() {
  const message = state.message;
  if (!message) return;
  try {
    await api('POST', '/api/settings/trusted-senders', { sender: message.from_addr });
  } catch (error) {
    showReaderError(error.message);
    return;
  }
  message.images_allowed = true;
  const address = message.from_addr.toLowerCase();
  if (!state.settings.trusted_senders.includes(address)) state.settings.trusted_senders.push(address);
  if (state.message === message) renderReader();
}

// Attachments being fetched from the mail server, by "message:section": the timer that
// stops waiting.
const pendingDownloads = new Map();
const DOWNLOAD_TIMEOUT_MS = 120000;

function downloadKey(messageId, section) {
  return `${messageId}:${section}`;
}

function attachmentUrl(messageId, section) {
  return `/api/messages/${messageId}/attachments/${encodeURIComponent(section)}`;
}

// Shows an attachment of the open message as downloading, or not.
function markDownloading(messageId, section, busy) {
  if (state.message?.id !== messageId) return;
  const button = view?.reader.querySelector(`.attachment[data-section="${CSS.escape(section)}"]`);
  button?.classList.toggle('loading', busy);
  button?.setAttribute('aria-busy', String(busy));
}

// The server answers with "Content-Disposition: attachment", so following the link saves
// the file and the page stays.
function saveAttachment(messageId, section) {
  const link = element('a', { href: attachmentUrl(messageId, section), download: '' });
  document.body.append(link);
  link.click();
  link.remove();
}

// Ends a download that was waiting: saves the file, or says why it failed.
function endDownload(messageId, section, error) {
  const key = downloadKey(messageId, section);
  if (!pendingDownloads.has(key)) return;
  clearTimeout(pendingDownloads.get(key));
  pendingDownloads.delete(key);
  markDownloading(messageId, section, false);
  if (!error) saveAttachment(messageId, section);
  else if (state.message?.id === messageId) showReaderError(`Could not download the attachment: ${error}`);
}

// Downloads an attachment of the open message. One already fetched is saved at once;
// otherwise the server fetches it and a parts_ready event ends the wait.
async function downloadAttachment(section) {
  const messageId = state.message?.id;
  if (messageId === undefined) return;
  const key = downloadKey(messageId, section);
  if (pendingDownloads.has(key)) return;
  // Waiting starts before the request: the event can arrive before its answer.
  pendingDownloads.set(key, setTimeout(
    () => endDownload(messageId, section, 'the mail server did not send it in time'),
    DOWNLOAD_TIMEOUT_MS,
  ));
  markDownloading(messageId, section, true);
  try {
    const answer = await api('POST', attachmentUrl(messageId, section));
    if (answer?.ready) endDownload(messageId, section, null);
  } catch (error) {
    endDownload(messageId, section, error.message);
  }
}

// Parts of a message arrived from the server: attachments waiting to be saved, or the
// images the open message's HTML shows (its frame reloads to put them in).
function applyPartsReady(event) {
  for (const section of event.sections) endDownload(event.message_id, section, event.error);
  const message = state.message;
  if (message?.id !== event.message_id || !message.images_pending) return;
  message.images_pending = false;
  const frame = view?.reader.querySelector('.mail-frame');
  // Setting src, even to the same address, loads the frame again.
  if (frame && !event.error) frame.src = frame.getAttribute('src');
}

async function openMessage(id) {
  closeComposer();
  const folderId = folderOf(id);
  if (folderId !== null && folderId === folderWithRole('drafts')?.id) {
    editDraftMessage(id);
    return;
  }
  clearTimeout(markReadTimer);
  Object.assign(state, { messageId: id, message: null, showImages: false });
  markSelected();
  renderReader();
  setPane('reader');
  view.reader.scrollTop = 0;
  let message;
  try {
    message = await api('GET', `/api/messages/${id}`);
  } catch (error) {
    if (state.messageId === id) view?.reader.replaceChildren(element('p', { class: 'form-error reader-empty' }, error.message));
    return;
  }
  if (state.messageId !== id) return;
  state.message = message;
  renderReader();
  scheduleMarkRead(message);
}

async function requestSync() {
  if (!view) return;
  const accountId = view.accountId;
  state.sync.set(accountId, { state: 'syncing' });
  renderStatus();
  try {
    await api('POST', `/api/accounts/${accountId}/sync`);
  } catch (error) {
    state.sync.set(accountId, { state: 'failed', error: error.message });
    renderStatus();
  }
}

// Folder changes reported by the live connection are gathered and applied together.
const pendingRefresh = { timer: null, list: false };

// Reloads the folders soon, and the message list too when `refreshList` is set.
function scheduleRefresh(refreshList) {
  if (refreshList) pendingRefresh.list = true;
  clearTimeout(pendingRefresh.timer);
  pendingRefresh.timer = setTimeout(applyRefresh, REFRESH_DELAY_MS);
}

function applyRefresh() {
  // A row still leaving the list (see animateRowOut) goes first: drawn again now, the rows
  // under it would jump instead of gliding up.
  if (view?.list.querySelector('.message-row.leaving')) {
    pendingRefresh.timer = setTimeout(applyRefresh, GAP_CLOSE_MS);
    return;
  }
  const refreshList = pendingRefresh.list;
  pendingRefresh.list = false;
  if (!view) return;
  loadFolders();
  if (!refreshList || state.folderId === null) return;
  // Results are searched again only at the top of the list, so nothing moves under a
  // reader further down.
  if (state.search) {
    if (view.listPane.scrollTop < NEAR_TOP_PX) runSearch();
    return;
  }
  if (view.listPane.scrollTop < NEAR_TOP_PX) loadFirstPage();
  else refreshListInPlace();
}

// Replacing the list while the user reads further down would move it under them. Instead
// the rows already shown are updated (read, flagged), and the New mail button appears only
// if newer messages arrived.
async function refreshListInPlace() {
  const folderId = state.folderId;
  const generation = listGeneration;
  let page;
  try {
    page = await api('GET', `/api/folders/${folderId}/messages`);
  } catch {
    return;
  }
  if (!view || generation !== listGeneration || folderId !== state.folderId) return;
  const fresh = new Map(page.messages.map((message) => [message.id, message]));
  state.messages.forEach((message, index) => {
    const update = fresh.get(message.id);
    if (!update) return;
    state.messages[index] = update;
    view.list.querySelector(`.message-row[data-message-id="${message.id}"]`)?.replaceWith(messageRow(update));
    if (state.message?.id === message.id) {
      Object.assign(state.message, { seen: update.seen, flagged: update.flagged });
      renderFlagButtons();
    }
  });
  const known = new Set(state.messages.map((message) => message.id));
  const newest = state.messages[0]?.date ?? 0;
  if (page.messages.some((message) => !known.has(message.id) && message.date >= newest)) {
    view.newMail.hidden = false;
  }
}

// Account dialog

function updatePasswordHint() {
  const domain = dom.form.elements.email.value.split('@')[1]?.trim().toLowerCase();
  const hints = [];
  if (state.editingId !== null) hints.push('Leave blank to keep the saved password.');
  if (GMAIL_DOMAINS.has(domain)) {
    hints.push('Gmail needs an app password (Google Account, Security, App passwords).');
  }
  dom.passwordHint.textContent = hints.join(' ');
}

function prefillGmail() {
  const fields = dom.form.elements;
  const domain = fields.email.value.split('@')[1]?.trim().toLowerCase();
  if (GMAIL_DOMAINS.has(domain) && !fields.imap_host.value && !fields.smtp_host.value) {
    fields.imap_host.value = 'imap.gmail.com';
    fields.imap_port.value = '993';
    fields.smtp_host.value = 'smtp.gmail.com';
    fields.smtp_port.value = '465';
  }
  updatePasswordHint();
}

function showFormError(message) {
  dom.formError.textContent = message;
  dom.formError.hidden = !message;
}

function openAccountDialog(account) {
  state.editingId = account?.id ?? null;
  dom.form.reset();
  const fields = dom.form.elements;
  if (account) {
    for (const name of ['email', 'label', 'login', 'imap_host', 'imap_port', 'smtp_host', 'smtp_port']) {
      fields[name].value = account[name] ?? '';
    }
    fields.display_name.value = account.display_name ?? '';
    fields.signature.value = account.signature ?? '';
  }
  fields.password.required = account === null;
  dom.dialogTitle.textContent = account ? 'Account settings' : 'Add account';
  dom.deleteButton.hidden = account === null;
  showFormError('');
  updatePasswordHint();
  dom.dialog.showModal();
  fields.email.focus();
}

function closeAccountDialog() {
  dom.dialog.close();
  state.editingId = null;
}

function formPayload() {
  const fields = dom.form.elements;
  return {
    email: fields.email.value,
    label: fields.label.value,
    display_name: fields.display_name.value,
    login: fields.login.value,
    password: fields.password.value || null,
    imap_host: fields.imap_host.value,
    imap_port: Number(fields.imap_port.value),
    smtp_host: fields.smtp_host.value,
    smtp_port: Number(fields.smtp_port.value),
    signature: fields.signature.value,
  };
}

function setBusy(button, busy) {
  if (busy) button.setAttribute('aria-busy', 'true');
  else button.removeAttribute('aria-busy');
  button.disabled = busy;
}

// Runs `action` with its button busy, and shows with `showError` why it failed.
async function withBusy(button, action, showError = showFormError) {
  showError('');
  setBusy(button, true);
  try {
    await action();
  } catch (error) {
    showError(error.message);
  } finally {
    setBusy(button, false);
  }
}

async function saveAccount(event) {
  event.preventDefault();
  if (!dom.form.reportValidity()) return;
  await withBusy(dom.saveButton, async () => {
    const editing = state.editingId;
    const before = state.accounts.find((account) => account.id === editing);
    const sentAt = liveSequence;
    const saved = editing === null
      ? await api('POST', '/api/accounts', formPayload())
      : await api('PUT', `/api/accounts/${editing}`, formPayload());
    // The connection check can finish, and its live event arrive, before this response
    // does. A status received after the request was sent is newer than the response's.
    const newer = latestStatus.get(saved.id);
    if (newer && newer.sequence > sentAt) saved.status = newer.status;
    if (before) moveDesktopChoice(desktopKey(before), saved);
    upsertAccount(saved);
    closeAccountDialog();
    setActive(saved.id);
  });
}

async function deleteAccount() {
  const account = state.accounts.find((candidate) => candidate.id === state.editingId);
  if (!account) return;
  const question = `Remove ${account.label} from rsmail? Mail on the server is not touched.`;
  if (!confirm(question)) return;
  await withBusy(dom.deleteButton, async () => {
    await api('DELETE', `/api/accounts/${account.id}`);
    state.accounts = state.accounts.filter((candidate) => candidate.id !== account.id);
    localStorage.removeItem(desktopKey(account));
    closeAccountDialog();
    setActive(state.accounts[0]?.id ?? null);
  });
}

// Browser notifications. The server says when mail arrives; each open tab shows it only
// while rsmail is not in front, and a shared tag stops several tabs from stacking up.

// Folders: the + above them makes one, and each ordinary folder has a menu to rename, move or
// delete it. The mail server decides, so the browser asks and waits for a live event with
// the answer.

// The folder whose menu is open, or was last.
let menuFolder = null;
// The folder form that is open: { accountId, folder (null for a new one), parent (the choice
// that means where it is now), waiting (for the mail server), tell, settle }.
let folderDraft = null;
// The folder whose deletion is being confirmed.
let folderToDelete = null;
// Changes the mail server has not answered yet: what each request is called, to know its
// answer by -> { resolve, reject }. Other tabs get the answers too, so no two may use the
// same names.
const folderRequests = new Map();
const tabName = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
let folderRequestCount = 0;

const isGmail = (account) => ['imap.gmail.com', 'imap.googlemail.com'].includes(account?.imap_host.toLowerCase());
const messageCount = (count) => `${count.toLocaleString()} ${count === 1 ? 'message' : 'messages'}`;

function folderOption(folder) {
  return element('option', { value: String(folder.id) }, `${'\u00a0'.repeat(folder.depth * 3)}${folder.name}`);
}

// The choice in the folder form for a place the sidebar does not show.
const HIDDEN_PLACE = 'hidden';

// The folder that `folder` is shown in, if any: the nearest one above it, further out.
function parentOf(folder) {
  const above = state.folders.slice(0, state.folders.indexOf(folder));
  return above.findLast((candidate) => candidate.depth < folder.depth) ?? null;
}

// The folders shown in `folder`, at any depth.
function foldersInside(folder) {
  const below = state.folders.slice(state.folders.indexOf(folder) + 1);
  const end = below.findIndex((other) => other.depth <= folder.depth);
  return end === -1 ? below : below.slice(0, end);
}

// As in mailbox.rs; app.css has their shades.
const FOLDER_COLORS = {
  none: 'No color', red: 'Red', orange: 'Orange', yellow: 'Yellow', green: 'Green', blue: 'Blue',
  purple: 'Purple', pink: 'Pink',
};

// The colors picked that the server may not have yet, by the folder's id.
const pickedColors = new Map();

// The colors a folder can have, as a row of its menu. A fieldset is a group to a screen
// reader; `role="group"` would bring Pico's look for joined buttons.
function colorChoices(folder) {
  return element('fieldset', { class: 'menu-colors', 'aria-label': 'Color' },
    ...Object.entries(FOLDER_COLORS).map(([color, label]) => element('button', {
      type: 'button', role: 'menuitemradio', class: 'menu-color', 'data-action': 'color-folder',
      'data-color': color, 'aria-checked': String(color === folder.color), 'aria-label': label, title: label,
    })));
}

// Gives the folder whose menu was used a color, or takes it away: at once here, then on the
// server. Picks made meanwhile are sent one after the other, so the last one stays.
async function colorFolder(color) {
  const folder = state.folders.find((candidate) => candidate.id === menuFolder);
  if (!folder || folder.color === color) return;
  const { id, name } = folder;
  let saved = folder.color;
  const sending = pickedColors.has(id);
  pickedColors.set(id, color);
  folder.color = color;
  renderFolders();
  if (sending) return;
  try {
    while (pickedColors.get(id) !== saved) {
      const next = pickedColors.get(id);
      await api('PUT', `/api/folders/${id}/color`, { color: next });
      saved = next;
    }
  } catch (error) {
    showToast(`Could not change the color of ${name}: ${error.message}`, { failed: true });
  }
  pickedColors.delete(id);
  // Undoes a pick that failed. The folders may have been loaded again meanwhile.
  const current = state.folders.find((candidate) => candidate.id === id);
  if (current) current.color = saved;
  renderFolders();
}

function openFolderMenu(anchor) {
  const folder = state.folders.find((candidate) => candidate.id === Number(anchor.dataset.menuFolder));
  if (!folder) return;
  menuFolder = folder.id;
  const [inside] = foldersInside(folder);
  const items = [
    { action: 'new-subfolder', icon: 'plus', label: 'New subfolder' },
    { action: 'rename-folder', icon: 'pen', label: 'Rename or move' },
    colorChoices(folder),
    '-',
    {
      action: 'delete-folder', icon: 'trash', label: 'Delete folder', danger: true,
      refused: inside ? `Delete its subfolder ${inside.name} first` : null,
    },
  ];
  // The sheet covers the folder it is about.
  if (phoneScreen.matches) {
    items.unshift(element('p', { class: 'menu-heading' }, `${folder.name}, ${messageCount(folder.total)}`));
  }
  toggleToolMenu(anchor, `Actions for ${folder.name}`, items, { side: 'left' });
}

// The folders pane was drawn again: an open folder menu belongs to its folder's new button,
// and goes with a folder that is gone.
function keepFolderMenu() {
  if (!toolMenu?.anchor.dataset.menuFolder || toolMenu.anchor.isConnected) return;
  const anchor = view.folderList.querySelector(`[data-menu-folder="${menuFolder}"]`);
  if (!anchor) {
    closeToolMenu();
    return;
  }
  anchor.setAttribute('aria-expanded', 'true');
  toolMenu.anchor = anchor;
}

// Asks for a change to a folder, and waits for the mail server's answer. Gives the folder's
// id.
function changeFolder(method, url, body) {
  folderRequestCount += 1;
  const request = `${tabName}-${folderRequestCount}`;
  return new Promise((resolve, reject) => {
    // Before asking: the live event can be here sooner than the response.
    folderRequests.set(request, { resolve, reject });
    api(method, url, { ...body, request }).catch((error) => {
      folderRequests.delete(request);
      reject(error);
    });
  });
}

async function applyFolderResult(event) {
  // The folders first, so whoever waits for a new one finds it there.
  if (event.account_id === state.activeId) await loadFolders();
  const waiting = folderRequests.get(event.request);
  folderRequests.delete(event.request);
  if (!event.error) waiting?.resolve(event.folder_id);
  else if (waiting) waiting.reject(new Error(event.error));
  // One of this tab's that had to wait for the mail server, after its form said so.
  else if (event.request.startsWith(`${tabName}-`)) {
    showToast(`A folder change could not be finished: ${event.error}`, { failed: true });
  }
}

// The live connection dropped: the answers may have come meanwhile.
function dropFolderRequests() {
  for (const { reject } of folderRequests.values()) {
    reject(new Error('The connection to rsmail dropped before the answer came. The folder list will show it.'));
  }
  folderRequests.clear();
}

function showFolderError(text) {
  dom.folderError.textContent = text;
  dom.folderError.hidden = !text;
}

function showFolderDeleteError(text) {
  dom.folderDeleteError.textContent = text;
  dom.folderDeleteError.hidden = !text;
}

// Opens the form for a new folder, inside `inside` if given, or for `folder`, to rename or
// move it. Resolves with the folder's id once the change is made, also when the form was
// closed meanwhile, or with null if there is none. `tell` says how it went, as a toast does.
function openFolderDialog({ folder = null, inside = null, tell = showToast } = {}) {
  const fields = dom.folderForm.elements;
  const parent = folder ? parentOf(folder) : inside;
  // Not inside itself, nor with the server's own folders; Archive is one people sort. One it
  // is in already stays a choice.
  const excluded = folder ? [folder, ...foldersInside(folder)] : [];
  const parents = state.folders.filter((candidate) => candidate === parent
    || ([null, 'archive'].includes(candidate.role) && !excluded.includes(candidate)));
  dom.folderForm.reset();
  // In a folder the server does not list, say: a choice of its own, or "Top level" would seem
  // to be where it is.
  const hidden = folder?.within ? element('option', { value: HIDDEN_PLACE }, folder.within) : '';
  fields.parent.replaceChildren(hidden, element('option', { value: '' }, 'Top level'), ...parents.map(folderOption));
  fields.parent.value = parent ? String(parent.id) : '';
  if (hidden) fields.parent.value = HIDDEN_PLACE;
  fields.name.value = folder?.name ?? '';
  dom.folderTitle.textContent = folder ? `Rename or move ${folder.name}` : 'New folder';
  dom.folderSave.textContent = folder ? 'Save' : 'Create folder';
  setBusy(dom.folderSave, false);
  showFolderError('');
  dom.folderDialog.showModal();
  fields.name.select();
  return new Promise((settle) => {
    folderDraft = {
      accountId: state.activeId, folder, parent: fields.parent.value, waiting: false, tell, settle,
    };
  });
}

// Sends the open folder form, and closes it once the mail server has made the change. The
// user may close it sooner: a message then says how it went.
async function saveFolder(event) {
  event.preventDefault();
  const draft = folderDraft;
  const { accountId, folder, parent } = draft;
  const fields = dom.folderForm.elements;
  // One way to write an accented letter, whatever the keyboard: servers compare bytes.
  const name = fields.name.value.trim().normalize();
  const chosen = fields.parent.value;
  const inside = chosen === '' ? null : Number(chosen);
  if (folder && chosen === parent && name === folder.name) {
    dom.folderDialog.close();
    return;
  }
  showFolderError('');
  setBusy(dom.folderSave, true);
  draft.waiting = true;
  let id;
  try {
    if (folder) {
      let spot = 'stay';
      if (chosen !== parent) spot = inside === null ? 'top' : { inside };
      id = await changeFolder('PUT', `/api/folders/${folder.id}`, { name, spot });
    } else {
      id = await changeFolder('POST', `/api/accounts/${accountId}/folders`, { name, parent: inside });
    }
  } catch (error) {
    draft.waiting = false;
    if (folderDraft === draft) {
      setBusy(dom.folderSave, false);
      showFolderError(error.message);
    } else {
      draft.settle(null);
      draft.tell(`Could not ${folder ? `change ${folder.name}` : `create ${name}`}: ${error.message}`, { failed: true });
    }
    return;
  }
  draft.settle(id);
  if (folderDraft === draft) dom.folderDialog.close();
  let done = `Created ${name}.`;
  if (folder) done = name === folder.name ? `Moved ${name}.` : `Renamed ${folder.name} to ${name}.`;
  draft.tell(done, { timeout: MARKED_TOAST_MS });
}

function ruleConditionsText(rule) {
  return rule.conditions
    .map(({ field, how, text }) => `${RULE_FIELDS[field]} ${RULE_COMPARISONS[how]} \u201c${text}\u201d`)
    .join(' and ');
}

// What deleting `folder` does to its messages, and to the rules that file mail there.
function deletionNotes(account, folder, filing) {
  const { total } = folder;
  const gmail = isGmail(account);
  const its = total === 1 ? 'Its message' : `Its ${messageCount(total)}`;
  let mail;
  if (gmail) {
    mail = 'On Gmail this folder is a label. ';
    if (total === 0) mail += 'No message has it.';
    else mail += `${its} ${total === 1 ? 'loses the label and stays' : 'lose the label and stay'} in All Mail.`;
  } else if (total === 0) {
    mail = 'It is empty. It will be deleted from the mail server.';
  } else {
    mail = `${its} ${total === 1 ? 'moves' : 'move'} to Trash. Then the folder is deleted from the mail server.`;
  }
  const notes = [element('div', { class: 'folder-note' },
    icon(gmail ? 'archive' : 'trash'), element('p', {}, mail))];
  if (filing.length > 0) {
    const text = filing.length === 1
      ? ['The rule ', element('strong', {}, ruleConditionsText(filing[0])),
        ' files mail here. It pauses until you give it another folder.']
      : [`${filing.length} rules file mail here. They pause until you give them another folder.`];
    notes.push(element('div', { class: 'folder-note' }, icon('rule'), element('p', {}, ...text)));
  }
  return notes;
}

async function openFolderDeletion(folder) {
  const account = activeAccount();
  let filing = [];
  try {
    const all = await api('GET', `/api/accounts/${account.id}/rules`);
    filing = all.filter((rule) => rule.folder_id === folder.id);
  } catch {
    // Only the note about them is missing then.
  }
  // The user went to another account meanwhile.
  if (state.activeId !== account.id) return;
  folderToDelete = { account, folder };
  dom.folderDeleteTitle.textContent = `Delete ${folder.name}?`;
  dom.folderDeleteText.replaceChildren(...deletionNotes(account, folder, filing));
  showFolderDeleteError('');
  setBusy(dom.folderDeleteConfirm, false);
  dom.folderDeleteDialog.showModal();
}

async function deleteFolder() {
  const deletion = folderToDelete;
  const { account, folder } = deletion;
  showFolderDeleteError('');
  setBusy(dom.folderDeleteConfirm, true);
  try {
    await changeFolder('DELETE', `/api/folders/${folder.id}`, {});
  } catch (error) {
    if (folderToDelete === deletion) {
      setBusy(dom.folderDeleteConfirm, false);
      showFolderDeleteError(error.message);
    } else {
      showToast(`Could not delete ${folder.name}: ${error.message}`, { failed: true });
    }
    return;
  }
  if (folderToDelete === deletion) dom.folderDeleteDialog.close();
  let text = `Deleted ${folder.name}.`;
  if (folder.total > 0) {
    text += folder.total === 1 ? ' Its message is' : ` Its ${messageCount(folder.total)} are`;
    text += isGmail(account) ? ' still in All Mail.' : ' in Trash.';
  }
  showToast(text, { timeout: MARKED_TOAST_MS });
}

// The actions of the folder whose menu was used.
function runFolderAction(name) {
  const folder = state.folders.find((candidate) => candidate.id === menuFolder);
  if (!folder) return;
  if (name === 'new-subfolder') openFolderDialog({ inside: folder });
  else if (name === 'rename-folder') openFolderDialog({ folder });
  else openFolderDeletion(folder);
}

function setUpFolders() {
  dom.folderForm.addEventListener('submit', saveFolder);
  document.getElementById('folder-cancel').addEventListener('click', () => dom.folderDialog.close());
  dom.folderDialog.addEventListener('close', () => {
    if (!folderDraft?.waiting) folderDraft?.settle(null);
    folderDraft = null;
  });
  dom.folderDeleteConfirm.addEventListener('click', deleteFolder);
  document.getElementById('folder-delete-cancel').addEventListener('click', () => dom.folderDeleteDialog.close());
  dom.folderDeleteDialog.addEventListener('close', () => {
    folderToDelete = null;
  });
}

// Mail rules: which folder new mail goes to as it arrives. They belong to an account, as
// folders do. The funnel in the reader's toolbar makes one from the open message; the
// account menu's Rules lists them.

const RULE_FIELDS = { from: 'From', to: 'To or Cc', subject: 'Subject' };
const RULE_COMPARISONS = { contains: 'contains', is: 'is exactly' };
const MAX_RULE_CONDITIONS = 10;
const MATCH_COUNT_DELAY_MS = 300;
// The choice that makes a folder, in the rule form's list of them.
const NEW_FOLDER = 'new';

// The rules listed in the open dialog, in the order they are checked.
let rules = [];
// The rule being written: the account, the rule it changes (null for a new one), and the
// message it is made from, if any.
let ruleDraft = null;
let matchTimer = null;
// Counts the lookups of matching mail: only the latest one's answer is shown.
let matchLookup = 0;

// What a condition on `field` looks for by default, taken from the message the rule is made
// from: the sender's address, the list or person it was sent to, or the subject.
function suggestedText(field) {
  const message = ruleDraft?.message;
  if (!message) return '';
  if (field === 'from') return message.from_addr || message.from_name;
  if (field === 'subject') return message.subject;
  const addresses = message.to.match(/[^\s<>,"]+@[^\s<>,"]+/g) ?? [];
  const own = accountEmail(message).toLowerCase();
  return addresses.find((address) => address.toLowerCase() !== own) ?? addresses[0] ?? '';
}

function optionList(choices, selected) {
  return Object.entries(choices).map(([value, label]) => {
    const option = element('option', { value }, label);
    option.selected = value === selected;
    return option;
  });
}

// One condition of the form. Choosing another part of the message swaps the text for that
// part's, unless the user wrote it.
function conditionRow({ field, how, text }) {
  const fieldSelect = element('select', { 'aria-label': 'Part of the message' }, ...optionList(RULE_FIELDS, field));
  const howSelect = element('select', { 'aria-label': 'How it is compared' }, ...optionList(RULE_COMPARISONS, how));
  const input = element('input', {
    type: 'text', required: '', maxlength: '200', autocomplete: 'off', autocapitalize: 'none',
    spellcheck: 'false', 'aria-label': 'Text to look for',
  });
  input.value = text;
  const remove = element('button', {
    type: 'button', class: 'icon-button rule-remove', title: 'Remove this condition', 'aria-label': 'Remove this condition',
  }, icon('x'));
  const row = element('div', { class: 'rule-condition' }, fieldSelect, howSelect, input, remove);
  let shown = field;
  fieldSelect.addEventListener('change', () => {
    if (input.value === suggestedText(shown)) input.value = suggestedText(fieldSelect.value);
    shown = fieldSelect.value;
  });
  remove.addEventListener('click', () => {
    row.remove();
    renderConditionCount();
    countMatches();
  });
  return row;
}

// One condition cannot be removed, and only so many can be added.
function renderConditionCount() {
  const rows = dom.ruleConditions.children;
  dom.ruleConditions.classList.toggle('several', rows.length > 1);
  dom.ruleAdd.disabled = rows.length >= MAX_RULE_CONDITIONS;
  dom.ruleWhen.textContent = rows.length > 1
    ? 'When a message matches all of these' : 'When a message arrives and';
}

function addCondition() {
  const row = conditionRow({ field: 'subject', how: 'contains', text: '' });
  dom.ruleConditions.append(row);
  renderConditionCount();
  row.querySelector('input').focus();
}

function ruleConditions() {
  return [...dom.ruleConditions.children].map((row) => {
    const [field, how] = row.querySelectorAll('select');
    return { field: field.value, how: how.value, text: row.querySelector('input').value.trim() };
  });
}

// `count` is null while it is not known.
function renderMatches(count) {
  let text = 'Also move the matching messages in the inbox';
  if (count !== null) {
    text = count === 1 ? 'Also move the matching message in the inbox'
      : `Also move the ${count.toLocaleString()} matching messages in the inbox`;
  }
  dom.ruleApply.textContent = text;
}

// Counts the messages in the inbox that match the form, soon: each change restarts the wait.
function countMatches() {
  clearTimeout(matchTimer);
  matchLookup += 1;
  const lookup = matchLookup;
  const conditions = ruleConditions();
  if (conditions.some(({ text }) => !text)) {
    renderMatches(null);
    return;
  }
  matchTimer = setTimeout(async () => {
    let count = null;
    try {
      ({ count } = await api('POST', `/api/accounts/${ruleDraft.accountId}/rules/matches`, { conditions }));
    } catch {
      // The number is only a help: saving the rule says what is wrong.
    }
    if (lookup === matchLookup) renderMatches(count);
  }, MATCH_COUNT_DELAY_MS);
}

// Folders a rule can file mail in: not the inbox it takes it from, nor the user's own mail.
function ruleTargets() {
  return state.folders.filter((folder) => !['inbox', 'drafts', 'sent'].includes(folder.role));
}

// The form's list of folders, with `wanted` (an id) chosen if it is one of them.
function fillRuleTargets(wanted) {
  const select = dom.ruleForm.elements.folder_id;
  const targets = ruleTargets();
  setOptions(select, [element('option', { value: '' }, 'Choose a folder...'),
    ...targets.map(folderOption), element('option', { value: NEW_FOLDER }, 'New folder...')]);
  select.value = targets.some((folder) => folder.id === wanted) ? String(wanted) : '';
  select.dataset.chosen = select.value;
}

// Choosing "New folder..." asks for one, and the rule keeps the folder it had until there is
// a new one.
async function chooseRuleTarget() {
  const select = dom.ruleForm.elements.folder_id;
  if (select.value !== NEW_FOLDER) {
    select.dataset.chosen = select.value;
    renderRuleTarget();
    return;
  }
  const { chosen } = select.dataset;
  select.value = chosen;
  const draft = ruleDraft;
  // A toast would be behind this form, which shows the new folder by choosing it.
  const tell = (text, options) => {
    if (ruleDraft !== draft) showToast(text, options);
    else if (options.failed) showRuleError(text);
  };
  const created = await openFolderDialog({ tell });
  // Closed, or another folder was chosen meanwhile.
  if (created === null || ruleDraft !== draft || select.dataset.chosen !== chosen) return;
  fillRuleTargets(created);
  renderRuleTarget();
}

// Mail put in Trash is always marked read, as mail the user deletes is.
function renderRuleTarget() {
  const { folder_id: folder, mark_read: markRead } = dom.ruleForm.elements;
  const trash = folder.value !== '' && Number(folder.value) === folderWithRole('trash')?.id;
  if (trash && !markRead.disabled) markRead.dataset.chosen = String(markRead.checked);
  if (!trash && markRead.disabled) markRead.checked = markRead.dataset.chosen === 'true';
  if (trash) markRead.checked = true;
  markRead.disabled = trash;
}

function showRuleError(text) {
  dom.ruleError.textContent = text;
  dom.ruleError.hidden = !text;
}

// On a phone, which has no room for them in the list: the rule's place in the order, with
// buttons to change it.
function renderRulePlace() {
  const index = rules.findIndex((rule) => rule.id === ruleDraft?.rule?.id);
  dom.ruleManage.hidden = index < 0;
  dom.rulePlace.textContent = `${index + 1} of ${rules.length}`;
  dom.ruleUp.disabled = index <= 0;
  dom.ruleDown.disabled = index === rules.length - 1;
}

// Opens the form for `rule`, or for a new one, made from `message` when given.
function openRuleDialog({ rule = null, message = null } = {}) {
  ruleDraft = { accountId: state.activeId, rule, message };
  dom.ruleForm.reset();
  showRuleError('');
  const fields = dom.ruleForm.elements;
  const conditions = rule?.conditions ?? [{ field: 'from', how: 'contains', text: suggestedText('from') }];
  dom.ruleConditions.replaceChildren(...conditions.map(conditionRow));
  renderConditionCount();
  // A message the user already filed somewhere says where its kind goes.
  fillRuleTargets(rule ? rule.folder_id : message && folderOf(message.id));
  fields.mark_read.disabled = false;
  fields.mark_read.checked = rule?.mark_read ?? false;
  fields.notify.checked = rule?.notify ?? false;
  fields.apply.checked = rule === null;
  renderRuleTarget();
  renderRulePlace();
  renderMatches(null);
  countMatches();
  dom.ruleTitle.textContent = rule ? 'Edit rule' : 'New rule';
  dom.ruleSave.textContent = rule ? 'Save' : 'Create rule';
  dom.ruleDialog.showModal();
  // What is left to choose. Not on a touch screen, where it would bring up the keyboard.
  if (canHover.matches) (suggestedText('from') ? fields.folder_id : dom.ruleConditions.querySelector('input')).focus();
}

// Takes the messages a rule just moved out of the inbox's list, or out of the results.
function removeFiled(moved, folderId) {
  const inbox = folderWithRole('inbox')?.id;
  for (const id of moved.filter((message) => folderOf(message) === inbox)) {
    removeFromList(id, moved.length === 1 ? folderId : null);
  }
}

async function saveRule(event) {
  event.preventDefault();
  const { accountId, rule } = ruleDraft;
  const fields = dom.ruleForm.elements;
  const input = {
    conditions: ruleConditions(),
    folder_id: Number(fields.folder_id.value),
    mark_read: fields.mark_read.checked,
    notify: fields.notify.checked,
    apply: fields.apply.checked,
  };
  showRuleError('');
  dom.ruleSave.setAttribute('aria-busy', 'true');
  dom.ruleSave.disabled = true;
  let saved;
  try {
    saved = rule
      ? await api('PUT', `/api/rules/${rule.id}`, input)
      : await api('POST', `/api/accounts/${accountId}/rules`, input);
  } catch (error) {
    showRuleError(error.message);
    return;
  } finally {
    dom.ruleSave.removeAttribute('aria-busy');
    dom.ruleSave.disabled = false;
  }
  dom.ruleDialog.close();
  const { moved, rule: { folder, folder_id: folderId } } = saved;
  let text = rule ? 'Rule saved.' : 'Rule created.';
  if (moved.length) text += ` ${moved.length.toLocaleString()} ${moved.length === 1 ? 'message' : 'messages'} moved to ${folder}.`;
  else if (!rule) text += ` New matching mail goes to ${folder}.`;
  if (state.activeId === accountId) removeFiled(moved, folderId);
  if (!dom.rulesDialog.open) {
    showToast(text, { timeout: MARKED_TOAST_MS });
    return;
  }
  // A toast would be behind the open list.
  dom.rulesStatus.textContent = text;
  loadRules(accountId).catch((error) => {
    dom.rulesStatus.textContent = error.message;
  });
}

// What a rule does, as a sentence.
function ruleOutcome(rule) {
  if (rule.folder_id === null) return `Paused: the folder ${rule.folder} is gone. Edit the rule to choose another.`;
  return `Move to ${rule.folder}${rule.mark_read ? ', mark read' : ''}, ${rule.notify ? 'still notify' : 'no notification'}`;
}

function ruleTool(action, iconName, label, disabled = false) {
  const button = element('button', {
    type: 'button', class: 'icon-button', 'data-rule-action': action, title: label, 'aria-label': label,
  }, icon(iconName));
  button.disabled = disabled;
  return button;
}

function ruleRow(rule, index) {
  const conditions = rule.conditions.flatMap(({ field, how, text }, position) => [
    position > 0 ? ' and ' : '',
    element('strong', {}, RULE_FIELDS[field]), ` ${RULE_COMPARISONS[how]} `, element('strong', {}, text),
  ]);
  const gone = rule.folder_id === null;
  const toggle = element('input', { type: 'checkbox', role: 'switch', 'data-rule-action': 'toggle', 'aria-label': 'Use this rule' });
  toggle.checked = rule.enabled;
  const word = gone ? 'Paused' : 'On';
  return element('li', { class: `rule${rule.enabled ? '' : ' off'}${gone ? ' gone' : ''}`, 'data-rule-id': String(rule.id) },
    element('span', { class: 'rule-order' },
      ruleTool('up', 'up', 'Move up', index === 0),
      ruleTool('down', 'down', 'Move down', index === rules.length - 1)),
    element('button', { type: 'button', class: 'rule-text', 'data-rule-action': 'edit', title: 'Edit rule' },
      element('span', { class: 'rule-conditions-text' }, ...conditions),
      element('span', { class: 'rule-outcome' }, ruleOutcome(rule))),
    element('label', { class: 'rule-switch' },
      element('span', { class: 'rule-word', 'aria-hidden': 'true' }, rule.enabled ? word : 'Off'), toggle),
    element('span', { class: 'rule-tools' },
      ruleTool('edit', 'pen', 'Edit rule'),
      ruleTool('delete', 'trash', 'Delete rule')));
}

function renderRules() {
  dom.ruleList.replaceChildren(...(rules.length ? rules.map(ruleRow)
    : [element('li', { class: 'rule-none muted' }, 'No rules yet. Add one here, or open a message and choose the funnel.')]));
  dom.rulesDialog.classList.toggle('empty', rules.length === 0);
}

async function loadRules(accountId) {
  rules = await api('GET', `/api/accounts/${accountId}/rules`);
  renderRules();
}

async function openRulesDialog() {
  const account = activeAccount();
  if (!account) return;
  dom.rulesTitle.textContent = `Rules for ${account.label}`;
  dom.rulesStatus.textContent = '';
  try {
    await loadRules(account.id);
  } catch (error) {
    showToast(`Could not read the rules: ${error.message}`, { failed: true });
    return;
  }
  dom.rulesDialog.showModal();
}

// Moves a rule up or down the order, keeping the focus on the button that did it.
async function shiftRule(id, direction) {
  rules = await api('POST', `/api/rules/${id}/shift`, { direction });
  renderRules();
  const tools = dom.ruleList.querySelectorAll(`[data-rule-id="${id}"] .rule-order button`);
  const pressed = direction === 'up' ? tools[0] : tools[1];
  // At the end of the list that button is disabled: its neighbour takes over.
  if (!dom.ruleDialog.open) (pressed.disabled ? [...tools].find((tool) => !tool.disabled) : pressed)?.focus();
}

async function deleteRule(id) {
  if (!window.confirm('Delete this rule? The mail it moved stays where it is.')) return;
  await api('DELETE', `/api/rules/${id}`);
  dom.ruleDialog.close();
  dom.rulesStatus.textContent = 'Rule deleted.';
  await loadRules(state.activeId);
}

async function toggleRule(id, enabled) {
  try {
    await api('PUT', `/api/rules/${id}/enabled`, { enabled });
    rules.find((rule) => rule.id === id).enabled = enabled;
  } finally {
    // Also after a failure: the switch goes back to what the rule is.
    renderRules();
    dom.ruleList.querySelector(`[data-rule-id="${id}"] [role="switch"]`)?.focus();
  }
}

async function handleRuleClick(event) {
  const target = event.target.closest('[data-rule-action]');
  if (!target) return;
  const id = Number(target.closest('.rule').dataset.ruleId);
  dom.rulesStatus.textContent = '';
  try {
    switch (target.dataset.ruleAction) {
      case 'up':
      case 'down': await shiftRule(id, target.dataset.ruleAction); break;
      case 'edit': openRuleDialog({ rule: rules.find((rule) => rule.id === id) }); break;
      case 'toggle': await toggleRule(id, target.checked); break;
      case 'delete': await deleteRule(id); break;
      default: break;
    }
  } catch (error) {
    dom.rulesStatus.textContent = error.message;
  }
}

// The same from the open form, on a phone.
async function manageRule(action) {
  try {
    await action(ruleDraft.rule.id);
    renderRulePlace();
  } catch (error) {
    showRuleError(error.message);
  }
}

function setUpRules() {
  dom.ruleForm.addEventListener('submit', saveRule);
  dom.ruleForm.elements.folder_id.addEventListener('change', chooseRuleTarget);
  for (const change of ['input', 'change']) dom.ruleConditions.addEventListener(change, countMatches);
  dom.ruleAdd.addEventListener('click', addCondition);
  dom.ruleUp.addEventListener('click', () => manageRule((id) => shiftRule(id, 'up')));
  dom.ruleDown.addEventListener('click', () => manageRule((id) => shiftRule(id, 'down')));
  document.getElementById('rule-delete').addEventListener('click', () => manageRule(deleteRule));
  document.getElementById('rule-cancel').addEventListener('click', () => dom.ruleDialog.close());
  dom.ruleDialog.addEventListener('close', () => {
    clearTimeout(matchTimer);
    matchLookup += 1;
    ruleDraft = null;
  });
  dom.ruleList.addEventListener('click', handleRuleClick);
  document.getElementById('rules-new').addEventListener('click', () => {
    dom.rulesStatus.textContent = '';
    openRuleDialog();
  });
  for (const id of ['rules-close', 'rules-back']) {
    document.getElementById(id).addEventListener('click', () => dom.rulesDialog.close());
  }
}

// Goes by the account's address, not its id: once an account is deleted, another can get its
// id, and this browser may never hear of either.
function desktopKey(account) {
  return `${DESKTOP_KEY}-${account.email.toLowerCase()}`;
}

// Moves what is saved under `oldKey`, if anything, to the account's own key.
function moveDesktopChoice(oldKey, account) {
  const choice = localStorage.getItem(oldKey);
  if (choice === null || oldKey === desktopKey(account)) return;
  localStorage.setItem(desktopKey(account), choice);
  localStorage.removeItem(oldKey);
}

// Version 0.1.26 saved it by account id. Takes that over for the accounts there are, and
// forgets it for those that are gone.
function adoptDesktopChoices() {
  const byId = (id) => `${DESKTOP_KEY}-${id}`;
  for (const account of state.accounts) moveDesktopChoice(byId(account.id), account);
  for (const key of Object.keys(localStorage)) {
    if (key.startsWith(byId('')) && /^\d+$/.test(key.slice(byId('').length))) {
      localStorage.removeItem(key);
    }
  }
}

// Whether the user wants this browser to show the account's new mail. They do, unless they
// turned it off. `account` is undefined for one added in another tab, not yet known here.
function desktopWanted(account) {
  const own = account ? localStorage.getItem(desktopKey(account)) : null;
  return (own ?? localStorage.getItem(DESKTOP_KEY)) !== 'off';
}

function desktopEnabled(account) {
  return 'Notification' in window
    && Notification.permission === 'granted'
    && desktopWanted(account);
}

function openFromNotification(accountId, messageId) {
  window.focus();
  if (state.activeId !== accountId) setActive(accountId);
  openMessage(messageId);
}

function notifyNewMail(event) {
  const account = state.accounts.find((candidate) => candidate.id === event.account_id);
  if (!desktopEnabled(account) || event.messages.length === 0) return;
  if (document.visibilityState === 'visible' && document.hasFocus()) return;
  const [first] = event.messages;
  const count = event.messages.length;
  const title = count === 1 ? first.from : `${count} new messages`;
  const lines = event.messages.slice(0, 3)
    .map((message) => (count === 1 ? '' : `${message.from}: `) + (message.subject || '(no subject)'));
  if (account && state.accounts.length > 1) lines.push(account.label);
  let notification;
  try {
    notification = new Notification(title, {
      body: lines.join('\n'),
      tag: `rsmail-${event.account_id}`,
    });
  } catch {
    // Mobile Chrome only allows notifications from a service worker; ntfy covers phones.
    return;
  }
  notification.addEventListener('click', () => {
    notification.close();
    openFromNotification(event.account_id, first.id);
  });
}

// Notifications dialog: the settings of one account, the one that is open. Whether this
// browser shows its new mail is remembered here (localStorage); pushes to a phone, on the
// server.

// The dialog as it was last opened: its account, and that account's settings as last read or
// saved. Each opening gets an object of its own, because the dialog can be closed, and
// opened for another account, while a request of the first is still running: its answer must
// not touch what the dialog shows by then.
let notifySession = null;

function notifyShows(session) {
  return dom.notifyDialog.open && notifySession === session;
}

function renderDesktopState() {
  let text;
  let canAsk = false;
  let canToggle = false;
  if (!('Notification' in window)) {
    text = 'This browser cannot show notifications.';
  } else if (!window.isSecureContext) {
    text = 'Browsers allow notifications only on https:// pages.';
  } else if (Notification.permission === 'denied') {
    text = 'Notifications are blocked for this site. Allow them in the browser\'s site settings.';
  } else if (Notification.permission === 'default') {
    text = 'Allow notifications to hear about new mail while rsmail is in a background tab.';
    canAsk = true;
  } else {
    text = 'Notifications are allowed in this browser.';
    canToggle = true;
  }
  dom.desktopState.textContent = text;
  dom.desktopAllow.hidden = !canAsk;
  dom.desktopToggleLabel.hidden = !canToggle;
  dom.desktopToggle.checked = desktopWanted(notifySession.account);
}

async function allowDesktop() {
  const { account } = notifySession;
  const permission = await Notification.requestPermission();
  if (permission === 'granted') localStorage.setItem(desktopKey(account), 'on');
  renderDesktopState();
}

function toggleDesktop() {
  localStorage.setItem(desktopKey(notifySession.account), dom.desktopToggle.checked ? 'on' : 'off');
}

// The line under the form says how it went, good or bad: it is always there, so that
// nothing moves.
function showNotifyStatus(text) {
  dom.notifyStatus.textContent = text;
  dom.notifyStatus.classList.remove('failed');
}

function showNotifyError(text) {
  dom.notifyStatus.textContent = text;
  dom.notifyStatus.classList.toggle('failed', Boolean(text));
}

// The rest of the push settings can be changed only while pushes are on.
function renderPushFields() {
  const on = dom.notifyForm.elements.push.checked;
  dom.ntfyFields.disabled = !on;
  dom.ntfyTest.disabled = !on || dom.ntfyTest.hasAttribute('aria-busy');
}

// What leaving the token blank does. rsmail sends a token only to the server it was saved
// with, so it forgets the token when the server changes.
function renderTokenHint() {
  const { ntfy_url: url, ntfy_token: token } = dom.notifyForm.elements;
  const { saved } = notifySession;
  if (!saved.ntfy_has_token) token.placeholder = 'Optional';
  else if (url.value.trim().replace(/\/+$/, '') === saved.ntfy_url) token.placeholder = 'Saved (leave blank to keep)';
  else token.placeholder = 'Not kept for a new server';
}

function fillNotifications(settings) {
  notifySession.saved = settings;
  const fields = dom.notifyForm.elements;
  fields.push.checked = settings.push;
  fields.ntfy_url.value = settings.ntfy_url;
  fields.ntfy_topic.value = settings.ntfy_topic;
  fields.ntfy_detail.value = settings.ntfy_detail;
  fields.ntfy_open.value = settings.ntfy_open;
  fields.ntfy_clear.checked = settings.ntfy_clear;
  fields.ntfy_token.value = '';
  fields.forget_token.checked = false;
  fields.forget_token.disabled = !settings.ntfy_has_token;
  renderTokenHint();
  renderPushFields();
}

async function openNotifyDialog() {
  const account = activeAccount();
  if (!account) return;
  const session = { account, saved: null };
  notifySession = session;
  let settings;
  try {
    settings = await api('GET', `/api/accounts/${account.id}/notifications`);
  } catch (error) {
    showToast(`Could not read the notification settings: ${error.message}`, { failed: true });
    return;
  }
  // Asked for again, or another account was opened, meanwhile.
  if (notifySession !== session || state.activeId !== account.id) return;
  dom.notifyTitle.textContent = `Notifications for ${account.label}`;
  showNotifyStatus('');
  renderDesktopState();
  fillNotifications(settings);
  dom.notifyDialog.showModal();
}

function notificationsPayload() {
  const fields = dom.notifyForm.elements;
  const payload = {
    push: fields.push.checked,
    ntfy_url: fields.ntfy_url.value,
    ntfy_topic: fields.ntfy_topic.value,
    ntfy_detail: fields.ntfy_detail.value,
    ntfy_open: fields.ntfy_open.value,
    ntfy_clear: fields.ntfy_clear.checked,
  };
  // Absent keeps the saved token; empty removes it.
  if (fields.ntfy_token.value) payload.ntfy_token = fields.ntfy_token.value;
  else if (fields.forget_token.checked) payload.ntfy_token = '';
  return payload;
}

// Runs `action` for the dialog as it is now open, with its button busy. Why it failed shows
// in the dialog, or in a toast if that was closed meanwhile.
async function runNotifyAction(button, action) {
  const session = notifySession;
  await withBusy(button, () => action(session), (message) => {
    if (notifyShows(session)) showNotifyError(message);
    else if (message) showToast(`Notifications for ${session.account.label}: ${message}`, { failed: true });
  });
  // The test button is free again, but only of use while pushes are on.
  renderPushFields();
}

async function saveNotifications(session) {
  if (!dom.notifyForm.reportValidity()) throw new Error('Check the highlighted field.');
  const url = `/api/accounts/${session.account.id}/notifications`;
  const saved = await api('PUT', url, notificationsPayload());
  if (notifyShows(session)) fillNotifications(saved);
}

async function submitNotifications(event) {
  event.preventDefault();
  await runNotifyAction(dom.notifySave, async (session) => {
    await saveNotifications(session);
    if (notifyShows(session)) dom.notifyDialog.close();
  });
}

async function sendTestPush() {
  await runNotifyAction(dom.ntfyTest, async (session) => {
    await saveNotifications(session);
    if (notifyShows(session)) showNotifyStatus('Sending a test push...');
    await api('POST', `/api/accounts/${session.account.id}/notifications/test`);
  });
}

function applyNtfyResult(event) {
  if (!dom.notifyDialog.open || event.account_id !== notifySession.account.id) return;
  if (event.error) showNotifyError(`Test push failed: ${event.error}`);
  else showNotifyStatus('Test push sent. It should be on your phone now.');
}

function setUpNotifications() {
  dom.notifyForm.addEventListener('submit', submitNotifications);
  dom.notifyForm.elements.push.addEventListener('change', renderPushFields);
  dom.notifyForm.elements.ntfy_url.addEventListener('input', renderTokenHint);
  dom.ntfyTest.addEventListener('click', sendTestPush);
  dom.desktopAllow.addEventListener('click', allowDesktop);
  dom.desktopToggle.addEventListener('change', toggleDesktop);
  document.getElementById('notify-cancel').addEventListener('click', () => dom.notifyDialog.close());
}

// Settings dialog: what all accounts share

function showSettingsError(message) {
  dom.settingsError.textContent = message;
  dom.settingsError.hidden = !message;
}

// Selects `value`, adding it as an option first if the list lacks it (a value saved by an
// older or newer page).
function setSelect(select, value) {
  const text = String(value);
  if (![...select.options].some((option) => option.value === text)) select.add(new Option(text, text));
  select.value = text;
}

function fillSettings(settings) {
  const fields = dom.settingsForm.elements;
  setSelect(fields.time_format, settings.time_format);
  setSelect(fields.layout, settings.layout);
  setSelect(fields.min_font_px, settings.min_font_px ?? '');
  setSelect(fields.mark_read_delay, settings.mark_read_delay ?? 'never');
  setSelect(fields.body_format, settings.body_format);
  setSelect(fields.quote_levels, settings.quote_levels ?? '');
  setSelect(fields.remote_images, settings.remote_images);
  fields.trusted_senders.value = settings.trusted_senders.join('\n');
}

async function openSettingsDialog() {
  showSettingsError('');
  dom.settingsStatus.textContent = '';
  dom.settingsForm.reset();
  dom.settingsDialog.showModal();
  try {
    fillSettings(await api('GET', '/api/settings'));
  } catch (error) {
    showSettingsError(error.message);
  }
}

function settingsPayload() {
  const fields = dom.settingsForm.elements;
  const numberOrNull = (value) => (value === '' || value === 'never' ? null : Number(value));
  return {
    time_format: fields.time_format.value,
    layout: fields.layout.value,
    min_font_px: numberOrNull(fields.min_font_px.value),
    mark_read_delay: numberOrNull(fields.mark_read_delay.value),
    body_format: fields.body_format.value,
    quote_levels: numberOrNull(fields.quote_levels.value),
    remote_images: fields.remote_images.value,
    trusted_senders: fields.trusted_senders.value.split(/[\s,;]+/).filter(Boolean),
  };
}

async function saveSettings() {
  if (!dom.settingsForm.reportValidity()) throw new Error('Check the highlighted field.');
  const saved = await api('PUT', '/api/settings', settingsPayload());
  fillSettings(saved);
  applySettings(saved);
}

// Fetches the open message again and shows it where it is, e.g. after a setting that
// changes how it looks.
async function reloadMessage() {
  const id = state.messageId;
  if (id === null) return;
  let message;
  try {
    message = await api('GET', `/api/messages/${id}`);
  } catch {
    return;
  }
  if (state.messageId !== id) return;
  state.message = message;
  renderReader();
  scheduleMarkRead(message);
}

// Puts newly loaded or saved settings into effect in the open view.
function applySettings(settings) {
  state.settings = { ...DEFAULT_SETTINGS, ...settings };
  if (!view) return;
  view.root.dataset.layout = state.settings.layout;
  applyPaneSizes();
  applyDensity();
  renderStatus();
  renderMessages();
  reloadMessage();
}

async function loadSettings() {
  try {
    applySettings(await api('GET', '/api/settings'));
  } catch {
    // The defaults stay; the settings dialog shows the error if it persists.
  }
}

async function submitSettings(event) {
  event.preventDefault();
  await withBusy(dom.settingsSave, async () => {
    await saveSettings();
    dom.settingsDialog.close();
  }, showSettingsError);
}

// Live updates over a WebSocket. A dropped connection retries with backoff, and after a
// reconnect everything is reloaded to catch what was missed while offline.

let liveRetryMs = 1000;
let liveWasConnected = false;
// Counts status events, so a save can tell which statuses arrived after its request.
let liveSequence = 0;
// Account id -> { sequence, status } of the last status event, one entry per account.
const latestStatus = new Map();

function applyAccountStatus(event) {
  liveSequence += 1;
  latestStatus.set(event.account_id, { sequence: liveSequence, status: event.status });
  const account = state.accounts.find((candidate) => candidate.id === event.account_id);
  // Unknown id: the save that created it is still in flight and will apply this status.
  if (!account) return;
  account.status = event.status;
  render();
}

function handleLiveMessage(message) {
  const event = JSON.parse(message.data);
  const isActive = event.account_id === state.activeId;
  switch (event.type) {
    case 'account_status':
      applyAccountStatus(event);
      break;
    case 'sync_started':
      state.sync.set(event.account_id, { state: 'syncing' });
      if (isActive) renderStatus();
      break;
    case 'sync_finished':
      state.sync.set(event.account_id, event.error
        ? { state: 'failed', error: event.error }
        : { state: 'done', at: new Date() });
      if (isActive) {
        renderStatus();
        // Messages that changed were announced by mailbox_changed; this catches folders
        // added or removed on the server.
        scheduleRefresh(false);
      }
      break;
    case 'mailbox_changed':
      // Any folder's change may change a search's results.
      if (isActive) scheduleRefresh(Boolean(state.search) || event.folder_id === state.folderId);
      scheduleAccountsRefresh();
      break;
    case 'new_mail':
      notifyNewMail(event);
      break;
    case 'ntfy_result':
      applyNtfyResult(event);
      break;
    case 'parts_ready':
      applyPartsReady(event);
      break;
    case 'headers_ready':
      applyHeadersReady(event);
      break;
    case 'message_changed':
      // Read again from the server (an older copy): show the new one.
      if (event.message_id === state.messageId) reloadMessage();
      break;
    case 'send_result':
      applySendResult(event);
      break;
    case 'unsubscribe_result':
      applyUnsubscribeResult(event);
      break;
    case 'folder_result':
      applyFolderResult(event);
      break;
    case 'indexing':
      searchWork.indexing = event.messages;
      renderSpinner();
      break;
    case 'reading_attachments':
      if (event.left > 0) searchWork.reading.set(event.account_id, event.left);
      else searchWork.reading.delete(event.account_id);
      renderSpinner();
      break;
    case 'quota_changed': {
      const account = state.accounts.find((candidate) => candidate.id === event.account_id);
      if (account) account.quota = event.quota;
      if (isActive) renderQuota();
      break;
    }
    default:
      break;
  }
}

function connectLive() {
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const socket = new WebSocket(`${scheme}//${location.host}/api/live`);
  socket.addEventListener('open', () => {
    liveRetryMs = 1000;
    // Also a change asked for before the first connection: its answer may have been missed.
    if (liveWasConnected || folderRequests.size > 0) {
      dropFolderRequests();
      loadAccounts();
      scheduleRefresh(true);
    }
    liveWasConnected = true;
  });
  socket.addEventListener('message', handleLiveMessage);
  socket.addEventListener('close', () => {
    forgetSearchWork();
    dropFolderRequests();
    setTimeout(connectLive, liveRetryMs);
    liveRetryMs = Math.min(liveRetryMs * 2, LIVE_RETRY_MAX_MS);
  });
}

// Composer: a message is written in the reader's place. What is typed is saved on the
// server a moment after typing stops, so a closed tab or a crash loses at most that moment.
// The server copies the draft to the account's Drafts folder now and then, and on close.

// Typing has to pause this long before the draft is saved.
const SAVE_DELAY_MS = 1500;
// The server refuses larger files (MAX_UPLOAD_BYTES in web.rs).
const MAX_UPLOAD_BYTES = 25 * 1024 * 1024;
// How long "Message sent" stays on screen.
const SENT_TOAST_MS = 4000;
// How long "Marked N messages as read" stays on screen.
const MARKED_TOAST_MS = 4000;
const MAX_SUGGESTIONS = 8;
const MARKDOWN_HINT = 'Markdown: **bold**, *italic*, [link](https://...), - list, > quote. '
  + 'Line breaks are kept.';

// The open composer, or null:
// { draft, fresh, dirty, saving, error, timer, uploads, sending, els }.
// `fresh` means created here and not touched since: closing it throws it away.
let composer = null;
// People to suggest in the address fields ({ name, email }), best first.
let contacts = [];
// The address suggestions on screen: { input, list, items, index, start, end }.
let suggest = null;
// Sends waiting out their undo window or the server: draft id -> { toast, timer }.
const sends = new Map();

// Toasts: short notes at the bottom of the screen. They float over the page, so nothing
// under them moves.

function toastArea() {
  let area = document.querySelector('.toasts');
  if (!area) {
    area = element('div', { class: 'toasts', role: 'status', 'aria-live': 'polite' });
    document.body.append(area);
  }
  return area;
}

function removeToast(toast) {
  toast.remove();
}

// Shows `text`, with buttons ({ label, run }) and a close button. A toast with `timeout`
// (milliseconds) goes by itself.
function showToast(text, { buttons = [], timeout = null, failed = false } = {}) {
  const message = element('span', { class: 'toast-text' }, text);
  const close = element('button', { type: 'button', class: 'toast-close', 'aria-label': 'Dismiss' }, icon('x'));
  const toast = element('div', { class: failed ? 'toast failed' : 'toast' }, message);
  for (const { label, run } of buttons) {
    const button = element('button', { type: 'button', class: 'toast-button' }, label);
    button.addEventListener('click', run);
    toast.append(button);
  }
  toast.append(close);
  close.addEventListener('click', () => removeToast(toast));
  toastArea().append(toast);
  if (timeout !== null) setTimeout(() => removeToast(toast), timeout);
  return toast;
}

// Replaces a toast's text and buttons, keeping its place. One the user dismissed stays
// dismissed.
function updateToast(toast, text, options = {}) {
  if (!toast.isConnected) return toast;
  const fresh = showToast(text, options);
  toast.replaceWith(fresh);
  return fresh;
}

// Contacts for the address suggestions, fetched again each time a composer opens (the list
// changes as mail comes in).
async function loadContacts() {
  try {
    contacts = await api('GET', '/api/contacts');
  } catch {
    // Suggestions are a convenience: without them the fields still work.
  }
}

function accountOf(draft) {
  return state.accounts.find((account) => account.id === draft.account_id) ?? null;
}

// One line of the header: a label and an input.
function composeRow(label, name, value, extra = null) {
  const id = `compose-${name}`;
  const input = element('input', {
    id, name, autocomplete: 'off', spellcheck: name === 'subject' ? 'true' : 'false',
  });
  input.value = value;
  const row = element('div', { class: `compose-row compose-${name}` },
    element('label', { for: id }, label), input, extra);
  return { row, input };
}

function filePill(file, pending = false) {
  const remove = pending ? null : element('button', {
    type: 'button', class: 'compose-file-remove', title: `Remove ${file.filename}`,
    'aria-label': `Remove ${file.filename}`,
  }, icon('x'));
  remove?.addEventListener('click', () => removeFile(file.id));
  return element('li', { class: pending ? 'compose-file loading' : 'compose-file', 'data-file-id': String(file.id ?? '') },
    element('span', { class: 'compose-file-icon' }, icon(pending ? 'refresh' : 'paperclip')),
    element('span', { class: 'attachment-name', title: file.filename }, file.filename),
    element('span', { class: 'muted' }, formatBytes(file.size)),
    remove);
}

// Tab goes through what one fills in: the recipients, the subject, the text. It skips the
// buttons in between (Cc, Bcc, Write, Preview); Shift+Tab still stops at them.
function tabForward(event, stops) {
  if (event.shiftKey || event.ctrlKey || event.altKey || event.metaKey) return;
  // An input method's Tab: it chooses among the words offered (Japanese, for one).
  if (event.isComposing) return;
  const index = stops.indexOf(event.target);
  if (index < 0) return;
  // The Cc and Bcc rows are hidden until asked for, and the text while previewing.
  const next = stops.slice(index + 1).find((stop) => !stop.closest('[hidden]'));
  if (!next) return;
  event.preventDefault();
  next.focus();
  // As the browser does for a one-line field it tabs to.
  if (next.matches('input')) next.select();
}

function buildComposer(draft, fresh) {
  const account = accountOf(draft);
  const from = account?.display_name ? `${account.display_name} <${account.email}>` : (account?.email ?? '');
  const editing = draft.state === 'editing';

  const send = editing
    ? element('button', { type: 'button', class: 'compose-send', 'data-action': 'send-draft', title: 'Send (Ctrl+Enter)' },
      icon('send'), 'Send')
    : element('button', { type: 'button', class: 'compose-send', disabled: '' }, icon('send'), 'Sending');
  const saveState = element('button', {
    type: 'button', class: 'icon-button save-state', 'data-action': 'save-draft',
  }, icon('check'));
  const toolbar = element('div', { class: 'compose-toolbar', role: 'toolbar', 'aria-label': 'Draft actions' },
    send,
    toolButton('attach-file', 'paperclip', 'Attach', 'Attach files (or drop them here)'),
    toolButton('discard-draft', 'trash', 'Discard', 'Discard this draft'),
    element('span', { class: 'tool-group' },
      saveState,
      toolButton('close-composer', 'x', 'Close', 'Close (the draft is kept)')));

  const toggles = element('span', { class: 'compose-toggles' },
    element('button', { type: 'button', 'data-action': 'show-cc', title: 'Add copy recipients' }, 'Cc'),
    element('button', { type: 'button', 'data-action': 'show-bcc', title: 'Add hidden copy recipients' }, 'Bcc'));
  const to = composeRow('To', 'to', draft.to, toggles);
  const cc = composeRow('Cc', 'cc', draft.cc);
  const bcc = composeRow('Bcc', 'bcc', draft.bcc);
  cc.row.hidden = !draft.cc;
  bcc.row.hidden = !draft.bcc;
  const subject = composeRow('Subject', 'subject', draft.subject);
  for (const { input } of [to, cc, bcc]) {
    input.setAttribute('role', 'combobox');
    input.setAttribute('aria-autocomplete', 'list');
    input.setAttribute('aria-expanded', 'false');
    input.addEventListener('input', () => showSuggestions(input));
    input.addEventListener('keydown', handleSuggestionKey);
    input.addEventListener('blur', hideSuggestions);
  }
  const fields = element('div', { class: 'compose-fields' },
    element('div', { class: 'compose-row compose-from' },
      element('span', { class: 'compose-label' }, 'From'), element('span', {}, from)),
    to.row, cc.row, bcc.row, subject.row);

  const writeTab = element('button', {
    type: 'button', role: 'tab', 'aria-selected': 'true', 'data-action': 'show-write',
  }, 'Write');
  const previewTab = element('button', {
    type: 'button', role: 'tab', 'aria-selected': 'false', 'data-action': 'show-preview',
  }, 'Preview');
  const tabs = element('div', { class: 'compose-tabs', role: 'tablist', 'aria-label': 'Message text' },
    writeTab, previewTab, element('span', { class: 'compose-hint muted', title: MARKDOWN_HINT }, 'Markdown'));
  const body = element('textarea', {
    class: 'compose-body', name: 'body', spellcheck: 'true', 'aria-label': 'Message text',
    placeholder: 'Write your message. Markdown works: **bold**, *italic*, - lists.',
  });
  body.value = draft.body;
  const preview = element('div', { class: 'compose-preview', hidden: '' });
  const files = element('ul', { class: 'compose-files' }, ...draft.files.map((file) => filePill(file)));
  const fileInput = element('input', { type: 'file', multiple: '', hidden: '' });
  fileInput.addEventListener('change', () => {
    uploadFiles(fileInput.files);
    fileInput.value = '';
  });

  const root = element('div', { class: 'composer' }, toolbar, fields, tabs, body, preview, files, fileInput);
  const inputs = [to.input, cc.input, bcc.input, subject.input, body];
  if (!editing) {
    for (const input of inputs) input.readOnly = true;
  }
  root.addEventListener('input', (event) => {
    if (event.target.matches('.compose-row input, .compose-body')) markDirty();
  });
  root.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      sendDraft();
    } else if (event.key === 'Tab') {
      tabForward(event, inputs);
    }
  });
  return {
    draft,
    fresh,
    dirty: false,
    saving: null,
    error: null,
    timer: null,
    uploads: 0,
    sending: false,
    els: {
      root, toolbar, send, saveState, to: to.input, cc: cc.input, bcc: bcc.input,
      ccRow: cc.row, bccRow: bcc.row, subject: subject.input, body, preview, files,
      fileInput, writeTab, previewTab,
    },
  };
}

// Shows a problem on the composer's toolbar, on one line (the tooltip has all of it).
function showComposeError(text, current = composer) {
  if (!current) return;
  current.els.toolbar.querySelector('.reader-error')?.remove();
  if (!text) return;
  current.els.toolbar.querySelector('.tool-group')
    .before(element('span', { class: 'form-error reader-error', role: 'alert', title: text }, text));
}

// The save state, on an icon that never changes size: a check when saved, a spinner while
// saving, and red when saving failed (a click tries again).
function renderSaveState(current = composer) {
  if (!current || current !== composer) return;
  const button = current.els.saveState;
  let name = 'check';
  let label = 'Saved';
  if (current.error) {
    name = 'refresh';
    label = `Not saved: ${current.error}. Click to try again.`;
  } else if (current.saving) {
    name = 'refresh';
    label = 'Saving...';
  } else if (current.dirty) {
    label = 'Not saved yet';
  }
  button.replaceChildren(icon(name));
  button.title = label;
  button.setAttribute('aria-label', label);
  button.dataset.state = current.error ? 'failed' : '';
  button.classList.toggle('spinning', Boolean(current.saving) && !current.error);
  button.classList.toggle('pending', current.dirty && !current.saving && !current.error);
}

function markDirty() {
  if (!composer) return;
  composer.dirty = true;
  composer.fresh = false;
  renderSaveState();
  clearTimeout(composer.timer);
  const current = composer;
  composer.timer = setTimeout(() => saveDraft(current), SAVE_DELAY_MS);
}

function draftFields(current) {
  const { to, cc, bcc, subject, body } = current.els;
  return { to: to.value, cc: cc.value, bcc: bcc.value, subject: subject.value, body: body.value };
}

// Saves what was typed since the last save. One save at a time, in order. True once
// everything typed is saved.
async function saveDraft(current) {
  clearTimeout(current.timer);
  while (current.saving) await current.saving;
  if (!current.dirty) return current.error === null;
  current.dirty = false;
  current.saving = api('PUT', `/api/drafts/${current.draft.id}`, draftFields(current))
    .then(() => {
      current.error = null;
    })
    .catch((error) => {
      current.dirty = true;
      current.error = error.message;
    })
    .finally(() => {
      current.saving = null;
      renderSaveState(current);
    });
  renderSaveState(current);
  await current.saving;
  return current.error === null && !current.dirty;
}

// Takes the composer off the screen's books; the caller decides what happens to the draft.
function leaveComposer() {
  const current = composer;
  if (!current) return null;
  clearTimeout(current.timer);
  hideSuggestions();
  composer = null;
  return current;
}

// What the reader shows once the composer is gone: the message it was opened from, if any.
// Where one pane shows at a time, that is the list for a message started from the list.
function showReaderAfterComposer(closed) {
  if (onePane.matches && closed.from !== 'reader') setPane('list');
  if (!state.message) {
    state.messageId = null;
    markSelected();
    setPane('list');
  }
  renderReader();
  scheduleHistory();
}

// Keeps a closed draft: its last edits are saved and the server copies it to the Drafts
// folder. A draft opened here and never touched is thrown away instead.
async function finishDraft(current) {
  while (current.saving) await current.saving;
  if (current.draft.state !== 'editing') return;
  try {
    if (current.fresh) {
      await api('DELETE', `/api/drafts/${current.draft.id}`);
    } else {
      await api('POST', `/api/drafts/${current.draft.id}/close`,
        current.dirty ? draftFields(current) : undefined);
    }
  } catch (error) {
    showToast(`The draft could not be saved: ${error.message}`, {
      failed: true,
      buttons: [{ label: 'Open draft', run: (event) => reopenDraft(current.draft.id, event) }],
    });
  }
}

function closeComposer() {
  const current = leaveComposer();
  if (!current) return;
  showReaderAfterComposer(current);
  finishDraft(current);
}

function focusComposer(current, kind) {
  const { to, body } = current.els;
  const toFirst = kind !== 'reply' && !to.value.trim();
  // One writes above the quote and the signature, also when getting there with Tab later. In
  // a draft opened again to fill in its recipients, that is after what was written so far.
  const caret = toFirst && kind === 'edit'
    ? body.value.search(/\n+(?:-- \n|-{10} Forwarded message |.+ wrote:\n>)|$/)
    : 0;
  body.setSelectionRange(caret, caret);
  if (toFirst) {
    to.focus();
    return;
  }
  body.focus();
  body.scrollTop = 0;
}

function openComposer(draft, { fresh = false, kind = 'edit' } = {}) {
  if (!view) return;
  const previous = leaveComposer();
  if (previous) finishDraft(previous);
  composer = buildComposer(draft, fresh);
  // The pane to go back to: the message being answered, or the list.
  composer.from = previous?.from ?? (view.root.dataset.view === 'reader' && state.message ? 'reader' : 'list');
  view.reader.replaceChildren(composer.els.root);
  setPane('reader');
  renderSaveState();
  if (draft.error) showComposeError(`Not sent: ${draft.error}`);
  else if (draft.state !== 'editing') showComposeError('This message is being sent.');
  focusComposer(composer, kind);
  loadContacts();
}

// Starts a draft: a new message (with fields filled in ahead, from a mailto: link), or a
// reply or forward of the open message.
async function startDraft(kind, fields = {}) {
  if (!view) return;
  const request = { account: view.accountId, kind, ...fields };
  if (kind !== 'new') {
    const message = state.message;
    if (!message) return;
    request.message = message.id;
    request.date_text = formatFullDate(message.date);
  }
  let draft;
  try {
    draft = await api('POST', '/api/drafts', request);
  } catch (error) {
    if (kind === 'new') showToast(`Could not start a message: ${error.message}`, { failed: true });
    else showReaderError(`Could not start the ${kind === 'forward' ? 'forward' : 'reply'}: ${error.message}`);
    return;
  }
  openComposer(draft, { fresh: true, kind: kind === 'reply_all' ? 'reply' : kind });
}

// A message of the Drafts folder: opened in the composer to carry on writing.
async function editDraftMessage(id) {
  Object.assign(state, { messageId: id, message: null });
  markSelected();
  let draft;
  try {
    draft = await api('POST', `/api/messages/${id}/edit`);
  } catch (error) {
    if (state.messageId === id && !composer) {
      view?.reader.replaceChildren(element('p', { class: 'form-error reader-empty' }, error.message));
      setPane('reader');
    }
    return;
  }
  if (state.messageId === id) openComposer(draft);
}

// Opens a draft by id (after an undo, or a send that failed), switching account if needed.
async function reopenDraft(id, event) {
  event?.currentTarget?.closest('.toast')?.remove();
  let draft;
  try {
    draft = await api('GET', `/api/drafts/${id}`);
  } catch (error) {
    showToast(`Could not open the draft: ${error.message}`, { failed: true });
    return;
  }
  showDraft(draft);
}

function showDraft(draft) {
  if (state.activeId !== draft.account_id) setActive(draft.account_id);
  openComposer(draft);
}

async function discardDraft() {
  const current = composer;
  if (!current) return;
  if (!current.fresh && !confirm('Discard this draft? It is deleted from the Drafts folder too.')) return;
  leaveComposer();
  showReaderAfterComposer(current);
  while (current.saving) await current.saving;
  try {
    await api('DELETE', `/api/drafts/${current.draft.id}`);
  } catch (error) {
    showToast(`Could not discard the draft: ${error.message}`, { failed: true });
  }
}

// Write and Preview: the preview is the HTML the recipients get, made by the server.
async function showTab(name) {
  const current = composer;
  if (!current) return;
  const { body, preview, writeTab, previewTab } = current.els;
  writeTab.setAttribute('aria-selected', String(name === 'write'));
  previewTab.setAttribute('aria-selected', String(name === 'preview'));
  body.hidden = name !== 'write';
  preview.hidden = name !== 'preview';
  if (name === 'write') {
    body.focus();
    return;
  }
  preview.replaceChildren();
  let html;
  try {
    ({ html } = await api('POST', '/api/markdown', { text: body.value }));
  } catch (error) {
    preview.replaceChildren(element('p', { class: 'form-error' }, error.message));
    return;
  }
  // Cleaned by the server (ammonia): no scripts, styles or event handlers get through.
  preview.innerHTML = html;
}

function showAddressRow(name) {
  if (!composer) return;
  const row = name === 'cc' ? composer.els.ccRow : composer.els.bccRow;
  row.hidden = false;
  row.querySelector('input').focus();
}

// Sending

// Shows the undo toast, counting down, then waits for the server's word on the send.
function trackSend(draft, undoMs) {
  const deadline = Date.now() + undoMs;
  sends.get(draft.id)?.toast.remove();
  const toast = showToast('', { buttons: [{ label: 'Undo', run: () => undoSend(draft.id) }] });
  const entry = { toast, timer: null };
  sends.set(draft.id, entry);
  const tick = () => {
    const left = Math.ceil((deadline - Date.now()) / 1000);
    if (left > 0) {
      entry.toast.querySelector('.toast-text').textContent = `Sending in ${left} s`;
      entry.timer = setTimeout(tick, 250);
    } else {
      entry.toast = updateToast(entry.toast, 'Sending...');
    }
  };
  tick();
}

async function sendDraft() {
  const current = composer;
  if (!current || current.sending || current.draft.state !== 'editing') return;
  if (current.uploads > 0) {
    showComposeError('Wait until the files are attached.', current);
    return;
  }
  current.sending = true;
  current.els.send.disabled = true;
  showComposeError('', current);
  let queued = null;
  try {
    if (!(await saveDraft(current))) throw new Error(`The draft could not be saved: ${current.error}`);
    queued = await api('POST', `/api/drafts/${current.draft.id}/send`);
  } catch (error) {
    current.sending = false;
    current.els.send.disabled = false;
    showComposeError(error.message, current);
    return;
  }
  if (composer === current) {
    leaveComposer();
    showReaderAfterComposer(current);
  }
  trackSend(current.draft, queued.undo_ms);
}

async function undoSend(id) {
  const entry = sends.get(id);
  if (!entry) return;
  clearTimeout(entry.timer);
  let draft;
  try {
    draft = await api('POST', `/api/drafts/${id}/undo`);
  } catch (error) {
    entry.toast = updateToast(entry.toast, `Could not undo: ${error.message}`, { failed: true });
    return;
  }
  sends.delete(id);
  entry.toast?.remove();
  showDraft(draft);
}

// The server sent a draft, or gave up on it (it is a draft again, with the reason).
function applySendResult(event) {
  const entry = sends.get(event.draft_id);
  if (entry) clearTimeout(entry.timer);
  sends.delete(event.draft_id);
  if (event.error) {
    const options = {
      failed: true,
      buttons: [{ label: 'Open draft', run: (click) => reopenDraft(event.draft_id, click) }],
    };
    const text = `Not sent: ${event.error}`;
    // Shown even if the user dismissed the countdown: the message did not go.
    if (entry?.toast.isConnected) updateToast(entry.toast, text, options);
    else showToast(text, options);
  } else if (entry) {
    updateToast(entry.toast, 'Message sent.', { timeout: SENT_TOAST_MS });
  }
}

// Files

async function uploadFile(current, file) {
  current.uploads += 1;
  current.fresh = false;
  const pill = filePill({ filename: file.name, size: file.size }, true);
  current.els.files.append(pill);
  try {
    const saved = await api('POST', `/api/drafts/${current.draft.id}/files`, file, {
      'Content-Type': file.type || 'application/octet-stream',
      'X-Filename': encodeURIComponent(file.name),
    });
    current.draft.files.push(saved);
    pill.replaceWith(filePill(saved));
  } catch (error) {
    pill.remove();
    showComposeError(`Could not attach ${file.name}: ${error.message}`, current);
  } finally {
    current.uploads -= 1;
  }
}

function uploadFiles(files) {
  const current = composer;
  if (!current || current.draft.state !== 'editing') return;
  for (const file of files) {
    if (file.size > MAX_UPLOAD_BYTES) {
      showComposeError(`${file.name} is over 25 MB, too big to attach.`, current);
    } else {
      uploadFile(current, file);
    }
  }
}

async function removeFile(id) {
  const current = composer;
  if (!current) return;
  const pill = current.els.files.querySelector(`[data-file-id="${id}"]`);
  pill?.classList.add('loading');
  try {
    await api('DELETE', `/api/drafts/${current.draft.id}/files/${id}`);
  } catch (error) {
    pill?.classList.remove('loading');
    showComposeError(`Could not remove the file: ${error.message}`, current);
    return;
  }
  current.draft.files = current.draft.files.filter((file) => file.id !== id);
  pill?.remove();
}

function isFileDrag(event) {
  return Boolean(event.dataTransfer?.types.includes('Files'));
}

function overComposer(event) {
  return Boolean(composer && event.target instanceof Node && composer.els.root.contains(event.target)
    && composer.draft.state === 'editing');
}

// Address suggestions: as an address is typed, matching people from the user's mail.

// The entry the caret is in: from the separator before it to the one after.
function addressEntry(input) {
  const { value } = input;
  const caret = input.selectionStart ?? value.length;
  let start = 0;
  let quoted = false;
  let angle = false;
  for (let index = 0; index < caret; index += 1) {
    const character = value[index];
    if (character === '"') quoted = !quoted;
    else if (!quoted && character === '<') angle = true;
    else if (!quoted && character === '>') angle = false;
    else if (!quoted && !angle && (character === ',' || character === ';')) start = index + 1;
  }
  const rest = value.slice(caret).search(/[,;]/);
  const end = rest === -1 ? value.length : caret + rest;
  return { start, end, text: value.slice(start, end).trim() };
}

// The addresses already in the draft's address fields, lowercased.
function addressesInDraft() {
  const found = new Set();
  for (const input of [composer.els.to, composer.els.cc, composer.els.bcc]) {
    for (const match of input.value.matchAll(/[^\s<>,;"]+@[^\s<>,;"]+/g)) found.add(match[0].toLowerCase());
  }
  return found;
}

// Contacts whose address, name, or a word of the name starts with `text`, then those that
// contain it, in the server's order (people written to first).
function matchContacts(text) {
  const needle = text.toLowerCase();
  if (!needle) return [];
  const taken = addressesInDraft();
  const starting = [];
  const containing = [];
  for (const contact of contacts) {
    const email = contact.email.toLowerCase();
    const name = contact.name.toLowerCase();
    if (taken.has(email)) continue;
    if (email.startsWith(needle) || name.startsWith(needle)
      || name.split(/\s+/).some((word) => word.startsWith(needle))) {
      starting.push(contact);
      if (starting.length === MAX_SUGGESTIONS) break;
    } else if (email.includes(needle) || name.includes(needle)) {
      containing.push(contact);
    }
  }
  return [...starting, ...containing].slice(0, MAX_SUGGESTIONS);
}

function hideSuggestions() {
  if (!suggest) return;
  suggest.list.remove();
  suggest.input.removeAttribute('aria-controls');
  suggest.input.removeAttribute('aria-activedescendant');
  suggest.input.setAttribute('aria-expanded', 'false');
  suggest = null;
}

function markSuggestion(index) {
  suggest.index = index;
  suggest.list.querySelectorAll('li').forEach((item, position) => {
    item.setAttribute('aria-selected', String(position === index));
    if (position === index) {
      suggest.input.setAttribute('aria-activedescendant', item.id);
      item.scrollIntoView({ block: 'nearest' });
    }
  });
}

function showSuggestions(input) {
  hideSuggestions();
  const entry = addressEntry(input);
  // Once the entry has an address in angle brackets it is complete.
  if (entry.text.includes('<')) return;
  const items = matchContacts(entry.text);
  if (items.length === 0) return;
  const list = element('ul', { class: 'suggestions', role: 'listbox', id: 'compose-suggestions' },
    ...items.map((contact, index) => element('li', { role: 'option', id: `compose-suggestion-${index}` },
      element('span', { class: 'suggestion-name' }, contact.name || contact.email),
      contact.name ? element('span', { class: 'muted' }, contact.email) : null)));
  // Pressing on a suggestion would take the focus from the field (and hide the list): it
  // is picked on mousedown, before that happens.
  list.addEventListener('mousedown', (event) => {
    event.preventDefault();
    const item = event.target.closest('li');
    if (item) pickSuggestion([...list.children].indexOf(item));
  });
  input.closest('.compose-row').append(list);
  input.setAttribute('aria-controls', list.id);
  input.setAttribute('aria-expanded', 'true');
  suggest = { input, list, items, index: 0, start: entry.start, end: entry.end };
  markSuggestion(0);
}

// How a contact is written in an address field: "Ann Lee <ann@x.org>".
function contactText(contact) {
  if (!contact.name) return contact.email;
  const name = /[",;<>@()[\]:\\.]/.test(contact.name)
    ? `"${contact.name.replace(/["\\]/g, '\\$&')}"`
    : contact.name;
  return `${name} <${contact.email}>`;
}

function pickSuggestion(index) {
  if (!suggest) return;
  const { input, items, start, end } = suggest;
  const contact = items[index];
  if (!contact) return;
  const before = input.value.slice(0, start);
  const after = input.value.slice(end).replace(/^\s*[,;]?\s*/, '');
  const inserted = `${before && !before.endsWith(' ') ? ' ' : ''}${contactText(contact)}, `;
  input.value = before + inserted + after;
  const caret = (before + inserted).length;
  input.setSelectionRange(caret, caret);
  hideSuggestions();
  markDirty();
}

function handleSuggestionKey(event) {
  if (!suggest || suggest.input !== event.target) return;
  const count = suggest.items.length;
  switch (event.key) {
    case 'ArrowDown':
      markSuggestion((suggest.index + 1) % count);
      break;
    case 'ArrowUp':
      markSuggestion((suggest.index - 1 + count) % count);
      break;
    case 'Enter':
      if (event.ctrlKey || event.metaKey) return;
      pickSuggestion(suggest.index);
      break;
    case 'Tab':
      if (event.shiftKey) return;
      pickSuggestion(suggest.index);
      break;
    case 'Escape':
      hideSuggestions();
      break;
    default:
      return;
  }
  event.preventDefault();
  event.stopPropagation();
}

// Leaving the page

// A tab closing (or reloading) with the composer open: its last edits go to the server in
// one request that outlives the page. A draft never touched is thrown away, unless the page
// is only being put aside (bfcache) and may come back.
function handlePageHide(event) {
  const current = composer;
  if (!current || current.draft.state !== 'editing') return;
  const path = `/api/drafts/${current.draft.id}`;
  const options = { credentials: 'same-origin', keepalive: true };
  if (current.fresh) {
    if (!event.persisted) fetch(path, { ...options, method: 'DELETE' });
    return;
  }
  const fields = current.dirty || current.saving ? draftFields(current) : null;
  fetch(`${path}/close`, fields
    ? { ...options, method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(fields) }
    : { ...options, method: 'POST' });
}

// Files still uploading, or a draft the server would not save, would be lost: the browser
// asks before leaving.
function warnBeforeUnload(event) {
  if (composer && (composer.uploads > 0 || composer.error)) event.preventDefault();
}

// mailto: links

// Asks the browser to open mailto: links here. It shows its own confirmation.
function registerMailto() {
  if (!navigator.registerProtocolHandler) {
    dom.settingsStatus.textContent = 'This browser cannot open email links in a web page.';
    return;
  }
  try {
    navigator.registerProtocolHandler('mailto', `${location.origin}/?mailto=%s`);
    dom.settingsStatus.textContent = 'Your browser asks you to confirm (it may be at the top of the window).';
  } catch (error) {
    dom.settingsStatus.textContent = `The browser refused: ${error.message}`;
  }
}

function decodeMailtoPart(text) {
  try {
    return decodeURIComponent(text);
  } catch {
    return text;
  }
}

// The fields of a mailto: link (RFC 6068). A + is a plus there, not a space.
function parseMailto(link) {
  if (!/^mailto:/i.test(link)) return null;
  const rest = link.slice('mailto:'.length);
  const mark = rest.indexOf('?');
  const path = mark === -1 ? rest : rest.slice(0, mark);
  const query = mark === -1 ? '' : rest.slice(mark + 1);
  const fields = { to: decodeMailtoPart(path), cc: '', bcc: '', subject: '', body: '' };
  for (const pair of query.split('&')) {
    const equals = pair.indexOf('=');
    if (equals === -1) continue;
    const name = pair.slice(0, equals).toLowerCase();
    const text = decodeMailtoPart(pair.slice(equals + 1));
    if (name === 'to' || name === 'cc' || name === 'bcc') {
      fields[name] = [fields[name], text].filter(Boolean).join(', ');
    } else if (name === 'subject' || name === 'body') {
      fields[name] = text;
    }
  }
  return fields;
}

// A mailto: link the browser opened this page with, taken off the address bar so a reload
// does not start another message.
function takeMailtoLink() {
  const link = new URLSearchParams(location.search).get('mailto');
  if (link === null) return null;
  history.replaceState(null, '', location.pathname);
  return parseMailto(link);
}

// Wiring

function closeSwitcher() {
  dom.switcher.open = false;
}

// Runs the action `name`, of the button `target` when a click asked for it.
function runAction(name, target = null) {
  switch (name) {
    case 'add-account': openAccountDialog(null); break;
    case 'edit-account': openAccountDialog(activeAccount()); break;
    case 'rules': openRulesDialog(); break;
    case 'make-rule': if (state.message) openRuleDialog({ message: state.message }); break;
    case 'notifications': openNotifyDialog(); break;
    case 'settings': openSettingsDialog(); break;
    case 'toggle-seen':
      if (state.message) setFlag(state.message.id, 'seen', !state.message.seen);
      break;
    case 'toggle-star':
      if (state.message) setFlag(state.message.id, 'flagged', !state.message.flagged);
      break;
    case 'archive': archiveMessage(); break;
    case 'delete': deleteMessage(); break;
    case 'trust-sender': trustSender(); break;
    case 'refresh': requestSync(); break;
    case 'show-images':
      state.showImages = true;
      renderReader();
      break;
    case 'mark-folder-read': markFolderRead(); break;
    case 'empty-folder': emptyFolder(); break;
    case 'new-folder': openFolderDialog(); break;
    case 'folder-menu': openFolderMenu(target); break;
    case 'new-subfolder':
    case 'rename-folder':
    case 'delete-folder': runFolderAction(name); break;
    case 'color-folder': colorFolder(target.dataset.color); break;
    case 'show-headers': showHeaders(); break;
    case 'unsubscribe': openUnsubscribeDialog(); break;
    case 'image-menu': {
      const anchor = view?.reader.querySelector('.images-tool');
      if (anchor && state.message) toggleToolMenu(anchor, 'Remote images', imageItems(state.message));
      break;
    }
    case 'more-menu': {
      const anchor = view?.reader.querySelector('.more-tool');
      if (anchor && state.message) toggleToolMenu(anchor, 'More actions', moreItems(anchor.closest('.reader-toolbar')));
      break;
    }
    case 'toggle-previews': togglePreviews(); break;
    case 'search-scope': toggleSearchScope(); break;
    case 'show-new':
      view.listPane.scrollTop = 0;
      loadFirstPage();
      break;
    case 'show-folders': setPane('folders'); break;
    case 'show-list': setPane('list'); break;
    case 'expand-sender': view?.reader.querySelector('.reader-sender')?.classList.toggle('expanded'); break;
    case 'compose': startDraft('new'); break;
    case 'reply': startDraft('reply'); break;
    case 'reply-all': startDraft('reply_all'); break;
    case 'forward': startDraft('forward'); break;
    case 'send-draft': sendDraft(); break;
    case 'attach-file': composer?.els.fileInput.click(); break;
    case 'discard-draft': discardDraft(); break;
    case 'close-composer': closeComposer(); break;
    case 'save-draft': if (composer) saveDraft(composer); break;
    case 'show-write': showTab('write'); break;
    case 'show-preview': showTab('preview'); break;
    case 'show-cc': showAddressRow('cc'); break;
    case 'show-bcc': showAddressRow('bcc'); break;
    case 'register-mailto': registerMailto(); break;
    default: break;
  }
}

// Single-key shortcuts, like other mail clients: c writes a new message, the others act on
// the open one. Ignored while typing, while writing, or with a dialog open.
function handleShortcut(event) {
  if (event.ctrlKey || event.metaKey || event.altKey || !view || composer) return;
  if (event.target instanceof Element
    && event.target.closest('input, textarea, select, [contenteditable]')) return;
  if (document.querySelector('dialog[open]')) return;
  if (event.key === '/') {
    event.preventDefault();
    view.searchInput.focus();
    return;
  }
  const actions = state.message
    ? {
      c: 'compose', e: 'archive', '#': 'delete', Delete: 'delete', s: 'toggle-star',
      u: 'toggle-seen', r: 'reply', a: 'reply-all', f: 'forward',
    }
    : { c: 'compose' };
  const action = actions[event.key];
  if (!action) return;
  event.preventDefault();
  runAction(action);
}

// Drag and drop: a message row dropped on a folder moves there, as Move to... does.

// The drag in progress ({ id, from }), since the drop's data cannot be read until the drop.
let dragged = null;
// The folder link highlighted under the pointer.
let dropTarget = null;

function markDropTarget(link) {
  if (dropTarget === link) return;
  dropTarget?.classList.remove('drop-target');
  dropTarget = link;
  dropTarget?.classList.add('drop-target');
}

// The folder link under the pointer that the dragged message can go to: any folder of the
// sidebar but the one it is in.
function dropFolder(event) {
  if (dragged === null || !(event.target instanceof Element)) return null;
  const link = event.target.closest('.folder-link[data-folder-id]');
  return link && Number(link.dataset.folderId) !== dragged.from ? link : null;
}

// What follows the pointer: the subject in a small pill, rather than a picture of the
// whole row. It must be on the page when the drag starts, and can go straight after.
function dragLabel(message) {
  const label = element('div', { class: 'drag-label' },
    icon('mail'), element('span', {}, message.subject || '(no subject)'));
  document.body.append(label);
  setTimeout(() => label.remove(), 0);
  return label;
}

function handleDragStart(event) {
  const row = event.target instanceof Element ? event.target.closest('.message-row') : null;
  if (!row) return;
  // No folder to drop on beside the list: a long press would only pick the row up.
  if (onePane.matches) {
    event.preventDefault();
    return;
  }
  const message = listedMessages().find((listed) => listed.id === Number(row.dataset.messageId));
  const from = message ? folderOf(message.id) : null;
  if (from === null) {
    event.preventDefault();
    return;
  }
  dragged = { id: message.id, from };
  // Drop the link's own data (its URL), so the row cannot be dropped as a link elsewhere.
  event.dataTransfer.clearData();
  event.dataTransfer.setData('application/x-rsmail-message', String(message.id));
  event.dataTransfer.effectAllowed = 'move';
  event.dataTransfer.setDragImage(dragLabel(message), 14, 14);
  row.classList.add('dragging');
}

function handleDragOver(event) {
  if (isFileDrag(event)) {
    // A file dropped anywhere else would make the browser leave the page to open it, so
    // the drop is refused outside the composer.
    event.preventDefault();
    const over = overComposer(event);
    event.dataTransfer.dropEffect = over ? 'copy' : 'none';
    composer?.els.root.classList.toggle('drop-files', over);
    return;
  }
  const link = dropFolder(event);
  markDropTarget(link);
  if (!link) return;
  // Allowing the drop is what makes the pointer show a move rather than "no".
  event.preventDefault();
  event.dataTransfer.dropEffect = 'move';
}

function handleDragLeave(event) {
  if (dropTarget && !dropTarget.contains(event.relatedTarget)) markDropTarget(null);
  if (composer && !composer.els.root.contains(event.relatedTarget)) {
    composer.els.root.classList.remove('drop-files');
  }
}

function endDrag() {
  if (dragged) view?.list.querySelector(`.message-row[data-message-id="${dragged.id}"]`)?.classList.remove('dragging');
  markDropTarget(null);
  dragged = null;
}

function handleDrop(event) {
  if (isFileDrag(event)) {
    event.preventDefault();
    composer?.els.root.classList.remove('drop-files');
    if (overComposer(event)) uploadFiles(event.dataTransfer.files);
    return;
  }
  const link = dropFolder(event);
  if (!link) return;
  event.preventDefault();
  const { id, from } = dragged;
  endDrag();
  // The list may have changed under the drag (it cannot by a click, but to be sure).
  if (folderOf(id) === from) relocateMessage(id, Number(link.dataset.folderId), { toss: false });
}

function handleClick(event) {
  const target = event.target.closest(
    '[data-action], [data-account-id], [data-folder-id], [data-message-id], [data-section], [data-delete-id], [data-seen-id]',
  );
  if (!target) {
    if (!dom.switcher.contains(event.target)) closeSwitcher();
    if (toolMenu && !toolMenu.menu.contains(event.target)) closeToolMenu();
    return;
  }
  event.preventDefault();
  closeSwitcher();
  // A pick in a toolbar menu closes it; so does a click outside (which lands on its
  // layer, and does nothing else). Its own button toggles it.
  if (toolMenu && !toolMenu.anchor.contains(target)) closeToolMenu();
  const { accountId, folderId, messageId, section, deleteId, seenId, action } = target.dataset;
  if (section) downloadAttachment(section);
  else if (deleteId) deleteById(Number(deleteId));
  else if (seenId) toggleSeenById(Number(seenId));
  else if (accountId) setActive(Number(accountId));
  else if (folderId) selectFolder(Number(folderId));
  else if (messageId) openMessage(Number(messageId));
  else runAction(action, target);
}

// Hovering the name types it out, r(eal)s(nappy)mail(!), with a typist's uneven rhythm:
// the hidden letters are typed (the "nappy" in one fast burst, so the word feels snappy),
// and the caret steps over the "s" and "mail" as if with the right arrow key. Leaving takes
// it all back the same way, with backspace and the left arrow. Mouse, pen or keyboard
// focus only: a tap on a phone would leave it typed out.
function setUpBrandTyping() {
  const brand = document.querySelector('.brand');
  if (!brand) return;
  // Every letter after the "r", in order. The ones always shown are stepped over, not typed.
  const keys = [...brand.querySelectorAll('.brand-fill > span, .brand-fixed')];
  const fixed = new Set(brand.querySelectorAll('.brand-fixed'));
  const burst = new Set(brand.querySelectorAll('.brand-burst > span'));
  const caret = element('span', { class: 'brand-caret', 'aria-hidden': 'true' });
  const still = window.matchMedia('(prefers-reduced-motion: reduce)');
  // How many letters the caret is past.
  let shown = 0;
  let target = 0;
  let timer = null;

  // The caret sits after the last letter it passed, or after the "r" when none.
  const placeCaret = () => {
    if (shown > 0) keys[shown - 1].after(caret);
    else keys[0].before(caret);
  };
  // The wait before the next key. Typing is quick and uneven, and "nappy" more than twice as
  // quick and nearly even, a word the fingers know; the arrow key is a little slower and
  // steadier, and the hand pauses when it moves between the letters and the arrow key.
  const forwardDelay = () => {
    const key = keys[shown];
    const arrow = fixed.has(key);
    const switching = shown > 0 && arrow !== fixed.has(keys[shown - 1]);
    let pace;
    if (arrow) pace = 70 + Math.random() * 30;
    else if (burst.has(key)) pace = 24 + Math.random() * 14;
    else pace = 47 + Math.random() * 60;
    return pace + (switching ? 100 : 0);
  };
  const step = () => {
    if (shown === target) {
      // Done: after typing, the caret blinks for as long as the name is hovered (or
      // focused); after erasing, it goes.
      if (target === 0) caret.remove();
      else caret.classList.add('idle');
      return;
    }
    const forward = shown < target;
    if (forward) {
      if (!fixed.has(keys[shown])) keys[shown].classList.add('typed');
      shown += 1;
    } else {
      // Backspace, or the left arrow over a letter that stays (removing nothing).
      shown -= 1;
      keys[shown].classList.remove('typed');
    }
    placeCaret();
    timer = setTimeout(step, forward ? forwardDelay() : 30);
  };
  const typeTo = (count) => {
    clearTimeout(timer);
    target = count;
    if (count === 0 && shown === 0) {
      caret.remove();
      return;
    }
    if (still.matches) {
      keys.forEach((key, index) => key.classList.toggle('typed', index < count && !fixed.has(key)));
      shown = count;
      caret.remove();
      return;
    }
    caret.classList.remove('idle');
    placeCaret();
    timer = setTimeout(step, target > shown ? forwardDelay() : 80);
  };
  const byPointer = (event) => event.pointerType === 'mouse' || event.pointerType === 'pen';
  brand.addEventListener('pointerenter', (event) => {
    if (byPointer(event)) typeTo(keys.length);
  });
  brand.addEventListener('pointerleave', (event) => {
    if (byPointer(event) && !brand.matches(':focus-visible')) typeTo(0);
  });
  brand.addEventListener('focus', () => {
    if (brand.matches(':focus-visible')) typeTo(keys.length);
  });
  brand.addEventListener('blur', () => {
    if (!brand.matches(':hover')) typeTo(0);
  });
}

// The server accepts changes and live updates only from RSMAIL_PUBLIC_URL. Opened at another
// address (127.0.0.1 instead of localhost, a tunnel on another port), the page would
// load but fail in confusing ways, so say so up front.
function checkOrigin() {
  const expected = document.querySelector('meta[name="rsmail-origin"]')?.content;
  if (!expected || expected === location.origin) return;
  const warning = document.getElementById('origin-warning');
  const link = element('a', { href: expected + location.pathname }, expected);
  warning.replaceChildren(
    `This page is open at ${location.origin}, but rsmail is set up for `, link,
    ' (RSMAIL_PUBLIC_URL). Here, live updates and changes are refused. Open ', link.cloneNode(true),
    ' instead, or change RSMAIL_PUBLIC_URL.');
  warning.hidden = false;
}

function toggleTheme() {
  const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
  localStorage.setItem(THEME_KEY, next);
  applyTheme();
}

document.addEventListener('DOMContentLoaded', () => {
  dom = {
    content: document.getElementById('content'),
    switcher: document.getElementById('account-switcher'),
    current: document.getElementById('account-current'),
    menu: document.getElementById('account-menu'),
    accountsEnd: document.getElementById('accounts-end'),
    editItem: document.getElementById('edit-account-item'),
    rulesItem: document.getElementById('rules-item'),
    notifyItem: document.getElementById('notify-item'),
    dialog: document.getElementById('account-dialog'),
    dialogTitle: document.getElementById('account-dialog-title'),
    form: document.getElementById('account-form'),
    formError: document.getElementById('account-error'),
    passwordHint: document.getElementById('password-hint'),
    saveButton: document.getElementById('account-save'),
    deleteButton: document.getElementById('account-delete'),
    settingsDialog: document.getElementById('settings-dialog'),
    settingsForm: document.getElementById('settings-form'),
    settingsError: document.getElementById('settings-error'),
    settingsStatus: document.getElementById('settings-status'),
    settingsSave: document.getElementById('settings-save'),
    notifyDialog: document.getElementById('notify-dialog'),
    notifyTitle: document.getElementById('notify-dialog-title'),
    notifyForm: document.getElementById('notify-form'),
    notifyStatus: document.getElementById('notify-status'),
    notifySave: document.getElementById('notify-save'),
    ntfyFields: document.getElementById('ntfy-fields'),
    ntfyTest: document.getElementById('ntfy-test'),
    desktopState: document.getElementById('desktop-state'),
    desktopAllow: document.getElementById('desktop-allow'),
    desktopToggle: document.getElementById('desktop-toggle'),
    desktopToggleLabel: document.getElementById('desktop-toggle-label'),
    statusBar: document.getElementById('statusbar'),
    statusBarText: document.getElementById('statusbar-text'),
    statusBarWork: document.getElementById('statusbar-work'),
    headersDialog: document.getElementById('headers-dialog'),
    headersSubject: document.getElementById('headers-subject'),
    headersText: document.getElementById('headers-text'),
    headersCopy: document.getElementById('headers-copy'),
    unsubscribeDialog: document.getElementById('unsubscribe-dialog'),
    unsubscribeTitle: document.getElementById('unsubscribe-dialog-title'),
    unsubscribeText: document.getElementById('unsubscribe-text'),
    unsubscribeConfirm: document.getElementById('unsubscribe-confirm'),
    folderDialog: document.getElementById('folder-dialog'),
    folderTitle: document.getElementById('folder-dialog-title'),
    folderForm: document.getElementById('folder-form'),
    folderError: document.getElementById('folder-error'),
    folderSave: document.getElementById('folder-save'),
    folderDeleteDialog: document.getElementById('folder-delete-dialog'),
    folderDeleteTitle: document.getElementById('folder-delete-title'),
    folderDeleteText: document.getElementById('folder-delete-text'),
    folderDeleteError: document.getElementById('folder-delete-error'),
    folderDeleteConfirm: document.getElementById('folder-delete-confirm'),
    ruleDialog: document.getElementById('rule-dialog'),
    ruleTitle: document.getElementById('rule-dialog-title'),
    ruleForm: document.getElementById('rule-form'),
    ruleWhen: document.getElementById('rule-when'),
    ruleConditions: document.getElementById('rule-conditions'),
    ruleAdd: document.getElementById('rule-add'),
    ruleApply: document.getElementById('rule-apply'),
    ruleError: document.getElementById('rule-error'),
    ruleManage: document.getElementById('rule-manage'),
    ruleUp: document.getElementById('rule-up'),
    ruleDown: document.getElementById('rule-down'),
    rulePlace: document.getElementById('rule-place'),
    ruleSave: document.getElementById('rule-save'),
    rulesDialog: document.getElementById('rules-dialog'),
    rulesTitle: document.getElementById('rules-dialog-title'),
    ruleList: document.getElementById('rule-list'),
    rulesStatus: document.getElementById('rules-status'),
  };
  document.addEventListener('click', handleClick);
  document.addEventListener('dragstart', handleDragStart);
  // Entering a folder highlights it at once; dragover then repeats while the pointer stays.
  document.addEventListener('dragenter', handleDragOver);
  document.addEventListener('dragover', handleDragOver);
  document.addEventListener('dragleave', handleDragLeave);
  document.addEventListener('drop', handleDrop);
  document.addEventListener('dragend', endDrag);
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && toolMenu) {
      const { anchor } = toolMenu;
      closeToolMenu();
      anchor.focus();
    } else if (event.key === 'Escape') {
      closeSwitcher();
    } else {
      handleShortcut(event);
    }
  });
  window.addEventListener('popstate', handlePopState);
  onePane.addEventListener('change', scheduleHistory);
  onePage.addEventListener('change', refitBody);
  // Dialogs and the account switcher are layers for Back too, however they open or close.
  const overlays = new MutationObserver(scheduleHistory);
  for (const overlay of [...document.querySelectorAll('dialog'), dom.switcher]) {
    overlays.observe(overlay, { attributeFilter: ['open'] });
  }
  window.visualViewport?.addEventListener('resize', fitKeyboard);
  // A menu placed under its button would be left behind.
  window.addEventListener('resize', closeToolMenu);
  document.getElementById('theme-toggle').addEventListener('click', toggleTheme);
  document.getElementById('account-cancel').addEventListener('click', closeAccountDialog);
  dom.deleteButton.addEventListener('click', deleteAccount);
  dom.form.addEventListener('submit', saveAccount);
  dom.form.elements.email.addEventListener('change', prefillGmail);
  dom.settingsForm.addEventListener('submit', submitSettings);
  document.getElementById('settings-cancel').addEventListener('click', () => dom.settingsDialog.close());
  document.getElementById('headers-close').addEventListener('click', () => dom.headersDialog.close());
  dom.headersCopy.addEventListener('click', copyHeaders);
  dom.headersDialog.addEventListener('close', () => {
    headersFor = null;
    dom.headersCopy.textContent = 'Copy';
  });
  document.getElementById('unsubscribe-cancel').addEventListener('click', () => dom.unsubscribeDialog.close());
  dom.unsubscribeConfirm.addEventListener('click', confirmUnsubscribe);
  dom.unsubscribeDialog.addEventListener('close', () => {
    unsubscribeFor = null;
  });
  setUpFolders();
  setUpRules();
  setUpNotifications();
  window.addEventListener('pagehide', handlePageHide);
  window.addEventListener('beforeunload', warnBeforeUnload);
  reducedMotion.addEventListener('change', renderSpinner);
  checkOrigin();
  setUpBrandTyping();
  const mailto = takeMailtoLink();
  // Settings first: they decide the layout the mail view is built with.
  loadSettings().then(loadAccounts).then(() => {
    if (mailto) startDraft('new', mailto);
  });
  connectLive();
});
