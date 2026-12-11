// What the companion's single stream shows, in order. Pure, so it can be
// tested with node: companion-stream.test.js.
//
// Transcript: the lines only. Assistant: commentary, questions and answers
// only. Together: both, in time order. A message is placed after the last
// transcript line that ended before it (`atSample`); a message without a
// position (an answer, or one read back from a saved session) follows the
// message before it.

const SPEAKERS = {microphone: 'You', computer: 'Others'};

function streamEntries(meeting, view, split = (text, source) => [{source, text}]) {
  const entries = [];
  const showLines = view !== 'assistant';
  const showMessages = view !== 'transcript';
  const translated = new Map((meeting.translations || []).map((line) => [`${line.startSample}:${line.endSample}`, line.text]));

  const lines = [];
  if (showLines) {
    for (const line of meeting.transcript || []) {
      const parts = split(line.text, line.source);
      const translation = translated.get(`${line.startSample}:${line.endSample}`);
      parts.forEach((part, index) => {
        lines.push({
          type: 'line',
          at: Number(line.endSample) || 0,
          speaker: SPEAKERS[part.source] || '',
          source: part.source || '',
          text: part.text,
          translation: translation === undefined ? null : translation,
          partIndex: index,
          partCount: parts.length,
          key: `${line.startSample}:${index}`,
        });
      });
    }
  }

  const messages = [];
  if (showMessages) {
    let previous = -1;
    (meeting.messages || []).forEach((message, index) => {
      const own = Number.isFinite(message.atSample) ? message.atSample : null;
      let at = own === null ? (previous < 0 ? Number.MAX_SAFE_INTEGER : previous) : own;
      if (at < previous) at = previous;
      previous = at;
      messages.push({type: 'message', at, message, index, key: `m${index}`});
    });
  }

  // Lines first on a tie: a comment is about what was just said.
  let li = 0;
  let mi = 0;
  while (li < lines.length || mi < messages.length) {
    if (mi >= messages.length || (li < lines.length && lines[li].at <= messages[mi].at)) entries.push(lines[li++]);
    else entries.push(messages[mi++]);
  }

  if (showLines && meeting.provisionalText) {
    const text = split(meeting.provisionalText, '').map((part) => part.text).join(' ').trim();
    if (text) entries.push({type: 'provisional', text, key: 'provisional'});
  }
  if (showLines && meeting.capture === 'listening') entries.push({type: 'listening', key: 'listening'});
  return entries;
}

// The short label on the translation button: "EN" for English, and so on.
function languageShort(name) {
  const value = String(name || '').trim();
  if (!value) return '';
  const known = {
    'chinese (simplified)': 'ZH', 'chinese (traditional)': 'ZH', 'portuguese (brazil)': 'PT', 'portuguese (portugal)': 'PT',
    japanese: 'JA', korean: 'KO', greek: 'EL', hebrew: 'HE', persian: 'FA', ukrainian: 'UK', swedish: 'SV', danish: 'DA', czech: 'CS',
  };
  return known[value.toLowerCase()] || value.slice(0, 2).toUpperCase();
}

if (typeof module !== 'undefined') module.exports = {streamEntries, languageShort};
