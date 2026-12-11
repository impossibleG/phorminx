// Live companion. One stream (companion-stream.js) and three panels that float
// over it: Important items, Commentary (on/off, who answers, focus, how often)
// and Translation (language, what to show). Backend: meeting_snapshot,
// meeting_action, meeting_layout and meeting_save_translation.
const invoke = window.__TAURI__?.core?.invoke;
const byId = (id) => document.getElementById(id);
const frame = byId('window-frame');
const stream = byId('stream');
let revision = -1;
let refreshInFlight = false;
let currentCapture = 'idle';
let layoutInitialized = false;
let splitFraction = 570;
let streamKey = '';
let finishRequested = false;
let sawRecording = false;
let itemsKey = '';
let currentItems = [];
let latest = null;
let showAllLanguages = false;
// The message over the bottom of the stream: one at a time, each with ×.
const messages = {notice: '', dismissedNotice: '', local: '', localProblem: false, polled: false, dismissedPoll: '', audioMuted: false};
// The audio warnings meeting capture reports (meeting_audio.rs). They can be
// hidden for the rest of a meeting.
const AUDIO_WARNINGS = [
  'audio reported a timing discontinuity',
  'Windows rerouted the audio stream',
  'Windows declined real-time scheduling',
];
const PROBLEM = /\b(fail(ed|s|ure)?|could not|couldn't|can't|cannot|error|unavailable|not available|denied|refused|lost)\b/i;
const dismissed = new Set();
const CAPTURE_LABELS = {idle: 'FINISHED', starting: 'STARTING…', listening: 'REC', stopping: 'FINISHING…'};
const INTERVALS = [[15, '15 s'], [30, '30 s'], [60, '1 min'], [120, '2 min']];
const COMMON_LANGUAGES = ['English', 'Portuguese (Brazil)', 'Spanish'];
const LANGUAGES = ['Arabic', 'Bengali', 'Chinese (Simplified)', 'Chinese (Traditional)', 'Czech', 'Danish', 'Dutch', 'English', 'Finnish', 'French', 'German', 'Greek', 'Hebrew', 'Hindi', 'Hungarian', 'Indonesian', 'Italian', 'Japanese', 'Korean', 'Norwegian', 'Persian', 'Polish', 'Portuguese (Brazil)', 'Portuguese (Portugal)', 'Romanian', 'Russian', 'Spanish', 'Swedish', 'Tagalog', 'Thai', 'Turkish', 'Ukrainian', 'Urdu', 'Vietnamese'];
const AI_LINK_NAMES = {claude: 'Claude', codex: 'ChatGPT', connected: 'Your AI'};

