const invoke = window.__TAURI__?.core?.invoke;
const byId = (id) => document.getElementById(id);
let revision = -1;
let refreshInFlight = false;
let settingsKey = '';
let transcriptKey = '';
let savedTranscriptKey = '';
let sessionsKey = '';

// Live translation can also go to the AI connected as "Your AI" (ai-setup.js).
const CONNECTED_TRANSLATION = '@connected-ai';
const translationAiSetup = window.PhorminxAiSetup && document.getElementById('translation-ai-setup')
  ? window.PhorminxAiSetup.create(document.getElementById('translation-ai-setup'))
  : null;
function updateTranslationModels(meeting) {
  const select = byId('translation-model');
  const names = translationAiSetup ? [...meeting.availableModels, CONNECTED_TRANSLATION] : meeting.availableModels;
  updateSelect(select, names, meeting.translationModel, 'Choose an installed model');
  const connected = [...select.options].find((option) => option.value === CONNECTED_TRANSLATION);
  if (connected) connected.textContent = 'Your AI (any AI you connect)';
  showTranslationSetup();
}
function showTranslationSetup() {
  translationAiSetup?.choose(document.getElementById('translation-model')?.value === CONNECTED_TRANSLATION ? 'connected' : '');
}
document.getElementById('translation-model')?.addEventListener('change', showTranslationSetup);

function updateSelect(select, names, selected, defaultLabel) {
  const fragment = document.createDocumentFragment();
  const initial = document.createElement('option');
  initial.value = '';
  initial.textContent = defaultLabel;
  fragment.append(initial);
  for (const name of names) {
    const option = document.createElement('option');
    option.value = name;
    option.textContent = name;
    fragment.append(option);
  }
  if (selected && !names.includes(selected)) {
    const missing = document.createElement('option');
    missing.value = selected;
    missing.textContent = `${selected} (unavailable)`;
    fragment.append(missing);
  }
  select.replaceChildren(fragment);
  select.value = selected || '';
}

function textRow(label, text) {
  const row = document.createElement('div');
  row.className = 'line';
  const heading = document.createElement('small');
  heading.textContent = label;
  row.append(heading);
  row.append(document.createTextNode(text));
  return row;
}

const SOURCE_LABELS = {microphone: 'YOU', computer: 'COMPUTER'};

function renderTranscript(meeting, target) {
  const fragment = document.createDocumentFragment();
  const translations = new Map(meeting.translations.map((line) => [`${line.startSample}:${line.endSample}`, line]));
  let shown = 0;
  for (const line of meeting.transcript) {
    // Times stay in the saved text; the transcript shows only who spoke and what.
    const parts = transcriptParts(line.text, line.source);
    const translation = translations.get(`${line.startSample}:${line.endSample}`);
    const translated = translation ? translationParts(translation.text, parts.length) : [];
    parts.forEach((part, index) => {
      shown += 1;
      fragment.append(textRow(SOURCE_LABELS[part.source] || 'CONVERSATION', part.text));
      if (translated[index]) {
        const row = document.createElement('div');
        row.className = 'translation';
        row.textContent = translated[index];
        fragment.append(row);
      }
    });
  }
  target.replaceChildren(fragment);
  if (!shown) target.append(textRow('', 'Nothing transcribed yet.'));
}

// The main window's Live page while a meeting runs: the companion has the
// meeting; this page shows only the latest lines and a short status.
const SPEAKER_NAMES = {microphone: 'You', computer: 'Others'};
const LATEST_LINES = 3;

