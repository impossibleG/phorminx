const assert = require('node:assert/strict');
const {wordChanges, sessionStatus, day, duration, edges} = require('./saved-session.js');

// Only the words the cleanup changed are marked, with what was heard.
const runs = wordChanges('we can sign by thirsty', 'we can sign by Thursday.');
assert.deepEqual(runs, [
  {text: 'we can sign by', changed: false, heard: ''},
  {text: 'Thursday.', changed: true, heard: 'thirsty'},
]);
assert.deepEqual(wordChanges('same words here', 'Same words here'), [{text: 'Same words here', changed: false, heard: ''}]);
const merged = wordChanges('the four cast was low', 'the forecast was low');
assert.equal(merged.filter((run) => run.changed).length, 1);
assert.equal(merged.find((run) => run.changed).heard, 'four cast');

assert.equal(sessionStatus({id: 1, finalState: 'done'}), 'Final transcript ready');
assert.equal(sessionStatus({id: 1, finalState: ''}), 'Live transcript only');
assert.equal(sessionStatus({id: 2, finalState: 'pending'}, {sessionId: 2, state: 'running', percent: 42}), 'Making the final transcript · 42%');

const now = new Date(2026, 11, 9, 10, 0);
assert.equal(day(new Date(2026, 11, 9, 8, 0).getTime(), now), 'Today');
assert.equal(day(new Date(2026, 11, 8, 23, 0).getTime(), now), 'Yesterday');
assert.equal(day(new Date(2026, 11, 5).getTime(), now), 'Dec 5');
assert.equal(day(new Date(2025, 11, 5).getTime(), now), 'Dec 5, 2025');
assert.equal(duration(52 * 60), '52 min');
assert.equal(duration(95 * 60), '1 h 35 min');
assert.equal(duration(65 * 60), '1 h 05 min');

// Live text matched by time can hold words of the next line; they are not shown as heard.
const edge = wordChanges('is that mostly the vendor contract or the hiring freeds so if we', 'Is that mostly the vendor contract or the hiring freeze?', true);
assert.deepEqual(edge.filter((run) => run.changed), [{text: 'freeze?', changed: true, heard: 'freeds'}]);
const added = wordChanges('we can sign by', 'we can sign by Thursday.', true);
assert.deepEqual(added.filter((run) => run.changed), [{text: 'Thursday.', changed: true, heard: ''}]);

// The dashes go under the words, not the punctuation around them.
assert.deepEqual(edges('freeze?'), ['', 'freeze', '?']);
assert.deepEqual(edges('"hiring freeze."'), ['"', 'hiring freeze', '."']);
assert.deepEqual(edges('Thursday'), ['', 'Thursday', '']);
assert.deepEqual(edges('—'), ['', '—', '']);
console.log('saved-session tests passed');
