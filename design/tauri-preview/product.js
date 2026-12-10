const tauriInvoke = window.__TAURI__?.core?.invoke;
const hostInvoke = tauriInvoke && ((command, args) => tauriInvoke(command.replace(/^plugin:phorminx-host\|/, ''), args));
const node = (id) => document.getElementById(id);
let appView = null;
let currentRoute = 'home';
let selectedHistoryId = null;
let appRefreshInFlight = false;
let lastHostRoute = null;
let knownActions = [];
let pendingSetupAction = null;
// False, or the id of the shortcut field waiting for keys.
let capturingShortcut = false;
let preferencesDirty = false;
let dictationDirty = false;
let privacyDirty = false;
let customInstructionsLoaded = false;
let historyGeneration = null;
let historyHits = null;
let historySearchTimer = null;
// The meeting assistant has two owners: its provider is set in Settings ›
// Models and its default instructions in Settings › Meetings. Each has its own
// unsaved flag, so one tab's save never saves the other tab's edits.
let providerDirty = false;
let presetDirty = false;
let modelsDirty = false;
let meetingsDirty = false;
let historyMode = 'exact';
let selectedLexiconId = null;
let lexiconDraft = false;
let selectedProfile = null;
let profileDraft = false;

function makeElement(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

function showRoute(route, persist = true) {
  // Meeting settings moved to Settings › Meetings; the old tab jumps there.
  if (route === 'meeting-settings') {
    showRoute('settings', persist);
    showSettingsTab('meetings');
    return;
  }
  // Profiles became Settings › Dictation › Per-app rules (the tray still asks for it).
  if (route === 'profiles' || route === 'profile-editor') {
    showRoute('settings', persist);
    showSettingsTab('dictation');
    openPerAppRules();
    return;
  }
  if (currentRoute === 'settings' && route !== 'settings') closePerAppRules();
  if (currentRoute === 'settings' && route !== 'settings' && capturingShortcut) void endShortcutCapture();
  // The meeting chat log already owns id="messages", so the Messages page is #messaging.
  const pageId = route === 'settings' ? 'app-settings' : route === 'messages' ? 'messaging' : route;
  const page = node(pageId);
  if (!page) return;
  currentRoute = route;
  for (const section of document.querySelectorAll('main > .page')) section.hidden = section !== page;
  for (const button of document.querySelectorAll('.side [data-route]')) {
    const belongsToMeetings = ['live', 'upcoming', 'saved', 'meeting-settings'].includes(route) && button.dataset.route === 'live';
    const belongsToModels = route === 'benchmarks' && button.dataset.route === 'models';
    const editorParent = route === 'action-editor' && button.dataset.route === 'actions';
    button.classList.toggle('active', button.dataset.route === route || belongsToMeetings || belongsToModels || editorParent);
  }
  for (const button of document.querySelectorAll('.meeting-tabs [data-route]')) {
    const active = button.dataset.route === route;
    button.classList.toggle('active', active);
    button.setAttribute('aria-selected', String(active));
  }
  if (route === 'saved') void action('refresh');
  if (route === 'actions') void refreshActions();
  if (route === 'models' || route === 'benchmarks') void window.PhorminxModels?.refresh();
  if (route === 'setup') { void refreshSetup(); void refreshUpdates(); void refreshRepair(); }
  if (route === 'history' && node('history-query').value.trim()) void startHistorySearch();
  if (route === 'prompts') window.dispatchEvent(new Event('prompts:show'));
  if (route === 'benchmarks') void showBenchmarks();
  document.dispatchEvent(new CustomEvent('phorminx:route', {detail: route}));
  window.phorminxMessages?.routeChanged(route);
  // Prompts, Investigations, Messages and Benchmarks are pages of this window
  // only; the host keeps the last other route.
  if (route === 'feedback') void refreshFeedbackHistory();
  if (persist && hostInvoke && !['prompts', 'investigations', 'messages', 'benchmarks', 'feedback', 'keep-awake', 'integrations', 'launcher'].includes(route)) {
    const hostRoute = ['live', 'upcoming', 'saved', 'meeting-settings'].includes(route) ? 'meetings' : route === 'action-editor' ? 'actions' : route;
    lastHostRoute = hostRoute;
    void hostInvoke('plugin:phorminx-host|host_select_route', {route: hostRoute}).catch((error) => { node('status').textContent = String(error); });
  }
}

function showSettingsTab(tab) {
  for (const button of document.querySelectorAll('[data-settings-tab]')) {
    const active = button.dataset.settingsTab === tab;
    button.classList.toggle('active', active);
    button.setAttribute('aria-selected', String(active));
  }
  for (const panel of document.querySelectorAll('.settings-panel')) panel.hidden = panel.id !== `settings-${tab}`;
  if (tab !== 'dictation') closePerAppRules();
  node('settings-back-meetings').hidden = tab !== 'meetings';
  if (tab === 'meetings' || tab === 'models') void refreshProvider();
  if (tab === 'models') void window.PhorminxModels?.refresh();
  if (tab === 'dictation') void refreshInputDevices();
  if (tab === 'updates') void refreshUpdates();
  if (tab === 'dictation' && !customInstructionsLoaded && hostInvoke) {
    customInstructionsLoaded = true;
    void hostInvoke('plugin:phorminx-host|host_custom_instructions')
      .then((text) => { if (!dictationDirty) node('custom-instructions').value = text || ''; })
      .catch((error) => {
        customInstructionsLoaded = false;
        SettingsSaveBars.failed('dictation', error);
      });
  }
}

function renderUpdates(view) {
  const status = SettingsLayoutLogic.updateStatus(view);
  node('update-status').dataset.state = status.state;
  node('update-installed').textContent = view.installedVersion;
  node('update-available').textContent = status.title;
  node('update-last-check').textContent = status.detail;
  node('update-daily').checked = view.dailyChecks;
  node('update-automatic').checked = view.automaticInstall;
  node('update-automatic').disabled = !view.configured || view.scheduled;
  node('setup-auto-updates').checked = view.automaticInstall;
  node('setup-auto-updates').disabled = !view.configured || view.scheduled;
  node('update-check').disabled = !view.configured || view.busy || view.scheduled;
  node('update-download').hidden = !view.availableVersion || view.downloaded;
  node('update-download').disabled = view.busy || view.scheduled;
  node('update-install').hidden = !view.downloaded || view.scheduled;
  node('update-install').disabled = view.busy || view.scheduled;
  node('update-restart').hidden = !view.downloaded;
  node('update-restart').disabled = view.busy;
  node('update-notes').textContent = `What’s new in ${view.installedVersion}`;
  // The panel already says what the notice would; keep it for the rest.
  const notice = view.configured ? view.notice : '';
  node('update-notice').textContent = notice && !/^(No newer signed|Version .* is available|Checking signed|Verified update ready)/.test(notice) ? notice : '';
  node('setup-update-note').textContent = view.configured
    ? (view.automaticInstall ? 'Automatic updates are on.' : 'Automatic updates are off. You can turn them on later in Settings.')
    : 'Signed updates are unavailable in this development build.';
}

async function refreshUpdates() {
  if (!hostInvoke) return;
  try { renderUpdates(await hostInvoke('host_update_snapshot')); }
  catch (error) { node('update-notice').textContent = String(error); node('setup-update-note').textContent = String(error); }
}

async function updateAction(kind, enabled) {
  try { renderUpdates(await hostInvoke('host_update_action', {kind, enabled})); }
  catch (error) { node('update-notice').textContent = String(error); node('setup-update-note').textContent = String(error); await refreshUpdates(); }
}

async function refreshInputDevices() {
  if (!hostInvoke) return;
  const select = node('dictation-microphone');
  const selected = dictationDirty ? select.value : appView?.settings.microphone || '';
  try {
    const names = await hostInvoke('host_input_devices');
    const options = [makeElement('option', '', 'Windows default')];
    options[0].value = '';
    for (const name of names) {
      const option = makeElement('option', '', name);
      option.value = name;
      options.push(option);
    }
    if (selected && !names.includes(selected)) {
      const missing = makeElement('option', '', `${selected} · unavailable`);
      missing.value = selected;
      options.push(missing);
    }
    select.replaceChildren(...options);
    select.value = selected;
  } catch (error) { SettingsSaveBars.failed('dictation', error); }
}

const CAPTURE_BUTTONS = {'launcher-shortcut': 'capture-shortcut', 'direct-shortcut': 'capture-direct-shortcut'};

async function endShortcutCapture() {
  if (!capturingShortcut) return;
  const field = capturingShortcut;
  capturingShortcut = false;
  node(CAPTURE_BUTTONS[field]).textContent = 'Press keys';
  node(field).readOnly = false;
  try { await hostInvoke('plugin:phorminx-host|host_action', {kind: 'end-shortcut-capture'}); }
  catch (error) { SettingsSaveBars.failed('preferences', error); }
}

function shortcutKey(event) {
  if (/^Key[A-Z]$/.test(event.code)) return event.code.slice(3);
  if (/^Digit[0-9]$/.test(event.code)) return event.code.slice(5);
  if (/^F(?:[1-9]|1[0-9]|2[0-4])$/.test(event.code)) return event.code;
  if (event.code === 'Space') return 'Space';
  if (event.code === 'Enter') return 'Enter';
  return null;
}

function dateLabel(timestamp) {
  const date = new Date(timestamp);
  return Number.isNaN(date.getTime()) ? 'Unknown date' : new Intl.DateTimeFormat(undefined, {dateStyle: 'medium', timeStyle: 'short'}).format(date);
}

function renderHome(view, runtimeStatus = 'checking') {
  node('runtime-state').textContent = runtimeStatus.charAt(0).toUpperCase() + runtimeStatus.slice(1);
  node('shortcut-display').textContent = view.settings.launcherShortcut;
  const systems = document.createDocumentFragment();
  for (const system of view.systems) {
    const row = makeElement('div', 'system-row');
    row.dataset.state = system.state;
    row.append(makeElement('span', 'system-name', system.name), makeElement('span', 'system-message', system.message));
    systems.append(row);
  }
  node('systems').replaceChildren(systems);
  const recent = document.createDocumentFragment();
  for (const item of view.history.slice(0, 4)) {
    const row = makeElement('div', 'recent-row');
    row.append(makeElement('time', '', dateLabel(item.createdAtMs)), makeElement('span', '', item.preview));
    recent.append(row);
  }
  if (!view.history.length) recent.append(makeElement('p', 'empty-state', view.historyEnabled ? 'No dictations yet.' : 'History is off.'));
  node('recent-history').replaceChildren(recent);
}

// "Today, 14:32", "Yesterday, 18:20" or "Dec 8, 10:31".
function whenLabel(timestamp) {
  const saved = window.PhorminxSaved;
  return saved?.day && saved?.time ? `${saved.day(timestamp)}, ${saved.time(timestamp)}` : dateLabel(timestamp);
}

function renderHistory(view) {
  const typed = node('history-query').value.trim();
  const query = typed.toLocaleLowerCase();
  const entries = query && historyHits !== null
    ? historyHits.map((hit) => ({id: hit.historyId, createdAtMs: hit.createdAtMs, preview: hit.passage}))
    : view.history.filter((entry) => entry.preview.toLocaleLowerCase().includes(query));
  const rows = entries.map((item) => {
    const note = view.history.find((entry) => entry.id === item.id)?.formattingNote;
    return window.PhorminxList.row({
      key: item.id,
      meta: whenLabel(item.createdAtMs),
      title: item.preview,
      status: note || '',
      statusKind: note ? 'warn' : '',
      active: item.id === selectedHistoryId,
      onOpen: () => { void selectHistory(item.id); },
    });
  });
  const empty = !view.historyEnabled ? 'History is off.' : window.PhorminxList.emptyText(typed, 'No dictations yet.');
  window.PhorminxList.render(node('history-list'), rows, empty);
}

function setHistoryMode(mode) {
  historyMode = mode === 'semantic' ? 'semantic' : 'exact';
  for (const button of document.querySelectorAll('[data-history-mode]')) {
    button.setAttribute('aria-pressed', String(button.dataset.historyMode === historyMode));
  }
  window.PhorminxList?.setFilterCount(node('history-filter'), historyMode === 'semantic' ? 1 : 0);
}

// The status line under the search box only says something useful:
// that a search runs, or why it could not search as asked.
function setHistoryStatus(text, failed = false) {
  const status = node('history-status');
  status.textContent = text === 'Search complete.' ? '' : text;
  status.classList.toggle('bad', Boolean(failed));
}

async function startHistorySearch() {
  const query = node('history-query').value.trim();
  if (!query) {
    historyGeneration = null;
    historyHits = null;
    setHistoryStatus('');
    if (appView) renderHistory(appView);
    return;
  }
  historyHits = null;
  historyGeneration = null;
  setHistoryStatus('Searching locally…');
  if (appView) renderHistory(appView);
  try {
    const generation = await hostInvoke('plugin:phorminx-host|host_library_search', {
      query,
      semantic: historyMode === 'semantic',
    });
    if (query === node('history-query').value.trim()) historyGeneration = generation;
  } catch (error) { setHistoryStatus(String(error), true); }
}

async function refreshLibrary() {
  if (!hostInvoke || currentRoute !== 'history' || historyGeneration === null) return;
  try {
    const update = await hostInvoke('plugin:phorminx-host|host_library_update');
    if (!update || update.generation !== historyGeneration) return;
    historyHits = update.hits;
    setHistoryStatus(update.status, update.failed);
    if (appView) renderHistory(appView);
  } catch (error) { setHistoryStatus(String(error), true); }
}

function lexiconTitle(item) {
  return `${item.alias} → ${item.canonical}`;
}

function renderLexicon(view) {
  const typed = node('lexicon-query').value.trim();
  const rows = view.lexicon
    .filter((item) => window.PhorminxList.matches(typed, item.alias, item.canonical, item.language, item.appExecutable))
    .map((item) => window.PhorminxList.row({
      key: item.id,
      meta: [item.enabled ? 'ACTIVE' : 'OFF', (item.language || 'any language').toLocaleUpperCase(), item.appExecutable].filter(Boolean).join(' · '),
      title: lexiconTitle(item),
      badge: item.enabled ? null : {text: 'Off', kind: 'off'},
      dim: !item.enabled,
      active: !lexiconDraft && item.id === selectedLexiconId,
      onOpen: () => openLexiconEditor(item),
    }));
  window.PhorminxList.render(node('lexicon-list'), rows, window.PhorminxList.emptyText(typed, 'No lexicon entries yet. New entry adds one.'));
  if (selectedLexiconId !== null && !lexiconDraft && !view.lexicon.some((item) => item.id === selectedLexiconId)) closeLexiconEditor();
}

function closeLexiconEditor() {
  selectedLexiconId = null;
  lexiconDraft = false;
  node('lexicon-form').hidden = true;
  node('lexicon-placeholder').hidden = false;
}

function openLexiconEditor(item = null, focus = true) {
  node('lexicon-form').reset();
  selectedLexiconId = item?.id ?? null;
  lexiconDraft = !item;
  node('lexicon-editor-kicker').textContent = item ? 'EDIT ENTRY' : 'NEW ENTRY';
  node('lexicon-editor-title').textContent = item ? lexiconTitle(item) : 'New entry';
  node('lexicon-id').value = item?.id || '';
  node('lexicon-alias').value = item?.alias || '';
  node('lexicon-canonical').value = item?.canonical || '';
  node('lexicon-language').value = item?.language || '';
  node('lexicon-app').value = item?.appExecutable || '';
  node('lexicon-case').value = item?.casePolicy || 'preserve-input';
  node('lexicon-enabled').checked = item?.enabled ?? true;
  node('delete-lexicon').hidden = !item;
  node('lexicon-result').textContent = '';
  node('lexicon-placeholder').hidden = true;
  node('lexicon-form').hidden = false;
  if (appView) renderLexicon(appView);
  if (focus) node('lexicon-alias').focus();
}

const INSERTION_LABELS = {automatic: 'Automatic', direct: 'Direct', clipboard: 'Clipboard only'};
const STYLE_LABELS = {raw: 'Raw', light: 'Light', balanced: 'Balanced', strong: 'Strong', structured: 'Structured', custom: 'Custom'};
// The built-in prompt each formatting uses; Raw uses none and Custom uses the
// instructions chosen for the rule.
const STYLE_PROMPTS = {light: 'format.light', balanced: 'format.balanced', strong: 'format.strong', structured: 'format.structured'};

// A rule's Instructions show the prompt its formatting actually uses.
function syncProfileInstructions() {
  const textarea = node('profile-instructions');
  const key = STYLE_PROMPTS[node('profile-style').value] || '';
  textarea.dataset.promptDefault = key;
  if (textarea.promptPicker) {
    textarea.promptPicker.defaultKey = key;
    textarea.promptPicker.render();
  }
}

// What a rule stores: nothing when it simply uses its formatting's built-in.
function profileInstructions() {
  const picker = node('profile-instructions').promptPicker;
  if (picker && picker.state().kind === 'default') return null;
  return node('profile-instructions').value.trim() || null;
}

// Settings › Dictation › Per-app rules (the old Profiles page).
function renderProfiles(view) {
  const count = view.profiles.length;
  node('per-app-summary').replaceChildren(
    'Use different formatting, language or insertion in one app, or block dictation there. ',
    ...(count ? [makeElement('strong', '', count === 1 ? '1 app' : `${count} apps`), count === 1 ? ' has its own rules.' : ' have their own rules.'] : ['No app has its own rules yet.']),
  );
  const rows = view.profiles.map((item) => window.PhorminxList.row({
    key: item.executable,
    meta: item.deny ? 'Dictation blocked here' : [STYLE_LABELS[item.formattingStyle] || item.formattingStyle, INSERTION_LABELS[item.insertionPreference] || item.insertionPreference, item.language].filter(Boolean).join(' · '),
    title: item.executable,
    badge: item.deny ? {text: 'Blocked', kind: 'bad'} : null,
    active: !profileDraft && item.executable === selectedProfile,
    onOpen: () => { void selectProfile(item.executable); },
  }));
  window.PhorminxList.render(node('per-app-list'), rows, 'No apps yet.');
  if (!node('per-app-panel').hidden && !profileDraft && !view.profiles.some((item) => item.executable === selectedProfile)) {
    if (view.profiles.length) void selectProfile(view.profiles[0].executable, false);
    else openProfileEditor(null, false);
  }
}

async function selectProfile(executable, focus = true) {
  try {
    const detail = await hostInvoke('plugin:phorminx-host|host_profile_detail', {executable});
    if (detail) openProfileEditor(detail, focus);
  } catch (error) { node('profile-result').textContent = String(error); }
}

// The panel opens below its card, as drawn: Settings scrolls the card up,
// adding room at the bottom of a short page while the panel is open. In a
// short window the card's heading may slide under the tabs, but the line with
// its button stays in view.
let perAppRoom = null;
function makeRoomForPerAppPanel() {
  const panel = node('per-app-panel');
  const cardNode = node('per-app-open').closest('.setting-card');
  let scroller = cardNode.parentElement;
  while (scroller && !/auto|scroll/.test(getComputedStyle(scroller).overflowY)) scroller = scroller.parentElement;
  if (!scroller) return;
  const card = cardNode.getBoundingClientRect();
  const row = node('per-app-open').closest('.per-app-row').getBoundingClientRect();
  const height = Math.min(panel.scrollHeight, window.innerHeight - 24);
  const short = card.bottom - 3 + height + 12 - window.innerHeight;
  const room = Math.min(short, row.top - scroller.getBoundingClientRect().top - 8);
  if (room <= 0) return;
  const spare = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
  if (spare < room) {
    if (!perAppRoom) perAppRoom = {scroller, padding: scroller.style.paddingBottom};
    scroller.style.paddingBottom = `${parseFloat(getComputedStyle(scroller).paddingBottom) + room - spare}px`;
  }
  scroller.scrollTop += room;
}

function releasePerAppRoom() {
  if (!perAppRoom) return;
  perAppRoom.scroller.style.paddingBottom = perAppRoom.padding;
  perAppRoom = null;
}

function placePerAppPanel() {
  const panel = node('per-app-panel');
  if (panel.hidden) return;
  const card = node('per-app-open').closest('.setting-card').getBoundingClientRect();
  const width = Math.min(700, window.innerWidth - 24);
  panel.style.width = `${width}px`;
  panel.style.left = `${Math.max(12, Math.min(card.right - width, window.innerWidth - width - 12))}px`;
  // Hanging from the card's lower edge, as drawn; raised over the card only
  // as far as the window needs.
  const height = Math.min(panel.scrollHeight, window.innerHeight - 24);
  panel.style.top = `${Math.max(12, Math.min(card.bottom - 3, window.innerHeight - height - 12))}px`;
}

function openPerAppRules() {
  const panel = node('per-app-panel');
  panel.hidden = false;
  node('per-app-open').setAttribute('aria-expanded', 'true');
  if (appView) renderProfiles(appView);
  const first = appView?.profiles[0];
  if (selectedProfile && appView?.profiles.some((item) => item.executable === selectedProfile)) void selectProfile(selectedProfile, false);
  else if (first) void selectProfile(first.executable, false);
  else openProfileEditor(null, false);
  makeRoomForPerAppPanel();
  placePerAppPanel();
  requestAnimationFrame(() => { makeRoomForPerAppPanel(); placePerAppPanel(); });
  node('per-app-close').focus({preventScroll: true});
}

function closePerAppRules(focus = false) {
  const panel = node('per-app-panel');
  if (panel.hidden) return;
  panel.hidden = true;
  releasePerAppRoom();
  node('per-app-open').setAttribute('aria-expanded', 'false');
  if (focus) node('per-app-open').focus();
}

// Below this size (roughly a 4B model) local models tend to return plain
// prose for Structured and Custom instructions; see the formatting bench.
const STRUCTURED_MODEL_BYTES = 4 * 1024 * 1024 * 1024;

function updateFormattingHint() {
  const hint = node('formatting-hint');
  const strength = node('formatting-strength').value;
  const name = node('formatting-model').value;
  const model = appView?.ollamaModels.find((entry) => entry.name === name);
  const small = model?.sizeBytes && model.sizeBytes < STRUCTURED_MODEL_BYTES;
  const restructures = strength === 'structured' || strength === 'custom';
  hint.textContent = restructures && small
    ? `${name} is a small model. Structured and Custom work best with a 7B-class model such as qwen2.5:7b-instruct.`
    : '';
  hint.hidden = !hint.textContent;
}

// Settings › Models: one speech list per job. Each list offers what is
// installed (from the model registry) plus the current choice.
const SPEECH_LABELS = {
  'whisper-large-v3-turbo-q8-0': 'Whisper Large Turbo · most accurate',
  'whisper-small-en-q5-1': 'Whisper Small · English',
  'whisper-base-multilingual-f16': 'Whisper Base · many languages',
  'whisper-base-en-f16': 'Whisper Base · English',
  'whisper-tiny-multilingual-f16': 'Whisper Tiny · many languages',
  'whisper-tiny-en-f16': 'Whisper Tiny · English',
};
// Dictation can switch to these (the others have no dictation profile yet).
const DICTATION_WHISPER = ['whisper-large-v3-turbo-q8-0', 'whisper-base-multilingual-f16', 'whisper-base-en-f16', 'whisper-tiny-multilingual-f16', 'whisper-tiny-en-f16'];
const INSTANT_LABEL = 'Instant · Vosk · fastest';

function installedSpeech() {
  const entries = window.PhorminxModels?.entries() || [];
  return {
    known: entries.length > 0,
    whisper: new Set(entries.filter((entry) => entry.family === 'whisper' && entry.installed && entry.id).map((entry) => entry.id)),
    vosk: entries.some((entry) => entry.family === 'vosk' && entry.installed),
  };
}

function fillSelect(select, options, value) {
  select.replaceChildren(...options.map(([optionValue, label]) => {
    const option = makeElement('option', '', label);
    option.value = optionValue;
    return option;
  }));
  select.value = value;
}

function speechLabel(id) {
  return id === 'instant' ? INSTANT_LABEL : SPEECH_LABELS[id] || (id === 'custom' ? 'Your own Whisper file' : id);
}

function dictationSpeech(view) {
  return view.settings.recognitionMode === 'instant' ? 'instant' : view.settings.accurateModelId || 'custom';
}

function renderSpeechChoices(view) {
  const installed = installedSpeech();
  const missing = (id) => installed.known && (id === 'instant' ? !installed.vosk : !installed.whisper.has(id));
  const label = (id, note) => `${speechLabel(id)}${missing(id) ? note : ''}`;
  const current = dictationSpeech(view);
  const dictation = DICTATION_WHISPER.filter((id) => installed.whisper.has(id)).map((id) => [id, speechLabel(id)]);
  if (installed.vosk) dictation.push(['instant', INSTANT_LABEL]);
  if (!dictation.some(([id]) => id === current)) dictation.unshift([current, label(current, ' · not installed')]);
  fillSelect(node('dictation-speech'), dictation, current);

  const meetings = view.settings.meetings;
  const live = [['', 'Same as dictation'], ...Object.keys(SPEECH_LABELS).filter((id) => installed.whisper.has(id)).map((id) => [id, speechLabel(id)])];
  if (installed.vosk) live.push(['instant', INSTANT_LABEL]);
  if (!live.some(([id]) => id === meetings.liveSpeech)) live.push([meetings.liveSpeech, label(meetings.liveSpeech, ' · not installed, uses dictation')]);
  fillSelect(node('meeting-live-speech'), live, meetings.liveSpeech);

  const final = Object.keys(SPEECH_LABELS).filter((id) => installed.whisper.has(id)).map((id) => [id, speechLabel(id)]);
  if (!final.some(([id]) => id === meetings.finalModel)) final.unshift([meetings.finalModel, label(meetings.finalModel, ' · not installed')]);
  fillSelect(node('meeting-final-model'), final, meetings.finalModel);
  updateSpeechHint();
}

// "Detect automatically" only works with a Whisper model that knows many
// languages; Instant (Vosk) and the English-only models need a language.
function autoLanguageAllowed() {
  const multilingual = (id) => Boolean(id) && id !== 'instant' && id !== 'custom' && !/-en-/.test(id);
  const live = node('meeting-live-speech').value;
  return multilingual(node('dictation-speech').value)
    && (!live || multilingual(live))
    && multilingual(node('meeting-final-model').value);
}

function renderLanguageChoice(current) {
  const value = current || node('recognition-language').value || 'en';
  const options = [];
  if (autoLanguageAllowed() || value === 'auto') options.push(['auto', 'Detect automatically']);
  options.push(['en', 'English'], ['pt-br', 'Portuguese (Brazil)']);
  if (!options.some(([code]) => code === value)) options.push([value, value]);
  fillSelect(node('recognition-language'), options, value);
}

// Settings › Models › Language models: plain lists of what is installed.
const AI_LINK_ASSISTANTS = [['link:claude', 'Claude · through your AI link'], ['link:codex', 'ChatGPT · through your AI link'], ['link:connected', 'Your AI · through your AI link']];

function installedModels(kind) {
  const entries = window.PhorminxModels?.entries() || [];
  if (entries.length) return entries.filter((entry) => entry.family === 'ollama' && entry.installed && entry.tags.includes(kind)).map((entry) => entry.name);
  return kind === 'language' ? (appView?.ollamaModels || []).map((model) => model.name) : [];
}

function fillModelSelect(select, kind, current, {first = [], last = [], label = (name) => name} = {}) {
  const same = window.PhorminxModels?.sameModel || ((left, right) => left === right);
  const options = [...first, ...installedModels(kind).map((name) => [name, label(name)])];
  const match = options.find(([value]) => value === current || (value && current && same(value, current)));
  if (current && !match) options.push([current, `${current} · not installed`]);
  options.push(...last);
  fillSelect(select, options, match ? match[0] : current);
}

function meetingAssistantValue(view) {
  const assistant = view?.settings.meetings.assistant || '';
  if (assistant) return `link:${assistant}`;
  const kind = node('provider-kind').value || 'ollama';
  return kind === 'ollama' ? node('provider-model').value : `external:${kind}`;
}

function renderMeetingAssistant(view, current = meetingAssistantValue(view)) {
  const kind = node('provider-kind').value || 'ollama';
  const first = [...AI_LINK_ASSISTANTS];
  // An OpenAI or Anthropic key saved before stays in use until another choice is saved.
  if (kind !== 'ollama') first.push([`external:${kind}`, `${node('provider-model').value || 'Model'} · ${kind === 'openai' ? 'OpenAI' : 'Anthropic'} key saved earlier`]);
  if (!current) first.push(['', 'Choose a model']);
  fillModelSelect(node('meeting-assistant'), 'language', current, {first, label: (name) => `${name} · on this PC`});
}

function renderLanguageModels(view) {
  const formatting = view.settings.formattingModel || '';
  fillModelSelect(node('formatting-model'), 'language', formatting, {first: formatting ? [] : [['', 'No model']]});
  fillModelSelect(node('meeting-cleanup-model'), 'language', view.settings.meetings.cleanupModel || '', {first: [['', 'Same as dictation formatting']]});
  renderMeetingAssistant(view);
  fillModelSelect(node('embedding-model'), 'embedding', view.settings.embeddingModel || '', {
    label: (name) => (/^nomic-embed-text(:latest)?$/.test(name) ? `${name} · recommended` : name),
    last: [['', 'Off']],
  });
}

function updateSpeechHint() {
  const installed = installedSpeech();
  const final = node('meeting-final-model').value;
  const hint = node('speech-hint');
  const notes = [];
  if (installed.known && final && !installed.whisper.has(final)) notes.push(`${speechLabel(final)} is not installed yet. Install it on the Models page so meetings can get a final transcript.`);
  if (installed.known && installed.whisper.size < 2 && !installed.vosk) notes.push('Install more speech models on the Models page to choose between them here.');
  hint.textContent = notes.join(' ');
  hint.hidden = !notes.length;
}

function renderModelSummaries(view) {
  node('dictation-speech-summary').textContent = speechLabel(dictationSpeech(view));
  node('formatting-model-summary').textContent = view.settings.formattingModel || 'No model';
}

// "Fix unclear words" and the recording only matter with a final transcript.
function updateMeetingAfterState() {
  const on = node('meeting-final-transcript').checked;
  node('meeting-fix-words').disabled = !on;
}

function renderModels(view, notice) {
  node('model-result').textContent = notice || '';
}

function renderSetup(view) {
  node('setup-stage').textContent = view.stage;
  node('setup-summary').textContent = view.summary;
  node('setup-start').hidden = !view.canStart;
  const fragment = document.createDocumentFragment();
  for (const item of view.actions) {
    const row = makeElement('div', 'setup-action');
    const description = makeElement('div', 'setup-action-description');
    description.append(makeElement('strong', '', item.title), makeElement('p', '', item.detail));
    if (item.progressPercent !== null) description.append(makeElement('small', '', `${item.progressPercent}%`));
    const button = makeElement('button', '', item.running ? 'Cancel' : item.complete ? 'Complete' : item.canRetry ? 'Retry' : 'Start');
    button.type = 'button';
    button.disabled = !item.running && (!item.available || item.complete);
    button.addEventListener('click', async () => {
      if (item.running) {
        try { await hostInvoke('plugin:phorminx-host|host_cancel_setup_action', {id: item.id}); await refreshSetup(); }
        catch (error) { node('setup-summary').textContent = String(error); }
      } else if (item.consent.length) {
        pendingSetupAction = item.id;
        node('setup-consent-title').textContent = item.title;
        node('setup-consent-details').replaceChildren(...item.consent.map((line) => makeElement('p', '', line)));
        node('setup-consent').returnValue = '';
        node('setup-consent').showModal();
      } else void startSetupAction(item.id, false);
    });
    row.append(description, button);
    fragment.append(row);
  }
  if (!view.actions.length) fragment.append(makeElement('div', 'record-row', 'No setup changes proposed.'));
  node('setup-list').replaceChildren(fragment);
}

const REPAIR_STATES = {ok: ['✓', 'Ready'], missing: ['!', 'Missing'], unused: ['–', 'Not set up']};

async function refreshRepair() {
  if (!hostInvoke) return;
  node('repair-status').textContent = 'Checking…';
  try {
    renderRepair(await hostInvoke('host_repair_status'));
    node('repair-status').textContent = '';
  } catch (error) { node('repair-status').textContent = String(error); }
}

function renderRepair(items) {
  const list = node('repair-list');
  list.replaceChildren();
  for (const item of items) {
    const row = makeElement('div', `repair-row repair-${item.state}`);
    row.setAttribute('role', 'listitem');
    const [mark, word] = REPAIR_STATES[item.state] || ['?', item.state];
    const badge = makeElement('span', 'repair-badge', `${mark} ${word}`);
    const text = makeElement('div', 'repair-text');
    text.append(makeElement('small', '', item.workflow.toUpperCase()), makeElement('strong', '', item.label), makeElement('span', '', item.detail));
    row.append(badge, text);
    // Screenshot text recognition has one row here; its download shows in the row.
    if (item.fix === 'ocr') {
      if (item.state !== 'ok') row.append(ocrRepairButton(row));
    } else if (item.fix) {
      const fix = makeElement('button', '', item.fix === 'setup' ? 'Run setup again' : 'Open Models');
      fix.type = 'button';
      fix.addEventListener('click', () => {
        if (item.fix === 'setup') node('bootstrap-consent').showModal();
        else showRoute('models');
      });
      row.append(fix);
    }
    list.append(row);
  }
}

let ocrRepairTimer = null;

function ocrRepairButton(row) {
  const fix = makeElement('button', '', 'Install');
  fix.type = 'button';
  const detail = row.querySelector('.repair-text span');
  const bar = makeElement('div', 'repair-progress');
  bar.hidden = true;
  bar.append(makeElement('span'));
  row.querySelector('.repair-text').append(bar);
  const show = (ocr) => {
    const percent = Math.round(100 * ocr.downloadedBytes / Math.max(1, ocr.totalBytes));
    fix.disabled = true;
    fix.textContent = 'Downloading…';
    detail.textContent = `Downloading and verifying the screenshot text models… ${percent}%`;
    bar.hidden = false;
    bar.firstElementChild.style.width = `${percent}%`;
  };
  const watch = () => {
    clearInterval(ocrRepairTimer);
    let rounds = 0;
    ocrRepairTimer = setInterval(async () => {
      rounds += 1;
      try {
        const ocr = (await hostInvoke('investigation_overview'))?.ocr;
        if (ocr?.state === 'downloading' && rounds <= 1800) { show(ocr); return; }
        clearInterval(ocrRepairTimer);
        if (ocr?.state === 'failed') node('repair-status').textContent = ocr.message;
        void refreshRepair();
        void window.PhorminxModels?.refresh();
      } catch (error) { clearInterval(ocrRepairTimer); node('repair-status').textContent = String(error); }
    }, 1000);
  };
  fix.addEventListener('click', async () => {
    fix.disabled = true;
    try {
      await hostInvoke('investigation_models', {kind: 'install'});
      show({downloadedBytes: 0, totalBytes: 1});
      watch();
    } catch (error) {
      fix.disabled = false;
      node('repair-status').textContent = String(error);
    }
  });
  // A download started elsewhere (Models page) keeps showing here.
  void hostInvoke('investigation_overview').then((overview) => {
    if (overview?.ocr?.state === 'downloading') { show(overview.ocr); watch(); }
  }).catch(() => {});
  return fix;
}

async function refreshSetup() {
  if (!hostInvoke) return;
  try {
    renderSetup(await hostInvoke('plugin:phorminx-host|host_setup_snapshot'));
    renderBootstrap(await hostInvoke('host_bootstrap_snapshot'));
  }
  catch (error) { node('setup-summary').textContent = String(error); }
}

let lastBootstrapState = '';

function renderBootstrap(view) {
  node('bootstrap-card').hidden = !view.available;
  if (!view.available) return;
  const working = view.state === 'working' || view.state === 'cancelling';
  if (view.repair) {
    node('bootstrap-label').textContent = 'REPAIR';
    node('bootstrap-title').textContent = 'Run setup again';
    node('bootstrap-intro').textContent = 'Reinstalls whatever is missing from the starter (speech recognition, GPU acceleration, Ollama, qwen2.5:1.5b and nomic-embed-text) and skips what is already there. Settings and saved text are kept.';
  }
  node('bootstrap-start').disabled = working;
  node('bootstrap-start').textContent = ['failed', 'cancelled'].includes(view.state) ? 'Retry' : view.repair ? 'Run setup again' : 'Prepare everything';
  // A repair can always run again; the first-run starter is done once complete.
  node('bootstrap-start').hidden = view.state === 'complete' && !view.repair;
  if (lastBootstrapState === 'working' && view.state !== 'working') void refreshRepair();
  lastBootstrapState = view.state;
  node('bootstrap-cancel').hidden = !working;
  node('bootstrap-cancel').disabled = view.state === 'cancelling';
  node('bootstrap-progress').textContent = working ? `Step ${view.step} of ${view.total}` : view.state === 'complete' ? 'Complete' : '';
  node('bootstrap-message').textContent = view.message;
  if (working) {
    node('setup-start').hidden = true;
    for (const button of node('setup-list').querySelectorAll('button')) button.disabled = true;
  }
}

async function refreshProvider() {
  if (!hostInvoke) return;
  try {
    const provider = await hostInvoke('meeting_provider');
    if (!presetDirty) node('provider-preset').value = provider.preset;
    if (providerDirty) return;
    node('provider-kind').value = provider.kind;
    node('provider-model').value = provider.model;
    node('provider-fallback').value = provider.fallbackModel;
    node('provider-endpoint').value = provider.endpoint;
    node('provider-key').value = '';
    node('provider-key').placeholder = provider.hasCredential ? 'Saved key retained when blank' : 'Optional for local Ollama';
    node('provider-clear-key').checked = false;
    if (appView && !modelsDirty) renderMeetingAssistant(appView);
  } catch (error) { node('models-result').textContent = String(error); }
}

async function startSetupAction(id, consentConfirmed) {
  try {
    await hostInvoke('plugin:phorminx-host|host_start_setup_action', {id, consentConfirmed});
    await refreshSetup();
  } catch (error) { node('setup-summary').textContent = String(error); }
}

function openProfileEditor(item = null, focus = true) {
  node('profile-form').reset();
  selectedProfile = item?.executable ?? null;
  profileDraft = !item;
  const none = !item && !appView?.profiles.length && !focus;
  node('per-app-empty').hidden = !none;
  node('per-app-fields').hidden = none;
  node('profile-original').value = item?.executable || '';
  node('profile-executable').value = item?.executable || '';
  node('profile-style').value = item?.formattingStyle || 'light';
  syncProfileInstructions();
  node('profile-language').value = item?.language || '';
  node('profile-insertion').value = item?.insertionPreference || 'automatic';
  node('profile-instructions').value = item?.customInstructions || '';
  node('profile-deny').checked = item?.deny || false;
  node('delete-profile').hidden = !item;
  node('profile-result').textContent = '';
  node('profile-instructions').dispatchEvent(new Event('input', {bubbles: true}));
  if (appView) renderProfiles(appView);
  if (focus) node('profile-executable').focus();
}

async function selectHistory(id) {
  selectedHistoryId = id;
  if (appView) renderHistory(appView);
  const item = appView?.history.find((entry) => entry.id === id);
  for (const option of node('history-variant').options) {
    option.disabled = item ? !item.variants[option.value] : option.value !== 'output';
  }
  if (node('history-variant').selectedOptions[0]?.disabled) node('history-variant').value = 'output';
  node('history-note').textContent = item?.formattingNote || '';
  node('history-note').hidden = !item?.formattingNote;
  node('history-meta').hidden = true;
  await loadHistoryText();
}

async function loadHistoryText() {
  const id = selectedHistoryId;
  if (id === null) return;
  const variant = node('history-variant').value;
  node('history-detail').textContent = 'Opening text…';
  try {
    const text = await hostInvoke('plugin:phorminx-host|host_history_text', {id, variant});
    if (selectedHistoryId === id && node('history-variant').value === variant) {
      if (text === null || text === undefined) node('history-detail').textContent = 'This text version is unavailable.';
      else showHistoryText(text);
      renderHistoryMeta(appView?.history.find((entry) => entry.id === id), text, variant);
    }
  } catch (error) {
    if (selectedHistoryId === id && node('history-variant').value === variant) node('history-detail').textContent = String(error);
  }
}

// The text as paragraphs: a blank line starts a new one.
function showHistoryText(text) {
  const paragraphs = String(text).split(/\n[^\S\n]*\n/).map((part) => part.replace(/^\n+|\n+$/g, '')).filter((part) => part.trim());
  node('history-detail').replaceChildren(...paragraphs.map((part) => makeElement('p', '', part)));
}

// Under the text: how it was formatted and where it went (the final output
// only), and how many words are shown.
function renderHistoryMeta(item, text, variant) {
  const meta = node('history-meta');
  const words = String(text || '').trim().split(/\s+/).filter(Boolean).length;
  const parts = [];
  const final = variant === 'output';
  if (final && item?.formattingStyle) parts.push(`Formatted with ${STYLE_LABELS[item.formattingStyle] || item.formattingStyle}`);
  if (final && item?.targetApp) parts.push(`Inserted into ${item.targetApp}`);
  if (text) parts.push(words === 1 ? '1 word' : `${words} words`);
  meta.textContent = parts.join(' · ');
  meta.hidden = !parts.length;
}

function renderList(targetId, items, emptyText, format) {
  const fragment = document.createDocumentFragment();
  for (const item of items) {
    const row = makeElement('div', 'record-row');
    const [heading, body] = format(item);
    row.append(makeElement('small', '', heading), makeElement('span', '', body));
    fragment.append(row);
  }
  if (!items.length) fragment.append(makeElement('div', 'record-row', emptyText));
  node(targetId).replaceChildren(fragment);
}

function renderActions(actions) {
  const typed = node('actions-query').value.trim();
  const rows = actions
    .filter((item) => window.PhorminxList.matches(typed, item.name, item.endpoint, item.method, item.launcherSlot ? `F${item.launcherSlot}` : ''))
    .map((item) => {
      const start = makeElement('button', 'lr-button', 'Record for action');
      start.type = 'button';
      start.addEventListener('click', async () => {
        start.disabled = true;
        const started = await action('trigger-action', item.id);
        if (!started) start.disabled = false;
      });
      return window.PhorminxList.row({
        key: item.id,
        meta: item.launcherSlot ? `F${item.launcherSlot} · ${item.method}` : item.method,
        title: item.name,
        status: item.endpoint,
        trailing: [start],
        chevron: true,
        label: `Edit ${item.name}`,
        onOpen: () => openActionEditor(item),
      });
    });
  window.PhorminxList.render(node('actions-list'), rows, window.PhorminxList.emptyText(typed, 'No saved actions yet. New action creates one.'));
}

async function refreshActions() {
  if (!hostInvoke) return;
  try {
    knownActions = await hostInvoke('meeting_actions');
    renderActions(knownActions);
  }
  catch (error) { node('actions-list').replaceChildren(window.PhorminxList.empty(String(error))); }
}

function openActionEditor(item = null) {
  node('action-form').reset();
  node('action-editor-title').textContent = item ? 'Edit action' : 'New action';
  node('action-id').value = item?.id || '';
  node('action-name').value = item?.name || '';
  node('action-slot').value = item?.launcherSlot || '';
  node('action-method').value = item?.method || 'POST';
  node('action-endpoint').value = item?.endpoint || '';
  node('action-payload-mode').value = item?.payloadMode || 'template';
  node('action-template').value = item?.payloadTemplate || '';
  node('action-model').value = item?.payloadModel || '';
  node('action-prompt').value = item?.payloadPrompt || '';
  node('action-auth').value = '';
  node('action-headers').value = '';
  node('delete-action').hidden = !item;
  node('action-result').textContent = '';
  window.PhorminxActionWizard?.open(item, {actions: knownActions, models: appView?.ollamaModels || []});
  showRoute('action-editor');
  node('action-name').focus();
}

async function waitForAction(predicate, afterRevision = null) {
  for (let attempt = 0; attempt < 25; attempt++) {
    await new Promise((resolve) => setTimeout(resolve, 120));
    if (afterRevision !== null) {
      const meeting = await hostInvoke('meeting_snapshot', {since: null});
      if (!meeting || meeting.actionRevision <= afterRevision) continue;
    }
    const actions = await hostInvoke('meeting_actions');
    if (predicate(actions)) return true;
  }
  return false;
}

function renderApp(view, runtimeStatus, notice) {
  appView = view;
  renderHome(view, runtimeStatus);
  renderHistory(view);
  renderLexicon(view);
  renderProfiles(view);
  renderModels(view, notice);
  if (!preferencesDirty) {
    node('launcher-shortcut').value = view.settings.launcherShortcut;
    node('direct-shortcut').value = view.settings.directShortcut || '';
    node('app-theme').value = view.settings.theme;
    node('recording-mode').value = view.settings.recordingMode;
    node('show-live-text').checked = view.settings.showLiveText !== false;
  }
  if (!dictationDirty) {
    node('minimum-rms').value = view.settings.minimumRms;
    node('minimum-rms-slider').value = String(rmsToSlider(view.settings.minimumRms));
    node('formatting-strength').value = view.settings.formattingStrength;
    node('formatting-passes').value = String(Math.min(view.settings.formattingPasses || 2, 3));
  }
  renderModelSummaries(view);
  if (!meetingsDirty) {
    const meetings = view.settings.meetings;
    node('meeting-final-transcript').checked = meetings.finalTranscript;
    node('meeting-fix-words').checked = meetings.fixUnclearWords;
    node('meeting-keep-recording').value = meetings.keepRecording;
    node('meeting-download-format').value = meetings.downloadFormat === 'text' ? 'text' : 'markdown';
    const interval = String(meetings.commentaryIntervalSecs || 30);
    const intervals = node('meeting-commentary-interval');
    if (![...intervals.options].some((option) => option.value === interval)) intervals.append(new Option(`${interval} seconds`, interval));
    intervals.value = interval;
    updateMeetingAfterState();
  }
  if (!modelsDirty) {
    node('recognition-mode').value = view.settings.recognitionMode;
    node('accurate-backend').value = view.settings.accurateBackend;
    node('model-residency').value = view.settings.modelResidency;
    renderSpeechChoices(view);
    renderLanguageChoice(view.settings.language);
    renderLanguageModels(view);
  }
  updateFormattingHint();
  if (!privacyDirty) {
    node('history-retention').value = view.settings.historyRetention;
    node('launch-at-login').checked = view.settings.launchAtLogin;
  }
  document.documentElement.dataset.theme = view.settings.theme === 'system'
    ? (window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light')
    : view.settings.theme;
}

async function refreshApp() {
  if (!hostInvoke || appRefreshInFlight) return;
  appRefreshInFlight = true;
  try {
    const [host, view] = await Promise.all([
      hostInvoke('plugin:phorminx-host|host_snapshot'),
      hostInvoke('plugin:phorminx-host|host_app_snapshot'),
    ]);
    renderApp(view, host.runtimeStatus, host.notice);
    node('status').textContent = host.notice || `${host.runtimeStatus} · Local`;
    if (host.route !== lastHostRoute) {
      const target = host.route.startsWith('settings') ? 'settings' : host.route === 'meetings' ? 'live' : host.route;
      showRoute(node(target) || target === 'settings' || target === 'profiles' ? target : 'home', false);
      lastHostRoute = host.route;
    }
  } catch (error) { node('status').textContent = String(error); }
  finally { appRefreshInFlight = false; }
}

let benchmarksShown = false;
let benchmarksOnline = false;

let benchmarksView = null;

function renderBenchmarks(collection) {
  benchmarksView = window.PhorminxBenchmarks.render(node('benchmarks-view'), collection, {
    loadReport: (id) => hostInvoke('benchmarks_report', {id, online: benchmarksOnline}),
    onRefresh: () => void refreshBenchmarks(),
    models: window.PhorminxModels && {
      entries: () => window.PhorminxModels.entries(),
      use: async (slot, name) => {
        const message = await hostInvoke('models_assign', {slot, name});
        void window.PhorminxModels.refresh();
        return message;
      },
      unuse: async (slot) => {
        const message = await hostInvoke('models_unassign', {slot});
        void window.PhorminxModels.refresh();
        return message;
      },
      download: async (name) => {
        await installModel(name, null);
        return `Downloading ${name}. Progress shows on Models; the list updates when it is done.`;
      },
    },
  });
}

async function refreshBenchmarks() {
  try {
    const collection = await hostInvoke('benchmarks_load', {online: true});
    benchmarksOnline = collection.source === 'online';
    renderBenchmarks(collection);
  } catch (error) { node('status').textContent = String(error); }
}

// Shows the bundled results at once, then quietly checks for newer published ones.
async function showBenchmarks() {
  if (benchmarksShown || !hostInvoke || !window.PhorminxBenchmarks) return;
  benchmarksShown = true;
  try {
    renderBenchmarks(await hostInvoke('benchmarks_load', {online: false}));
    void refreshBenchmarks();
  } catch (error) { benchmarksShown = false; node('status').textContent = String(error); }
}

for (const button of document.querySelectorAll('[data-route]')) {
  button.addEventListener('click', () => showRoute(button.dataset.route));
}
for (const button of document.querySelectorAll('[data-settings-tab]')) button.addEventListener('click', () => showSettingsTab(button.dataset.settingsTab));
node('update-daily').addEventListener('change', (event) => void updateAction('daily-checks', event.target.checked));
node('update-automatic').addEventListener('change', (event) => void updateAction('automatic-install', event.target.checked));
node('setup-auto-updates').addEventListener('change', (event) => void updateAction('automatic-install', event.target.checked));
node('update-check').addEventListener('click', () => void updateAction('check'));
node('update-download').addEventListener('click', () => void updateAction('download'));
node('update-install').addEventListener('click', () => void updateAction('install-on-exit'));
node('update-restart').addEventListener('click', () => void updateAction('restart-now'));
node('history-query').addEventListener('input', () => {
  if (historySearchTimer) clearTimeout(historySearchTimer);
  historySearchTimer = setTimeout(() => { void startHistorySearch(); }, 250);
  if (appView) renderHistory(appView);
});
for (const button of document.querySelectorAll('[data-history-mode]')) {
  button.addEventListener('click', () => {
    if (button.dataset.historyMode === historyMode) return;
    setHistoryMode(button.dataset.historyMode);
    void startHistorySearch();
  });
}
setHistoryMode('exact');
node('lexicon-query').addEventListener('input', () => { if (appView) renderLexicon(appView); });
node('actions-query').addEventListener('input', () => renderActions(knownActions));
node('history-variant').addEventListener('change', () => { void loadHistoryText(); });
node('test-dictation').addEventListener('click', async () => {
  try { await hostInvoke('plugin:phorminx-host|host_action', {kind: 'test-dictation'}); }
  catch (error) { node('status').textContent = String(error); }
});
node('open-feedback').addEventListener('click', async () => {
  try { await hostInvoke('plugin:phorminx-host|host_open_feedback'); }
  catch (error) { node('status').textContent = String(error); }
});
node('new-action').addEventListener('click', () => openActionEditor());
node('new-lexicon').addEventListener('click', () => openLexiconEditor());
node('per-app-open').addEventListener('click', () => {
  if (node('per-app-panel').hidden) openPerAppRules();
  else closePerAppRules(true);
});
node('per-app-close').addEventListener('click', () => closePerAppRules(true));
node('per-app-add').addEventListener('click', () => {
  node('per-app-empty').hidden = true;
  node('per-app-fields').hidden = false;
  openProfileEditor(null);
});
window.addEventListener('resize', placePerAppPanel);
document.addEventListener('scroll', placePerAppPanel, true);
document.addEventListener('mousedown', (event) => {
  const panel = node('per-app-panel');
  if (panel.hidden || panel.contains(event.target) || node('per-app-open').contains(event.target)) return;
  // The prompt picker opens its own panel over this one.
  if (event.target.closest('.prompt-panel, .prompt-picker-panel, dialog')) return;
  closePerAppRules();
}, true);
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape' || node('per-app-panel').hidden || document.querySelector('.prompt-panel, .prompt-picker-panel')) return;
  event.preventDefault();
  closePerAppRules(true);
});
for (const fields of document.querySelectorAll('.provider-fields')) {
  fields.addEventListener('input', () => { presetDirty = true; });
  fields.addEventListener('change', () => { presetDirty = true; });
}
for (const id of ['provider-kind', 'provider-model', 'provider-fallback', 'provider-endpoint', 'provider-key', 'provider-clear-key']) {
  node(id).addEventListener('input', () => { providerDirty = true; });
  node(id).addEventListener('change', () => { providerDirty = true; });
}
// The assistant's provider fields are in Settings › Models and its
// instructions in Settings › Meetings. Each tab saves only its own part.
async function saveProviderSettings({provider = false, preset = false} = {}) {
    const before = await hostInvoke('meeting_provider');
    await hostInvoke('meeting_save_provider', {provider: SettingsLayoutLogic.providerPayload(before, {
      kind: node('provider-kind').value,
      model: node('provider-model').value.trim(),
      fallbackModel: node('provider-fallback').value.trim(),
      endpoint: node('provider-endpoint').value.trim(),
      apiKey: node('provider-key').value,
      clearCredential: node('provider-clear-key').checked,
      preset: node('provider-preset').value,
    }, {provider, preset})});
    let saved = false;
    for (let attempt = 0; attempt < 25; attempt++) {
      await new Promise((resolve) => setTimeout(resolve, 120));
      const current = await hostInvoke('meeting_provider');
      if (current.revision > before.revision) { saved = true; break; }
    }
    if (!saved) {
      const meeting = await hostInvoke('meeting_snapshot', {since: null});
      throw new Error(meeting?.notice || 'Assistant settings were not confirmed.');
    }
    if (provider) providerDirty = false;
    if (preset) presetDirty = false;
    await refreshProvider();
}
node('setup-consent').addEventListener('close', () => {
  const id = pendingSetupAction;
  pendingSetupAction = null;
  if (node('setup-consent').returnValue === 'confirm' && id) void startSetupAction(id, true);
});
node('bootstrap-start').addEventListener('click', () => node('bootstrap-consent').showModal());
node('repair-refresh').addEventListener('click', () => void refreshRepair());
node('bootstrap-cancel').addEventListener('click', async () => {
  try { renderBootstrap(await hostInvoke('host_cancel_bootstrap')); }
  catch (error) { node('bootstrap-message').textContent = String(error); }
});
node('bootstrap-consent').addEventListener('close', async () => {
  if (node('bootstrap-consent').returnValue !== 'confirm') return;
  try { renderBootstrap(await hostInvoke('host_start_bootstrap')); }
  catch (error) { node('bootstrap-message').textContent = String(error); }
});
node('setup-start').addEventListener('click', async () => {
  try { await hostInvoke('plugin:phorminx-host|host_action', {kind: 'start-after-setup'}); }
  catch (error) { node('setup-summary').textContent = String(error); }
});
node('profile-style').addEventListener('change', syncProfileInstructions);
node('profile-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  node('profile-result').textContent = 'Saving…';
  try {
    await hostInvoke('plugin:phorminx-host|host_save_profile', {
      originalExecutable: node('profile-original').value || null,
      executable: node('profile-executable').value.trim(),
      formattingStyle: node('profile-style').value,
      customInstructions: profileInstructions(),
      language: node('profile-language').value.trim() || null,
      insertionPreference: node('profile-insertion').value,
      deny: node('profile-deny').checked,
    });
    const saved = node('profile-executable').value.trim();
    profileDraft = false;
    selectedProfile = saved;
    await refreshApp();
    await selectProfile(saved, false);
    node('profile-result').textContent = 'Saved.';
  } catch (error) { node('profile-result').textContent = String(error); }
});
node('delete-profile').addEventListener('click', async () => {
  const executable = node('profile-original').value;
  if (!executable || !window.confirm(`Delete the rules for ${executable}?`)) return;
  node('profile-result').textContent = 'Deleting…';
  try {
    await hostInvoke('plugin:phorminx-host|host_delete_profile', {executable});
    selectedProfile = null;
    await refreshApp();
  } catch (error) { node('profile-result').textContent = String(error); }
});
node('lexicon-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  node('lexicon-result').textContent = 'Saving…';
  try {
    await hostInvoke('plugin:phorminx-host|host_save_lexicon', {
      id: node('lexicon-id').value ? Number(node('lexicon-id').value) : null,
      canonical: node('lexicon-canonical').value.trim(),
      alias: node('lexicon-alias').value.trim(),
      language: node('lexicon-language').value.trim() || null,
      appExecutable: node('lexicon-app').value.trim() || null,
      casePolicy: node('lexicon-case').value,
      enabled: node('lexicon-enabled').checked,
    });
    const alias = node('lexicon-alias').value.trim();
    const canonical = node('lexicon-canonical').value.trim();
    await refreshApp();
    const saved = appView?.lexicon.find((item) => item.id === selectedLexiconId) || appView?.lexicon.find((item) => item.alias === alias && item.canonical === canonical);
    if (saved) openLexiconEditor(saved, false);
    node('lexicon-result').textContent = 'Saved.';
  } catch (error) { node('lexicon-result').textContent = String(error); }
});
node('delete-lexicon').addEventListener('click', async () => {
  const id = Number(node('lexicon-id').value);
  if (!id || !window.confirm('Delete this lexicon entry?')) return;
  node('lexicon-result').textContent = 'Deleting…';
  try {
    await hostInvoke('plugin:phorminx-host|host_delete_lexicon', {id});
    closeLexiconEditor();
    await refreshApp();
  } catch (error) { node('lexicon-result').textContent = String(error); }
});
node('action-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const id = node('action-id').value;
  const name = node('action-name').value.trim();
  const before = new Set(knownActions.map((item) => item.id));
  node('action-result').textContent = 'Saving…';
  try {
    const beforeMeeting = await hostInvoke('meeting_snapshot', {since: null});
    await hostInvoke('meeting_save_action', {action: {
      id, name,
      endpoint: node('action-endpoint').value.trim(),
      method: node('action-method').value,
      payloadTemplate: node('action-template').value,
      authorization: node('action-auth').value,
      headersJson: node('action-headers').value,
      launcherSlot: node('action-slot').value ? Number(node('action-slot').value) : null,
      payloadMode: node('action-payload-mode').value,
      payloadModel: node('action-model').value.trim(),
      payloadPrompt: node('action-prompt').value,
    }});
    if (await waitForAction((actions) => actions.some((item) => id ? item.id === id && item.name === name : !before.has(item.id) && item.name === name), beforeMeeting.actionRevision)) {
      await refreshActions();
      showRoute('actions');
    } else {
      const snapshot = await hostInvoke('meeting_snapshot', {since: null});
      node('action-result').textContent = snapshot?.notice || 'The action was not confirmed. Check its settings and try again.';
    }
  } catch (error) { node('action-result').textContent = String(error); }
});
node('delete-action').addEventListener('click', async () => {
  const id = node('action-id').value;
  if (!id || !window.confirm('Delete this saved action?')) return;
  node('action-result').textContent = 'Deleting…';
  try {
    await hostInvoke('meeting_delete_action', {id});
    if (await waitForAction((actions) => !actions.some((item) => item.id === id))) {
      await refreshActions();
      showRoute('actions');
    } else {
      const snapshot = await hostInvoke('meeting_snapshot', {since: null});
      node('action-result').textContent = snapshot?.notice || 'Deletion was not confirmed. Please retry.';
    }
  } catch (error) { node('action-result').textContent = String(error); }
});
node('preferences-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (capturingShortcut) await endShortcutCapture();
  SettingsSaveBars.saving('preferences');
  try {
    await hostInvoke('plugin:phorminx-host|host_save_preferences', {
      theme: node('app-theme').value,
      recordingMode: node('recording-mode').value,
      launcherShortcut: node('launcher-shortcut').value.trim(),
      showLiveText: node('show-live-text').checked,
      directShortcut: node('direct-shortcut').value.trim() || null,
    });
    preferencesDirty = false;
    SettingsSaveBars.saved('preferences');
    remindUnsavedModels();
    await refreshApp();
  } catch (error) { SettingsSaveBars.failed('preferences', error); }
});
// Each tab's save bar names the fields changed since the last save.
for (const [form, key] of [['preferences-form', 'preferences'], ['dictation-form', 'dictation'], ['privacy-form', 'privacy'], ['meetings-form', 'meetings']]) {
  const changed = (event) => { if (event.target.matches('input, select, textarea')) SettingsSaveBars.changed(key, event.target); };
  node(form).addEventListener('input', changed);
  node(form).addEventListener('change', changed);
}
node('preferences-form').addEventListener('input', () => { preferencesDirty = true; });
node('preferences-form').addEventListener('change', () => { preferencesDirty = true; });
node('dictation-form').addEventListener('input', () => { dictationDirty = true; });
node('dictation-form').addEventListener('change', () => { dictationDirty = true; updateFormattingHint(); });
node('privacy-form').addEventListener('input', () => { privacyDirty = true; });
node('privacy-form').addEventListener('change', () => { privacyDirty = true; });