function node(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

function chip(label, selected, onClick, className = 'chip') {
  const button = node('button', `${className}${selected ? ' sel' : ''}`, label);
  button.type = 'button';
  button.setAttribute('role', 'radio');
  button.setAttribute('aria-checked', String(selected));
  button.addEventListener('click', onClick);
  return button;
}

function nearBottom(element) {
  return element.scrollHeight - element.scrollTop - element.clientHeight < 72;
}

// Messages float over the bottom of the stream until × dismisses them; a
// dismissed message stays gone while it is still the current one. Audio
// warnings can also be hidden until this meeting ends.
function isAudioWarning(text) {
  return Boolean(text) && AUDIO_WARNINGS.some((part) => text.includes(part));
}

// A real problem is drawn in red and offers only ×.
function isProblem(text) {
  return Boolean(text) && !isAudioWarning(text) && PROBLEM.test(text);
}

function showMessage() {
  const element = byId('status-strip');
  const notice = messages.notice && messages.notice !== messages.dismissedNotice
    && !(messages.audioMuted && isAudioWarning(messages.notice)) ? messages.notice : '';
  const text = messages.local || notice;
  element.hidden = !text;
  if (!text) return;
  const audio = isAudioWarning(text);
  element.classList.toggle('audio', audio);
  element.classList.toggle('bad', !audio && (text === messages.local ? messages.localProblem : isProblem(text)));
  byId('status-text').textContent = text;
  byId('status-actions').hidden = !audio;
}

// A message from this window, such as a failed click: shown until dismissed
// or replaced.
function toast(text, problem = false) {
  messages.local = String(text || '');
  messages.localProblem = problem;
  messages.polled = false;
  showMessage();
}

// A failed refresh repeats every second: once dismissed it stays gone, and it
// leaves by itself when refreshing works again.
function pollFailed(text) {
  if (text === messages.dismissedPoll || (messages.local && !messages.polled)) return;
  messages.local = text;
  messages.localProblem = true;
  messages.polled = true;
  showMessage();
}

function pollWorked() {
  messages.dismissedPoll = '';
  if (messages.polled) { messages.local = ''; messages.polled = false; showMessage(); }
}

// The meeting's own notice, read from every snapshot.
function setNotice(text) {
  const next = String(text || '');
  if (next !== messages.notice) {
    messages.notice = next;
    messages.dismissedNotice = '';
    if (next) messages.local = '';
  }
  showMessage();
}

function dismissMessage() {
  if (messages.local) {
    if (messages.polled) messages.dismissedPoll = messages.local;
    messages.local = '';
    messages.polled = false;
  } else {
    messages.dismissedNotice = messages.notice;
  }
  showMessage();
}

function muteAudioWarnings() {
  messages.audioMuted = true;
  if (isAudioWarning(messages.local)) messages.local = '';
  showMessage();
}

function persistLayout() {
  if (!invoke) return;
  void invoke('meeting_layout', {view: frame.dataset.view, language: frame.dataset.language, split: splitFraction})
    .catch((error) => toast(String(error), true));
}

function selectLayout(group, value) {
  const attribute = group === 'view' ? 'roomTab' : 'languageChoice';
  const selector = group === 'view' ? '[data-room-tab]' : '[data-language-choice]';
  frame.dataset[group] = value;
  document.querySelectorAll(selector).forEach((button) => {
    const on = button.dataset[attribute] === value;
    button.classList.toggle('active', on);
    button.setAttribute(group === 'view' ? 'aria-selected' : 'aria-checked', String(on));
  });
  streamKey = '';
  if (latest) renderStream(latest);
}

// ---- Panels -------------------------------------------------------------

function openPanel(name) {
  byId('panel-caret').hidden = true;
  for (const button of document.querySelectorAll('[data-panel]')) {
    const open = button.dataset.panel === name && button.getAttribute('aria-expanded') !== 'true';
    button.setAttribute('aria-expanded', String(open));
    const panel = byId(`${button.dataset.panel}-panel`);
    panel.hidden = !open;
    if (open) {
      // As drawn: the panel hangs 5px under the header, with a small pointer
      // centred under the button that opened it.
      const top = document.querySelector('.cmp-head').offsetHeight + 5;
      panel.style.top = `${top}px`;
      const caret = byId('panel-caret');
      const box = button.getBoundingClientRect();
      const frameBox = document.querySelector('.cmp').getBoundingClientRect();
      caret.style.top = `${top - 7}px`;
      caret.style.left = `${Math.round(box.left - frameBox.left + box.width / 2 - 7)}px`;
      caret.hidden = false;
      if (name === 'items') byId('items-text').focus();
      if (name === 'commentary') void aiSetup?.refresh();
    }
  }
}

function closePanels() {
  byId('panel-caret').hidden = true;
  for (const button of document.querySelectorAll('[data-panel][aria-expanded=true]')) {
    button.setAttribute('aria-expanded', 'false');
    byId(`${button.dataset.panel}-panel`).hidden = true;
  }
}

for (const button of document.querySelectorAll('[data-panel]')) {
  button.addEventListener('click', (event) => { event.stopPropagation(); openPanel(button.dataset.panel); });
}
document.addEventListener('pointerdown', (event) => {
  if (event.target.closest('.cmp-panel, [data-panel]')) return;
  closePanels();
});
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape') return;
  const open = document.querySelector('[data-panel][aria-expanded=true]');
  if (!open) return;
  closePanels();
  open.focus();
});

// ---- Stream -------------------------------------------------------------

function renderLine(entry, meeting) {
  const row = node('div', `cmp-line${entry.translation ? ' translated' : ''}`);
  const speaker = entry.speaker === 'You' ? 'you' : entry.speaker === 'Others' ? 'others' : '';
  row.append(node('span', `who ${speaker}`, entry.speaker));
  const content = node('div');
  content.append(node('p', 'original', entry.text));
  if (entry.translation) {
    // A translation that covers several parts arrives once, on the last part.
    const parts = translationParts(entry.translation, entry.partCount);
    if (parts[entry.partIndex]) content.append(node('p', 'translation', parts[entry.partIndex]));
  } else if (entry.translation === null && meeting.translationActive && meeting.capture !== 'idle' && entry.isLast) {
    content.append(node('p', 'pending', 'Translating…'));
  }
  row.append(content);
  return row;
}

