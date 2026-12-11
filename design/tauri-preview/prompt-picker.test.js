const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const context = {window: {}};
vm.createContext(context);
vm.runInContext(fs.readFileSync(path.join(__dirname, 'prompt-picker.js'), 'utf8'), context);
const logic = context.window.PromptPickerLogic;
const plain = (value) => JSON.parse(JSON.stringify(value));

const prompts = [
  {id: 1, name: 'Formatting: Balanced', tags: ['built-in', 'dictation'], body: 'Improve punctuation.', builtinKey: 'format.balanced', usedBy: ['Dictation (Balanced formatting)', 'Dictation (Custom formatting)']},
  {id: 2, name: 'Meeting instructions', tags: ['built-in', 'meetings'], body: 'Help me respond.', builtinKey: 'meeting.instructions', usedBy: []},
  {id: 3, name: 'my custom formatting', tags: ['dictation'], body: 'Keep names. @[Lists]', builtinKey: null, usedBy: []},
  {id: 4, name: 'Lists', tags: [], body: 'Use bullets for steps.', builtinKey: null},
];

// A field stores exactly one reference by id; anything else is not one.
assert.equal(logic.reference(12), '@{prompt:12}');
assert.equal(logic.referenceId(' @{prompt:12} '), 12);
for (const value of ['', 'free text', '@{prompt:0}', '@{prompt:x}', '@{prompt:12} more', '@[Lists]', null, undefined]) {
  assert.equal(logic.referenceId(value), null, String(value));
}

// What the field shows.
assert.deepEqual(plain(logic.state('@{prompt:3}', prompts, 'format.balanced')), {kind: 'prompt', prompt: prompts[2]});
assert.deepEqual(plain(logic.state('@{prompt:99}', prompts, 'format.balanced')), {kind: 'missing', id: 99});
assert.deepEqual(plain(logic.state('', prompts, 'meeting.instructions')), {kind: 'default', prompt: prompts[1]});
assert.deepEqual(plain(logic.state('  ', prompts, '')), {kind: 'empty'});
assert.deepEqual(plain(logic.state('', [], 'format.balanced')), {kind: 'empty'});
assert.deepEqual(plain(logic.state(' Old free text ', prompts, 'format.balanced')), {kind: 'text', text: 'Old free text'});

// Search covers name, text and tags; the tag filter narrows; the chosen
// prompt comes first, then the user's own, then built-ins, by name.
const names = (list) => list.map((prompt) => prompt.name);
assert.deepEqual(names(logic.filter(prompts, '', null, null)), ['Lists', 'my custom formatting', 'Formatting: Balanced', 'Meeting instructions']);
assert.deepEqual(names(logic.filter(prompts, '', null, 2)), ['Meeting instructions', 'Lists', 'my custom formatting', 'Formatting: Balanced']);
assert.deepEqual(names(logic.filter(prompts, 'BULLETS', null, null)), ['Lists']);
assert.deepEqual(names(logic.filter(prompts, 'meet', null, null)), ['Meeting instructions']);
assert.deepEqual(names(logic.filter(prompts, '', 'dictation', null)), ['my custom formatting', 'Formatting: Balanced']);
assert.deepEqual(names(logic.filter(prompts, 'nothing like this', null, null)), []);
assert.deepEqual(plain(logic.tags(prompts)), ['built-in', 'dictation', 'meetings']);

// Where a prompt is used.
assert.equal(logic.usedBy(prompts[0]), 'Used by: Dictation (Balanced formatting), Dictation (Custom formatting)');
assert.equal(logic.usedBy(prompts[1]), 'Not used anywhere yet');
assert.equal(logic.usedBy(prompts[3]), 'Not used anywhere yet');

// New and edited prompts are checked like the library checks them.
assert.deepEqual(plain(logic.parseTags(' Work, #email, work,, ')), ['work', 'email']);
assert.equal(logic.problem('  ', 'x', prompts, null), 'Give the prompt a name.');
assert.equal(logic.problem('Use [this]', 'x', prompts, null), 'A prompt name cannot contain [ or ].');
assert.equal(logic.problem('n'.repeat(81), 'x', prompts, null), 'The name is too long.');
assert.equal(logic.problem('LISTS', 'x', prompts, null), 'Another prompt already has this name.');
assert.equal(logic.problem('Lists', 'x', prompts, 4), '');
assert.equal(logic.problem('New one', '   ', prompts, null), 'Write the instructions.');
assert.equal(logic.problem('  New   one ', 'Do it.', prompts, null), '');

console.log('prompt-picker tests passed');