// Saving another tab never saves Models. When Models still has unsaved
// changes, say so briefly instead of leaving them behind silently.
function remindUnsavedModels() {
  if (!modelsDirty) return;
  SettingsToast.show('Models has unsaved changes. Save them in the Models tab.', {label: 'Open Models', run: () => showSettingsTab('models')});
}
// Dictation and Settings › Models share one save: the fields live on both
// tabs, and the backend takes them together.
// Saving the Dictation tab sends the Models fields as they were last saved,
// so unsaved Models changes stay unsaved (the toast says where they are).
function saveDictationSettings(whisper = null, {keepSavedModels = false} = {}) {
  const saved = keepSavedModels && appView ? appView.settings : null;
  return hostInvoke('plugin:phorminx-host|host_save_dictation_settings', {
    mode: saved ? saved.recognitionMode : node('recognition-mode').value,
    backend: saved ? saved.accurateBackend : node('accurate-backend').value,
    microphone: node('dictation-microphone').value || null,
    language: saved ? saved.language : node('recognition-language').value.trim(),
    minimumRms: node('minimum-rms').value,
    strength: node('formatting-strength').value,
    model: saved ? saved.formattingModel || null : node('formatting-model').value || null,
    lifecycle: saved ? saved.modelResidency : node('model-residency').value,
    customInstructions: node('custom-instructions').value.trim() || null,
    passes: Number(node('formatting-passes').value),
    whisper,
  });
}

