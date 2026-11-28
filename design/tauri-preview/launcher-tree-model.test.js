const assert = require('node:assert/strict');
const tree = require('./launcher-tree-model.js');

const action = (path, name, reason = null) => ({digit: path.at(-1), path, kind: 'action', name, reason, children: [], freeDigits: [], level: path.length - 1});
const group = (path, name, children, freeDigits) => ({digit: path.at(-1), path, kind: 'group', name, reason: null, children, freeDigits, level: path.length});

// Key 3 Messages, 4 Investigations, 5 Work › (1 Lock, 2 Tools › (1 Save)), 6 Unlock (greyed), 7-9 free.
const tools = group([5, 2], 'Tools', [action([5, 2, 1], 'Save secret')], [2, 3, 4, 5, 6, 7, 8, 9]);
const work = group([5], 'Work', [action([5, 1], 'Lock now'), tools], [3, 4, 5, 6, 7, 8, 9]);
const page = {
  maxDepth: 4,
  slots: [
    {digit: 3, usedBy: 'Messages', node: null},
    {digit: 4, usedBy: 'Investigations', node: null},
    {digit: 5, usedBy: null, node: work},
    {digit: 6, usedBy: null, node: action([6], 'Unlock', 'only while locked')},
    {digit: 7, usedBy: null, node: null},
    {digit: 8, usedBy: null, node: null},
    {digit: 9, usedBy: null, node: null},
  ],
};

// Walking and finding.
assert.deepEqual(tree.nodes(page).map((n) => tree.pathKey(n.path)), ['5', '5.1', '5.2', '5.2.1', '6']);
assert.equal(tree.findNode(page, [5, 2]).name, 'Tools');
assert.equal(tree.findNode(page, [5, 9]), null);
assert.equal(tree.breadcrumb(page, [5, 2]), 'Work › Tools');
assert.equal(tree.groupLevels(work), 2);
assert.equal(tree.groupLevels(tree.findNode(page, [6])), 0);

// Free keys: the main panel skips keys others use.
assert.deepEqual(tree.freeRoot(page), [7, 8, 9]);
assert.deepEqual(tree.freeDigits(page, []), [7, 8, 9]);
assert.deepEqual(tree.freeDigits(page, [5]), [3, 4, 5, 6, 7, 8, 9]);
assert.deepEqual(tree.freeDigits(page, [6]), []);

// Moving: never into itself, its own group, or past the depth limit.
assert.deepEqual(tree.moveTargets(page, [5]).map((t) => t.path), []);
assert.deepEqual(tree.moveTargets(page, [5, 2, 1]).map((t) => t.path), [[], [5]]);
assert.deepEqual(tree.moveTargets(page, [6]).map((t) => t.path), [[5], [5, 2]]);
assert.equal(tree.moveTargets(page, [6])[1].label, 'Key 5 › 2: Work › Tools');
const shallow = {...page, maxDepth: 2};
assert.deepEqual(tree.moveTargets(shallow, [5, 2]).map((t) => t.path), [[]]);
assert.deepEqual(tree.moveTargets(shallow, [6]).map((t) => t.path), [[5], [5, 2]]);
const noRoom = {...page, slots: page.slots.map((s) => (s.node || s.usedBy ? s : {...s, usedBy: 'Action'}))};
assert.deepEqual(tree.moveTargets(noRoom, [5, 1]).map((t) => t.path), [[5, 2]]);

// What the launcher shows.
assert.deepEqual(tree.panelRows(page, []).map((r) => [r.key, r.label, Boolean(r.dimmed)]), [
  [1, 'Dictate', false], [2, 'Start meeting', false], [3, 'Messages', false], [4, 'Investigations', false],
  [5, 'Work ›', false], [6, 'Unlock (only while locked)', true], [0, 'Give feedback', false],
]);
assert.deepEqual(tree.panelRows(page, [5]).map((r) => [r.key, r.label, Boolean(r.group)]), [[1, 'Lock now', false], [2, 'Tools ›', true]]);
assert.deepEqual(tree.panelRows(page, [6]), []);

console.log('launcher-tree-model tests passed');
