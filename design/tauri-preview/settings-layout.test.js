const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const context = {window: {}};
vm.createContext(context);
vm.runInContext(fs.readFileSync(path.join(__dirname, 'settings-layout.js'), 'utf8'), context);
const logic = context.window.SettingsLayoutLogic;
const plain = (value) => JSON.parse(JSON.stringify(value));

// Save bar text.
assert.equal(logic.unsavedText([]), 'Unsaved changes.');
assert.equal(logic.unsavedText(['Strength']), 'Unsaved changes: Strength.');
assert.equal(logic.unsavedText(['Strength', 'Strength', ' Microphone ']), 'Unsaved changes: Strength, Microphone.');
assert.equal(logic.unsavedText(['A', 'B', 'C', 'D', 'E']), 'Unsaved changes: A, B, C and 2 more.');
assert.equal(logic.SAVED, 'All changes saved.');

// When the last check happened, in local time.
const now = new Date(2026, 11, 10, 18, 0).getTime();
const at = (y, m, d, h, min) => new Date(y, m, d, h, min).getTime() / 1000;
assert.equal(logic.whenText(at(2026, 11, 10, 17, 42), now), 'today at 17:42');
assert.equal(logic.whenText(at(2026, 11, 9, 9, 5), now), 'yesterday at 09:05');
assert.equal(logic.whenText(at(2026, 11, 4, 11, 20), now), 'Dec 4 at 11:20');

// The Updates panel: green current, amber ready, grey checking or unknown.
const base = {installedVersion: '0.2.10', dailyChecks: true, automaticInstall: true, configured: true, busy: false, availableVersion: null, downloaded: false, scheduled: false, lastSuccessfulCheck: at(2026, 11, 10, 17, 42), checkError: null, notice: ''};
assert.deepEqual(plain(logic.updateStatus(base, now)), {state: 'current', title: 'Up to date', detail: 'Last checked today at 17:42 · GitHub Releases, signature verified'});
assert.equal(logic.updateStatus({...base, busy: true}, now).state, 'checking');
assert.equal(logic.updateStatus({...base, busy: true}, now).title, 'Checking for updates…');
assert.deepEqual(plain(logic.updateStatus({...base, availableVersion: '0.2.11', downloaded: true}, now)), {state: 'ready', title: '0.2.11 is downloaded', detail: 'Installs on restart, or after 30 idle minutes.'});
assert.equal(logic.updateStatus({...base, availableVersion: '0.2.11', downloaded: true, automaticInstall: false}, now).detail, 'Installs when you restart Phorminx.');
assert.equal(logic.updateStatus({...base, availableVersion: '0.2.11'}, now).title, '0.2.11 is available');
assert.equal(logic.updateStatus({...base, availableVersion: '0.2.11', busy: true}, now).title, 'Downloading 0.2.11…');
assert.equal(logic.updateStatus({...base, availableVersion: '0.2.11', downloaded: true, scheduled: true}, now).title, '0.2.11 installs when Phorminx closes');
assert.equal(logic.updateStatus({...base, lastSuccessfulCheck: null}, now).title, 'Not checked yet');
assert.equal(logic.updateStatus({...base, lastSuccessfulCheck: null}, now).state, 'idle');
const failed = logic.updateStatus({...base, checkError: 'GitHub could not be reached.'}, now);
assert.equal(failed.state, 'idle');
assert.equal(failed.title, 'Could not check for updates');
assert.match(failed.detail, /^GitHub could not be reached\. Last checked today at 17:42/);
assert.equal(logic.updateStatus({...base, configured: false}, now).state, 'idle');
assert.equal(logic.updateStatus({...base, configured: false}, now).title, 'Updates are off in this build');

// Meetings saves only its instructions; Models saves only the provider.
const savedProvider = {kind: 'ollama', model: 'llama3.2:3b', fallbackModel: '', endpoint: 'http://127.0.0.1:11434', preset: 'Saved instructions'};
const formProvider = {kind: 'ollama', model: 'qwen2.5:7b', fallbackModel: 'llama3.2:3b', endpoint: 'http://127.0.0.1:11434', apiKey: 'typed', clearCredential: true, preset: 'New instructions'};
const meetingsOnly = logic.providerPayload(savedProvider, formProvider, {preset: true});
assert.equal(meetingsOnly.preset, 'New instructions');
assert.equal(meetingsOnly.model, 'llama3.2:3b', 'a pending Models choice is not saved by Meetings');
assert.equal(meetingsOnly.fallbackModel, '');
assert.equal(meetingsOnly.apiKey, '', 'a blank key keeps the saved key');
assert.equal(meetingsOnly.clearCredential, false);
const modelsOnly = logic.providerPayload(savedProvider, formProvider, {provider: true});
assert.equal(modelsOnly.model, 'qwen2.5:7b');
assert.equal(modelsOnly.apiKey, 'typed');
assert.equal(modelsOnly.clearCredential, true);
assert.equal(modelsOnly.preset, 'Saved instructions', 'unsaved Meetings instructions are not saved by Models');
const both = logic.providerPayload(savedProvider, formProvider, {provider: true, preset: true});
assert.deepEqual([both.model, both.preset], ['qwen2.5:7b', 'New instructions']);

console.log('settings-layout tests passed');
