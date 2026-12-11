// node home.test.js — Home's pure logic (no DOM, no host).
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const context = vm.createContext({window: {}, Date, Math, Map, Set, Number, String, Array, Promise});
vm.runInContext(fs.readFileSync(path.join(__dirname, 'home.js'), 'utf8'), context);
const logic = context.window.HomeLogic;

// Thursday, December 10 2026, 17:42 local time.
const now = new Date(2026, 11, 10, 17, 42).getTime();
const at = (day, hour, minute = 0) => new Date(2026, 11, day, hour, minute).getTime();

assert.equal(logic.layout('timeline'), 'timeline');
assert.equal(logic.layout(undefined), 'launchpad', 'Launchpad is the default');
assert.equal(logic.layout('mosaic'), 'launchpad');

assert.equal(logic.startOfWeek(now), at(7, 0), 'weeks start on Monday');
assert.equal(logic.startOfWeek(at(13, 23)), at(7, 0), 'Sunday belongs to the week that began on Monday');
assert.equal(logic.startOfDay(now), at(10, 0));

assert.equal(logic.dayWord(at(10, 9), now), 'TODAY');
assert.equal(logic.dayWord(at(9, 18, 52), now), 'YESTERDAY');
assert.equal(logic.dayWord(at(8, 9), now), 'DEC 8');
assert.equal(logic.dayTime(at(10, 14, 30), now), 'Today 14:30');
assert.equal(logic.dayTime(at(11, 9), now), 'Tomorrow 09:00');
assert.equal(logic.until(now + 40 * 60000, now), 'in 40 min');
assert.equal(logic.untilLong(now + 40 * 60000, now), 'in 40 minutes');
assert.equal(logic.untilLong(now + 60 * 60000, now), 'in 1 hour');
assert.equal(logic.until(now + 3 * 86400000, now), '');

assert.deepEqual([...logic.keys('Ctrl+Alt+Space')], ['Ctrl', 'Alt', 'Space']);
assert.deepEqual([...logic.keys('')], []);
assert.equal(logic.appName('C:\\Program Files\\Microsoft Office\\OUTLOOK.EXE'), 'Outlook');
assert.equal(logic.appName('winword.exe'), 'Word');
assert.equal(logic.appName('figma.exe'), 'Figma');
assert.equal(logic.appName(null), '');

// Readiness counts only the systems in use: Vosk is ignored in accurate mode.
const systems = (whisper, vosk = 'needs-attention', ollama = 'ready') => ({
  settings: {recognitionMode: 'accurate'},
  systems: [
    {name: 'Microphone', state: 'ready', message: 'Microphone is ready.'},
    {name: 'Whisper', state: whisper, message: 'The Whisper model isn’t installed'},
    {name: 'Vosk', state: vosk, message: 'Vosk is not installed.'},
    {name: 'Ollama', state: ollama, message: 'Ollama is not running.'},
  ],
});
assert.equal(logic.readiness(systems('ready')).state, 'ready');
const almost = logic.readiness(systems('needs-attention'));
assert.equal(almost.state, 'almost');
assert.equal(almost.title, 'Dictation needs one thing: the Whisper model isn’t installed.');
assert.equal(almost.detail, 'Microphone and Ollama are ready.');
assert.equal(logic.headTitle(almost), 'Almost ready.');
const two = logic.readiness(systems('needs-attention', 'ready', 'needs-attention'));
assert.equal(two.state, 'attention');
assert.equal(logic.readiness(systems('checking')).state, 'checking');
assert.equal(logic.readiness({...systems('ready'), settings: {recognitionMode: 'instant'}}).state, 'almost', 'instant mode needs Vosk');

// The top bar never shows a raw identifier.
assert.equal(logic.statusWord('needsattention'), 'Needs attention');
assert.equal(logic.statusWord('ready', systems('needs-attention')), 'Almost ready');
assert.equal(logic.statusWord('ready', systems('ready')), 'Ready');
assert.equal(logic.statusWord('listening', systems('needs-attention')), 'Listening');
assert.equal(logic.statusWord('needsattention', systems('needs-attention')), 'Almost ready', 'one missing thing is “Almost ready”');
assert.equal(logic.statusWord('needsattention', systems('needs-attention', 'ready', 'needs-attention')), 'Needs attention');
assert.equal(logic.statusWord('nospeech'), 'No speech heard');

// Next meeting: the earliest planned one that has not started.
const plans = [
  {id: 1, title: 'Later', scheduledAtMs: at(11, 9)},
  {id: 2, title: 'Supplier sync', scheduledAtMs: now + 40 * 60000},
  {id: 3, title: 'Started', scheduledAtMs: now - 60000, sessionId: 9},
  {id: 4, title: 'Unscheduled', scheduledAtMs: null},
  {id: 5, title: 'Long past', scheduledAtMs: now - 3600000},
];
assert.equal(logic.nextMeeting(plans, now).title, 'Supplier sync');
assert.equal(logic.nextMeeting([], now), null);

// Most used action resolves to the action's current name, skipping deleted ones.
const used = logic.mostUsedAction([{actionId: 'gone', runs: 9}, {actionId: 'slack', runs: 4}], [{id: 'slack', name: 'Summarise to Slack'}]);
assert.equal(used.name, 'Summarise to Slack');
assert.equal(used.runs, 4);
assert.equal(logic.mostUsedAction([], []), null);