function messageLabel(line) {
  if (line.role === 'You') return 'YOU ASKED';
  if (line.kind === 'commentary') {
    const style = COMMENTARY_STYLES.find(([value]) => value === (latest?.commentaryStyle || ''));
    const who = latest?.aiLinkLabel || 'COMMENTARY';
    return style && style[0] ? `${style[1].toUpperCase()} · ${who.toUpperCase()}` : who === 'COMMENTARY' ? 'COMMENTARY' : `COMMENTARY · ${who.toUpperCase()}`;
  }
  if (line.kind === 'ai-link') return String(line.role || 'AI').toUpperCase();
  return 'ANSWER';
}

// A question and the answer that follows it share one card, as drawn.
function answerParts(line) {
  if (!line.text) return [node('p', '', line.status === 'waiting' ? 'Thinking…' : '')];
  const body = node('div', 'markdown');
  body.append(renderMarkdown(line.text));
  const parts = [body];
  if (line.status === 'failed' || line.status === 'stopped') parts.push(node('div', 'status', line.status));
  return parts;
}

function renderMessage(entry, meeting, answer = null) {
  const line = entry.message;
  const commentary = line.kind === 'commentary';
  const card = node('div', `cmp-card ${line.role === 'You' ? 'question' : commentary ? 'commentary' : 'answer'}`);
  const head = node('div', 'cmp-card-head');
  head.append(node('span', '', messageLabel(line)));
  if (commentary) {
    const dismiss = node('button', '', 'Dismiss');
    dismiss.type = 'button';
    dismiss.addEventListener('click', () => { dismissed.add(line.text); streamKey = ''; renderStream(latest); });
    head.append(dismiss);
  }
  card.append(head);
  const parts = commentary ? commentaryParts(line.text) : {body: line.text, pins: []};
  if (line.role === 'You' || !line.text) {
    card.append(node('p', line.role === 'You' ? 'q' : '', line.text || (line.status === 'waiting' ? 'Thinking…' : '')));
  } else {
    const body = node('div', 'markdown');
    body.append(renderMarkdown(parts.body));
    card.append(body);
  }
  for (const pin of parts.pins) {
    const pinned = hasItem(meeting.importantItems, pin);
    const button = node('button', 'cmp-pin', pinned ? `Pinned · ${pin}` : `+ Pin as important · ${pin}`);
    button.type = 'button';
    button.disabled = pinned;
    button.addEventListener('click', () => { void action('pin-item', pin).catch(() => {}); });
    card.append(button);
  }
  if (line.status === 'failed' || line.status === 'stopped') card.append(node('div', 'status', line.status));
  if (answer) card.append(...answerParts(answer.message));
  return card;
}

function renderStream(meeting) {
  const view = frame.dataset.view;
  const key = JSON.stringify([view, meeting.transcript, meeting.translations, meeting.provisionalText, meeting.capture,
    meeting.translationActive, meeting.messages, meeting.importantItems, meeting.aiLinkLabel, meeting.commentaryStyle, [...dismissed]]);
  if (key === streamKey) return;
  streamKey = key;
  const follow = nearBottom(stream);
  const entries = streamEntries(meeting, view, transcriptParts)
    .filter((entry) => !(entry.type === 'message' && entry.message.kind === 'commentary' && dismissed.has(entry.message.text)));
  let lastLine = -1;
  entries.forEach((entry, index) => { if (entry.type === 'line') lastLine = index; });
  const rows = document.createDocumentFragment();
  const isAnswer = (entry) => entry?.type === 'message' && entry.message.role !== 'You' && entry.message.kind !== 'commentary';
  let skip = -1;
  entries.forEach((entry, index) => {
    if (index === skip) return;
    if (entry.type === 'line') rows.append(renderLine({...entry, isLast: index === lastLine}, meeting));
    else if (entry.type === 'message' && entry.message.role === 'You' && isAnswer(entries[index + 1])) {
      skip = index + 1;
      rows.append(renderMessage(entry, meeting, entries[index + 1]));
    } else if (entry.type === 'message') rows.append(renderMessage(entry, meeting));
    else if (entry.type === 'provisional') rows.append(node('div', 'cmp-provisional', entry.text));
    else if (entry.type === 'listening') {
      const tail = node('div', 'cmp-listening');
      tail.append(node('i'), node('span', '', 'Listening…'));
      rows.append(tail);
    }
  });
  stream.replaceChildren(rows);
  if (follow) stream.scrollTop = stream.scrollHeight;
}