// Like the Dictation tab, the Meetings tab keeps the Models fields as saved.
function saveMeetingPrefs({keepSavedModels = false} = {}) {
  const saved = keepSavedModels && appView ? appView.settings.meetings : null;
  const assistant = node('meeting-assistant').value;
  return hostInvoke('host_save_meeting_settings', {
    liveSpeech: saved ? saved.liveSpeech : node('meeting-live-speech').value,
    finalTranscript: node('meeting-final-transcript').checked,
    finalModel: saved ? saved.finalModel : node('meeting-final-model').value,
    fixUnclearWords: node('meeting-fix-words').checked,
    cleanupModel: saved ? saved.cleanupModel : node('meeting-cleanup-model').value.trim(),
    keepRecording: node('meeting-keep-recording').value,
    assistant: saved ? saved.assistant : (assistant.startsWith('link:') ? assistant.slice(5) : ''),
    commentaryIntervalSecs: Number(node('meeting-commentary-interval').value) || 30,
    downloadFormat: node('meeting-download-format').value,
  });
}

// A local model chosen as the Meeting assistant becomes the local assistant.
node('meeting-assistant').addEventListener('change', () => {
  const value = node('meeting-assistant').value;
  if (!value || value.startsWith('link:') || value.startsWith('external:')) return;
  if (node('provider-kind').value !== 'ollama') node('provider-endpoint').value = '';
  node('provider-kind').value = 'ollama';
  node('provider-model').value = value;
  providerDirty = true;
});
for (const id of ['dictation-speech', 'meeting-live-speech', 'meeting-final-model']) {
  node(id).addEventListener('change', () => renderLanguageChoice(node('recognition-language').value));
}