function renderLatest(meeting) {
  const parts = [];
  for (const line of meeting.transcript) {
    for (const part of transcriptParts(line.text, line.source)) parts.push({...part, at: line.startSample});
  }
  const rows = parts.slice(-LATEST_LINES).map((part) => {
    const row = document.createElement('div');
    row.className = 'latest-line';
    const time = document.createElement('time');
    time.textContent = longClock(part.at);
    const who = document.createElement('span');
    who.className = `latest-who ${part.source}`;
    who.textContent = SPEAKER_NAMES[part.source] || '';
    const text = document.createElement('p');
    text.textContent = part.text;
    row.append(time, who, text);
    return row;
  });
  const provisional = meeting.provisionalText ? transcriptParts(meeting.provisionalText, '').map((part) => part.text).join(' ') : '';
  if (provisional) {
    const row = document.createElement('div');
    row.className = 'latest-line provisional';
    row.append(document.createElement('time'), document.createElement('span'));
    const text = document.createElement('p');
    text.textContent = `${provisional}…`;
    row.append(text);
    rows.push(row);
  }
  if (!rows.length) {
    const empty = document.createElement('p');
    empty.className = 'latest-empty';
    empty.textContent = meeting.capture === 'listening' ? 'Listening…' : 'Nothing transcribed yet.';
    rows.push(empty);
  }
  byId('transcript').replaceChildren(...rows);
}

function longClock(samples) {
  const seconds = Math.floor(samples / 16000);
  const hours = Math.floor(seconds / 3600);
  return `${String(hours).padStart(2, '0')}:${String(Math.floor((seconds % 3600) / 60)).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`;
}

function renderLiveStatus(meeting) {
  const running = meeting.capture !== 'idle';
  // A saved session opened from Saved sessions is not the live meeting.
  const live = running || !meeting.savedSession;
  byId('live-status').hidden = !running;
  byId('live-items').hidden = running;
  byId('live-idle').hidden = running || meeting.transcript.length > 0;
  byId('live-latest').hidden = !live || (!running && !meeting.transcript.length);
  byId('live-cards').hidden = !running && !(meeting.finalTranscript && meeting.finalTranscript.sessionId === meeting.sessionId && !meeting.savedSession);
  const sources = [!meeting.microphoneMuted && 'mic', !meeting.computerAudioMuted && 'computer'].filter(Boolean);
  const state = meeting.capture === 'listening' ? 'Recording' : meeting.capture === 'starting' ? 'Starting' : 'Ending';
  const heard = sources.length === 2 ? 'Mic and computer' : sources[0] === 'mic' ? 'Mic' : sources[0] === 'computer' ? 'Computer' : 'Both muted';
  byId('live-kicker').textContent = `${state} · ${longClock(meeting.capturedSamples)} · ${heard}`;
  byId('meetings-badge').hidden = !running;
  byId('live-title').textContent = meeting.title || 'Untitled session';
  const items = meeting.importantItems || [];
  byId('live-items-summary').textContent = items.length ? `${items.filter((item) => item.done).length} of ${items.length} covered` : 'No items';
  const settings = typeof appView !== 'undefined' && appView ? appView.settings.meetings : null;
  const final = meeting.finalTranscript && meeting.finalTranscript.sessionId === meeting.sessionId ? meeting.finalTranscript : {};
  const progress = byId('live-after-progress');
  progress.hidden = final.state !== 'running';
  if (final.state === 'running') {
    byId('live-after-title').textContent = `Making the final transcript · ${final.percent || 0}%`;
    byId('live-after-detail').textContent = final.detail || 'Reprocessing the full recording';
    progress.querySelector('i').style.width = `${final.percent || 0}%`;
  } else if (final.state === 'done') {
    byId('live-after-title').textContent = 'Final transcript ready';
    byId('live-after-detail').textContent = 'Open it in Saved sessions';
  } else if (final.state === 'failed') {
    byId('live-after-title').textContent = 'Final transcript not made';
    byId('live-after-detail').textContent = final.detail || 'The live transcript was kept';
  } else if (settings && !settings.finalTranscript) {
    byId('live-after-title').textContent = 'Live transcript only';
    byId('live-after-detail').textContent = 'Turn on the final transcript in Settings › Meetings';
  } else {
    byId('live-after-title').textContent = 'Final transcript';
    byId('live-after-detail').textContent = 'The full recording is reprocessed when you end';
  }
  byId('live-assistant-title').textContent = meeting.aiLinkProvider ? meeting.aiLinkLabel : meeting.commentaryModel ? `This PC · ${meeting.commentaryModel}` : 'This PC';
  byId('live-assistant-detail').textContent = meeting.autoCommentaryEnabled ? 'Commentary on in the companion' : 'Answers in the companion';
}