// ---- Items --------------------------------------------------------------

function saveItems(items) { void action('items', JSON.stringify(items)).catch(() => {}); }

function renderItems(meeting) {
  const key = JSON.stringify([meeting.importantItems, meeting.planTitle]);
  if (key === itemsKey) return;
  itemsKey = key;
  currentItems = meeting.importantItems || [];
  const covered = currentItems.filter((item) => item.done).length;
  byId('items-count').textContent = currentItems.length ? `${covered}/${currentItems.length}` : '';
  byId('items-toggle').title = currentItems.length ? `Important items, ${covered} of ${currentItems.length} covered` : 'Important items';
  byId('items-summary').textContent = currentItems.length ? `${covered} of ${currentItems.length} covered` : '';
  byId('items-plan').textContent = meeting.planTitle ? `From the plan "${meeting.planTitle}"` : '';
  const rows = document.createDocumentFragment();
  currentItems.forEach((item, index) => {
    const row = node('li');
    row.classList.toggle('done', item.done);
    const label = node('label');
    const check = node('input');
    check.type = 'checkbox';
    check.checked = item.done;
    check.addEventListener('change', () => saveItems(currentItems.map((other, at) => (at === index ? {...other, done: check.checked} : other))));
    label.append(check, document.createTextNode(item.text));
    const remove = node('button', '', '×');
    remove.type = 'button';
    remove.setAttribute('aria-label', `Remove ${item.text}`);
    remove.addEventListener('click', () => saveItems(currentItems.filter((_, at) => at !== index)));
    row.append(label, remove);
    rows.append(row);
  });
  if (!currentItems.length) rows.append(node('li', 'empty', 'No items yet. Add what must not be forgotten; the assistant keeps them in mind.'));
  byId('items-list').replaceChildren(rows);
}

// ---- Commentary and who answers ------------------------------------------

let pendingAiLink = '';
let lastAiLinkNotice = '';
const aiSetup = window.PhorminxAiSetup?.create(byId('ai-setup'), {
  onReady(provider) {
    if (pendingAiLink !== provider) return;
    pendingAiLink = '';
    void action('ai-link', provider).catch(() => {});
  },
  onError(message) { toast(message, true); },
});

function chooseAiLink(value) {
  if (value === 'off' || !aiSetup) {
    pendingAiLink = '';
    aiSetup?.choose('');
    void action('ai-link', value).catch(() => {});
    return;
  }
  aiSetup.choose(value);
  if (aiSetup.usable(value)) {
    pendingAiLink = '';
    void action('ai-link', value).catch(() => {});
  } else {
    pendingAiLink = value;
    void aiSetup.refresh();
  }
}

function aiLinkNote(key, meeting) {
  if (key === 'off') return '';
  const available = new Set(meeting.aiLinkAvailable || []);
  const state = aiSetup ? aiSetup.state(key) : (available.has(key) ? 'ready' : 'not_installed');
  if (state === 'not_installed') return 'install';
  if (state === 'signed_out' || state === 'expired') return 'sign in';
  if (state === 'off' || state === 'waiting') return 'connect';
  return '';
}

