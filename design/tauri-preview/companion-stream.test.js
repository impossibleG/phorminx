const assert = require('assert');
const {streamEntries, languageShort} = require('./companion-stream.js');

const meeting = {
  capture: 'listening',
  transcript: [
    {startSample: 0, endSample: 100, source: 'computer', text: 'one'},
    {startSample: 100, endSample: 200, source: 'microphone', text: 'two'},
    {startSample: 200, endSample: 300, source: 'computer', text: 'three'},
  ],
  translations: [{startSample: 100, endSample: 200, text: 'dois'}],
  messages: [
    {role: 'Assistant', kind: 'commentary', text: 'c1', atSample: 150},
    {role: 'You', kind: '', text: 'q', atSample: 300},
    {role: 'Assistant', kind: '', text: 'a'},
    {role: 'Assistant', kind: 'commentary', text: 'early', atSample: 50},
  ],
  provisionalText: 'and then',
};

const kinds = (entries) => entries.map((entry) => (entry.type === 'line' ? entry.text : entry.type === 'message' ? entry.message.text : entry.type));

// Together interleaves by time; a message never moves before the one before it.
assert.deepStrictEqual(kinds(streamEntries(meeting, 'together')), ['one', 'c1', 'two', 'three', 'q', 'a', 'early', 'provisional', 'listening']);
// Transcript is lines only; Assistant is messages only.
assert.deepStrictEqual(kinds(streamEntries(meeting, 'transcript')), ['one', 'two', 'three', 'provisional', 'listening']);
assert.deepStrictEqual(kinds(streamEntries(meeting, 'assistant')), ['c1', 'q', 'a', 'early']);

// Speakers and translations.
const lines = streamEntries(meeting, 'transcript').filter((entry) => entry.type === 'line');
assert.deepStrictEqual(lines.map((line) => line.speaker), ['Others', 'You', 'Others']);
assert.strictEqual(lines[1].translation, 'dois');
assert.strictEqual(lines[0].translation, null);

// Messages from a saved session without positions go after the transcript.
const saved = {capture: 'idle', transcript: meeting.transcript, messages: [{role: 'You', text: 'later'}]};
assert.deepStrictEqual(kinds(streamEntries(saved, 'together')), ['one', 'two', 'three', 'later']);

assert.strictEqual(languageShort('English'), 'EN');
assert.strictEqual(languageShort('Portuguese (Brazil)'), 'PT');
assert.strictEqual(languageShort(''), '');
console.log('companion-stream tests passed');