function clock(samples) {
  const seconds = Math.floor(samples / 16000);
  return `${String(Math.floor(seconds / 60)).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`;
}

// Start and Finish answer the click at once; the snapshot then confirms.
let pendingCapture = '';
let pendingSince = 0;
let lastCapture = 'idle';
let savedSessionId = null;

function renderCaptureControls(meeting) {
  if (pendingCapture === 'starting' && meeting.capture !== 'idle') pendingCapture = '';
  if (pendingCapture === 'stopping' && meeting.capture === 'idle') pendingCapture = '';
  // A start that failed reports through the notice and never leaves idle.
  if (pendingCapture && Date.now() - pendingSince > 10000) pendingCapture = '';
  const capture = pendingCapture || meeting.capture;
  const start = byId('start');
  const stop = byId('stop');
  start.disabled = capture !== 'idle';
  start.hidden = capture === 'listening' || capture === 'stopping';
  start.textContent = capture === 'starting' ? 'Starting…' : 'Start meeting';
  byId('meeting-state').hidden = capture === 'listening';
  start.classList.toggle('busy', capture === 'starting');
  stop.disabled = capture === 'idle' || capture === 'stopping';
  stop.textContent = capture === 'stopping' ? 'Ending…' : 'End meeting';
  stop.classList.toggle('busy', capture === 'stopping');
  const state = byId('meeting-state');
  state.textContent = capture === 'listening' ? `Recording ${clock(meeting.capturedSamples)}`
    : capture === 'starting' ? 'Starting…'
    : capture === 'stopping' ? 'Saving the last words…' : '';
  state.classList.toggle('recording', capture === 'listening');
  state.classList.toggle('busy', capture === 'starting' || capture === 'stopping');
  // A meeting that just ended in this window gets a saved notice with a way to it.
  if (lastCapture !== 'idle' && meeting.capture === 'idle' && meeting.sessionId && meeting.historyEnabled) {
    savedSessionId = meeting.sessionId;
    byId('meeting-saved-title').textContent = meeting.title || 'Untitled session';
    byId('meeting-saved').hidden = false;
  }
  if (meeting.capture !== 'idle') byId('meeting-saved').hidden = true;
  lastCapture = meeting.capture;
}


let itemsKey = '';
let currentItems = [];

function renderItems(meeting) {
  const lockIn = byId('live-text-lock-in');
  if (lockIn && document.activeElement !== lockIn) lockIn.value = String(meeting.liveTextLockInSecs || 5);
  const nextKey = JSON.stringify([meeting.importantItems, meeting.planTitle]);
  if (nextKey === itemsKey) return;
  itemsKey = nextKey;
  currentItems = meeting.importantItems || [];
  byId('live-plan-title').textContent = meeting.planTitle ? `· ${meeting.planTitle}` : '';
  const list = document.createDocumentFragment();
  currentItems.forEach((item, index) => {
    const chip = document.createElement('li');
    chip.classList.toggle('done', item.done);
    const check = document.createElement('input');
    check.type = 'checkbox';
    check.checked = item.done;
    check.setAttribute('aria-label', `Covered: ${item.text}`);
    check.addEventListener('change', () => saveItems(currentItems.map((other, at) => (at === index ? {...other, done: check.checked} : other))));
    const text = document.createElement('span');
    text.textContent = item.text;
    const remove = document.createElement('button');
    remove.type = 'button';
    remove.textContent = '×';
    remove.setAttribute('aria-label', `Remove ${item.text}`);
    remove.addEventListener('click', () => saveItems(currentItems.filter((_, at) => at !== index)));
    chip.append(check, text, remove);
    list.append(chip);
  });
  byId('live-items-list').replaceChildren(list);
  byId('live-items').classList.toggle('empty', !currentItems.length);
}