function renderCommentary(meeting) {
  const on = meeting.autoCommentaryEnabled;
  const toggle = byId('commentary');
  toggle.classList.toggle('on', on);
  toggle.setAttribute('aria-checked', String(on));
  const linked = meeting.aiLinkProvider || '';
  const selected = pendingAiLink || linked || 'off';
  for (const button of byId('ai-link-choices').children) {
    const key = button.dataset.aiLink;
    const isOn = key === selected;
    button.classList.toggle('sel', isOn);
    button.setAttribute('aria-checked', String(isOn));
    const note = aiLinkNote(key, meeting);
    const label = key === 'off' ? 'This PC' : AI_LINK_NAMES[key];
    if (button.dataset.label !== `${label}|${note}`) {
      button.dataset.label = `${label}|${note}`;
      button.replaceChildren(document.createTextNode(label));
      if (note) button.append(node('small', '', note));
    }
  }
  if (aiSetup && linked && !pendingAiLink) aiSetup.choose(linked);
  if (aiSetup && meeting.aiLinkNotice !== lastAiLinkNotice) {
    lastAiLinkNotice = meeting.aiLinkNotice;
    if (meeting.aiLinkNotice) void aiSetup.status();
  }
  const label = meeting.aiLinkLabel;
  byId('ai-link-hint').textContent = linked
    ? `${label} writes the commentary and answers your questions. The transcript is sent to ${label} while this is on.`
    : meeting.commentaryModel
      ? `Runs on this PC with ${meeting.commentaryModel}. Nothing leaves your computer.`
      : 'Choose a local model in Settings › Models, or pick an AI above.';
  const stop = byId('ai-link-off');
  stop.hidden = !linked;
  stop.textContent = linked ? `Stop sending to ${label}` : '';

  const styles = byId('commentary-styles');
  const style = meeting.commentaryStyle || '';
  if (styles.dataset.value !== style) {
    styles.dataset.value = style;
    styles.replaceChildren(...COMMENTARY_STYLES.map(([value, name]) => chip(name, value === style, () => { void action('commentary-style', value).catch(() => {}); })));
  }
  const intervals = byId('commentary-intervals');
  const secs = Number(meeting.autoCommentaryIntervalSecs);
  if (intervals.dataset.value !== String(secs)) {
    intervals.dataset.value = String(secs);
    const options = INTERVALS.some(([value]) => value === secs) ? INTERVALS : [...INTERVALS, [secs, `${secs} s`]];
    intervals.replaceChildren(...options.map(([value, name]) => {
      const button = node('button', value === secs ? 'active' : '', name);
      button.type = 'button';
      button.setAttribute('role', 'radio');
      button.setAttribute('aria-checked', String(value === secs));
      button.addEventListener('click', () => { void action('commentary-interval', String(value)).catch(() => {}); });
      return button;
    }));
  }
  const commentaryButton = byId('commentary-toggle');
  commentaryButton.querySelector('.badge-dot').hidden = !on;
  commentaryButton.title = on ? `Commentary, on${linked ? ` · ${label}` : ''}` : 'Commentary, off';
  commentaryButton.setAttribute('aria-label', commentaryButton.title);

  const sending = byId('ai-link-sending');
  const live = meeting.capture !== 'idle';
  sending.hidden = !linked || !live;
  sending.textContent = linked ? (meeting.aiLinkBusy ? `· ${label} is reading…` : `· Sending to ${label}`) : '';
  sending.classList.toggle('busy', Boolean(linked && meeting.aiLinkBusy));
}

// ---- Translation ---------------------------------------------------------

function saveLanguage(language) {
  if (!invoke || !latest) return;
  if (!latest.translationModel) { toast('Choose a translation model in Settings › Models first.'); return; }
  void invoke('meeting_save_translation', {language, model: latest.translationModel})
    .then(() => refresh())
    .catch((error) => toast(String(error), true));
}

function renderTranslation(meeting) {
  const configured = Boolean(meeting.translationLanguage && meeting.translationModel);
  const toggle = byId('translation');
  toggle.classList.toggle('on', meeting.translationActive);
  toggle.setAttribute('aria-checked', String(meeting.translationActive));
  toggle.setAttribute('aria-disabled', String(!configured));
  const current = meeting.translationLanguage || '';
  const key = `${current}|${showAllLanguages}|${meeting.translationModel}`;
  const box = byId('translation-languages');
  if (box.dataset.value !== key) {
    box.dataset.value = key;
    const names = showAllLanguages ? LANGUAGES : [...new Set([current, ...COMMON_LANGUAGES].filter(Boolean))];
    if (current && !names.includes(current)) names.unshift(current);
    const chips = names.map((name) => chip(name, name === current, () => saveLanguage(name)));
    if (!showAllLanguages) chips.push(chip('More…', false, () => { showAllLanguages = true; renderTranslation(latest); }));
    box.classList.toggle('scroll', showAllLanguages);
    box.replaceChildren(...chips);
  }
  const modelName = window.PhorminxAiSetup?.translationModelName(meeting.translationModel) || meeting.translationModel;
  byId('translation-detail').textContent = meeting.translationModel
    ? `Uses ${modelName}${modelName === meeting.translationModel ? ' on this PC' : ''}. Change it in Settings › Models.`
    : 'Choose a translation model in Settings › Models.';
  const button = byId('translation-toggle');
  button.querySelector('.badge-dot').hidden = !meeting.translationActive;
  button.title = meeting.translationActive ? `Translation, into ${current}` : 'Translation, off';
  button.setAttribute('aria-label', button.title);
}

