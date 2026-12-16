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
const SVG_NS = 'http://www.w3.org/2000/svg';
const GMAIL_DOMAINS = new Set(['gmail.com', 'googlemail.com']);
const LIVE_RETRY_MAX_MS = 30000;

const state = {
  accounts: [],
  activeId: Number(localStorage.getItem(ACTIVE_KEY)) || null,
  editingId: null,
};

// Element references, filled once the document has loaded.
let dom;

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
  node.append(...children);
  return node;
}

function statusDot(status) {
  return element('span', { class: 'status-dot', 'data-state': status.state });
}

function statusText(status) {
  switch (status.state) {
    case 'connected': return 'Connected';
    case 'failed': return `Connection failed: ${status.message}`;
    default: return 'Checking the connection...';
  }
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
    // The sign-in session expired: reloading sends the browser through Authelia again.
    location.reload();
    throw new Error('Signed out');
  }
  if (!response.ok) {
    const problem = await response.json().catch(() => ({ error: response.statusText }));
    throw new Error(problem.error);
  }
  return response.status === 204 ? null : response.json();
}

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

function renderAccountCard(account) {
  return element('article', { class: 'account-card' },
    element('header', {},
      element('h1', {}, account.label),
      element('p', { class: 'muted' }, account.email)),
    element('p', { class: 'status-line', 'data-state': account.status.state },
      statusDot(account.status), statusText(account.status)),
    element('p', { class: 'muted' },
      'Mail sync is not built yet: for now this page shows whether rsmail can log in '
      + 'to the IMAP and SMTP servers.'),
    element('footer', {},
      element('button', { type: 'button', class: 'secondary outline', 'data-action': 'edit-account' },
        'Account settings')));
}

function render() {
  renderSwitcher();
  const active = activeAccount();
  dom.content.replaceChildren(active ? renderAccountCard(active) : renderEmptyState());
}

function showLoadError(message) {
  dom.content.replaceChildren(element('p', { class: 'form-error' },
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

function upsertAccount(saved) {
  const index = state.accounts.findIndex((account) => account.id === saved.id);
  if (index === -1) state.accounts.push(saved);
  else state.accounts[index] = saved;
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

// Live updates over a WebSocket. A dropped connection retries with backoff, and after a
// reconnect the account list is reloaded to catch anything missed while offline.

let liveRetryMs = 1000;
let liveWasConnected = false;
// Counts live events, so a save can tell which statuses arrived after its request.
let liveSequence = 0;
// Account id -> { sequence, status } of the last status event, one entry per account.
const latestStatus = new Map();

function handleLiveMessage(message) {
  const event = JSON.parse(message.data);
  if (event.type !== 'account_status') return;
  liveSequence += 1;
  latestStatus.set(event.account_id, { sequence: liveSequence, status: event.status });
  const account = state.accounts.find((candidate) => candidate.id === event.account_id);
  // Unknown id: the save that created it is still in flight and will apply this status.
  if (!account) return;
  account.status = event.status;
  render();
}

function connectLive() {
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const socket = new WebSocket(`${scheme}//${location.host}/api/live`);
  socket.addEventListener('open', () => {
    liveRetryMs = 1000;
    if (liveWasConnected) loadAccounts();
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

function handleClick(event) {
  const target = event.target.closest('[data-action], [data-account-id]');
  if (!target) {
    if (!dom.switcher.contains(event.target)) closeSwitcher();
    return;
  }
  event.preventDefault();
  closeSwitcher();
  if (target.dataset.accountId) {
    setActive(Number(target.dataset.accountId));
  } else if (target.dataset.action === 'add-account') {
    openAccountDialog(null);
  } else if (target.dataset.action === 'edit-account') {
    openAccountDialog(activeAccount());
  }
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
  loadAccounts();
  connectLive();
});