function saveItems(items) { void action('items', JSON.stringify(items)); }

function render(meeting) {
  window.phorminxMeeting = meeting;
  if (document.body.dataset.shell !== 'product') {
    byId('status').textContent = `${meeting.capture} · ${meeting.notice || meeting.translationNotice || 'Local meeting worker ready'}`;
  }
  renderCaptureControls(meeting);
  renderLiveStatus(meeting);
  const nextTranscriptKey = JSON.stringify([meeting.transcript, meeting.provisionalText, meeting.capture]);
  if (nextTranscriptKey !== transcriptKey) {
    transcriptKey = nextTranscriptKey;
    renderLatest(meeting);
  }
  renderItems(meeting);

  const saved = window.PhorminxSaved;
  const progressKey = meeting.finalTranscript ? [meeting.finalTranscript.sessionId, meeting.finalTranscript.state, meeting.finalTranscript.percent] : null;
  const nextSessionsKey = JSON.stringify([meeting.sessions, meeting.savedSession, meeting.sessionId, progressKey]);
  if (nextSessionsKey !== sessionsKey && saved && window.PhorminxList) {
    sessionsKey = nextSessionsKey;
    // The shared list (lists.js): the house style every list copies.
    const STATUS_KINDS = {done: 'ok', pending: 'warn', running: 'warn', failed: 'bad'};
    const rows = meeting.sessions.map((session) => {
      const running = meeting.finalTranscript && meeting.finalTranscript.sessionId === session.id && meeting.finalTranscript.state === 'running';
      return window.PhorminxList.row({
        key: session.id,
        meta: saved.sessionLine(session),
        title: session.title || 'Untitled session',
        status: saved.sessionStatus(session, meeting.finalTranscript),
        statusKind: running ? 'warn' : STATUS_KINDS[session.finalState] || '',
        active: Boolean(meeting.savedSession && meeting.sessionId === session.id),
        onOpen: () => { void action('select', String(session.id)); },
      });
    });
    window.PhorminxList.render(byId('sessions'), rows, window.PhorminxList.emptyText(byId('query').value, 'No saved meetings yet.'));
  } else if (nextSessionsKey !== sessionsKey) {
    sessionsKey = nextSessionsKey;
    const sessions = document.createDocumentFragment();
    for (const session of meeting.sessions) {
      const button = document.createElement('button');
      button.type = 'button';
      button.classList.toggle('active', meeting.savedSession && meeting.sessionId === session.id);
      if (saved) {
        const when = document.createElement('small');
        when.className = 'session-when';
        when.textContent = saved.sessionLine(session);
        const title = document.createElement('strong');
        title.textContent = session.title || 'Untitled session';
        const status = document.createElement('small');
        status.className = `session-status ${session.finalState || 'live'}`;
        status.textContent = saved.sessionStatus(session, meeting.finalTranscript);
        button.append(when, title, status);
        const running = meeting.finalTranscript && meeting.finalTranscript.sessionId === session.id && meeting.finalTranscript.state === 'running';
        if (running) {
          const bar = document.createElement('span');
          bar.className = 'session-progress';
          const fill = document.createElement('i');
          fill.style.width = `${meeting.finalTranscript.percent || 0}%`;
          bar.append(fill);
          button.append(bar);
        }
      } else {
        button.textContent = session.title || 'Untitled session';
        const source = document.createElement('small');
        source.textContent = session.source;
        button.append(source);
      }
      button.addEventListener('click', () => { void action('select', String(session.id)); });
      sessions.append(button);
    }
    byId('sessions').replaceChildren(sessions);
    if (!meeting.sessions.length) byId('sessions').append(textRow('', byId('query').value.trim() ? 'No matches. Try another phrase.' : 'No saved meetings yet.'));
  }
  byId('saved-title').textContent = meeting.savedSession ? meeting.title || 'Untitled session' : 'Select a session';
  const nextSavedTranscriptKey = JSON.stringify([meeting.savedSession, meeting.sessionId, meeting.transcript, meeting.translations]);
  if (nextSavedTranscriptKey !== savedTranscriptKey) {
    savedTranscriptKey = nextSavedTranscriptKey;
    if (meeting.savedSession) renderTranscript(meeting, byId('saved-transcript'));
    else byId('saved-transcript').replaceChildren(textRow('', 'Select a session to read its transcript.'));
  }
  if (saved) saved.render(meeting);

  const nextSettingsKey = JSON.stringify([
    meeting.inputDevices, meeting.outputDevices, meeting.availableModels,
    meeting.selectedInputDevice, meeting.selectedOutputDevice,
    meeting.translationLanguage, meeting.translationModel,
  ]);
  if (nextSettingsKey !== settingsKey) {
    settingsKey = nextSettingsKey;
    updateSelect(byId('output-device'), meeting.outputDevices, meeting.selectedOutputDevice, 'Windows default');
    updateSelect(byId('input-device'), meeting.inputDevices, meeting.selectedInputDevice, 'Windows default');
    updateTranslationModels(meeting);
    setTranslationLanguage(meeting.translationLanguage || '');
  }
  byId('translation-notice').textContent = meeting.translationNotice;
}

