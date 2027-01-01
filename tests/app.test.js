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

// As much of an element as the dialogs tested here need.
class FakeElement {
  constructor(properties = {}) {
    this.attributes = new Map();
    this.classes = new Set();
    this.classList = {
      remove: (name) => this.classes.delete(name),
      toggle: (name, on) => (on ? this.classes.add(name) : this.classes.delete(name)),
    };
    Object.assign(this, { textContent: '', hidden: false, disabled: false, options: [] }, properties);
  }

  setAttribute(name, value) {
    this.attributes.set(name, value);
    if (name === 'value') this.value = value;
  }

  removeAttribute(name) { this.attributes.delete(name); }

  hasAttribute(name) { return this.attributes.has(name); }

  showModal() { this.open = true; }

  close() { this.open = false; }

  reportValidity() { return true; }

  append(...children) {
    this.textContent += children.filter((child) => typeof child === 'string').join('');
  }

  replaceChildren(...children) {
    this.options = children.filter((child) => typeof child !== 'string');
  }

  reset() {}

  select() {}
}

function fakeDom() {
  const names = [
    'notifyTitle', 'notifyStatus', 'notifySave', 'ntfyFields', 'ntfyTest', 'desktopState',
    'desktopAllow', 'desktopToggleLabel', 'desktopToggle',
  ];
  const fields = [
    'push', 'ntfy_url', 'ntfy_topic', 'ntfy_token', 'ntfy_detail', 'ntfy_open', 'ntfy_clear',
    'forget_token',
  ];
  const make = (list) => Object.fromEntries(list.map((name) => [name, new FakeElement()]));
  return {
    ...make(names),
    notifyDialog: new FakeElement({ open: false }),
    notifyForm: new FakeElement({ elements: make(fields) }),
    ...make(['folderTitle', 'folderSave', 'folderError']),
    folderDialog: new FakeElement({ open: false }),
    folderForm: new FakeElement({ elements: make(['name', 'parent']) }),
    ...make(['folderDeleteTitle', 'folderDeleteText', 'folderDeleteConfirm', 'folderDeleteError']),
    folderDeleteDialog: new FakeElement({ open: false }),
    ruleDialog: new FakeElement({ open: false }),
    ruleError: new FakeElement(),
    ruleForm: new FakeElement({
      elements: {
        folder_id: new FakeElement({ dataset: {} }),
        mark_read: new FakeElement({ dataset: {}, checked: false }),
      },
    }),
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
    document: {
      documentElement: new FakeElement({ dataset: {} }),
      addEventListener() {},
      createElement: () => new FakeElement(),
    },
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
    ntfy_clear: true,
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

test('Tab goes from the recipients to the subject to the text of a message', () => {
  const page = load();
  const field = (name, tag = 'input') => ({
    name,
    hidden: false,
    selected: false,
    closest() { return this.hidden ? this : null; },
    matches: (selector) => selector === tag,
    focus() { page.focused = name; },
    select() { this.selected = true; },
  });
  const [to, cc, bcc, subject, body] = [
    field('to'), field('cc'), field('bcc'), field('subject'), field('body', 'textarea'),
  ];
  const press = (target, keys = {}) => {
    page.focused = null;
    page.app.tabForward({ target, preventDefault() {}, ...keys }, [to, cc, bcc, subject, body]);
    return page.focused;
  };

  cc.hidden = true;
  bcc.hidden = true;
  const plain = [press(to), press(subject), press(body), press({}), press(subject, { shiftKey: true })];
  const composing = press(subject, { isComposing: true });
  cc.hidden = false;
  const withCc = [press(to), press(cc)];
  body.hidden = true;
  const previewing = press(subject);

  assert.deepEqual(plain, ['subject', 'body', null, null, null]);
  assert.equal(composing, null, 'the Tab is for the input method');
  assert.deepEqual(withCc, ['cc', 'subject']);
  assert.equal(previewing, null, 'the browser goes on to the tabs');
  assert.equal(subject.selected, true);
});

test('the caret waits where one writes in the text of a message', () => {
  const page = load();
  const open = (kind, to, text) => {
    const seen = {};
    const body = {
      value: text,
      setSelectionRange(start) { seen.caret = start; },
      focus() { seen.focused = 'body'; },
    };
    page.app.focusComposer({ els: { to: { value: to, focus() { seen.focused = 'to'; } }, body } }, kind);
    return [seen.focused, seen.caret];
  };
  const forwarded = '\n\n---------- Forwarded message ---------\nFrom: Ann';

  assert.deepEqual(open('new', '', '\n\n-- \nJoe'), ['to', 0]);
  assert.deepEqual(open('forward', '', forwarded), ['to', 0]);
  assert.deepEqual(open('reply', '', '\n\n> Hi'), ['body', 0]);
  assert.deepEqual(open('edit', 'ann@example.com', 'Hi Ann'), ['body', 0]);
  // Opened again without recipients: after what was written.
  assert.deepEqual(open('edit', '', 'Hi\n\nall'), ['to', 7]);
  assert.deepEqual(open('edit', '', 'Hi\n\nall\n\n-- \nJoe'), ['to', 7]);
  assert.deepEqual(open('edit', '', `See below${forwarded}`), ['to', 9]);
  assert.deepEqual(open('edit', '', 'Thanks\n\nOn Monday, Ann wrote:\n> Hi\n> all'), ['to', 6]);
  assert.deepEqual(open('edit', '', '\n\n-- \nJoe'), ['to', 0]);
});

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

test('the switch that removes read pushes shows and saves what each account has', async () => {
  const page = load();
  const { ntfy_clear: clear } = page.dom.notifyForm.elements;
  await openDialog(page, WORK, settings('work', { ntfy_clear: false }));
  const work = clear.checked;
  await openDialog(page, HOME, settings('home'));
  const home = clear.checked;

  clear.checked = false;
  page.app.submitNotifications(submitted);

  assert.deepEqual([work, home], [false, true]);
  assert.equal(page.calls.at(-1).body.ntfy_clear, false);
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

// Folders as the server lists them: in display order, each with its depth.
const FOLDERS = [
  ['Inbox', 0, 'inbox'], ['Archive', 0, 'archive'], ['2025', 1, null],
  ['Homelab', 0, null], ['Alerts', 1, null], ['Disks', 2, null], ['Travel', 0, null],
].map(([name, depth, role], index) => ({ id: index + 1, name, depth, role, total: 0, unread: 0, color: 'none' }));

const named = (page, name) => page.state.folders.find((folder) => folder.name === name);
// The server's answer to what a call of the page asked for.
const answer = (call, folderId, error = null) => ({
  type: 'folder_result', account_id: WORK.id, request: call.body.request, folder_id: folderId, error,
});

// Opens the form for a new folder, fills it in and submits it.
function submitNewFolder(page, name) {
  page.app.openFolderDialog();
  page.dom.folderForm.elements.name.value = name;
  return page.app.saveFolder(submitted);
}

test('a folder knows the one it is in, and those inside it', () => {
  const page = load();
  page.state.folders = FOLDERS;
  const parent = (name) => page.app.parentOf(named(page, name))?.name;
  const inside = (name) => page.app.foldersInside(named(page, name)).map((folder) => folder.name);

  assert.equal(parent('2025'), 'Archive');
  assert.equal(parent('Disks'), 'Alerts');
  assert.equal(parent('Homelab'), undefined);
  assert.equal(inside('Homelab').join(), 'Alerts,Disks');
  assert.equal(inside('Archive').join(), '2025');
  assert.equal(inside('Travel').length, 0);
});

// A page with the folders, and the menu of Travel used.
function loadWithTravelMenu() {
  const page = load();
  const reload = () => { page.state.folders = FOLDERS.map((folder) => ({ ...folder })); };
  reload();
  vm.runInContext(`menuFolder = ${named(page, 'Travel').id}`, page.app);
  return { page, reload, color: () => named(page, 'Travel').color };
}

test('the last of several colors picked for a folder stays', async () => {
  const { page, color } = loadWithTravelMenu();

  const coloring = page.app.colorFolder('blue');
  const atOnce = color();
  // Back to none, before the server has answered.
  await page.app.colorFolder('none');
  const sentTogether = page.calls.length;
  page.calls[0].answer(null);
  await new Promise(setImmediate);
  page.calls[1].answer(null);
  await coloring;
  await page.app.colorFolder('none');

  assert.equal(atOnce, 'blue');
  assert.equal(sentTogether, 1);
  assert.equal(page.calls.map(({ method, url, body }) => `${method} ${url} ${body.color}`).join(),
    'PUT /api/folders/7/color blue,PUT /api/folders/7/color none');
  assert.equal(color(), 'none');
});

test('a color the server did not take is undone', async () => {
  const { page, reload, color } = loadWithTravelMenu();

  const coloring = page.app.colorFolder('blue');
  page.calls[0].answer(null);
  await coloring;
  const refused = page.app.colorFolder('red');
  // The folders are loaded again meanwhile.
  reload();
  page.calls[1].fail('Cannot reach rsmail.');
  await refused;

  assert.equal(color(), 'blue');
  assert.equal(page.toasts.join(), 'Could not change the color of Travel: Cannot reach rsmail.');
});

test('a new folder can be there before the request for it is answered', async () => {
  const page = load();

  const saving = submitNewFolder(page, '  Invoices ');
  const asked = page.calls.at(-1);
  const busy = page.dom.folderSave.disabled;
  await page.app.applyFolderResult(answer(asked, 9));
  asked.answer(null);
  await saving;

  const { request, ...body } = asked.body;
  assert.equal(`${asked.method} ${asked.url}`, 'POST /api/accounts/1/folders');
  assert.equal(JSON.stringify(body), '{"name":"Invoices","parent":null}');
  assert.match(request, /./);
  assert.equal(busy, true);
  assert.equal(page.dom.folderDialog.open, false);
  assert.equal(page.toasts.join(), 'Created Invoices.');
});

test('two new folders of the same name each get their own answer', async () => {
  const page = load();
  const refusal = 'There is already a folder called 2025 there.';

  const first = submitNewFolder(page, '2025');
  const firstCall = page.calls.at(-1);
  // Closed while the server is slow, and another one asked for, elsewhere.
  vm.runInContext('folderDraft = null', page.app);
  const second = submitNewFolder(page, '2025');
  const secondCall = page.calls.at(-1);
  await page.app.applyFolderResult(answer(firstCall, 8));
  await first;
  const waiting = page.dom.folderSave.disabled;
  await page.app.applyFolderResult(answer(secondCall, null, refusal));
  await second;

  assert.notEqual(firstCall.body.request, secondCall.body.request);
  assert.equal(page.toasts.join(), 'Created 2025.');
  assert.equal(waiting, true);
  assert.equal(page.dom.folderDialog.open, true);
  assert.equal(page.dom.folderError.textContent, refusal);
});

test('a refused folder change shows in its form, or in a message once that is closed', async () => {
  const page = load();
  const refusal = 'There is already a folder called Trips there.';

  const refused = submitNewFolder(page, 'Trips');
  await page.app.applyFolderResult(answer(page.calls.at(-1), null, refusal));
  await refused;
  const shown = page.dom.folderError.textContent;
  const saving = page.app.saveFolder(submitted);
  vm.runInContext('folderDraft = null', page.app);
  await page.app.applyFolderResult(answer(page.calls.at(-1), null, refusal));
  await saving;

  assert.equal(shown, refusal);
  assert.equal(page.toasts.join(), `Could not create Trips: ${refusal}`);
});

test('a new folder for a rule is told in its form, also once the folder form is closed', async () => {
  const page = load();
  page.state.folders = FOLDERS;
  const { folder_id: target } = page.dom.ruleForm.elements;
  vm.runInContext('ruleDraft = {}', page.app);
  page.app.fillRuleTargets(4);
  // Asks for a folder and closes the form before the mail server answers.
  const ask = (name) => {
    target.value = target.options.at(-1).value;
    const choosing = page.app.chooseRuleTarget();
    page.dom.folderForm.elements.name.value = name;
    const saving = page.app.saveFolder(submitted);
    vm.runInContext('folderDraft = null', page.app);
    return Promise.all([choosing, saving]);
  };

  const refused = ask('Trips');
  await page.app.applyFolderResult(answer(page.calls.at(-1), null, 'No.'));
  await refused;
  const kept = target.value;
  const error = page.dom.ruleError.textContent;
  const made = ask('Trips');
  page.state.folders = [...FOLDERS, { ...FOLDERS[6], id: 8, name: 'Trips' }];
  await page.app.applyFolderResult({ ...answer(page.calls.at(-1), 8), account_id: HOME.id });
  await made;

  assert.deepEqual([kept, error], ['4', 'Could not create Trips: No.']);
  assert.equal(target.value, '8');
  assert.equal(page.toasts.length, 0, 'they would be behind the form');
});

test('a change that failed after its form gave up waiting is told', async () => {
  const page = load();

  const saving = submitNewFolder(page, 'Trips');
  const asked = page.calls.at(-1);
  page.app.dropFolderRequests();
  await saving;
  const late = { ...answer(asked, null, 'No.'), account_id: HOME.id };
  await page.app.applyFolderResult(late);
  await page.app.applyFolderResult({ ...late, request: 'another-tab-1' });

  assert.deepEqual(page.toasts, ['A folder change could not be finished: No.']);
});

test('a change asked for before the live connection was there does not wait forever', async () => {
  const page = load();
  const listeners = {};
  page.app.given.WebSocket = class {
    addEventListener(name, listener) { listeners[name] = listener; }
  };
  vm.runInContext(`
    WebSocket = given.WebSocket;
    location = { protocol: 'https:', host: 'mail.example.com' };
    loadAccounts = scheduleRefresh = () => {};
  `, page.app);

  const saving = submitNewFolder(page, 'Trips');
  page.app.connectLive();
  listeners.open();
  await saving;

  assert.match(page.dom.folderError.textContent, /connection to rsmail dropped/);
});

test('a form does not wait for an answer that a dropped connection may have lost', async () => {
  const page = load();

  const saving = submitNewFolder(page, 'Trips');
  page.app.dropFolderRequests();
  await saving;

  assert.match(page.dom.folderError.textContent, /connection to rsmail dropped/);
  assert.equal(page.dom.folderSave.disabled, false);
  assert.equal(page.dom.folderDialog.open, true);
});

test('a folder in one the server does not list can go to the top level', () => {
  const page = load();
  const hidden = { ...named({ state: { folders: FOLDERS } }, 'Travel'), within: 'Old' };
  page.state.folders = [...FOLDERS.filter((folder) => folder.id !== hidden.id), hidden];
  const { parent, name } = page.dom.folderForm.elements;
  // The place sent for what the form says.
  const spot = (choice) => {
    page.app.openFolderDialog({ folder: hidden });
    if (choice === undefined) name.value = 'Trips';
    else parent.value = choice;
    page.app.saveFolder(submitted);
    return JSON.stringify(page.calls.at(-1).body.spot);
  };

  const untouched = spot();
  const shown = parent.options.slice(0, 2).map((option) => option.textContent).join();

  assert.equal(untouched, '"stay"');
  assert.equal(shown, 'Old,Top level');
  assert.equal(spot(''), '"top"');
  assert.equal(spot('4'), '{"inside":4}');
  const asked = page.calls.length;
  page.app.openFolderDialog({ folder: hidden });
  page.app.saveFolder(submitted);
  assert.equal(page.calls.length, asked, 'nothing to change');
  assert.equal(page.dom.folderDialog.open, false);
});

test('the question before a deletion is not asked in another account', async () => {
  const page = load();
  page.state.folders = FOLDERS;

  const asking = page.app.openFolderDeletion(named(page, 'Travel'));
  page.state.activeId = HOME.id;
  page.calls.at(-1).answer([]);
  await asking;

  assert.equal(page.calls.at(-1).url, '/api/accounts/1/rules');
  assert.equal(page.dom.folderDeleteDialog.open, false);
});

test('the lists of folders on screen follow the folders', () => {
  const page = load();
  page.state.folders = FOLDERS;
  const move = new FakeElement({ value: '', closest: () => null });
  const { folder_id: target } = page.dom.ruleForm.elements;
  vm.runInContext('fitToolbar = () => {}', page.app);
  page.app.given.reader = { querySelector: () => move };
  vm.runInContext('view = { reader: given.reader }', page.app);
  page.app.renderFolderChoices();
  page.dom.ruleDialog.open = true;
  page.app.fillRuleTargets(7);
  const untouched = target.options;
  page.app.renderFolderChoices();
  const same = target.options === untouched;

  page.state.folders = [...FOLDERS, { ...FOLDERS[6], id: 8, name: 'Trips' }];
  page.app.renderFolderChoices();
  const names = (select) => select.options.map((option) => option.textContent.trim());
  const chosen = target.value;
  page.state.folders = FOLDERS.slice(0, 6);
  page.app.renderFolderChoices();

  assert.equal(same, true, 'an open list is left alone');
  assert.equal(chosen, '7');
  assert.equal(names(move).includes('Trips'), false, 'and gone again');
  assert.equal(names(target).at(-1), 'New folder...');
  assert.equal(target.value, '', 'its folder is gone');
});

test('a folder that goes away leaves the message being written on screen', async () => {
  const panes = async (composing) => {
    const page = load();
    page.app.given.composer = composing ? {} : null;
    vm.runInContext(`
      composer = given.composer;
      view = { accountId: 1, searchInput: {}, listPane: {}, root: { dataset: { view: 'reader' } } };
      applyDensity = renderFolders = renderMessages = renderReader = loadFirstPage = scheduleHistory = () => {};
    `, page.app);
    Object.assign(page.state, { folders: FOLDERS, folderId: 7 });
    const loading = page.app.loadFolders();
    page.calls.at(-1).answer(FOLDERS.slice(0, 6));
    await loading;
    return [page.state.folderId, vm.runInContext('view.root.dataset.view', page.app)].join();
  };

  assert.equal(await panes(true), '1,reader');
  assert.equal(await panes(false), '1,list');
});