node('dictation-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  SettingsSaveBars.saving('dictation');
  try {
    await saveDictationSettings(null, {keepSavedModels: modelsDirty});
    dictationDirty = false;
    SettingsSaveBars.saved('dictation');
    remindUnsavedModels();
    await refreshApp();
  } catch (error) { SettingsSaveBars.failed('dictation', error); }
});

for (const id of ['models-form', 'meetings-form']) {
  const mark = () => { if (id === 'models-form') modelsDirty = true; else meetingsDirty = true; };
  node(id).addEventListener('input', mark);
  node(id).addEventListener('change', mark);
}
node('meeting-final-transcript').addEventListener('change', updateMeetingAfterState);
node('meeting-final-model').addEventListener('change', updateSpeechHint);
for (const button of document.querySelectorAll('[data-settings-jump]')) button.addEventListener('click', () => showSettingsTab(button.dataset.settingsJump));
for (const button of document.querySelectorAll('[data-route-jump]')) button.addEventListener('click', () => showRoute(button.dataset.routeJump));
node('settings-back-meetings').addEventListener('click', () => showRoute('live'));
for (const button of document.querySelectorAll('[data-settings-route]')) button.addEventListener('click', () => { showRoute('settings'); showSettingsTab(button.dataset.settingsRoute); });