async function refresh() {
  if (!invoke || refreshInFlight) return;
  refreshInFlight = true;
  try {
    const meeting = await invoke('meeting_snapshot', {since: revision < 0 ? null : revision});
    if (meeting) { revision = meeting.revision; lastMeeting = meeting; render(meeting); }
  } catch (error) { byId('status').textContent = String(error); }
  finally { refreshInFlight = false; }
}

async function refreshNow() { revision = -1; await refresh(); }

async function action(kind, value) {
  if (!invoke) { byId('status').textContent = 'Tauri bridge unavailable.'; return false; }
  try { await invoke('meeting_action', {kind, value: value ?? null}); await refresh(); return true; }
  catch (error) { byId('status').textContent = String(error); return false; }
}

for (const button of document.querySelectorAll('[data-route]')) {
  button.addEventListener('click', () => {
    if (document.body.dataset.shell === 'product') return;
    document.querySelectorAll('[data-route]').forEach((peer) => peer.classList.toggle('active', peer === button));
    document.querySelectorAll('.page').forEach((page) => { page.hidden = page.id !== button.dataset.route; });
    if (button.dataset.route === 'saved') void action('refresh');
  });
}
byId('start').addEventListener('click', async () => {
  pendingCapture = 'starting';
  pendingSince = Date.now();
  byId('meeting-saved').hidden = true;
  byId('start').disabled = true;
  byId('start').textContent = 'Starting…';
  if (!await action('start')) { pendingCapture = ''; byId('start').disabled = false; byId('start').textContent = 'Start meeting'; }
});
byId('stop').addEventListener('click', async () => {
  pendingCapture = 'stopping';
  pendingSince = Date.now();
  byId('stop').disabled = true;
  byId('stop').textContent = 'Finishing…';
  if (!await action('stop')) pendingCapture = '';
});
byId('meeting-saved-close').addEventListener('click', () => { byId('meeting-saved').hidden = true; });
byId('meeting-saved-open').addEventListener('click', () => {
  byId('meeting-saved').hidden = true;
  if (typeof showRoute === 'function') showRoute('saved');
  if (savedSessionId) void action('select', String(savedSessionId));
});
byId('companion').addEventListener('click', () => { void action('companion'); });
byId('live-text-lock-in')?.addEventListener('change', (event) => { void action('live-text-lock-in', event.target.value); });
byId('live-item-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const input = byId('live-item-text');
  const text = input.value.trim();
  if (text && await action('pin-item', text)) input.value = '';
});
byId('search').addEventListener('submit', (event) => { event.preventDefault(); void action('search', byId('query').value.trim()); });
// No Search button, as in the approved mockup: the list follows what you type.
let searchTimer = null;
byId('query').addEventListener('input', () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => { void action('search', byId('query').value.trim()); }, 250);
});
// Settings › Meetings saves these (product.js calls them from its Save).
let lastMeeting = null;
async function saveMeetingDevices({onlyIfChanged = false} = {}) {
  if (!invoke) return;
  const outputDevice = byId('output-device').value || null;
  const microphoneDevice = byId('input-device').value || null;
  if (onlyIfChanged && lastMeeting && outputDevice === (lastMeeting.selectedOutputDevice || null) && microphoneDevice === (lastMeeting.selectedInputDevice || null)) return;
  await invoke('meeting_save_devices', {outputDevice, microphoneDevice});
  await refreshNow();
}
// Live translation targets. The value is the name the translation model is told.
const TRANSLATION_LANGUAGES = ['Arabic', 'Bengali', 'Chinese (Simplified)', 'Chinese (Traditional)', 'Czech', 'Danish', 'Dutch', 'English', 'Finnish', 'French', 'German', 'Greek', 'Hebrew', 'Hindi', 'Hungarian', 'Indonesian', 'Italian', 'Japanese', 'Korean', 'Norwegian', 'Persian', 'Polish', 'Portuguese (Brazil)', 'Portuguese (Portugal)', 'Romanian', 'Russian', 'Spanish', 'Swedish', 'Tagalog', 'Thai', 'Turkish', 'Ukrainian', 'Urdu', 'Vietnamese'];
// Earlier versions took free text; common spellings map onto the list.
const LANGUAGE_ALIASES = {portuguese: 'Portuguese (Brazil)', 'português': 'Portuguese (Brazil)', 'portugues': 'Portuguese (Brazil)', 'pt-br': 'Portuguese (Brazil)', 'pt': 'Portuguese (Brazil)', 'pt-pt': 'Portuguese (Portugal)', 'brazilian portuguese': 'Portuguese (Brazil)', chinese: 'Chinese (Simplified)', mandarin: 'Chinese (Simplified)', 'zh': 'Chinese (Simplified)', en: 'English', es: 'Spanish', 'español': 'Spanish', espanol: 'Spanish', fr: 'French', 'français': 'French', de: 'German', deutsch: 'German', it: 'Italian', ja: 'Japanese', ko: 'Korean', ru: 'Russian', farsi: 'Persian', filipino: 'Tagalog'};

