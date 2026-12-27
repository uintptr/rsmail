// Tests of static/app.js that need no browser: run them with `node --test tests/app.test.js`.
//
// The script is loaded as the page loads it, but with stand-ins for the parts of the
// browser it uses, and with `api` (its calls to the server) answered by the test.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const SCRIPT = path.join(__dirname, '..', 'static', 'app.js');
const DESKTOP_KEY = 'rsmail-desktop-notifications';
const WORK = { id: 1, label: 'Work', email: 'Work@example.com' };
const HOME = { id: 2, label: 'Home', email: 'home@example.com' };

// Like the browser's: its own keys are what is stored.
class Storage {
  getItem(key) { return Object.hasOwn(this, key) ? this[key] : null; }

  setItem(key, value) { this[key] = String(value); }

  removeItem(key) { delete this[key]; }
}

// As much of an element as the notifications dialog needs.
class FakeElement {
  constructor(properties = {}) {
    this.attributes = new Map();
    this.classes = new Set();
    this.classList = {
      remove: (name) => this.classes.delete(name),
      toggle: (name, on) => (on ? this.classes.add(name) : this.classes.delete(name)),
    };
    Object.assign(this, { textContent: '', hidden: false, disabled: false }, properties);
  }

  setAttribute(name, value) { this.attributes.set(name, value); }

  removeAttribute(name) { this.attributes.delete(name); }

  hasAttribute(name) { return this.attributes.has(name); }

  showModal() { this.open = true; }

  close() { this.open = false; }

  reportValidity() { return true; }
}

function fakeDom() {
  const names = [
    'notifyTitle', 'notifyStatus', 'notifySave', 'ntfyFields', 'ntfyTest', 'desktopState',
    'desktopAllow', 'desktopToggleLabel', 'desktopToggle',
  ];
  const fields = [
    'push', 'ntfy_url', 'ntfy_topic', 'ntfy_token', 'ntfy_detail', 'ntfy_open', 'forget_token',
  ];
  const make = (list) => Object.fromEntries(list.map((name) => [name, new FakeElement()]));
  return {
    ...make(names),
    notifyDialog: new FakeElement({ open: false }),
    notifyForm: new FakeElement({ elements: make(fields) }),
  };
}

// Loads the script with two accounts, Work open.
function load({ stored = {}, permission = 'granted' } = {}) {
  const localStorage = Object.assign(new Storage(), stored);
  const page = {
    calls: [],
    toasts: [],
    localStorage,
    dom: fakeDom(),
    // Lets what waits for an answered call run.
    settle: () => new Promise((resolve) => { setImmediate(resolve); }),
  };
  const media = { matches: false, addEventListener() {} };
  const context = vm.createContext({
    console,
    localStorage,
    sessionStorage: new Storage(),
    matchMedia: () => media,
    ResizeObserver: class {},
    isSecureContext: true,
    Notification: { permission, requestPermission: async () => permission },
    document: { documentElement: new FakeElement({ dataset: {} }), addEventListener() {} },
  });
  context.window = context;
  vm.runInContext(fs.readFileSync(SCRIPT, 'utf8'), context, { filename: SCRIPT });
  // Functions of the script are properties of its global object, so these replace them.
  context.api = (method, url, body) => new Promise((answer, fail) => {
    page.calls.push({ method, url, body, answer, fail: (text) => fail(new Error(text)) });
  });
  context.showToast = (text) => page.toasts.push(text);
  // Its `let` and `const` are not, but another script of the page sees them.
  context.given = { dom: page.dom, accounts: [WORK, HOME].map((account) => ({ ...account })) };
  vm.runInContext('dom = given.dom; state.accounts = given.accounts; state.activeId = 1', context);
  page.state = vm.runInContext('state', context);
  page.app = context;
  return page;
}

function settings(topic, others = {}) {
  return {
    push: true,
    ntfy_url: `https://${topic}.example.com`,
    ntfy_topic: topic,
    ntfy_has_token: false,
    ntfy_detail: 'full',
    ntfy_open: 'rsmail',
    ...others,
  };
}

// Opens an account's notifications dialog, and answers with its settings.
async function openDialog(page, account, saved) {
  page.state.activeId = account.id;
  const opened = page.app.openNotifyDialog();
  page.calls.at(-1).answer(saved);
  await opened;
}

const shownTopic = (page) => page.dom.notifyForm.elements.ntfy_topic.value;
const lastCall = (page) => {
  const { method, url } = page.calls.at(-1);
  return `${method} ${url}`;
};
const submitted = { preventDefault() {} };

test('a late answer to a test push leaves the dialog of another account alone', async () => {
  const page = load();
  await openDialog(page, WORK, settings('work'));

  const testing = page.app.sendTestPush();
  const save = page.calls.at(-1);
  page.dom.notifyDialog.close();
  await openDialog(page, HOME, settings('home', { ntfy_detail: 'count' }));
  save.answer(settings('work'));
  await page.settle();
  const tested = lastCall(page);
  page.calls.at(-1).answer(null);
  await testing;

  assert.equal(tested, 'POST /api/accounts/1/notifications/test');
  assert.equal(page.dom.notifyDialog.open, true);
  assert.equal(page.dom.notifyTitle.textContent, 'Notifications for Home');
  assert.equal(shownTopic(page), 'home');
  assert.equal(page.dom.notifyStatus.textContent, '');

  page.app.submitNotifications(submitted);
  assert.equal(lastCall(page), 'PUT /api/accounts/2/notifications');
  const { body } = page.calls.at(-1);
  assert.deepEqual([body.ntfy_topic, body.ntfy_detail], ['home', 'count']);
});

