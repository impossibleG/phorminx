// node prompts.test.js — the Prompts page's pure logic (no DOM, no host).
const assert = require('node:assert/strict');
const logic = require('./prompts.js');

const at = (day, hour = 12, minute = 0) => new Date(2026, 11, day, hour, minute).getTime();
const library = [
  {id: 1, name: 'Commentary: Balanced', body: 'Comment on the meeting.', tags: ['built-in', 'meetings'], version: 1, updatedAtMs: at(10), builtinKey: 'commentary.balanced', usedBy: ['Meeting commentary (Balanced)']},
  {id: 2, name: 'Meeting notes for Ana', body: 'Notes with decisions.', tags: ['meetings', 'email'], version: 3, updatedAtMs: at(9, 18, 12), builtinKey: null, usedBy: ['Settings › Meetings › Default instructions']},
  {id: 3, name: 'Polite email reply', body: 'Reply kindly.', tags: ['email'], version: 2, updatedAtMs: at(4), builtinKey: null, usedBy: []},
  {id: 4, name: 'Format: Balanced', body: 'Improve punctuation.', tags: ['dictation'], version: 1, updatedAtMs: at(10), builtinKey: 'format.balanced', usedBy: ['Settings › Dictation › Custom', 'Per-app rules › outlook.exe']},
];
const ids = (list) => list.map((prompt) => prompt.id);

// Tags must all match; the source switch is separate.
assert.deepEqual(ids(logic.filtered(library, {tags: ['meetings']})), [1, 2]);
assert.deepEqual(ids(logic.filtered(library, {tags: ['meetings', 'email']})), [2], 'a prompt shows only with all chosen tags');
assert.deepEqual(ids(logic.filtered(library, {tags: ['MEETINGS']})), [1, 2], 'tags match regardless of case');
assert.deepEqual(ids(logic.filtered(library, {source: 'builtin'})), [1, 4]);
assert.deepEqual(ids(logic.filtered(library, {source: 'mine'})), [2, 3]);
assert.deepEqual(ids(logic.filtered(library, {tags: ['meetings'], source: 'builtin'})), [1]);
assert.deepEqual(ids(logic.filtered(library, {query: 'reply kindly'})), [3], 'search reads the text too');
assert.deepEqual(ids(logic.filtered(library, {query: '#email'})), [2, 3], 'search reads the tags');
assert.deepEqual(ids(logic.filtered(library, {query: 'balanced', source: 'mine'})), []);
assert.deepEqual(ids(logic.filtered(library)), [1, 2, 3, 4]);

assert.deepEqual(logic.tagCounts(library), [['email', 2], ['meetings', 2], ['dictation', 1]]);
assert.equal(logic.filterCount({tags: ['meetings'], source: 'builtin'}), 2, 'the number on the filter button');
assert.equal(logic.filterCount({tags: [], source: 'all'}), 0);
assert.equal(logic.source('mine'), 'mine');
assert.equal(logic.source('other'), 'all');

assert.equal(logic.meta(library[1]), 'v3 · 9 Dec 2026 · #meetings #email');
assert.equal(logic.meta(library[0]), 'v1 · 10 Dec 2026 · #meetings', 'the built-in tag is the badge, not a #tag');
assert.equal(logic.status(library[1]), 'Used by: Settings › Meetings › Default instructions');
assert.equal(logic.status(library[2]), 'Not used yet');
assert.equal(logic.stamp(at(9, 18, 12)), 'Dec 9, 18:12');

// Tag pills.
assert.deepEqual(logic.addTags(['built-in'], 'dictation, #formatting'), ['built-in', 'dictation', 'formatting']);
assert.deepEqual(logic.addTags(['Email'], 'email,  ,work'), ['Email', 'work'], 'no duplicates, no empty tags');

assert.equal(logic.versionKind({version: 3}, 0, library[3]), 'current');
assert.equal(logic.versionKind({version: 1}, 2, library[3]), 'original', 'a built-in’s first version is the original');
assert.equal(logic.versionKind({version: 1}, 1, library[2]), '');

const form = (prompt, change = {}) => ({name: prompt.name, body: prompt.body, tags: [...prompt.tags], ...change});
assert.equal(logic.dirty(library[2], form(library[2])), false);
assert.equal(logic.dirty(library[2], form(library[2], {body: 'Reply.'})), true);
assert.equal(logic.dirty(library[2], form(library[2], {tags: ['email', 'work']})), true);
assert.equal(logic.dirty(library[3], form(library[3], {name: 'Anything'})), false, 'a built-in name is fixed, so it is never a change');
assert.equal(logic.dirty(null, {name: '', body: '', tags: []}), false);
assert.equal(logic.dirty(null, {name: 'New', body: '', tags: []}), true);

console.log('prompts tests passed');