function canonicalLanguage(value) {
  const key = value.trim().toLowerCase();
  if (!key) return '';
  return TRANSLATION_LANGUAGES.find((name) => name.toLowerCase() === key) || LANGUAGE_ALIASES[key] || value.trim();
}

function setTranslationLanguage(saved) {
  const select = byId('translation-language');
  const value = canonicalLanguage(saved);
  const names = [...TRANSLATION_LANGUAGES];
  // Keep a language saved earlier that is not on the list, so saving never drops it.
  if (value && !names.includes(value)) names.unshift(value);
  const options = [new Option('Off', '')];
  for (const name of names) options.push(new Option(TRANSLATION_LANGUAGES.includes(name) ? name : `${name} (saved earlier)`, name));
  select.replaceChildren(...options);
  select.value = value;
}
setTranslationLanguage('');

async function saveMeetingTranslation({onlyIfChanged = false} = {}) {
  if (!invoke) return;
  const language = byId('translation-language').value;
  const model = byId('translation-model').value;
  if (onlyIfChanged && lastMeeting && language === canonicalLanguage(lastMeeting.translationLanguage || '') && model === (lastMeeting.translationModel || '')) return;
  // A language without a model is kept for later; the model is chosen in Settings › Models.
  if (language && !model) throw new Error('Choose a live translation model in Settings › Models first.');
  await invoke('meeting_save_translation', {language, model});
  await refreshNow();
}
if (invoke) { void refresh(); setInterval(() => { void refresh(); }, 250); }
else byId('status').textContent = 'Open this preview in the Phorminx Tauri application.';