test('a late answer to Save does not close the dialog of another account', async () => {
  const page = load();
  await openDialog(page, WORK, settings('work'));

  const saving = page.app.submitNotifications(submitted);
  const save = page.calls.at(-1);
  page.dom.notifyDialog.close();
  await openDialog(page, HOME, settings('home'));
  save.answer(settings('work'));
  await saving;

  assert.equal(page.dom.notifyDialog.open, true);
  assert.equal(shownTopic(page), 'home');
});

test('a save shows what the server kept, and closes its own dialog', async () => {
  const page = load();
  await openDialog(page, WORK, settings('work'));

  const saving = page.app.submitNotifications(submitted);
  page.calls.at(-1).answer(settings('kept'));
  await saving;

  assert.equal(page.dom.notifyDialog.open, false);
  assert.equal(shownTopic(page), 'kept');
});

test('a save that fails after its dialog was closed is told in a toast', async () => {
  const page = load();
  await openDialog(page, WORK, settings('work'));

  const saving = page.app.submitNotifications(submitted);
  const save = page.calls.at(-1);
  page.dom.notifyDialog.close();
  await openDialog(page, HOME, settings('home'));
  save.fail('Cannot reach rsmail.');
  await saving;

  assert.deepEqual(page.toasts, ['Notifications for Work: Cannot reach rsmail.']);
  assert.equal(page.dom.notifyStatus.textContent, '');
});

test('the dialog does not open for an account that was left meanwhile', async () => {
  const page = load();

  const opened = page.app.openNotifyDialog();
  page.state.activeId = HOME.id;
  page.calls.at(-1).answer(settings('work'));
  await opened;

  assert.equal(page.dom.notifyDialog.open, false);
});

test('the test button stays off while a test runs, and while pushes are off', async () => {
  const page = load();
  const { push } = page.dom.notifyForm.elements;
  await openDialog(page, WORK, settings('work'));

  const testing = page.app.sendTestPush();
  page.calls.at(-1).answer(settings('work'));
  await page.settle();
  const whileTesting = page.dom.ntfyTest.disabled;
  push.checked = false;
  page.calls.at(-1).answer(null);
  await testing;
  const whileOff = page.dom.ntfyTest.disabled;
  push.checked = true;
  page.app.renderPushFields();

  assert.deepEqual([whileTesting, whileOff, page.dom.ntfyTest.disabled], [true, true, false]);
});

test('the token field says when the saved token will not be kept', async () => {
  const page = load();
  const { ntfy_url: url, ntfy_token: token } = page.dom.notifyForm.elements;
  await openDialog(page, WORK, settings('work', { ntfy_has_token: true }));
  const hintFor = (typed) => {
    url.value = typed;
    page.app.renderTokenHint();
    return token.placeholder;
  };

  assert.equal(token.placeholder, 'Saved (leave blank to keep)');
  assert.equal(hintFor('https://ntfy.sh'), 'Not kept for a new server');
  assert.equal(hintFor(' https://work.example.com/ '), 'Saved (leave blank to keep)');
  await openDialog(page, HOME, settings('home'));
  assert.equal(token.placeholder, 'Optional');
});

test('allowing notifications counts for the account it was asked for', async () => {
  const page = load({ stored: { [DESKTOP_KEY]: 'off' } });
  await openDialog(page, WORK, settings('work'));

  const asked = page.app.allowDesktop();
  page.dom.notifyDialog.close();
  await openDialog(page, HOME, settings('home'));
  await asked;

  const [work, home] = page.state.accounts;
  assert.deepEqual([page.app.desktopWanted(work), page.app.desktopWanted(home)], [true, false]);
});

test('an account that gets the id of a deleted one starts with notifications on', async () => {
  const page = load();
  const [, home] = page.state.accounts;
  await openDialog(page, HOME, settings('home'));
  page.dom.desktopToggle.checked = false;
  page.app.toggleDesktop();

  // Deleted, and its id given to a new account, while this browser was closed.
  const next = { id: home.id, label: 'New', email: 'new@example.com' };

  assert.equal(page.app.desktopEnabled(home), false);
  assert.equal(page.app.desktopEnabled(next), true);
  assert.equal(page.app.desktopEnabled(undefined), true, 'one not known here yet');
});

test('choices saved by account id are taken over, or forgotten with their account', () => {
  const page = load({
    stored: { [`${DESKTOP_KEY}-1`]: 'off', [`${DESKTOP_KEY}-7`]: 'off', [DESKTOP_KEY]: 'on' },
  });

  page.app.adoptDesktopChoices();
  page.app.adoptDesktopChoices();

  assert.deepEqual({ ...page.localStorage }, {
    [DESKTOP_KEY]: 'on',
    [`${DESKTOP_KEY}-work@example.com`]: 'off',
  });
});

test('a choice follows its account to a new address', () => {
  const page = load({ stored: { [`${DESKTOP_KEY}-work@example.com`]: 'off' } });
  const [work] = page.state.accounts;
  const key = page.app.desktopKey(work);

  page.app.moveDesktopChoice(key, work);
  const same = page.app.desktopWanted(work);
  const renamed = { ...work, email: 'office@example.com' };
  page.app.moveDesktopChoice(key, renamed);

  assert.deepEqual([same, page.app.desktopWanted(renamed)], [false, false]);
  assert.equal(page.localStorage.getItem(key), null);
});
