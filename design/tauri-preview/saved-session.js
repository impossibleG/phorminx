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
    return minutes >= 60 ? `${Math.floor(minutes / 60)} h ${minutes % 60} min` : `${minutes} min`;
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
      return `Improving transcript · ${progress.percent || 0}%`;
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
  function wordChanges(before, after) {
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
    let i = 0;
    let j = 0;
    while (i < a.length || j < b.length) {
      if (i < a.length && j < b.length && norm(a[i]) === norm(b[j])) { push(b[j], false, ''); i += 1; j += 1; }
      else if (j < b.length && (i >= a.length || table[i][j + 1] >= table[i + 1][j])) { push(b[j], true, ''); j += 1; }
      else { push('', true, a[i]); i += 1; }
    }
    return runs.filter((run) => run.text || run.heard).map((run) => ({...run, text: run.text.trim(), heard: run.heard.trim()}));
  }

  function finalRow(line) {
    const row = document.createElement('div');
    row.className = 'saved-line';
    const at = document.createElement('time');
    at.textContent = clock(line.startSample);
    const who = document.createElement('span');
    who.className = `saved-who ${line.source}`;
    who.textContent = SPEAKERS[line.source] || '';
    const text = document.createElement('p');
    if (line.heard) {
      for (const run of wordChanges(line.heard, line.text)) {
        if (!run.changed) { text.append(document.createTextNode(`${run.text} `)); continue; }
        if (!run.text) continue;
        const fixed = document.createElement('span');
        fixed.className = 'fixed-word';
        fixed.textContent = run.text;
        fixed.title = run.heard ? `Heard: ${run.heard}` : 'Added after the meeting';
        text.append(fixed, document.createTextNode(' '));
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
    byId('saved-assistant').hidden = tab !== 'assistant';
    byId('saved-footnote').hidden = tab !== 'final' || !(lastMeeting?.savedFinal?.lines || []).some((line) => line.heard);
  }

  function availableTabs(meeting) {
    const tabs = [];
    if ((meeting.savedFinal?.lines || []).length) tabs.push('final');
    tabs.push('live');
    if ((meeting.messages || []).some((message) => message.text)) tabs.push('assistant');
    return tabs;
  }

  function renderNote(meeting) {
    const final = meeting.savedFinal || {};
    const progress = meeting.finalTranscript && meeting.finalTranscript.sessionId === meeting.sessionId ? meeting.finalTranscript : null;
    const note = byId('saved-final-note');
    const text = byId('saved-final-text');
    const actionButton = byId('saved-final-action');
    const bar = byId('saved-final-progress');
    let message = '';
    let action = '';
    const running = progress && progress.state === 'running';
    if (running) {
      message = `Improving the transcript · ${progress.percent || 0}%. ${progress.detail || ''}`;
    } else if (final.state === 'done') {
      message = `Final transcript. ${final.detail || ''}`;
      if (final.recordingKept) action = 'Make it again';
    } else if (final.state === 'pending' || final.state === 'running') {
      message = 'The final transcript is waiting to start.';
    } else if (final.state === 'failed') {
      message = `The final transcript could not be made. ${final.detail || ''}`;
      if (final.recordingKept) action = 'Try again';
    } else if (final.state === 'off') {
      message = final.detail || 'Live transcript only. The final transcript was off for this meeting.';
      if (final.recordingKept) action = 'Make final transcript';
    }
    let audio = '';
    if (final.recordingKept) {
      audio = final.recordingUntilMs ? `Audio kept until ${day(final.recordingUntilMs)}.` : final.state === 'done' ? 'Audio kept until you delete it.' : 'Audio kept until the final transcript is made.';
    }
    text.textContent = message;
    actionButton.hidden = !action;
    actionButton.textContent = action;
    byId('saved-audio-text').textContent = audio;
    byId('saved-audio-line').hidden = !audio;
    text.parentElement.hidden = !message;
    byId('saved-delete-audio').hidden = !final.recordingKept;
    bar.hidden = !running;
    if (running) bar.querySelector('i').style.width = `${progress.percent || 0}%`;
    note.hidden = !meeting.savedSession || (!message && !audio);
    note.classList.toggle('failed', final.state === 'failed' && !running);
  }

  function renderDownload(meeting) {
    const final = meeting.savedFinal || {};
    byId('saved-actions').hidden = !meeting.savedSession;
    const audio = byId('saved-export-audio');
    audio.disabled = !final.recordingKept;
    byId('saved-audio-note').textContent = !final.recordingKept ? 'Not kept for this meeting'
      : final.recordingUntilMs ? `Kept until ${day(final.recordingUntilMs)}, then deleted`
      : final.state === 'done' ? 'Kept until you delete it' : 'Kept until the final transcript is made';
  }

  function render(meeting) {
    lastMeeting = meeting;
    if (!byId('saved-final')) return;
    const session = (meeting.sessions || []).find((item) => item.id === meeting.sessionId);
    byId('saved-when').textContent = meeting.savedSession && session && session.createdAtMs
      ? `${day(session.createdAtMs)}, ${time(session.createdAtMs)}${session.seconds ? ` · ${duration(session.seconds)}` : ''}`
      : '';
    renderNote(meeting);
    renderDownload(meeting);
    const final = meeting.savedFinal || {};
    const nextFinalKey = JSON.stringify([meeting.sessionId, final.lines]);
    if (nextFinalKey !== finalKey) {
      finalKey = nextFinalKey;
      const rows = (final.lines || []).map(finalRow);
      byId('saved-final').replaceChildren(...(rows.length ? rows : [empty('Nothing was heard in the recording.')]));
    }
    const nextAssistantKey = JSON.stringify([meeting.sessionId, meeting.messages]);
    if (nextAssistantKey !== assistantKey) {
      assistantKey = nextAssistantKey;
      const rows = (meeting.messages || []).filter((message) => message.text).map((message) => {
        const row = document.createElement('div');
        row.className = 'line';
        const heading = document.createElement('small');
        heading.textContent = (message.role || '').toUpperCase();
        const body = document.createElement('div');
        body.className = 'markdown';
        if (typeof renderMarkdown === 'function' && message.role !== 'You') body.append(renderMarkdown(message.text));
        else body.textContent = message.text;
        row.append(heading, body);
        return row;
      });
      byId('saved-assistant').replaceChildren(...rows);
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

  function closeMenu() {
    byId('saved-download-menu').hidden = true;
    byId('saved-download').setAttribute('aria-expanded', 'false');
  }

  async function download(format) {
    closeMenu();
    const meeting = lastMeeting;
    if (!meeting || !meeting.sessionId || !window.__TAURI__) return;
    const result = byId('saved-export-result');
    byId('saved-export-text').textContent = format === 'audio' ? 'Saving the audio…' : 'Saving…';
    byId('saved-export-show').hidden = true;
    result.hidden = false;
    result.classList.remove('failed');
    try {
      exported = await window.__TAURI__.core.invoke('meeting_export', {
        sessionId: meeting.sessionId, format, offsetMinutes: -new Date().getTimezoneOffset(),
      });
      const name = String(exported).split(/[\\/]/).pop();
      byId('saved-export-text').textContent = `Saved to Downloads as ${name}`;
      byId('saved-export-show').hidden = false;
    } catch (error) {
      byId('saved-export-text').textContent = String(error);
      result.classList.add('failed');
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
      menu.hidden = !menu.hidden;
      byId('saved-download').setAttribute('aria-expanded', String(!menu.hidden));
    });
    for (const item of document.querySelectorAll('[data-export]')) {
      item.addEventListener('click', () => { void download(item.dataset.export); });
    }
    document.addEventListener('pointerdown', (event) => {
      if (!event.target.closest('#saved-actions')) closeMenu();
    });
    document.addEventListener('keydown', (event) => { if (event.key === 'Escape') closeMenu(); });
    byId('saved-export-show').addEventListener('click', () => {
      if (exported) window.__TAURI__?.core.invoke('meeting_show_file', {path: exported}).catch((error) => {
        byId('saved-export-text').textContent = String(error);
      });
    });
    byId('saved-export-close').addEventListener('click', () => { byId('saved-export-result').hidden = true; });
    byId('saved-final-action').addEventListener('click', () => {
      if (lastMeeting?.sessionId) meetingAction('make-final', lastMeeting.sessionId);
    });
    byId('saved-delete-audio').addEventListener('click', () => {
      if (!lastMeeting?.sessionId) return;
      if (!window.confirm('Delete this meeting\'s audio? Its transcripts stay. The final transcript cannot be made again after this.')) return;
      meetingAction('delete-recording', lastMeeting.sessionId);
    });
  }

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', wire);
    else wire();
    window.PhorminxSaved = {render, sessionStatus, sessionLine};
  }
  if (typeof module !== 'undefined') module.exports = {wordChanges, sessionStatus, day, duration};
})();