// ---- Header and end card -------------------------------------------------

function renderHeader(meeting) {
  byId('session-title').textContent = meeting.title || 'Untitled session';
  const finishing = (finishRequested && meeting.capture !== 'idle') || meeting.capture === 'stopping';
  const shown = finishing ? 'stopping' : meeting.capture;
  const kicker = document.querySelector('.cmp-kicker');
  byId('record-status').textContent = CAPTURE_LABELS[shown] || shown.toUpperCase();
  kicker.classList.toggle('recording', shown === 'listening');
  kicker.classList.toggle('busy', shown === 'starting' || shown === 'stopping');
  const seconds = Math.floor(meeting.capturedSamples / 16000);
  const hours = Math.floor(seconds / 3600);
  const clock = `${String(Math.floor((seconds % 3600) / 60)).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`;
  // As in the approved mockup: "REC · 00:42:17" while recording, "FINISHED · 52:04" after.
  const shownClock = meeting.capture === 'idle'
    ? (hours ? `${hours}:${clock}` : clock)
    : `${String(hours).padStart(2, '0')}:${clock}`;
  byId('elapsed').textContent = `· ${shownClock}`;
  frame.classList.toggle('finished', meeting.capture === 'idle');
  const finish = byId('finish');
  finish.textContent = meeting.capture === 'idle' ? 'Finished' : finishing ? 'Finishing…' : 'Finish';
  finish.disabled = meeting.capture === 'idle' || finishing;
  finish.classList.toggle('busy', finishing);
  if (meeting.capture === 'idle') finishRequested = false;
  for (const [id, muted, name] of [['mic', meeting.microphoneMuted, 'Microphone'], ['computer', meeting.computerAudioMuted, 'Computer sound']]) {
    const button = byId(id);
    button.setAttribute('aria-pressed', String(!muted));
    button.title = `${name} ${muted ? 'muted' : 'on'}`;
    button.setAttribute('aria-label', button.title);
  }
}

// Time left for the final transcript, from how fast the percentage has moved
// since this window first saw it running.
let etaStart = null;
function minutesLeft(sessionId, percent) {
  const now = Date.now();
  if (!etaStart || etaStart.sessionId !== sessionId || percent < etaStart.percent) {
    etaStart = {sessionId, percent, at: now};
    return '';
  }
  const done = percent - etaStart.percent;
  const elapsed = now - etaStart.at;
  if (done < 1 || elapsed < 5000) return '';
  const minutes = Math.ceil(((100 - percent) * elapsed / done) / 60000);
  return minutes <= 1 ? 'about 1 minute left' : `about ${minutes} minutes left`;
}

function renderEndCard(meeting) {
  // Only a meeting that recorded in this window ends with the saved card.
  const show = sawRecording && meeting.capture === 'idle' && meeting.sessionId && meeting.historyEnabled;
  byId('end-card').hidden = !show;
  if (!show) return;
  const final = meeting.finalTranscript && meeting.finalTranscript.sessionId === meeting.sessionId ? meeting.finalTranscript : {};
  const progress = byId('end-progress');
  const percentLine = byId('end-percent');
  if (final.state === 'running') {
    const percent = final.percent || 0;
    byId('end-detail').textContent = 'Making the final transcript from the full recording.';
    progress.hidden = false;
    progress.querySelector('i').style.width = `${percent}%`;
    const left = minutesLeft(meeting.sessionId, percent);
    percentLine.textContent = `${percent}%${left ? ` · ${left}` : ''}. You can close this window.`;
    percentLine.hidden = false;
  } else if (final.state === 'done') {
    byId('end-detail').textContent = 'The final transcript is ready in Phorminx under Meetings › Saved sessions.';
    progress.hidden = true;
    percentLine.hidden = true;
  } else {
    byId('end-detail').textContent = 'Find it in Phorminx under Meetings › Saved sessions.';
    progress.hidden = true;
    percentLine.hidden = true;
  }
}

