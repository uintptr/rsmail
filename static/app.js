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
// 'off' when the user turned browser notifications off on this device.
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

async function api(method, path, body) {
  const options = { method, credentials: 'same-origin' };
  if (body !== undefined) {
    options.headers = { 'Content-Type': 'application/json' };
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
  return response.status === 204 || response.status === 202 ? null : response.json();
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

function formatSize(bytes) {
  // Attachments are base64 on the wire, about 4/3 of their real size.
  const size = bytes * 0.75;
  if (size < 1024) return `${Math.round(size)} B`;
  if (size < 1024 * 1024) return `${Math.round(size / 1024)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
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
  const foldersPane = element('div', { class: 'pane folders-pane', role: 'navigation', 'aria-label': 'Folders' },
    element('div', { class: 'pane-head' }, title, refresh), status, folderList);

  const listTitle = element('h2', {});
  const newMail = element('button', { type: 'button', class: 'new-mail', 'data-action': 'show-new', hidden: '' },
    'New mail');
  const list = element('div', { class: 'message-list' });
  const sentinel = element('div', { class: 'list-sentinel' });
  const listPane = element('section', { class: 'pane list-pane', 'aria-label': 'Messages' },
    element('div', { class: 'pane-head' },
      element('button', {
        type: 'button', class: 'icon-button narrow-only', 'data-action': 'show-folders',
        'aria-label': 'Folders',
      }, icon('menu')),
      listTitle, newMail),
    list, sentinel);

  const reader = element('section', { class: 'pane reader-pane', 'aria-label': 'Message' });
  const root = element('div', { class: 'mail', 'data-view': 'list', 'data-layout': state.settings.layout },
    foldersPane, listPane, reader);

  // Loads the next page when the end of the list scrolls into view (or nearly).
  const observer = new IntersectionObserver((entries) => {
    if (entries.some((entry) => entry.isIntersecting)) loadMoreMessages();
  }, { root: listPane, rootMargin: '600px' });
  observer.observe(sentinel);

  return {
    accountId: account.id, root, title, refresh, status, folderList,
    listPane, listTitle, newMail, list, sentinel, reader, observer,
  };
}

function closeMailView() {
  view?.observer.disconnect();
  view = null;
  document.title = 'rsmail';
}

function openMailView(account) {
  closeMailView();
  Object.assign(state, {
    folders: [], folderId: null, messages: [], next: null, messageId: null, message: null,
  });
  listGeneration += 1;
  view = buildMailView(account);
  dom.content.replaceChildren(view.root);
  renderStatus();
  renderFolders();
  renderMessages();
  renderReader();
  loadFolders();
}

function setPane(name) {
  if (view) view.root.dataset.view = name;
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
}

function renderFolders() {
  if (!view) return;
  const items = state.folders.map((folder) => {
    const link = element('a', {
      href: '#', class: 'folder-link', 'data-folder-id': String(folder.id),
      'aria-current': String(folder.id === state.folderId),
    },
    icon(ROLE_ICONS[folder.role] ?? 'folder'),
    element('span', { class: 'folder-name' }, folder.name),
    folder.unread > 0 ? element('span', { class: 'folder-count' }, String(folder.unread)) : null);
    link.style.setProperty('--depth', String(folder.depth));
    return element('li', {}, link);
  });
  if (items.length === 0) {
    items.push(element('li', { class: 'muted folder-placeholder' }, 'Loading folders...'));
  }
  view.folderList.replaceChildren(...items);
  const current = state.folders.find((folder) => folder.id === state.folderId);
  view.listTitle.textContent = current?.name ?? '';
  const inbox = state.folders.find((folder) => folder.role === 'inbox');
  document.title = inbox?.unread ? `(${inbox.unread}) rsmail` : 'rsmail';
}

function messageRow(message) {
  const classes = ['message-row'];
  if (!message.seen) classes.push('unread');
  if (message.id === state.messageId) classes.push('selected');
  return element('a', { href: '#', class: classes.join(' '), 'data-message-id': String(message.id) },
    element('span', { class: 'row-top' },
      element('span', { class: 'row-sender' }, senderName(message)),
      message.has_attachments ? icon('paperclip') : null,
      message.flagged ? element('span', { class: 'row-flag', title: 'Flagged' }, icon('star')) : null,
      element('time', { class: 'row-date', datetime: new Date(message.date * 1000).toISOString() },
        formatListDate(message.date))),
    element('span', { class: 'row-subject' }, message.subject || '(no subject)'),
    element('span', { class: 'row-snippet' }, message.snippet));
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
  if (state.messages.length === 0) {
    view.list.replaceChildren(element('p', { class: 'muted list-placeholder' }, listPlaceholder()));
    return;
  }
  view.list.replaceChildren(...state.messages.map(messageRow));
}

function markSelected() {
  view?.list.querySelectorAll('.message-row').forEach((row) => {
    row.classList.toggle('selected', Number(row.dataset.messageId) === state.messageId);
  });
}

function renderReader() {
  if (!view) return;
  const back = element('button', { type: 'button', class: 'icon-button narrow-only back-button', 'data-action': 'show-list' },
    icon('back'), 'Back');
  const message = state.message;
  if (!message) {
    const text = state.messageId === null ? 'Select a message to read it.' : 'Loading...';
    view.reader.replaceChildren(element('div', { class: 'reader-empty muted' }, icon('mail'), element('p', {}, text)));
    return;
  }
  const recipients = element('span', { class: 'muted reader-recipients' },
    message.to ? `To: ${message.to}` : '', message.cc ? ` Cc: ${message.cc}` : '');
  const sender = element('div', { class: 'reader-sender' },
    element('strong', {}, senderName(message)),
    message.from_name && message.from_addr ? element('span', { class: 'muted' }, ` <${message.from_addr}>`) : null,
    element('br'),
    recipients);
  const html = showsHtml(message);
  const actions = [seenButton(message)];
  if (html && !message.images_allowed && !state.showImages) {
    actions.push(
      element('button', { type: 'button', class: 'secondary outline small', 'data-action': 'show-images' },
        icon('image'), 'Show images'),
      element('button', {
        type: 'button', class: 'secondary outline small', 'data-action': 'trust-sender',
        title: `Always load images from ${message.from_addr}`,
      }, 'Always from this sender'));
  }
  const attachments = message.attachments.length === 0 ? null : element('ul', { class: 'attachments' },
    ...message.attachments.map((attachment) => element('li', { title: attachment.mime_type },
      icon('paperclip'),
      element('span', {}, attachment.filename ?? attachment.mime_type),
      element('span', { class: 'muted' }, formatSize(attachment.size)))));
  const head = element('header', { class: 'reader-head' },
    back,
    element('h2', {}, message.subject || '(no subject)'),
    element('div', { class: 'reader-meta' },
      avatar(message.from_name, message.from_addr),
      sender,
      element('time', { class: 'muted', datetime: new Date(message.date * 1000).toISOString() },
        formatFullDate(message.date))),
    element('div', { class: 'reader-actions' }, ...actions),
    attachments);
  let body;
  if (html) {
    // The body is its own page with a strict CSP: no scripts, and no remote images until
    // the user asks. The sandbox keeps it away from this page as well.
    body = element('iframe', {
      class: 'mail-frame',
      title: 'Message body',
      sandbox: 'allow-popups allow-popups-to-escape-sandbox',
      referrerpolicy: 'no-referrer',
      src: `/api/messages/${message.id}/body${state.showImages ? '?images=1' : ''}`,
    });
  } else {
    body = textBody(message.text_body ?? '');
  }
  view.reader.replaceChildren(head, body);
}

// HTML unless the user prefers plain text and the message has some.
function showsHtml(message) {
  if (!message.has_html) return false;
  return !(state.settings.body_format === 'text' && message.text_body);
}

function seenButton(message) {
  const label = message.seen ? 'Mark unread' : 'Mark read';
  return element('button', {
    type: 'button', class: 'secondary outline small seen-toggle', 'data-action': 'toggle-seen',
  }, icon('mail'), label);
}

// Updates the reader's read/unread button without rebuilding the reader (which would
// reload the message frame).
function renderSeenButton() {
  const button = view?.reader.querySelector('.seen-toggle');
  if (button && state.message) button.replaceWith(seenButton(state.message));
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
  state.folders = folders;
  if (!folders.some((folder) => folder.id === state.folderId)) {
    const inbox = folders.find((folder) => folder.role === 'inbox') ?? folders[0];
    if (inbox) {
      selectFolder(inbox.id);
      return;
    }
    state.folderId = null;
    renderMessages();
  }
  renderFolders();
}

function selectFolder(id) {
  Object.assign(state, { folderId: id, messages: [], next: null, messageId: null, message: null });
  renderFolders();
  renderMessages();
  renderReader();
  setPane('list');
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
    if (state.message?.id === message.id && !state.message.seen) setSeen(message.id, true);
  }, delay * 1000);
}

// Shows a message as read or unread in the list and the reader, before the server confirms.
function applySeenLocally(id, seen) {
  const listed = state.messages.find((message) => message.id === id);
  if (listed) listed.seen = seen;
  view?.list.querySelector(`.message-row[data-message-id="${id}"]`)?.classList.toggle('unread', !seen);
  if (state.message?.id === id) {
    state.message.seen = seen;
    renderSeenButton();
  }
}

// Marks a message read or unread. Folder counts follow from the server's live event.
async function setSeen(id, seen) {
  if (state.message?.id === id) clearTimeout(markReadTimer);
  applySeenLocally(id, seen);
  try {
    await api('PUT', `/api/messages/${id}/seen`, { seen });
  } catch (error) {
    applySeenLocally(id, !seen);
    if (state.message?.id === id) {
      view?.reader.querySelector('.reader-actions')
        ?.append(element('span', { class: 'form-error', role: 'alert' }, error.message));
    }
  }
}

async function trustSender() {
  const message = state.message;
  if (!message) return;
  try {
    await api('POST', '/api/settings/trusted-senders', { sender: message.from_addr });
  } catch (error) {
    view?.reader.querySelector('.reader-actions')
      ?.append(element('span', { class: 'form-error', role: 'alert' }, error.message));
    return;
  }
  message.images_allowed = true;
  const address = message.from_addr.toLowerCase();
  if (!state.settings.trusted_senders.includes(address)) state.settings.trusted_senders.push(address);
  if (state.message === message) renderReader();
}

async function openMessage(id) {
  clearTimeout(markReadTimer);
  Object.assign(state, { messageId: id, message: null, showImages: false });
  markSelected();
  renderReader();
  setPane('reader');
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
  const refreshList = pendingRefresh.list;
  pendingRefresh.list = false;
  if (!view) return;
  loadFolders();
  if (!refreshList || state.folderId === null) return;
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
    if (state.message?.id === message.id && state.message.seen !== update.seen) {
      state.message.seen = update.seen;
      renderSeenButton();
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
  };
}

async function withBusy(button, action) {
  button.setAttribute('aria-busy', 'true');
  button.disabled = true;
  try {
    await action();
  } catch (error) {
    showFormError(error.message);
  } finally {
    button.removeAttribute('aria-busy');
    button.disabled = false;
  }
}

async function saveAccount(event) {
  event.preventDefault();
  if (!dom.form.reportValidity()) return;
  await withBusy(dom.saveButton, async () => {
    const editing = state.editingId;
    const sentAt = liveSequence;
    const saved = editing === null
      ? await api('POST', '/api/accounts', formPayload())
      : await api('PUT', `/api/accounts/${editing}`, formPayload());
    // The connection check can finish, and its live event arrive, before this response
    // does. A status received after the request was sent is newer than the response's.
    const newer = latestStatus.get(saved.id);
    if (newer && newer.sequence > sentAt) saved.status = newer.status;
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
    closeAccountDialog();
    setActive(state.accounts[0]?.id ?? null);
  });
}

// Browser notifications. The server says when mail arrives; each open tab shows it only
// while rsmail is not in front, and a shared tag stops several tabs from stacking up.

function desktopEnabled() {
  return 'Notification' in window
    && Notification.permission === 'granted'
    && localStorage.getItem(DESKTOP_KEY) !== 'off';
}

function openFromNotification(accountId, messageId) {
  window.focus();
  if (state.activeId !== accountId) setActive(accountId);
  openMessage(messageId);
}

function notifyNewMail(event) {
  if (!desktopEnabled() || event.messages.length === 0) return;
  if (document.visibilityState === 'visible' && document.hasFocus()) return;
  const account = state.accounts.find((candidate) => candidate.id === event.account_id);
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

// Notification settings dialog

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
  dom.desktopToggle.checked = localStorage.getItem(DESKTOP_KEY) !== 'off';
}

async function allowDesktop() {
  const permission = await Notification.requestPermission();
  if (permission === 'granted') localStorage.removeItem(DESKTOP_KEY);
  renderDesktopState();
}

function toggleDesktop() {
  if (dom.desktopToggle.checked) localStorage.removeItem(DESKTOP_KEY);
  else localStorage.setItem(DESKTOP_KEY, 'off');
}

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
  fields.ntfy_url.value = settings.ntfy_url;
  fields.ntfy_topic.value = settings.ntfy_topic;
  fields.ntfy_detail.value = settings.ntfy_detail;
  fields.ntfy_token.value = '';
  fields.ntfy_token.placeholder = settings.ntfy_has_token ? 'Saved (leave blank to keep)' : 'Optional';
  fields.forget_token.checked = false;
  dom.forgetTokenLabel.hidden = !settings.ntfy_has_token;
}

async function openSettingsDialog() {
  showSettingsError('');
  dom.settingsStatus.textContent = '';
  renderDesktopState();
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
  const payload = {
    time_format: fields.time_format.value,
    layout: fields.layout.value,
    min_font_px: numberOrNull(fields.min_font_px.value),
    mark_read_delay: numberOrNull(fields.mark_read_delay.value),
    body_format: fields.body_format.value,
    quote_levels: numberOrNull(fields.quote_levels.value),
    remote_images: fields.remote_images.value,
    trusted_senders: fields.trusted_senders.value.split(/[\s,;]+/).filter(Boolean),
    ntfy_url: fields.ntfy_url.value,
    ntfy_topic: fields.ntfy_topic.value,
    ntfy_detail: fields.ntfy_detail.value,
  };
  // Absent keeps the saved token; empty removes it.
  if (fields.ntfy_token.value) payload.ntfy_token = fields.ntfy_token.value;
  else if (fields.forget_token.checked) payload.ntfy_token = '';
  return payload;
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

async function withSettingsBusy(button, action) {
  showSettingsError('');
  button.setAttribute('aria-busy', 'true');
  button.disabled = true;
  try {
    await action();
  } catch (error) {
    showSettingsError(error.message);
  } finally {
    button.removeAttribute('aria-busy');
    button.disabled = false;
  }
}

async function submitSettings(event) {
  event.preventDefault();
  await withSettingsBusy(dom.settingsSave, async () => {
    await saveSettings();
    dom.settingsDialog.close();
  });
}

async function sendTestPush() {
  await withSettingsBusy(dom.ntfyTest, async () => {
    dom.settingsStatus.textContent = '';
    await saveSettings();
    if (!dom.settingsForm.elements.ntfy_url.value) {
      throw new Error('Enter an ntfy server and topic first.');
    }
    dom.settingsStatus.textContent = 'Sending a test push...';
    await api('POST', '/api/settings/ntfy-test');
  });
}

function applyNtfyResult(event) {
  if (!dom.settingsDialog.open) return;
  if (event.error) {
    dom.settingsStatus.textContent = '';
    showSettingsError(`Test push failed: ${event.error}`);
  } else {
    dom.settingsStatus.textContent = 'Test push sent. It should be on your phone now.';
  }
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
      if (isActive) scheduleRefresh(event.folder_id === state.folderId);
      scheduleAccountsRefresh();
      break;
    case 'new_mail':
      notifyNewMail(event);
      break;
    case 'ntfy_result':
      applyNtfyResult(event);
      break;
    default:
      break;
  }
}

function connectLive() {
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const socket = new WebSocket(`${scheme}//${location.host}/api/live`);
  socket.addEventListener('open', () => {
    liveRetryMs = 1000;
    if (liveWasConnected) {
      loadAccounts();
      scheduleRefresh(true);
    }
    liveWasConnected = true;
  });
  socket.addEventListener('message', handleLiveMessage);
  socket.addEventListener('close', () => {
    setTimeout(connectLive, liveRetryMs);
    liveRetryMs = Math.min(liveRetryMs * 2, LIVE_RETRY_MAX_MS);
  });
}

// Wiring

function closeSwitcher() {
  dom.switcher.open = false;
}

function runAction(name) {
  switch (name) {
    case 'add-account': openAccountDialog(null); break;
    case 'edit-account': openAccountDialog(activeAccount()); break;
    case 'settings': openSettingsDialog(); break;
    case 'toggle-seen':
      if (state.message) setSeen(state.message.id, !state.message.seen);
      break;
    case 'trust-sender': trustSender(); break;
    case 'refresh': requestSync(); break;
    case 'show-images':
      state.showImages = true;
      renderReader();
      break;
    case 'show-new':
      view.listPane.scrollTop = 0;
      loadFirstPage();
      break;
    case 'show-folders': setPane('folders'); break;
    case 'show-list': setPane('list'); break;
    default: break;
  }
}

function handleClick(event) {
  const target = event.target.closest('[data-action], [data-account-id], [data-folder-id], [data-message-id]');
  if (!target) {
    if (!dom.switcher.contains(event.target)) closeSwitcher();
    return;
  }
  event.preventDefault();
  closeSwitcher();
  const { accountId, folderId, messageId, action } = target.dataset;
  if (accountId) setActive(Number(accountId));
  else if (folderId) selectFolder(Number(folderId));
  else if (messageId) openMessage(Number(messageId));
  else runAction(action);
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
    ntfyTest: document.getElementById('ntfy-test'),
    forgetTokenLabel: document.getElementById('forget-token-label'),
    desktopState: document.getElementById('desktop-state'),
    desktopAllow: document.getElementById('desktop-allow'),
    desktopToggle: document.getElementById('desktop-toggle'),
    desktopToggleLabel: document.getElementById('desktop-toggle-label'),
  };
  document.addEventListener('click', handleClick);
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') closeSwitcher();
  });
  document.getElementById('theme-toggle').addEventListener('click', toggleTheme);
  document.getElementById('account-cancel').addEventListener('click', closeAccountDialog);
  dom.deleteButton.addEventListener('click', deleteAccount);
  dom.form.addEventListener('submit', saveAccount);
  dom.form.elements.email.addEventListener('change', prefillGmail);
  dom.settingsForm.addEventListener('submit', submitSettings);
  dom.ntfyTest.addEventListener('click', sendTestPush);
  dom.desktopAllow.addEventListener('click', allowDesktop);
  dom.desktopToggle.addEventListener('change', toggleDesktop);
  document.getElementById('settings-cancel').addEventListener('click', () => dom.settingsDialog.close());
  checkOrigin();
  // Settings first: they decide the layout the mail view is built with.
  loadSettings().then(loadAccounts);
  connectLive();
});
