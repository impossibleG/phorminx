// Home: three layouts over the same live data, chosen in Settings › General ›
// Appearance. Launchpad (big start cards), Instrument panel (status, tiles,
// last dictations) and Today timeline (one feed of what is next and what just
// happened). Everything shown is read from the app; nothing is made up, and a
// tile with no data says so plainly.
(() => {
  const DAY = 24 * 60 * 60 * 1000;
  const SPEECH_SYSTEM = {instant: 'Vosk', accurate: 'Whisper'};
  const RUNTIME_WORDS = {
    starting: 'Starting', ready: 'Ready', listening: 'Listening', transcribing: 'Transcribing',
    refining: 'Refining', inserted: 'Inserted', copied: 'Copied', nospeech: 'No speech heard',
    needsattention: 'Needs attention', checking: 'Checking',
  };
  const AREA = {Microphone: 'Dictation', Whisper: 'Dictation', Vosk: 'Dictation', Ollama: 'Formatting'};

  function pad(value) { return String(value).padStart(2, '0'); }

  const HomeLogic = {
    LAYOUTS: ['launchpad', 'instrument', 'timeline'],

    layout(value) { return HomeLogic.LAYOUTS.includes(value) ? value : 'launchpad'; },

    startOfDay(ms) { const date = new Date(ms); date.setHours(0, 0, 0, 0); return date.getTime(); },

    /** Monday 00:00 of the week that holds `ms`, in local time. */
    startOfWeek(ms) {
      const date = new Date(HomeLogic.startOfDay(ms));
      const back = (date.getDay() + 6) % 7;
      date.setDate(date.getDate() - back);
      return date.getTime();
    },

    time(ms) { const date = new Date(ms); return `${pad(date.getHours())}:${pad(date.getMinutes())}`; },

    /** "TODAY", "YESTERDAY" or "DEC 8" for a feed group or a dictation row. */
    dayWord(ms, now) {
      const day = HomeLogic.startOfDay(ms);
      const today = HomeLogic.startOfDay(now);
      if (day === today) return 'TODAY';
      if (day === today - DAY || (day < today && day >= HomeLogic.startOfDay(today - 1))) return 'YESTERDAY';
      return new Date(ms).toLocaleDateString('en-US', {month: 'short', day: 'numeric'}).toUpperCase();
    },

    /** "Today 14:30", "Tomorrow 09:00" or "Dec 12 14:30". */
    dayTime(ms, now) {
      const day = HomeLogic.startOfDay(ms);
      const today = HomeLogic.startOfDay(now);
      const word = day === today ? 'Today'
        : day === HomeLogic.startOfDay(today + DAY + 3600000) ? 'Tomorrow'
          : new Date(ms).toLocaleDateString('en-US', {month: 'short', day: 'numeric'});
      return `${word} ${HomeLogic.time(ms)}`;
    },

    /** "in 40 min", "in 2 h", "now" or "" when it is not soon. */
    until(ms, now) {
      const minutes = Math.round((ms - now) / 60000);
      if (minutes < -5) return '';
      if (minutes <= 0) return 'now';
      if (minutes < 60) return `in ${minutes} min`;
      if (minutes < 24 * 60) return `in ${Math.round(minutes / 60)} h`;
      return '';
    },

    /** "in 40 minutes" for the timeline's up-next row. */
    untilLong(ms, now) {
      const short = HomeLogic.until(ms, now);
      return short.replace(/ min$/, ' minutes').replace(/ h$/, (match) => (short === 'in 1 h' ? ' hour' : ' hours'));
    },

    /** The keys of a shortcut as keycaps: "Ctrl+Alt+Space" → ["Ctrl","Alt","Space"]. */
    keys(shortcut) {
      const text = String(shortcut || '').trim();
      if (!text) return [];
      return text.split('+').map((key) => key.trim()).filter(Boolean);
    },

    /** "OUTLOOK.EXE" → "Outlook", "winword.exe" → "Word". */
    appName(executable) {
      const base = String(executable || '').split(/[\\/]/).pop().replace(/\.exe$/i, '');
      if (!base) return '';
      const known = {winword: 'Word', excel: 'Excel', powerpnt: 'PowerPoint', outlook: 'Outlook', olk: 'Outlook', msedge: 'Edge', chrome: 'Chrome', firefox: 'Firefox', code: 'VS Code', notepad: 'Notepad', teams: 'Teams', 'ms-teams': 'Teams', slack: 'Slack', discord: 'Discord', explorer: 'File Explorer', windowsterminal: 'Terminal', obsidian: 'Obsidian', notion: 'Notion'};
      return known[base.toLowerCase()] || base.charAt(0).toUpperCase() + base.slice(1);
    },

    /** The systems dictation and formatting depend on, with the speech
     *  engine actually chosen (Vosk for instant, Whisper for accurate). */
    relevantSystems(view) {
      const speech = SPEECH_SYSTEM[view?.settings?.recognitionMode] || 'Whisper';
      return (view?.systems || []).filter((system) => system.name === 'Microphone' || system.name === 'Ollama' || system.name === speech);
    },

    /** Plain-words readiness: ready, almost (one thing to fix), attention
     *  (more than one) or checking. */
    readiness(view) {
      const systems = HomeLogic.relevantSystems(view);
      if (!systems.length || systems.some((system) => system.state === 'checking')) {
        return {state: 'checking', title: 'Checking…', detail: '', issues: [], ready: []};
      }
      const issues = systems.filter((system) => system.state === 'needs-attention');
      const ready = systems.filter((system) => system.state === 'ready');
      const names = ready.map((system) => (system.name === 'Whisper' || system.name === 'Vosk' ? 'the speech model' : system.name));
      const readyLine = names.length ? `${HomeLogic.joinWords(names).replace(/^the /, 'The ')} ${names.length === 1 ? 'is' : 'are'} ready.` : '';
      if (!issues.length) return {state: 'ready', title: 'Ready when you are.', detail: '', issues, ready};
      if (issues.length === 1) {
        const issue = issues[0];
        return {state: 'almost', title: `${AREA[issue.name] || issue.name} needs one thing: ${HomeLogic.sentence(issue.message)}`, detail: readyLine, issues, ready};
      }
      return {state: 'attention', title: `${issues.length} things need attention: ${issues.map((issue) => HomeLogic.sentence(issue.message).replace(/\.$/, '')).join('; ')}.`, detail: readyLine, issues, ready};
    },

    /** The head of Instrument panel: "Ready when you are.", "Almost ready." … */
    headTitle(readiness) {
      return {ready: 'Ready when you are.', almost: 'Almost ready.', attention: 'Needs attention.', checking: 'Checking…'}[readiness.state];
    },

    /** The top bar's word: the runtime state while dictating, otherwise
     *  readiness in plain words. Never a raw identifier like "needsattention". */
    statusWord(runtimeStatus, view) {
      const key = String(runtimeStatus || 'checking').toLowerCase().replace(/[^a-z]/g, '');
      if ((key === 'ready' || key === 'needsattention') && view) {
        const readiness = HomeLogic.readiness(view);
        if (readiness.state === 'almost') return 'Almost ready';
        if (readiness.state === 'attention') return 'Needs attention';
        if (readiness.state === 'ready') return 'Ready';
      }
      return RUNTIME_WORDS[key] || (key ? key.charAt(0).toUpperCase() + key.slice(1) : 'Checking');
    },

    sentence(text) {
      const value = String(text || '').trim();
      if (!value) return '';
      // Names keep their capital: "Whisper model not found." stays so.
      const proper = /^(Whisper|Vosk|Ollama|Windows|Phorminx|GitHub)\b/.test(value);
      const first = proper ? value : value.charAt(0).toLowerCase() + value.slice(1);
      return /[.!?]$/.test(first) ? first : `${first}.`;
    },

    joinWords(words) {
      if (words.length <= 1) return words.join('');
      return `${words.slice(0, -1).join(', ')} and ${words[words.length - 1]}`;
    },

    /** The next planned meeting that has not started yet (or started within
     *  the last five minutes), with its time; null when none is planned. */
    nextMeeting(plans, now) {
      return (plans || [])
        .filter((plan) => plan.scheduledAtMs && plan.scheduledAtMs >= now - 5 * 60000 && !plan.sessionId)
        .sort((a, b) => a.scheduledAtMs - b.scheduledAtMs)[0] || null;
    },

    /** The most used saved action this week, with its current name. */
    mostUsedAction(actionUse, actions) {
      for (const use of actionUse || []) {
        const action = (actions || []).find((entry) => entry.id === use.actionId);
        if (action) return {id: action.id, name: action.name, runs: use.runs};
      }
      return null;
    },

    /** The setup action that fixes `systemName`, if Setup & repair offers
     *  one now: getting the files first, then turning them on. Never an
     *  unrelated action such as launch at login or a benchmark. */
    fixFor(systemName, actions) {
      const words = {Whisper: ['accurate', 'whisper', 'ggml'], Vosk: ['instant', 'vosk'], Ollama: ['ollama'], Microphone: ['microphone']}[systemName];
      if (!words) return null;
      const order = ['download:', 'import:', 'external:install:', 'ollama:pull:', 'microphone:', 'activate:', 'external:start:', 'validate:'];
      const rank = (item) => order.findIndex((kind) => item.id.startsWith(`action:${kind}`));
      return (actions || [])
        .filter((item) => item.available && !item.complete && !item.running && rank(item) >= 0)
        .filter((item) => words.some((word) => item.id.toLowerCase().includes(word)))
        .sort((a, b) => rank(a) - rank(b))[0] || null;
    },

    /** The footer's short words for a problem: "Speech model missing." */
    healthIssue(label, message) {
      if (/not (found|installed|downloaded)|missing/i.test(String(message || ''))) return `${label} missing.`;
      if (/not running|stopped|unreachable/i.test(String(message || ''))) return `${label} not running.`;
      return `${label}: ${HomeLogic.sentence(message).replace(/^./, (c) => c.toUpperCase())}`;
    },

    /** "Install" when the fix gets files, "Start" when it starts a tool,
     *  "Fix" for any other fix, "Open Setup" when Setup has none to offer. */
    fixWord(action) {
      if (!action) return 'Open Setup';
      if (/^action:(download|import|external:install|ollama:pull):/.test(action.id)) return 'Install';
      if (/^action:external:start:/.test(action.id)) return 'Start';
      return 'Fix';
    },

    /** The download size Setup states for an action ("466 MB"), or "". */
    fixSize(action) {
      const match = /(\d+(?:[.,]\d+)?\s?(?:KB|MB|GB))/i.exec(`${action?.title || ''} ${action?.detail || ''}`);
      return match ? match[1] : '';
    },

    /** The model's name from a Settings option label. */
    modelName(label) {
      return String(label || '').split(' · ')[0].replace(/\s*\(.*?\)\s*$/, '').trim();
    },

    /** What a plan's instructions are called: the chosen prompt's name, or
     *  the first line of free text; "" when there are none or the prompt is
     *  gone. */
    instructionsName(text, prompts) {
      const value = String(text || '').trim();
      const match = /^@\{prompt:(\d+)\}$/.exec(value);
      if (match) return (prompts || []).find((prompt) => prompt.id === Number(match[1]))?.name || '';
      return value.split('\n')[0].slice(0, 60);
    },

    unreadTotal(messaging) {
      return (messaging?.contacts || []).reduce((sum, contact) => sum + (contact.blocked ? 0 : contact.unread || 0), 0);
    },

    /** One feed, newest first: dictations, saved meetings, captures grouped
     *  per investigation and hour, and the newest message per contact. */
    feed(data, now) {
      const items = [];
      for (const entry of data.history || []) {
        if (entry.createdAtMs < data.feedSinceMs) continue;
        const app = HomeLogic.appName(entry.targetApp);
        items.push({kind: 'dictation', at: entry.createdAtMs, id: entry.id, title: app ? `Dictation in ${app}` : 'Dictation', detail: entry.preview});
      }
      for (const meeting of data.home?.meetings || []) {
        const minutes = Math.max(1, Math.round((meeting.endedAtMs - meeting.createdAtMs) / 60000));
        const facts = [meeting.hasFinal ? 'Final transcript ready' : 'Live transcript saved'];
        if (meeting.hasSummary) facts.push('summary written');
        items.push({kind: 'meeting', at: meeting.endedAtMs, id: meeting.id, title: `${meeting.title} · ${minutes} min, saved`, detail: facts.join(' · ')});
      }
      const groups = new Map();
      for (const capture of data.home?.captures || []) {
        const key = `${capture.investigationId}:${HomeLogic.startOfDay(capture.createdAtMs)}:${Math.floor(capture.createdAtMs / 3600000)}`;
        if (!groups.has(key)) groups.set(key, {investigationId: capture.investigationId, title: capture.investigationTitle, at: capture.createdAtMs, labels: []});
        const group = groups.get(key);
        group.at = Math.max(group.at, capture.createdAtMs);
        group.labels.push({at: capture.createdAtMs, text: capture.label || capture.kind});
      }
      for (const group of groups.values()) {
        const count = group.labels.length;
        // In the order they were captured, as they read in the investigation.
        const labels = group.labels.sort((a, b) => a.at - b.at).map((label) => label.text);
        items.push({kind: 'capture', at: group.at, id: group.investigationId, title: `${count === 1 ? '1 capture' : `${count} captures`} in “${group.title}”`, detail: labels.slice(0, 4).join(' · ')});
      }
      const unread = new Map((data.messaging?.contacts || []).map((contact) => [contact.id, contact.unread || 0]));
      for (const message of data.home?.incoming || []) {
        const count = unread.get(message.contactId) || 0;
        const title = count ? `${message.contactName} · ${count === 1 ? '1 new message' : `${count} new messages`}` : message.contactName;
        items.push({kind: 'message', at: message.atMs, id: message.contactId, title, detail: `“${message.text}”`});
      }
      return items.sort((a, b) => b.at - a.at);
    },

    /** Feed items under TODAY / YESTERDAY / date headings, newest first. */
    grouped(items, now) {
      const out = [];
      for (const item of items) {
        const word = HomeLogic.dayWord(item.at, now);
        const last = out[out.length - 1];
        if (!last || last.word !== word) out.push({word, items: [item]});
        else last.items.push(item);
      }
      return out;
    },
  };

  window.HomeLogic = HomeLogic;
  if (typeof document === 'undefined') return;

  // ---------- page ----------
  const invoke = window.__TAURI__?.core?.invoke;
  const node = (id) => document.getElementById(id);
  const ICONS = {
    mic: '<rect x="5.5" y="1.5" width="5" height="8" rx="2.5"/><path d="M3 7.5a5 5 0 0 0 10 0M8 12.5v2"/>',
    calendar: '<rect x="2" y="3" width="12" height="11" rx="1.5"/><path d="M2 6.5h12M5 1.5v3M11 1.5v3"/>',
    meeting: '<rect x="2" y="3" width="12" height="11" rx="1.5"/><path d="M2 6.5h12"/>',
    search: '<circle cx="7" cy="7" r="4.5"/><path d="M10.5 10.5 14 14"/>',
    bolt: '<path d="M9 1.5 3 9h5l-1 5.5L13 7H8z"/>',
    message: '<path d="M2 3h12v8H6l-4 3z"/>',
  };
  const FEED_ICON = {dictation: 'mic', meeting: 'meeting', capture: 'search', message: 'message', next: 'calendar'};
  const FILTERS = [['all', 'All'], ['dictation', 'Dictations'], ['meeting', 'Meetings'], ['capture', 'Captures'], ['message', 'Messages']];
  let data = {};
  let lastView = null;
  let lastRuntime = 'checking';
  let filter = 'all';
  let loading = null;
  let loadedAt = 0;
  let snoozedIssue = '';

  function el(tag, className = '', text = '') {
    const element = document.createElement(tag);
    if (className) element.className = className;
    if (text) element.textContent = text;
    return element;
  }
  function icon(name, size = 14) {
    const span = el('span', 'hm-ico');
    span.innerHTML = `<svg width="${size}" height="${size}" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" aria-hidden="true">${ICONS[name]}</svg>`;
    return span;
  }
  function dot(kind = '') { return el('i', `hm-dot${kind ? ` hm-${kind}` : ''}`); }
  function button(text, className, onClick) {
    const control = el('button', className, text);
    control.type = 'button';
    control.addEventListener('click', onClick);
    return control;
  }
  function link(text, onClick) { return button(text, 'hm-link', onClick); }
  function keycaps(shortcut, plus = false) {
    const keys = HomeLogic.keys(shortcut);
    const holder = el('span', 'hm-keys');
    if (!keys.length) { holder.append(el('span', 'hm-muted', 'Off')); return holder; }
    keys.forEach((key, index) => {
      if (plus && index) holder.append(el('span', 'hm-plus', '+'));
      holder.append(el('kbd', 'hm-key', key));
    });
    return holder;
  }
  function row(label, value) {
    const line = el('div', 'hm-sc');
    line.append(typeof label === 'string' ? el('span', '', label) : label, value);
    return line;
  }
  function go(route) { if (typeof showRoute === 'function') showRoute(route); }
  function call(command, args) { return invoke ? invoke(command, args).catch(() => null) : Promise.resolve(null); }

  async function load(force = false) {
    if (!invoke) return;
    if (loading) return loading;
    if (!force && Date.now() - loadedAt < 4000) return;
    const now = Date.now();
    const feedSinceMs = HomeLogic.startOfDay(now) - DAY;
    loading = (async () => {
      const [home, plans, overview, messaging, update, awake, actions, setup, prompts] = await Promise.all([
        call('host_home_snapshot', {weekSinceMs: HomeLogic.startOfWeek(now), feedSinceMs}),
        call('meeting_plans'),
        call('investigation_overview'),
        call('host_messaging_snapshot'),
        call('host_update_snapshot'),
        call('keep_awake_snapshot'),
        call('meeting_actions'),
        call('host_setup_snapshot'),
        call('prompts_list'),
      ]);
      data = {home, plans, overview, messaging, update, awake, actions, setup, prompts, feedSinceMs};
      loadedAt = Date.now();
    })();
    try { await loading; } finally { loading = null; }
    draw();
  }

  // ---------- shared pieces ----------
  function fixAction(systemName) {
    const name = systemName || HomeLogic.readiness(lastView).issues[0]?.name;
    return name ? HomeLogic.fixFor(name, data.setup?.actions) : null;
  }
  function startFix(item) {
    if (!item) { go('setup'); return; }
    if (typeof requestSetupAction === 'function') requestSetupAction(item);
    else go('setup');
  }
  function shortcutsCard(short) {
    const card = el('section', 'hm-card');
    card.append(el('small', '', 'SHORTCUTS'));
    const settings = lastView.settings;
    card.append(
      row(short ? 'Open' : 'Open Phorminx', keycaps(settings.launcherShortcut, !short)),
      row(short ? 'Dictate' : 'Dictate directly (hold)', keycaps(settings.directShortcut, !short)),
    );
    return card;
  }
  // A model's name from its Settings option ("Whisper Base · English ·
  // not installed" → "Whisper Base"), and whether that option says it is
  // missing.
  function optionText(id, value) {
    const select = node(id);
    const option = select && [...select.options].find((entry) => entry.value === value);
    return option ? HomeLogic.modelName(option.textContent) : '';
  }
  function optionMissing(id, value) {
    const select = node(id);
    const option = select && [...select.options].find((entry) => entry.value === value);
    return Boolean(option && /not installed/i.test(option.textContent));
  }
  function modelChips() {
    const settings = lastView.settings;
    const systems = HomeLogic.relevantSystems(lastView);
    const speechSystem = systems.find((system) => system.name === 'Whisper' || system.name === 'Vosk');
    const ollama = systems.find((system) => system.name === 'Ollama');
    const speechName = optionText('dictation-speech', node('dictation-speech')?.value) || (settings.recognitionMode === 'instant' ? 'Vosk' : 'Whisper');
    const chips = [
      {label: 'Speech', name: speechName, missing: speechSystem?.state === 'needs-attention', note: speechSystem?.state === 'needs-attention' ? 'not installed' : ''},
      {label: 'Formatting', name: settings.formattingModel || 'Off', missing: Boolean(settings.formattingModel) && ollama?.state === 'needs-attention'},
      {label: 'Meetings', name: optionText('meeting-final-model', settings.meetings?.finalModel) || settings.meetings?.finalModel || 'Off', missing: optionMissing('meeting-final-model', settings.meetings?.finalModel), note: optionMissing('meeting-final-model', settings.meetings?.finalModel) ? 'not installed' : ''},
      {label: 'Search', name: settings.embeddingModel || 'Off'},
    ];
    const holder = el('div', 'hm-mchips');
    for (const chip of chips) {
      const item = el('span', `hm-mchip${chip.missing ? ' hm-miss' : ''}`);
      item.append(dot(chip.missing ? 'warn' : chip.name === 'Off' ? 'idle' : ''), document.createTextNode(chip.label), el('span', '', chip.note ? `${chip.name} · ${chip.note}` : chip.name));
      holder.append(item);
    }
    return holder;
  }
  function strip(readiness, compact) {
    if (readiness.state !== 'almost' && readiness.state !== 'attention') return null;
    const key = readiness.title;
    if (compact && snoozedIssue === key) return null;
    const box = el('div', `hm-strip${compact ? ' hm-compact' : ''}`);
    const text = el('div');
    text.append(el('b', '', readiness.title));
    if (!compact && readiness.detail) text.append(el('p', '', readiness.detail));
    box.append(dot('warn'), text);
    const fix = fixAction();
    const size = HomeLogic.fixSize(fix);
    const short = HomeLogic.fixWord(fix);
    const label = compact ? (size && short === 'Install' ? `Install (${size})` : short)
      : fix ? (size && !fix.title.includes(size) ? `${fix.title} (${size})` : fix.title) : 'Open Setup & repair';
    box.append(button(label, `hm-btn hm-primary${compact ? ' hm-sm' : ''}`, () => startFix(fix)));
    if (compact) box.append(button('Later', 'hm-btn hm-sm hm-ghost', () => { snoozedIssue = key; draw(); }));
    return box;
  }
  function keepAwakeLine() {
    const awake = data.awake;
    if (!awake) return {state: 'Unavailable', detail: '', on: false};
    if (!awake.active) return {state: 'Off', detail: 'The PC can sleep as usual.', on: false};
    return {state: 'On', detail: awake.endsAtMs ? `Until ${HomeLogic.time(awake.endsAtMs)}.` : 'Until you turn it off.', on: true};
  }
  async function setKeepAwake(on) {
    const screen = node('keep-awake-screen')?.checked ?? true;
    data.awake = await call('keep_awake_set', on ? {active: true, keepScreenOn: screen, minutes: 60} : {active: false, keepScreenOn: screen});
    draw();
  }
  function updateFacts() {
    const update = data.update;
    if (!update) return {title: 'Unavailable', detail: '', state: 'idle'};
    const status = window.SettingsLayoutLogic ? window.SettingsLayoutLogic.updateStatus(update) : {title: '', detail: '', state: 'idle'};
    const checked = update.lastSuccessfulCheck ? ` · checked ${HomeLogic.time(update.lastSuccessfulCheck * 1000)}` : '';
    return {title: status.title, detail: `${update.installedVersion || ''}${checked}`, state: status.state};
  }
  function lastDictation() { return (lastView.history || [])[0] || null; }
  function activeInvestigation() {
    const overview = data.overview;
    if (!overview?.activeId) return null;
    return overview.investigations?.find((item) => item.id === overview.activeId) || null;
  }
  function latestIncoming() { return data.home?.incoming?.[0] || null; }
  function promptName(text) { return HomeLogic.instructionsName(text, data.prompts); }

  // ---------- A · Instrument panel ----------
  function drawInstrument(body, readiness, now) {
    const alert = strip(readiness, false);
    if (alert) body.append(alert);
    const grid = el('div', 'hm-hgrid');
    const models = el('section', 'hm-card');
    models.append(el('small', '', 'MODELS IN USE'), modelChips());
    grid.append(shortcutsCard(false), models);
    body.append(grid);

    const tiles = el('div', 'hm-tiles');
    const tile = (kicker, title, lines, action, onAction) => {
      const box = el('section', 'hm-tile');
      box.append(el('small', '', kicker), el('b', '', title));
      const text = el('p');
      for (const [index, line] of lines.filter(Boolean).entries()) {
        if (index) text.append(el('br'));
        if (line instanceof Node) text.append(line); else text.append(document.createTextNode(line));
      }
      box.append(text);
      if (action) box.append(link(action, onAction));
      tiles.append(box);
    };
    const next = HomeLogic.nextMeeting(data.plans, now);
    if (next) {
      const soon = HomeLogic.until(next.scheduledAtMs, now);
      const instructions = promptName(next.instructions);
      tile('NEXT MEETING', next.title, [`${HomeLogic.dayTime(next.scheduledAtMs, now)}${soon ? ` · ${soon}` : ''}`, next.items?.length ? `${next.items.length} important ${next.items.length === 1 ? 'item' : 'items'}` : instructions ? `“${instructions}”` : ''], 'Open →', () => go('upcoming'));
    } else tile('NEXT MEETING', 'Nothing planned', ['Plan one with a time to see it here.'], 'Plan →', () => go('upcoming'));
    const investigation = activeInvestigation();
    if (investigation) {
      const capturing = el('span', 'hm-capturing');
      capturing.append(dot('rec'), document.createTextNode(` Capturing · ${investigation.itemCount} ${investigation.itemCount === 1 ? 'card' : 'cards'}`));
      tile('INVESTIGATION', investigation.title, [capturing], 'Open →', () => window.PhorminxInvestigations?.open(investigation.id));
    } else tile('INVESTIGATION', 'None capturing', ['Start or open one to capture into it.'], 'Open →', () => go('investigations'));
    const unread = HomeLogic.unreadTotal(data.messaging);
    const incoming = latestIncoming();
    if (!data.messaging?.status?.enabled && data.messaging) tile('MESSAGES', 'Off', ['Messaging is off until you turn it on.'], 'Set up →', () => go('messages'));
    else tile('MESSAGES', unread ? `${unread} unread` : 'No unread', incoming ? [`${incoming.contactName} · ${HomeLogic.time(incoming.atMs)}`, `“${incoming.text}”`] : ['Nothing new today.'], incoming ? 'Reply →' : 'Open →', () => (incoming ? window.phorminxMessages?.open(incoming.contactId) : go('messages')));
    const update = updateFacts();
    tile('UPDATES', update.title, [update.detail], 'Details →', () => { go('settings'); if (typeof showSettingsTab === 'function') showSettingsTab('updates'); });
    const awake = keepAwakeLine();
    tile('KEEP AWAKE', awake.state, [awake.detail], awake.on ? 'Turn off →' : 'Turn on for 1 h →', () => void setKeepAwake(!awake.on));
    body.append(tiles);

    const recent = el('section', 'hm-recent');
    const head = el('div', 'hm-recent-head');
    head.append(el('small', '', 'LAST DICTATIONS'), button('View history', 'hm-btn hm-sm', () => go('history')));
    recent.append(head);
    const history = (lastView.history || []).slice(0, 3);
    for (const entry of history) {
      const line = el('button', 'hm-rrow');
      line.type = 'button';
      line.append(el('time', '', `${HomeLogic.dayWord(entry.createdAtMs, now)} ${HomeLogic.time(entry.createdAtMs)}`), el('span', '', entry.preview));
      line.addEventListener('click', () => { go('history'); if (typeof selectHistory === 'function') void selectHistory(entry.id); });
      recent.append(line);
    }
    if (!history.length) recent.append(el('p', 'hm-empty', lastView.historyEnabled ? 'No dictations yet.' : 'History is off.'));
    body.append(recent);
  }

  // ---------- B · Today timeline ----------
  function feedRow(item, now, next = false) {
    const line = el('div', `hm-item${next ? ' hm-next' : ''}`);
    line.tabIndex = 0;
    line.setAttribute('role', 'button');
    const text = el('div');
    text.append(el('b', '', item.title), el('p', '', item.detail || ''));
    line.append(el('time', '', HomeLogic.time(item.at)), icon(FEED_ICON[next ? 'next' : item.kind]), text);
    const open = () => {
      if (item.kind === 'dictation') { go('history'); if (typeof selectHistory === 'function') void selectHistory(item.id); }
      else if (item.kind === 'meeting') { go('saved'); void call('meeting_action', {kind: 'select', value: String(item.id)}); }
      else if (item.kind === 'capture') window.PhorminxInvestigations?.open(item.id);
      else if (item.kind === 'message') window.phorminxMessages?.open(item.id);
      else if (item.kind === 'next') go('upcoming');
    };
    if (next) line.append(button('Start', 'hm-btn hm-sm hm-primary', async (event) => { event.stopPropagation(); await call('meeting_plan_start', {id: item.id}); go('live'); }));
    else line.append(el('span', 'hm-chev', '›'));
    line.addEventListener('click', open);
    line.addEventListener('keydown', (event) => { if (event.key === 'Enter') open(); });
    return line;
  }
  function drawTimeline(body, readiness, now) {
    const alert = strip(readiness, true);
    if (alert) body.append(alert);
    const layout = el('div', 'hm-tl');
    const main = el('div', 'hm-feed');
    const filters = el('div', 'hm-filters');
    filters.setAttribute('role', 'group');
    filters.setAttribute('aria-label', 'Show');
    for (const [key, label] of FILTERS) {
      const chip = button(label, `hm-tag${filter === key ? ' hm-on' : ''}`, () => { filter = key; draw(); });
      chip.setAttribute('aria-pressed', String(filter === key));
      filters.append(chip);
    }
    main.append(filters);
    const next = HomeLogic.nextMeeting(data.plans, now);
    if (next && (filter === 'all' || filter === 'meeting') && next.scheduledAtMs - now < 2 * DAY) {
      main.append(el('div', 'hm-group', 'UP NEXT'));
      const soon = HomeLogic.untilLong(next.scheduledAtMs, now);
      const facts = ['Meeting plan ready'];
      const instructions = promptName(next.instructions);
      if (instructions) facts.push(`instructions “${instructions}”`);
      if (next.items?.length) facts.push(`${next.items.length} important ${next.items.length === 1 ? 'item' : 'items'}`);
      main.append(feedRow({kind: 'next', id: next.id, at: next.scheduledAtMs, title: `${next.title}${soon ? ` · ${soon}` : ` · ${HomeLogic.dayTime(next.scheduledAtMs, now)}`}`, detail: facts.join(' · ')}, now, true));
    }
    const items = HomeLogic.feed({...data, history: lastView.history}, now).filter((item) => filter === 'all' || item.kind === filter);
    for (const group of HomeLogic.grouped(items, now)) {
      main.append(el('div', 'hm-group', group.word));
      for (const item of group.items) main.append(feedRow(item, now));
    }
    if (!items.length) main.append(el('p', 'hm-empty', filter === 'all' ? 'Nothing yet today or yesterday.' : 'Nothing of this kind today or yesterday.'));
    const aside = el('aside', 'hm-aside');
    const week = el('section', 'hm-card');
    week.append(el('small', '', 'THIS WEEK'));
    const counts = data.home?.week;
    week.append(
      row('Dictations', el('b', '', counts ? String(counts.dictations) : '–')),
      row('Meetings saved', el('b', '', counts ? String(counts.meetings) : '–')),
      row('Captures', el('b', '', counts ? String(counts.captures) : '–')),
    );
    const awakeCard = el('section', 'hm-card');
    const awake = keepAwakeLine();
    awakeCard.append(el('small', '', 'KEEP AWAKE'), row(el('span', awake.on ? '' : 'hm-muted', awake.on ? `On · ${awake.detail.replace(/\.$/, '').toLowerCase()}` : 'Off'), button(awake.on ? 'Turn off' : '1 hour', 'hm-btn hm-sm', () => void setKeepAwake(!awake.on))));
    aside.append(shortcutsCard(true), week, awakeCard);
    layout.append(main, aside);
    body.append(layout);
  }

  // ---------- C · Launchpad ----------
  function startCard(options) {
    const card = el('div', `hm-start${options.hero ? ' hm-hero' : ''}`);
    card.tabIndex = 0;
    card.setAttribute('role', 'button');
    card.setAttribute('aria-label', options.title);
    const go_ = el('span', 'hm-go', '›');
    const ico = icon(options.icon, options.hero ? 24 : 18);
    ico.className = 'hm-sico';
    card.append(go_, ico, el('h3', '', options.title), el('p', '', options.text));
    if (options.extra) card.append(options.extra);
    const fact = el('div', 'hm-fact');
    if (options.fact) {
      if (options.factLabel) fact.append(el('span', '', options.factLabel));
      if (options.factBreak) fact.append(el('br'));
      fact.append(document.createTextNode(options.fact));
    } else fact.append(el('span', '', options.empty || ''));
    card.append(fact);
    card.addEventListener('click', options.onOpen);
    card.addEventListener('keydown', (event) => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); options.onOpen(); } });
    return card;
  }
  function drawLaunchpad(body, readiness, now) {
    const pad = el('div', 'hm-pad');
    const settings = lastView.settings;
    const keys = el('div', 'hm-hero-keys');
    keys.append(row(el('span', 'hm-muted', 'Open the launcher'), keycaps(settings.launcherShortcut)), row(el('span', 'hm-muted', 'Hold to dictate directly'), keycaps(settings.directShortcut)));
    const last = lastDictation();
    const app = last ? HomeLogic.appName(last.targetApp) : '';
    pad.append(startCard({
      hero: true, icon: 'mic', title: 'Dictate', text: 'Speak in any app; the text appears where your cursor is.', extra: keys,
      factLabel: last ? `Last · ${HomeLogic.dayWord(last.createdAtMs, now) === 'TODAY' ? '' : `${HomeLogic.dayTime(last.createdAtMs, now).replace(/ \d\d:\d\d$/, '')} `}${HomeLogic.time(last.createdAtMs)}${app ? ` in ${app}` : ''}` : '',
      fact: last ? last.preview : '', factBreak: true, empty: lastView.historyEnabled ? 'No dictations yet.' : 'History is off.',
      onOpen: () => node('test-dictation')?.click(),
    }));
    const next = HomeLogic.nextMeeting(data.plans, now);
    pad.append(startCard({
      icon: 'calendar', title: 'Start meeting', text: 'Live transcript, commentary and a final transcript.',
      factLabel: next ? 'Next' : '', fact: next ? ` · ${next.title} ${HomeLogic.dayWord(next.scheduledAtMs, now) === 'TODAY' ? 'at' : 'on'} ${HomeLogic.dayWord(next.scheduledAtMs, now) === 'TODAY' ? HomeLogic.time(next.scheduledAtMs) : HomeLogic.dayTime(next.scheduledAtMs, now)}` : '', empty: 'No meeting planned',
      onOpen: () => go('live'),
    }));
    const investigation = activeInvestigation();
    pad.append(startCard({
      icon: 'search', title: 'New note', text: 'Add to the investigation that is capturing.',
      factLabel: investigation ? 'Capturing' : '', fact: investigation ? ` · ${investigation.title} (${investigation.itemCount})` : '', empty: 'No investigation capturing',
      onOpen: () => (investigation ? window.PhorminxInvestigations?.open(investigation.id) : go('investigations')),
    }));
    const used = HomeLogic.mostUsedAction(data.home?.actionUse, data.actions);
    pad.append(startCard({
      icon: 'bolt', title: 'Run action', text: 'Send the selection or clipboard to one of your actions.',
      factLabel: used ? 'Most used' : '', fact: used ? ` · ${used.name}` : '', empty: (data.actions || []).length ? 'No action run this week' : 'No actions yet',
      onOpen: () => go('actions'),
    }));
    const unread = HomeLogic.unreadTotal(data.messaging);
    const incoming = latestIncoming();
    pad.append(startCard({
      icon: 'message', title: 'Message', text: 'Write to a contact, peer to peer.',
      factLabel: incoming ? (unread ? `${unread} unread` : 'Last') : '', fact: incoming ? ` · ${incoming.contactName}, ${HomeLogic.time(incoming.atMs)}` : '',
      empty: data.messaging && !data.messaging.status?.enabled ? 'Messaging is off' : unread ? `${unread} unread` : 'No new messages',
      onOpen: () => (incoming ? window.phorminxMessages?.open(incoming.contactId) : go('messages')),
    }));
    body.append(pad);

    const health = el('div', 'hm-health');
    health.append(el('small', '', 'HEALTH'));
    for (const system of HomeLogic.relevantSystems(lastView)) {
      const item = el('span');
      const bad = system.state === 'needs-attention';
      const label = system.name === 'Whisper' || system.name === 'Vosk' ? 'Speech model' : system.name;
      item.append(dot(bad ? 'warn' : system.state === 'checking' ? 'idle' : ''), document.createTextNode(bad ? `${HomeLogic.healthIssue(label, system.message)} ` : `${label} ready`));
      if (bad) { const fix = fixAction(system.name); item.append(link(HomeLogic.fixWord(fix), () => startFix(fix))); }
      health.append(item);
    }
    const update = updateFacts();
    const updateItem = el('span');
    updateItem.append(dot(update.state === 'current' ? '' : update.state === 'ready' ? 'warn' : 'idle'), document.createTextNode(`${update.title}${data.update?.installedVersion ? ` · ${data.update.installedVersion}` : ''}`));
    const awake = keepAwakeLine();
    const awakeItem = el('span');
    awakeItem.append(dot(awake.on ? '' : 'idle'), document.createTextNode(awake.on ? `Keep awake on${data.awake?.endsAtMs ? ` until ${HomeLogic.time(data.awake.endsAtMs)}` : ''}` : 'Keep awake off'));
    health.append(updateItem, awakeItem);
    body.append(health);
  }

  // ---------- render ----------
  function draw() {
    if (!lastView) return;
    const now = Date.now();
    const layout = HomeLogic.layout(lastView.settings?.homeLayout);
    const readiness = HomeLogic.readiness(lastView);
    const page = node('home');
    page.dataset.home = layout;
    if (layout === 'timeline') {
      node('home-kicker').textContent = `TODAY · ${new Date(now).toLocaleDateString('en-US', {weekday: 'long', month: 'long', day: 'numeric'}).toUpperCase()}`;
      node('home-title').textContent = 'Ready when you are.';
    } else {
      node('home-kicker').textContent = 'THE INSTRUMENT';
      node('home-title').textContent = layout === 'launchpad' ? 'What do you want to start?' : HomeLogic.headTitle(readiness);
    }
    const body = node('home-body');
    const scroll = body.scrollTop;
    body.replaceChildren();
    if (layout === 'instrument') drawInstrument(body, readiness, now);
    else if (layout === 'timeline') drawTimeline(body, readiness, now);
    else drawLaunchpad(body, readiness, now);
    body.scrollTop = scroll;
  }

  window.PhorminxHome = {
    render(view, runtimeStatus) {
      lastView = view;
      lastRuntime = runtimeStatus;
      draw();
      if (!node('home').hidden) void load();
    },
    refresh: () => load(true),
    statusWord: (runtimeStatus, view) => HomeLogic.statusWord(runtimeStatus, view || lastView),
  };
  document.addEventListener('phorminx:route', (event) => { if (event.detail === 'home') void load(true); });
  setInterval(() => { if (!node('home')?.hidden) void load(true); }, 30000);
})();