node('models-save').addEventListener('click', async () => {
  const result = node('models-result');
  result.textContent = 'Saving…';
  try {
    const speech = node('dictation-speech').value;
    if (speech === 'instant') node('recognition-mode').value = 'instant';
    else if (speech) node('recognition-mode').value = 'accurate';
    const whisper = speech && speech !== 'instant' && speech !== 'custom' ? speech : null;
    await saveDictationSettings(whisper);
    await saveMeetingPrefs();
    if ((node('embedding-model').value.trim() || null) !== (appView?.settings.embeddingModel || null)) {
      await hostInvoke('plugin:phorminx-host|host_save_privacy_settings', {
        retention: appView.settings.historyRetention,
        embeddingModel: node('embedding-model').value.trim() || null,
        launchAtLogin: appView.settings.launchAtLogin,
        directShortcut: appView.settings.directShortcut || null,
      });
    }
    if (typeof saveMeetingTranslation === 'function') await saveMeetingTranslation({onlyIfChanged: true});
    if (providerDirty) await saveProviderSettings({provider: true});
    modelsDirty = false;
    result.textContent = 'Saved.';
    await refreshApp();
  } catch (error) { result.textContent = String(error?.message || error); }
});

node('meetings-save').addEventListener('click', async () => {
  SettingsSaveBars.saving('meetings');
  try {
    if (typeof saveMeetingDevices === 'function') await saveMeetingDevices({onlyIfChanged: true});
    await saveMeetingPrefs({keepSavedModels: modelsDirty});
    if (typeof saveMeetingTranslation === 'function') await saveMeetingTranslation({onlyIfChanged: true});
    if (presetDirty) await saveProviderSettings({preset: true});
    meetingsDirty = false;
    SettingsSaveBars.saved('meetings');
    remindUnsavedModels();
    await refreshApp();
  } catch (error) { SettingsSaveBars.failed('meetings', error); }
});
node('privacy-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  SettingsSaveBars.saving('privacy');
  try {
    // Search's model and the direct shortcut belong to other tabs; send them as saved.
    await hostInvoke('plugin:phorminx-host|host_save_privacy_settings', {
      retention: node('history-retention').value,
      embeddingModel: appView?.settings.embeddingModel || null,
      launchAtLogin: node('launch-at-login').checked,
      directShortcut: appView?.settings.directShortcut || null,
    });
    privacyDirty = false;
    SettingsSaveBars.saved('privacy');
    remindUnsavedModels();
    await refreshApp();
  } catch (error) { SettingsSaveBars.failed('privacy', error); }
});
async function beginShortcutCapture(field) {
  if (capturingShortcut) {
    const same = capturingShortcut === field;
    await endShortcutCapture();
    if (same) return;
  }
  try {
    await hostInvoke('plugin:phorminx-host|host_action', {kind: 'begin-shortcut-capture'});
    capturingShortcut = field;
    preferencesDirty = true;
    node(CAPTURE_BUTTONS[field]).textContent = 'Cancel';
    node(field).readOnly = true;
    SettingsSaveBars.note('preferences', 'Press the new shortcut. Esc cancels, Backspace turns it off.');
  } catch (error) { SettingsSaveBars.failed('preferences', error); }
}
node('capture-shortcut').addEventListener('click', () => void beginShortcutCapture('launcher-shortcut'));
node('capture-direct-shortcut').addEventListener('click', () => void beginShortcutCapture('direct-shortcut'));
document.addEventListener('keydown', (event) => {
  if (!capturingShortcut) return;
  event.preventDefault();
  event.stopPropagation();
  const field = capturingShortcut;
  if (event.key === 'Escape') {
    if (appView) node(field).value = (field === 'direct-shortcut' ? appView.settings.directShortcut : appView.settings.launcherShortcut) || '';
    void endShortcutCapture();
    SettingsSaveBars.note('preferences', 'Shortcut unchanged.');
    return;
  }
  // Only the direct shortcut can be off; the launcher always needs a key.
  if (field === 'direct-shortcut' && (event.key === 'Backspace' || event.key === 'Delete') && !event.ctrlKey && !event.altKey) {
    node(field).value = '';
    SettingsSaveBars.changed('preferences', 'Dictate directly');
    void endShortcutCapture();
    return;
  }
  const key = shortcutKey(event);
  if (!key) return;
  const parts = [];
  if (event.ctrlKey) parts.push('Ctrl');
  if (event.altKey) parts.push('Alt');
  if (event.shiftKey) parts.push('Shift');
  if (event.metaKey) parts.push('Win');
  parts.push(key);
  node(field).value = parts.join('+');
  SettingsSaveBars.changed('preferences', field === 'direct-shortcut' ? 'Dictate directly' : 'Open Phorminx');
  void endShortcutCapture();
}, true);
node('update-notes').addEventListener('click', () => void updateAction('release-notes'));

