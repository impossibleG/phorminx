// Meetings › Saved sessions: the final transcript made after the meeting,
// the live one, the assistant conversation, and Download.
(function () {
  const RATE = 16000;
  const SPEAKERS = {microphone: 'You', computer: 'Others'};
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

  function clock(samples) {
    const seconds = Math.floor(samples / RATE);
    const pad = (value) => String(value).padStart(2, '0');
    return `${pad(Math.floor(seconds / 3600))}:${pad(Math.floor((seconds % 3600) / 60))}:${pad(seconds % 60)}`;
  }

  function duration(seconds) {
    const minutes = Math.max(1, Math.round(seconds / 60));
    return minutes >= 60 ? `${Math.floor(minutes / 60)} h ${String(minutes % 60).padStart(2, '0')} min` : `${minutes} min`;
  }

  function sameDay(a, b) {
    return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
  }

  // "Today", "Yesterday", "Dec 5" or "Dec 5, 2025".
  function day(ms, now = new Date()) {
    const date = new Date(ms);
    if (sameDay(date, now)) return 'Today';
    const yesterday = new Date(now);
    yesterday.setDate(now.getDate() - 1);
    if (sameDay(date, yesterday)) return 'Yesterday';
    const text = `${MONTHS[date.getMonth()]} ${date.getDate()}`;
    return date.getFullYear() === now.getFullYear() ? text : `${text}, ${date.getFullYear()}`;
  }

  function time(ms) {
    const date = new Date(ms);
    return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
  }

  // What the saved list says under a session's title.
  function sessionStatus(session, progress) {
    if (progress && progress.sessionId === session.id && progress.state === 'running') {
      return `Making the final transcript · ${progress.percent || 0}%`;
    }
    switch (session.finalState) {
      case 'done': return 'Final transcript ready';
      case 'pending': case 'running': return 'Final transcript waiting';
      case 'failed': return 'Final transcript not made';
      default: return 'Live transcript only';
    }
  }

  function sessionLine(session) {
    const parts = [];
    if (session.createdAtMs) parts.push(day(session.createdAtMs));
    if (session.seconds) parts.push(duration(session.seconds));
    return parts.join(' · ');
  }

  // Words of `after` that differ from `before`, as runs: [{text, changed, heard}].
  function wordChanges(before, after, trimEdges = false) {
    const a = before.split(/\s+/).filter(Boolean);
    const b = after.split(/\s+/).filter(Boolean);
    const norm = (word) => word.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '');
    const table = Array.from({length: a.length + 1}, () => new Array(b.length + 1).fill(0));
    for (let i = a.length - 1; i >= 0; i -= 1) {
      for (let j = b.length - 1; j >= 0; j -= 1) {
        table[i][j] = norm(a[i]) === norm(b[j]) ? table[i + 1][j + 1] + 1 : Math.max(table[i + 1][j], table[i][j + 1]);
      }
    }
    const runs = [];
    const push = (text, changed, heard) => {
      const last = runs[runs.length - 1];
      if (last && last.changed === changed && changed === false) last.text += ` ${text}`;
      else if (last && changed && last.changed) { last.text += text ? ` ${text}` : ''; last.heard += heard ? ` ${heard}` : ''; }
      else runs.push({text, changed, heard});
    };
    // `before` may hold a little more than this line (live text is matched by
    // time), so live words before the first match and after the last match
    // count only where they sit next to a changed word at the line's edge.
    let i = 0;
    let j = 0;
    const steps = [];
    while (i < a.length || j < b.length) {
      if (i < a.length && j < b.length && norm(a[i]) === norm(b[j])) { steps.push(['same', a[i], b[j]]); i += 1; j += 1; }
      else if (j < b.length && (i >= a.length || table[i][j + 1] >= table[i + 1][j])) { steps.push(['add', '', b[j]]); j += 1; }
      else { steps.push(['drop', a[i], '']); i += 1; }
    }
    const firstSame = steps.findIndex((step) => step[0] === 'same');
    let lastSame = -1;
    steps.forEach((step, index) => { if (step[0] === 'same') lastSame = index; });
    // In an edge block, keep only as many live words as the block has new
    // words, nearest the matched part: the rest belong to neighbouring lines.
    const keep = new Set(steps.keys());
    if (trimEdges && firstSame >= 0) {
      const trim = (from, to, nearestLast) => {
        const block = steps.slice(from, to).map((step, k) => [step, from + k]);
        const adds = block.filter(([step]) => step[0] === 'add').length;
        const drops = block.filter(([step]) => step[0] === 'drop').map(([, index]) => index);
        const kept = nearestLast ? drops.slice(Math.max(0, drops.length - adds)) : drops.slice(0, adds);
        for (const index of drops) if (!kept.includes(index)) keep.delete(index);
      };
      trim(0, firstSame, true);
      trim(lastSame + 1, steps.length, false);
    }
    steps.forEach((step, index) => {
      if (!keep.has(index)) return;
      if (step[0] === 'same') { push(step[2], false, ''); return; }
      if (step[0] === 'add') { push(step[2], true, ''); return; }
      push('', true, step[1]);
    });
    return runs.filter((run) => run.text || run.heard).map((run) => ({...run, text: run.text.trim(), heard: run.heard.trim()}));
  }

  // The live words of one speaker around a final line, by time.
  function liveAround(line, live) {
    const slack = RATE * 2;
    return (live || [])
      .filter((segment) => segment.endSample + slack >= line.startSample && segment.startSample <= line.endSample + slack)
      .flatMap((segment) => (typeof transcriptParts === 'function' ? transcriptParts(segment.text, segment.source) : [{source: segment.source, text: segment.text}]))
      .filter((part) => !part.source || part.source === line.source)
      .map((part) => part.text)
      .join(' ');
  }

  // The dashes sit under the changed words, not the punctuation around them:
  // [before, words, after].
  function edges(text) {
    const [, lead, core, trail] = text.match(/^([^\p{L}\p{N}]*)(.*?)([^\p{L}\p{N}]*)$/su);
    return core ? [lead, core, trail] : ['', text, ''];
  }

  // Dashed words changed from the live text; hover shows what was heard live.
  function finalRow(line, live) {
    const row = document.createElement('div');
    row.className = 'saved-line';
    const at = document.createElement('time');
    at.textContent = clock(line.startSample);
    const who = document.createElement('span');
    who.className = `saved-who ${line.source}`;
    who.textContent = SPEAKERS[line.source] || '';
    const text = document.createElement('p');
    const heardLive = liveAround(line, live);
    if (heardLive) {
      for (const run of wordChanges(heardLive, line.text, true)) {
        if (!run.changed) { text.append(document.createTextNode(`${run.text} `)); continue; }
        if (!run.text) continue;
        const [lead, core, trail] = edges(run.text);
        const fixed = document.createElement('span');
        fixed.className = 'fixed-word';
        fixed.textContent = core;
        fixed.title = run.heard ? `Heard live as: ${run.heard}` : 'Live text had nothing here';
        if (lead) text.append(lead);
        text.append(fixed, `${trail} `);
      }
    } else {
      text.textContent = line.text;
    }
    row.append(at, who, text);
    return row;
  }

  function empty(text) {
    const row = document.createElement('p');
    row.className = 'saved-empty';
    row.textContent = text;
    return row;
  }

  let tab = '';
  let tabFor = '';
  let finalKey = '';
  let assistantKey = '';
  let summaryKey = '';
  // Moved into the final transcript, so it is kept here while rows are replaced.
  let footnoteNode = null;
  let lastMeeting = null;
  let exported = '';

  function byId(id) { return document.getElementById(id); }

  function showTab(next, available) {
    tab = available.includes(next) ? next : available[0] || 'live';
    for (const button of document.querySelectorAll('[data-saved-tab]')) {
      const on = button.dataset.savedTab === tab;
      button.classList.toggle('active', on);
      button.setAttribute('aria-selected', String(on));
      button.hidden = !available.includes(button.dataset.savedTab);
    }
    byId('saved-final').hidden = tab !== 'final';
    byId('saved-transcript').hidden = tab !== 'live';
    byId('saved-summary').hidden = tab !== 'summary';
    // The footnote sits right under the final transcript's last line.
    footnoteNode = footnoteNode || byId('saved-footnote');
    const footnote = footnoteNode;
    if (footnote.parentElement !== byId('saved-final')) byId('saved-final').append(footnote);
    footnote.hidden = tab !== 'final' || !byId('saved-final').querySelector('.fixed-word');
  }

  function availableTabs(meeting) {
    const tabs = [];
    if ((meeting.savedFinal?.lines || []).length) tabs.push('final');
    tabs.push('live');
    if (meeting.savedFinal?.summary) tabs.push('summary');
    return tabs;
  }

  function renderNote(meeting) {
    const final = meeting.savedFinal || {};
    const progress = meeting.finalTranscript && meeting.finalTranscript.sessionId === meeting.sessionId ? meeting.finalTranscript : null;
    const note = byId('saved-final-note');
    const text = byId('saved-final-text');
    const bar = byId('saved-final-progress');
    let message = '';
    const running = progress && progress.state === 'running';
    if (running) {
      message = `Making the final transcript · ${progress.percent || 0}%. ${progress.detail || ''}`;
    } else if (final.state === 'done') {
      message = `Final transcript. ${final.detail || ''}`;
    } else if (final.state === 'pending' || final.state === 'running') {
      message = 'The final transcript is waiting to start.';
    } else if (final.state === 'failed') {
      message = `The final transcript could not be made. ${final.detail || ''}`;
    } else if (final.state === 'off') {
      message = final.detail || 'Live transcript only. The final transcript was off for this meeting.';
    }
    text.textContent = message;
    bar.hidden = !running;
    if (running) bar.querySelector('i').style.width = `${progress.percent || 0}%`;
    note.hidden = !meeting.savedSession || !message;
    note.classList.toggle('failed', final.state === 'failed' && !running);
  }

  function renderDownload(meeting) {
    const final = meeting.savedFinal || {};
    byId('saved-actions').hidden = !meeting.savedSession;
    orderMenu();
    const audio = byId('saved-export-audio');
    audio.disabled = !final.recordingKept;
    byId('saved-audio-note').textContent = !final.recordingKept ? 'Not kept for this meeting'
      : final.recordingUntilMs ? `Kept until ${day(final.recordingUntilMs)}, then deleted`
      : final.state === 'done' ? 'Kept until you delete it' : 'Kept until the final transcript is made';
  }

  /** Who spoke, from the transcript's sources: Phorminx hears "You" and "Others", not names. */
  function people(meeting) {
    const sources = new Set();
    for (const segment of meeting.transcript || []) {
      const parts = typeof transcriptParts === 'function' ? transcriptParts(segment.text, segment.source) : [{source: segment.source}];
      for (const part of parts) sources.add(part.source);
    }
    const you = sources.has('microphone');
    const others = sources.has('computer');
    return you && others ? 'You and others' : you ? 'You' : others ? 'Others' : '';
  }

  function render(meeting) {
    lastMeeting = meeting;
    if (!byId('saved-final')) return;
    const session = (meeting.sessions || []).find((item) => item.id === meeting.sessionId);
    byId('saved-when').textContent = meeting.savedSession && session && session.createdAtMs
      ? [`${day(session.createdAtMs)}, ${time(session.createdAtMs)}${session.seconds ? ` to ${time(session.createdAtMs + session.seconds * 1000)}` : ''}`, people(meeting)].filter(Boolean).join(' · ')
      : '';
    renderNote(meeting);
    renderDownload(meeting);
    const final = meeting.savedFinal || {};
    const nextFinalKey = JSON.stringify([meeting.sessionId, final.lines, (meeting.transcript || []).length]);
    if (nextFinalKey !== finalKey) {
      finalKey = nextFinalKey;
      const rows = (final.lines || []).map((line) => finalRow(line, meeting.transcript));
      byId('saved-final').replaceChildren(...(rows.length ? rows : [empty('Nothing was heard in the recording.')]));
    }
    const summary = final.summary || '';
    const nextSummaryKey = JSON.stringify([meeting.sessionId, summary]);
    if (nextSummaryKey !== summaryKey) {
      summaryKey = nextSummaryKey;
      const box = byId('saved-summary');
      if (typeof renderMarkdown === 'function') box.replaceChildren(renderMarkdown(summary));
      else box.textContent = summary;
    }
    // Ask about it: the questions asked about this meeting and their answers.
    const nextAssistantKey = JSON.stringify([meeting.sessionId, meeting.messages]);
    if (nextAssistantKey !== assistantKey) {
      assistantKey = nextAssistantKey;
      const list = byId('saved-ask-list');
      const rows = (meeting.messages || []).filter((message) => message.text || message.status === 'waiting').map((message) => {
        const asked = message.role === 'You';
        const row = document.createElement('div');
        row.className = `saved-ask-entry ${asked ? 'question' : 'answer'}`;
        const heading = document.createElement('small');
        heading.textContent = asked ? 'YOU ASKED' : (message.role || '').toUpperCase();
        const body = document.createElement('div');
        body.className = 'markdown';
        if (!message.text) body.textContent = 'Thinking…';
        else if (typeof renderMarkdown === 'function' && !asked) body.append(renderMarkdown(message.text));
        else body.textContent = message.text;
        row.append(heading, body);
        return row;
      });
      list.replaceChildren(...rows);
      list.hidden = !rows.length;
      list.scrollTop = list.scrollHeight;
    }
    const tabs = availableTabs(meeting);
    byId('saved-tabs').hidden = !meeting.savedSession || tabs.length < 2;
    // Another session, or a final transcript that just arrived, opens on its first tab.
    const nextTabFor = JSON.stringify([meeting.sessionId, tabs[0]]);
    if (nextTabFor !== tabFor) {
      tabFor = nextTabFor;
      tab = '';
    }
    showTab(meeting.savedSession ? tab || tabs[0] : 'live', meeting.savedSession ? tabs : ['live']);
  }

  // preview.js's action() refreshes the page and shows any error.
  function meetingAction(kind, id) {
    if (typeof action === 'function') void action(kind, String(id));
    else window.__TAURI__?.core.invoke('meeting_action', {kind, value: String(id)}).catch(() => {});
  }

  // Settings › Meetings › Download format is listed first.
  function orderMenu() {
    const menu = byId('saved-download-menu');
    const format = (typeof appView !== 'undefined' && appView?.settings?.meetings?.downloadFormat) === 'text' ? 'text' : 'markdown';
    const first = menu.querySelector(`[data-export="${format}"]`);
    if (first && menu.firstElementChild !== first) menu.prepend(first);
  }

  function closeMenu() {
    byId('saved-download-menu').hidden = true;
    byId('saved-download').setAttribute('aria-expanded', 'false');
  }

  function closeAsk() {
    byId('saved-ask-panel').hidden = true;
    byId('saved-ask').setAttribute('aria-expanded', 'false');
  }

  async function download(format) {
    closeMenu();
    const meeting = lastMeeting;
    if (!meeting || !meeting.sessionId || !window.__TAURI__) return;
    const result = byId('saved-export-result');
    result.hidden = true;
    try {
      exported = await window.__TAURI__.core.invoke('meeting_export', {
        sessionId: meeting.sessionId, format, offsetMinutes: -new Date().getTimezoneOffset(),
      });
    } catch (error) {
      byId('saved-export-text').textContent = String(error);
      result.hidden = false;
    }
  }

  function wire() {
    if (!byId('saved-final')) return;
    for (const button of document.querySelectorAll('[data-saved-tab]')) {
      button.addEventListener('click', () => showTab(button.dataset.savedTab, availableTabs(lastMeeting || {})));
    }
    byId('saved-download').addEventListener('click', (event) => {
      event.stopPropagation();
      const menu = byId('saved-download-menu');
      closeAsk();
      orderMenu();
      menu.hidden = !menu.hidden;
      byId('saved-download').setAttribute('aria-expanded', String(!menu.hidden));
    });
    for (const item of document.querySelectorAll('[data-export]')) {
      item.addEventListener('click', () => { void download(item.dataset.export); });
    }
    document.addEventListener('pointerdown', (event) => {
      if (!event.target.closest('#saved-actions')) { closeMenu(); closeAsk(); }
    });
    document.addEventListener('keydown', (event) => { if (event.key === 'Escape') { closeMenu(); closeAsk(); } });
    byId('saved-export-close').addEventListener('click', () => { byId('saved-export-result').hidden = true; });
    byId('saved-ask').addEventListener('click', (event) => {
      event.stopPropagation();
      const panel = byId('saved-ask-panel');
      closeMenu();
      panel.hidden = !panel.hidden;
      byId('saved-ask').setAttribute('aria-expanded', String(!panel.hidden));
      if (!panel.hidden) byId('saved-ask-text').focus();
    });
    byId('saved-ask-form').addEventListener('submit', (event) => {
      event.preventDefault();
      const input = byId('saved-ask-text');
      const text = input.value.trim();
      if (!text || !lastMeeting?.sessionId) return;
      input.value = '';
      meetingAction('ask', text);
    });
  }

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', wire);
    else wire();
    window.PhorminxSaved = {render, sessionStatus, sessionLine, day, time};
  }
  if (typeof module !== 'undefined') module.exports = {wordChanges, sessionStatus, day, duration, edges};
})();
