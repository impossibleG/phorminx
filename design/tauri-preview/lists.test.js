const assert = require('node:assert/strict');
const {matches, emptyText, step} = require('./lists.js');

// Every word of the search has to appear, in any field, in any case.
assert.equal(matches('', 'anything'), true);
assert.equal(matches('  ', 'anything'), true);
assert.equal(matches('jira', 'Create a Jira ticket', 'https://acme.atlassian.net'), true);
assert.equal(matches('acme ticket', 'Create a Jira ticket', 'https://acme.atlassian.net'), true);
assert.equal(matches('acme slack', 'Create a Jira ticket', 'https://acme.atlassian.net'), false);
assert.equal(matches('PHORMINX', 'fornix', 'Phorminx'), true);
assert.equal(matches('x', null, undefined), false);

// The empty line says what is missing.
assert.equal(emptyText('', 'No saved actions yet. New action creates one.'), 'No saved actions yet. New action creates one.');
assert.equal(emptyText(' invoice ', 'No saved actions yet.'), 'Nothing matches “invoice”.');

// Up from the first row returns to the search box; Down stops at the last row.
assert.equal(step(-1, 1, 3), 0);
assert.equal(step(-1, -1, 3), -1);
assert.equal(step(0, -1, 3), -1);
assert.equal(step(1, 1, 3), 2);
assert.equal(step(2, 1, 3), 2);
assert.equal(step(-1, 1, 0), -1);

console.log('lists tests passed');