if (hostInvoke) { void refreshApp(); setInterval(() => { void refreshApp(); }, 4000); }
else node('status').textContent = 'Open this page inside Phorminx.';
if (hostInvoke) setInterval(() => { if (currentRoute === 'setup') void refreshSetup(); }, 1500);
if (hostInvoke) setInterval(() => { if (currentRoute === 'settings' && !node('settings-updates').hidden) void refreshUpdates(); }, 1500);
if (hostInvoke) setInterval(() => { void refreshLibrary(); }, 450);

// Model fields pick from the shared registry, offering only the right kind.
const MODEL_FILTERS = [['all', 'All'], ['installed', 'Installed'], ['speech', 'Speech'], ['language', 'Language'], ['ocr', 'Screenshots']];
const MODEL_TAG_LABELS = {language: 'Language', embedding: 'Search', vision: 'Vision', tools: 'Tools', speech: 'Speech', ocr: 'Screenshot text'};
const MODEL_FAMILIES = {ollama: 'Ollama', whisper: 'Whisper', vosk: 'Vosk', ocr: 'PaddleOCR'};
let modelFilter = 'all';

function renderRegistry(entries) {
  const query = node('model-search').value.trim().toLowerCase();
  const list = node('model-registry');
  const shown = entries.filter((entry) => {
    if (modelFilter === 'installed' && !entry.installed) return false;
    if (!['all', 'installed'].includes(modelFilter) && !entry.tags.includes(modelFilter)) return false;
    const haystack = [entry.name, MODEL_FAMILIES[entry.family], entry.note, ...entry.tags.map((tag) => MODEL_TAG_LABELS[tag] || tag), ...entry.usedBy].join(' ').toLowerCase();
    return !query || haystack.includes(query);
  });
  // One table row per model, as in the approved mockup: Model, Size, Used by, then
  // Installed or the Install / Remove button.
  const rows = shown.map((entry) => {
    const row = makeElement('div', `model-entry model-row${entry.installed ? ' installed' : ''}`);
    row.setAttribute('role', 'listitem');
    const head = makeElement('div', 'model-entry-head');
    const size = entry.sizeBytes ? (entry.sizeBytes >= 1073741824 ? `${(entry.sizeBytes / 1073741824).toFixed(1)} GB` : `${Math.round(entry.sizeBytes / 1048576)} MB`) : '';
    const fullTitle = entry.family === 'whisper' && SPEECH_LABELS[entry.id] ? SPEECH_LABELS[entry.id] : entry.family === 'vosk' ? 'Instant · Vosk · fastest' : entry.family === 'ocr' ? 'Screenshot text recognition' : entry.name;
    const [title, ...titleNotes] = entry.family === 'vosk' ? ['Instant · Vosk', 'fastest'] : fullTitle.split(' · ');
    const kind = MODEL_TAG_LABELS[entry.tags[0]] || '';
    const description = [kind === 'Screenshot text' ? '' : kind, ...titleNotes, entry.note].filter(Boolean).join(' · ');
    head.append(makeElement('strong', '', title), makeElement('small', '', description));
    const used = makeElement('div', 'model-tags');
    if (entry.usedBy.length) for (const feature of entry.usedBy) used.append(makeElement('span', 'model-tag used', feature));
    else used.append(makeElement('span', 'model-muted', entry.installed ? 'Not used' : 'Not installed'));
    row.append(head, makeElement('span', 'model-size', size), used);
    // This page installs and removes; it never changes what a feature uses.
    const install = !entry.installed && (entry.family === 'ollama' || entry.family === 'vosk' || entry.family === 'ocr' || (entry.family === 'whisper' && DICTATION_WHISPER.includes(entry.id)));
    if (install) {
      const button = makeElement('button', '', 'Install');
      button.type = 'button';
      button.addEventListener('click', () => void installRegistryModel(entry));
      row.append(button);
    } else if (entry.installed && !entry.usedBy.length && ['ollama', 'whisper', 'ocr'].includes(entry.family)) {
      const button = makeElement('button', 'quiet', 'Remove');
      button.type = 'button';
      button.addEventListener('click', () => void removeRegistryModel(entry));
      row.append(button);
    } else {
      row.append(makeElement('span', 'model-muted', entry.installed ? 'Installed' : ''));
    }
    return row;
  });
  if (!rows.length) rows.push(makeElement('p', 'setting-hint', 'No model matches.'));
  list.replaceChildren(...rows);
}