const setup = [
  {id: 'action:startup:disable', title: 'Disable launch at login', available: true, complete: false},
  {id: 'action:validate:accurate:en', title: 'Validate installed recognition', available: true, complete: false},
  {id: 'action:download:whisper-base:sha256-1', title: 'Install Whisper', available: true, complete: false},
  {id: 'action:benchmark:quick', title: 'Run benchmark', available: true, complete: false},
];
assert.equal(logic.fixFor('Whisper', setup).title, 'Install Whisper', 'getting the files comes before validating');
assert.equal(logic.fixFor('Whisper', setup.slice(0, 2)).title, 'Validate installed recognition');
assert.equal(logic.fixFor('Whisper', setup.slice(0, 1)), null, 'launch at login never fixes dictation');
assert.equal(logic.fixFor('Ollama', setup), null);
assert.equal(logic.fixFor('Ollama', [{id: 'action:external:start:ollama', title: 'Start Ollama', available: true, complete: false}]).title, 'Start Ollama');

assert.equal(logic.healthIssue('Speech model', 'Whisper model not found.'), 'Speech model missing.');
assert.equal(logic.healthIssue('Ollama', 'Ollama is not running.'), 'Ollama not running.');
assert.equal(logic.healthIssue('Microphone', 'Windows blocks microphone access'), 'Microphone: Windows blocks microphone access.');
assert.equal(logic.fixWord(setup[2]), 'Install');
assert.equal(logic.fixWord(setup[1]), 'Fix');
assert.equal(logic.fixWord(null), 'Open Setup');

assert.equal(logic.fixSize({title: 'Install Whisper Small', detail: 'Downloads 466 MB from Hugging Face.'}), '466 MB');
assert.equal(logic.fixSize({title: 'Validate installed recognition', detail: ''}), '');
assert.equal(logic.fixSize(null), '');

assert.equal(logic.modelName('Whisper Base · English · not installed'), 'Whisper Base');
assert.equal(logic.modelName('Whisper Large Turbo · most accurate · not installed'), 'Whisper Large Turbo');
assert.equal(logic.modelName('Llama 3.2 (3B)'), 'Llama 3.2');
assert.equal(logic.sentence('Whisper model not found'), 'Whisper model not found.');
assert.equal(logic.sentence('The microphone is muted'), 'the microphone is muted.');
assert.equal(logic.instructionsName('@{prompt:18}', [{id: 18, name: 'Supplier call coach'}]), 'Supplier call coach');
assert.equal(logic.instructionsName('@{prompt:19}', [{id: 18, name: 'Supplier call coach'}]), '', 'a deleted prompt shows nothing');
assert.equal(logic.instructionsName('Ask about delivery dates\nand prices', []), 'Ask about delivery dates');
assert.equal(logic.instructionsName('', []), '');

assert.equal(logic.unreadTotal({contacts: [{unread: 2}, {unread: 1, blocked: true}, {unread: 0}]}), 2);

// The feed: newest first, captures grouped, messages with their unread count.
const feed = logic.feed({
  feedSinceMs: at(9, 0),
  history: [
    {id: 11, createdAtMs: at(10, 16, 41), preview: 'Please move the supplier sync', targetApp: 'OUTLOOK.EXE'},
    {id: 10, createdAtMs: at(9, 18, 52), preview: 'Note for the board update', targetApp: 'WINWORD.EXE'},
    {id: 9, createdAtMs: at(8, 10), preview: 'Too old', targetApp: null},
  ],
  home: {
    meetings: [{id: 7, title: 'Weekly ops', createdAtMs: at(10, 10, 8), endedAtMs: at(10, 11), hasFinal: true, hasSummary: true}],
    captures: [
      {investigationId: 3, investigationTitle: 'Supplier contract review', kind: 'image', label: 'Clause 7.2 screenshot', createdAtMs: at(10, 15, 2)},
      {investigationId: 3, investigationTitle: 'Supplier contract review', kind: 'link', label: 'Price index', createdAtMs: at(10, 15, 0)},
    ],
    incoming: [{contactId: 4, contactName: 'Ana Ribeiro', text: 'Can you send the numbers?', atMs: at(10, 17, 20), unread: true}],
  },
  messaging: {contacts: [{id: 4, unread: 2}]},
}, now);
assert.deepEqual([...feed.map((item) => item.kind)], ['message', 'dictation', 'capture', 'meeting', 'dictation']);
assert.equal(feed[0].title, 'Ana Ribeiro · 2 new messages');
assert.equal(feed[0].detail, '“Can you send the numbers?”');
assert.equal(feed[1].title, 'Dictation in Outlook');
assert.equal(feed[2].title, '2 captures in “Supplier contract review”');
assert.equal(feed[2].detail, 'Price index · Clause 7.2 screenshot', 'captures read in the order they were taken');
assert.equal(feed[3].title, 'Weekly ops · 52 min, saved');
assert.equal(feed[3].detail, 'Final transcript ready · summary written');
const groups = logic.grouped(feed, now);
assert.deepEqual([...groups.map((group) => group.word)], ['TODAY', 'YESTERDAY']);
assert.equal(groups[1].items[0].title, 'Dictation in Word');

console.log('home tests passed');