function render(meeting) {
  latest = meeting;
  if (!layoutInitialized) {
    splitFraction = meeting.companionSplitFraction || 570;
    // The side-by-side "split" view is now the single Together stream.
    selectLayout('view', meeting.companionView === 'split' ? 'together' : meeting.companionView);
    selectLayout('language', meeting.companionTranslationView);
    layoutInitialized = true;
  }
  if (meeting.capture !== 'idle') sawRecording = true;
  // "Don't show again this meeting" and dismissed messages last until the
  // next meeting starts.
  if (meeting.capture !== 'idle' && currentCapture === 'idle') { messages.audioMuted = false; messages.dismissedNotice = ''; }
  currentCapture = meeting.capture;
  renderHeader(meeting);
  renderItems(meeting);
  renderCommentary(meeting);
  renderTranslation(meeting);
  renderStream(meeting);
  renderEndCard(meeting);
  setNotice(meeting.notice || meeting.aiLinkNotice || meeting.translationNotice || '');
}

async function refresh() {
  if (!invoke || refreshInFlight) return;
  refreshInFlight = true;
  try {
    const meeting = await invoke('meeting_snapshot', {since: revision < 0 ? null : revision});
    pollWorked();
    if (meeting) { revision = meeting.revision; render(meeting); }
  } catch (error) {
    pollFailed(String(error));
  } finally {
    refreshInFlight = false;
  }
}

async function action(kind, value) {
  if (!invoke) throw new Error('Tauri bridge unavailable.');
  try {
    await invoke('meeting_action', {kind, value: value ?? null});
    await refresh();
  } catch (error) {
    toast(String(error), true);
    throw error;
  }
}

for (const button of document.querySelectorAll('[data-room-tab]')) {
  button.addEventListener('click', () => { selectLayout('view', button.dataset.roomTab); persistLayout(); });
}
for (const button of document.querySelectorAll('[data-language-choice]')) {
  button.addEventListener('click', () => { selectLayout('language', button.dataset.languageChoice); persistLayout(); });
}
byId('mic').addEventListener('click', () => { void action('mute-microphone').catch(() => {}); });
byId('computer').addEventListener('click', () => { void action('mute-computer').catch(() => {}); });
byId('commentary').addEventListener('click', () => { void action('commentary').catch(() => {}); });
for (const button of byId('ai-link-choices').children) {
  button.addEventListener('click', () => chooseAiLink(button.dataset.aiLink));
}
byId('ai-link-off').addEventListener('click', () => chooseAiLink('off'));
byId('hide').addEventListener('click', () => { void action('hide-companion').catch(() => {}); });
byId('translation').addEventListener('click', () => {
  if (byId('translation').getAttribute('aria-disabled') === 'true') {
    toast(latest?.translationModel ? 'Pick a language first.' : 'Choose a translation model in Settings › Models first.');
    return;
  }
  void action('translation').catch(() => {});
});
byId('items-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const input = byId('items-text');
  const text = input.value.trim();
  if (!text) return;
  try { await action('pin-item', text); input.value = ''; } catch (_) { /* The notice explains. */ }
});
byId('end-close').addEventListener('click', () => { void action('hide-companion').catch(() => {}); });
byId('end-open').addEventListener('click', () => { void action('open-saved').catch(() => {}); });
byId('finish').addEventListener('click', () => {
  if (currentCapture === 'idle' || finishRequested) return;
  // Respond at once; the backend can take a few seconds to flush the last words.
  finishRequested = true;
  const finish = byId('finish');
  finish.textContent = 'Finishing…';
  finish.disabled = true;
  finish.classList.add('busy');
  byId('record-status').textContent = CAPTURE_LABELS.stopping;
  void action('stop').catch(() => { finishRequested = false; finish.disabled = false; finish.textContent = 'Finish'; finish.classList.remove('busy'); });
});
byId('composer').addEventListener('submit', async (event) => {
  event.preventDefault();
  const input = byId('question');
  const text = input.value.trim();
  if (!text) return;
  input.disabled = true;
  try { await action('ask', text); input.value = ''; }
  catch (_) { /* Keep the unsent question available for retry. */ }
  finally { input.disabled = false; input.focus(); }
});

byId('status-dismiss').addEventListener('click', dismissMessage);
byId('status-mute').addEventListener('click', muteAudioWarnings);
if (!invoke) toast('Open this companion from Phorminx.');
else {
  void invoke('meeting_theme').then((theme) => {
    frame.classList.toggle('dark', theme === 'dark');
    frame.classList.toggle('light', theme !== 'dark');
  }).catch(() => {});
  void refresh();
  void aiSetup?.status();
  setInterval(() => { void refresh(); }, 250);
}