function renderModelFilters() {
  const group = node('model-filters');
  group.replaceChildren(...MODEL_FILTERS.map(([id, label]) => {
    const chip = makeElement('button', 'chip', label);
    chip.type = 'button';
    chip.setAttribute('aria-pressed', String(modelFilter === id));
    chip.addEventListener('click', () => {
      modelFilter = id;
      renderModelFilters();
      renderRegistry(window.PhorminxModels?.entries() || []);
      group.querySelector(`[aria-pressed="true"]`)?.focus();
    });
    return chip;
  }));
}

let modelPullTimer = null;

async function installRegistryModel(entry) {
  const status = node('model-install-status');
  try {
    if (entry.family === 'ollama') { await installModel(entry.name, entry.tags[0]); return; }
    if (entry.family === 'ocr') { await installScreenshotText(); return; }
    if (entry.family === 'vosk') {
      status.textContent = 'Choose the official Vosk files to install…';
      await hostInvoke('plugin:phorminx-host|host_install_vosk', {select: false});
    } else {
      status.textContent = `Downloading and verifying ${SPEECH_LABELS[entry.id] || entry.name}…`;
      await hostInvoke('host_install_whisper_model', {manifestId: entry.id});
    }
    watchSpeechInstall();
  } catch (error) { status.textContent = String(error); }
}

