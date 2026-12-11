const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const context = {window: {}};
vm.createContext(context);
vm.runInContext(fs.readFileSync(path.join(__dirname, 'messages-compose.js'), 'utf8'), context);
const logic = context.window.ComposeLogic;

// 13px text at line-height 1.5 is 19.5px a line, with 18px of padding.
assert.equal(logic.MAX_LINES, 6);
assert.equal(logic.fitHeight(38, 19.5, 18, 66), 66, 'never shorter than the buttons column');
assert.equal(logic.fitHeight(96, 19.5, 18, 66), 96, 'grows with the text');
assert.equal(logic.fitHeight(500, 19.5, 18, 66), 135, 'stops at six lines');
assert.equal(logic.overflows(135, 19.5, 18), false);
assert.equal(logic.overflows(160, 19.5, 18), true);
assert.equal(logic.countText(486, 4000), '486 / 4000');

console.log('messages-compose tests passed');