// Speech installs report through the app notice; refresh the list when done.
let speechInstallTimer = null;
function watchSpeechInstall() {
  clearInterval(speechInstallTimer);
  let rounds = 0;
  speechInstallTimer = setInterval(async () => {
    rounds += 1;
    const notice = node('status').textContent;
    if (/Model download: \d+%/.test(notice)) node('model-install-status').textContent = notice.replace('Model download', 'Downloading');
    if (/downloaded and verified|installed and verified|failed/i.test(notice) || rounds > 1800) {
      clearInterval(speechInstallTimer);
      node('model-install-status').textContent = notice;
      await window.PhorminxModels?.refresh();
    }
  }, 1000);
}

// Screenshot text recognition (PaddleOCR) downloads through Investigations.
async function installScreenshotText() {
  const status = node('model-install-status');
  status.textContent = 'Downloading and verifying the screenshot text models…';
  await hostInvoke('investigation_models', {kind: 'install'});
  clearInterval(speechInstallTimer);
  let rounds = 0;
  speechInstallTimer = setInterval(async () => {
    rounds += 1;
    try {
      const overview = await hostInvoke('investigation_overview');
      const ocr = overview?.ocr;
      if (ocr?.state === 'downloading') status.textContent = `Downloading the screenshot text models… ${Math.round(100 * ocr.downloadedBytes / Math.max(1, ocr.totalBytes))}%`;
      if (!ocr || ocr.state !== 'downloading' || rounds > 1800) {
        clearInterval(speechInstallTimer);
        status.textContent = ocr?.message || '';
        await window.PhorminxModels?.refresh();
      }
    } catch (error) {
      clearInterval(speechInstallTimer);
      status.textContent = String(error);
    }
  }, 1000);
}

async function removeRegistryModel(entry) {
  if (entry.family === 'ocr') {
    if (!window.confirm('Remove the screenshot text models? Text already extracted is kept.')) return;
    try {
      await hostInvoke('investigation_models', {kind: 'remove'});
      node('model-install-status').textContent = '';
      await window.PhorminxModels?.refresh();
    } catch (error) { node('model-install-status').textContent = String(error); }
    return;
  }
  const name = entry.family === 'whisper' ? SPEECH_LABELS[entry.id] || entry.name : entry.name;
  if (!window.confirm(`Remove ${name} from this computer? You can install it again later.`)) return;
  const status = node('model-install-status');
  try {
    status.textContent = await hostInvoke('models_remove', {family: entry.family, name: entry.name});
    await window.PhorminxModels?.refresh();
  } catch (error) { status.textContent = String(error); }
}

async function installModel(name, expected) {
  const status = node('model-install-status');
  try {
    const view = await hostInvoke('models_pull', {name, expected: expected || null});
    status.textContent = view.message;
    clearInterval(modelPullTimer);
    modelPullTimer = setInterval(async () => {
      const pull = await hostInvoke('models_pull_status');
      status.textContent = pull.percent != null && pull.state === 'pulling' ? `${pull.message} (${pull.percent}%)` : pull.message;
      if (pull.state !== 'pulling') {
        clearInterval(modelPullTimer);
        void window.PhorminxModels?.refresh();
      }
    }, 1000);
  } catch (error) { status.textContent = String(error); }
}

if (window.PhorminxModels) {
  PhorminxModels.attach('action-model', {kind: 'language', empty: 'Choose a model'});
  document.addEventListener('phorminx:models', (event) => {
    renderRegistry(event.detail);
    benchmarksView?.redraw();
    if (appView && !modelsDirty) {
      renderSpeechChoices(appView);
      renderLanguageChoice(appView.settings.language);
      renderLanguageModels(appView);
    }
  });
  for (const button of document.querySelectorAll('[data-models-settings]')) button.addEventListener('click', () => { showRoute('settings'); showSettingsTab('models'); });
  node('model-search').addEventListener('input', () => renderRegistry(PhorminxModels.entries()));
  renderModelFilters();
  void PhorminxModels.refresh();
}

// Feedback: reports and comments sent from this computer, with their status.
const FEEDBACK_STATES = {open: 'Open', solved: '✓ Solved', shared: 'Shared · waiting for the team or shown', removed: 'Taken down'};

function renderFeedbackHistory(items) {
  const rows = items.map((item) => {
    const row = makeElement('div', `record-row feedback-row feedback-${item.status}`);
    row.setAttribute('role', 'listitem');
    const head = makeElement('div', 'feedback-head');
    const sent = new Date(item.sentAtMs).toLocaleString(undefined, {dateStyle: 'medium', timeStyle: 'short'});
    head.append(makeElement('small', '', `${item.kind === 'comment' ? 'COMMENT' : 'REPORT'} · ${sent}`), makeElement('span', 'feedback-state', FEEDBACK_STATES[item.status] || item.status));
    const text = makeElement('p', 'feedback-text', item.text);
    row.append(head, text);
    if (item.resolutionNote) row.append(makeElement('p', 'feedback-note', `From the team: ${item.resolutionNote}`));
    const actions = makeElement('div', 'feedback-actions');
    if (item.kind === 'comment' && item.status === 'shared') {
      const remove = makeElement('button', '', 'Take down from website');
      remove.type = 'button';
      remove.addEventListener('click', async () => {
        if (!window.confirm('Remove this comment from phorminx.net for good?')) return;
        try { await hostInvoke('feedback_remove_comment', {id: item.id}); void refreshFeedbackHistory(); }
        catch (error) { node('feedback-status').textContent = String(error); }
      });
      actions.append(remove);
    }
    const forget = makeElement('button', '', 'Remove from this list');
    forget.type = 'button';
    forget.addEventListener('click', async () => {
      try { await hostInvoke('feedback_forget', {id: item.id}); void refreshFeedbackHistory(); }
      catch (error) { node('feedback-status').textContent = String(error); }
    });
    actions.append(forget);
    row.append(actions);
    return row;
  });
  if (!rows.length) rows.push(makeElement('div', 'record-row', 'Nothing sent yet. Use “New report or comment” to tell the team what happened, or what you like.'));
  node('feedback-list').replaceChildren(...rows);
}

async function refreshFeedbackHistory() {
  if (!hostInvoke) return;
  try {
    const items = await hostInvoke('feedback_history');
    renderFeedbackHistory(items);
    const solved = items.filter((item) => item.status === 'solved').length;
    node('feedback-status').textContent = solved ? `${solved} solved` : '';
  } catch (error) { node('feedback-status').textContent = String(error); }
}

node('feedback-check').addEventListener('click', async () => {
  node('feedback-status').textContent = 'Checking with phorminx.net…';
  try {
    const solved = await hostInvoke('feedback_check_now');
    await refreshFeedbackHistory();
    node('feedback-status').textContent = solved ? `${solved} newly solved.` : 'Up to date.';
  } catch (error) { node('feedback-status').textContent = String(error); }
});

// Settings › Dictation: "Ignore sounds quieter than" is a slider from quiet
// room to noisy room (approved mockup) instead of a raw level. The slider is
// logarithmic between 0.0005 and 0.05; the level itself is still what is saved.
const RMS_LOW = 0.0005;
const RMS_HIGH = 0.05;
function rmsToSlider(value) {
  const level = Math.min(RMS_HIGH, Math.max(RMS_LOW, Number(value) || RMS_LOW));
  return Math.round((Math.log(level / RMS_LOW) / Math.log(RMS_HIGH / RMS_LOW)) * 100);
}
function sliderToRms(position) {
  return Number((RMS_LOW * (RMS_HIGH / RMS_LOW) ** (Number(position) / 100)).toPrecision(2));
}
node('minimum-rms-slider').addEventListener('input', () => {
  node('minimum-rms').value = String(sliderToRms(node('minimum-rms-slider').value));
  node('minimum-rms').dispatchEvent(new Event('input', {bubbles: true}));
});
