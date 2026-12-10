// Settings layout: the save bar under each tab's cards, the short message
// that Models still has unsaved changes, and the Updates status panel.
//
// The logic at the top is pure and shared with settings-layout.test.js.
// product.js owns the forms and calls window.SettingsSaveBars and
// window.SettingsToast; it also draws Updates with SettingsLayoutLogic.
(function () {
  'use strict';

  const SAVED = 'All changes saved.';
  const MAX_NAMED = 3;

  function two(value) { return String(value).padStart(2, '0'); }

  function sameDay(a, b) {
    return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
  }

  const SettingsLayoutLogic = {
    SAVED,

    /** The save bar's text while fields are unsaved: up to three names,
     *  then a count, e.g. "Unsaved changes: Strength, Microphone." */
    unsavedText(labels) {
      const names = [...new Set((labels || []).map((label) => String(label || '').trim()).filter(Boolean))];
      if (!names.length) return 'Unsaved changes.';
      const shown = names.slice(0, MAX_NAMED).join(', ');
      const more = names.length - MAX_NAMED;
      return more > 0 ? `Unsaved changes: ${shown} and ${more} more.` : `Unsaved changes: ${shown}.`;
    },

    /** "today at 17:42", "yesterday at 09:05" or "Dec 4 at 11:20". */
    whenText(seconds, now = Date.now()) {
      const date = new Date(seconds * 1000);
      const today = new Date(now);
      const yesterday = new Date(now - 24 * 60 * 60 * 1000);
      const time = `${two(date.getHours())}:${two(date.getMinutes())}`;
      if (sameDay(date, today)) return `today at ${time}`;
      if (sameDay(date, yesterday)) return `yesterday at ${time}`;
      const month = date.toLocaleString('en-US', {month: 'short'});
      return `${month} ${date.getDate()} at ${time}`;
    },

    /** What the Updates panel says for an UpdateView:
     *  {state: 'current'|'ready'|'checking'|'idle', title, detail}.
     *  Green is current, amber is an update waiting for you, grey is
     *  checking or nothing known yet. */
    updateStatus(view, now = Date.now()) {
      const checked = view.lastSuccessfulCheck
        ? `Last checked ${this.whenText(view.lastSuccessfulCheck, now)} · GitHub Releases, signature verified`
        : '';
      if (!view.configured) {
        return {state: 'idle', title: 'Updates are off in this build', detail: 'This development build has no release-signing key, so it cannot check for signed releases.'};
      }
      if (view.scheduled) {
        return {state: 'ready', title: `${view.availableVersion || 'The update'} installs when Phorminx closes`, detail: 'It never interrupts an active dictation or meeting.'};
      }
      if (view.downloaded) {
        return {state: 'ready', title: `${view.availableVersion} is downloaded`, detail: view.automaticInstall ? 'Installs on restart, or after 30 idle minutes.' : 'Installs when you restart Phorminx.'};
      }
      if (view.availableVersion) {
        return view.busy
          ? {state: 'ready', title: `Downloading ${view.availableVersion}…`, detail: 'The download is checked against its signature before it can install.'}
          : {state: 'ready', title: `${view.availableVersion} is available`, detail: checked || 'Download it to install.'};
      }
      if (view.busy) return {state: 'checking', title: 'Checking for updates…', detail: 'Looking at GitHub Releases.'};
      if (view.checkError) return {state: 'idle', title: 'Could not check for updates', detail: checked ? `${view.checkError} ${checked}.` : view.checkError};
      if (view.lastSuccessfulCheck) return {state: 'current', title: 'Up to date', detail: checked};
      return {state: 'idle', title: 'Not checked yet', detail: view.dailyChecks ? 'Phorminx checks GitHub Releases once a day.' : 'Press Check now to look for a new release.'};
    },

    /** The meeting assistant is saved in one call, but its parts belong to two
     *  tabs: the provider (kind, model, fallback, endpoint, key) to Models and
     *  the default instructions to Meetings. Each tab sends only its own part;
     *  the other part is sent as last saved, so one tab's save never saves the
     *  other's unsaved edits. A blank key keeps the saved key. */
    providerPayload(saved, form, {provider = false, preset = false} = {}) {
      const keep = saved || {};
      return {
        kind: provider ? form.kind : keep.kind,
        model: provider ? form.model : keep.model,
        fallbackModel: provider ? form.fallbackModel : keep.fallbackModel,
        endpoint: provider ? form.endpoint : keep.endpoint,
        apiKey: provider ? form.apiKey : '',
        clearCredential: provider ? Boolean(form.clearCredential) : false,
        preset: preset ? form.preset : keep.preset,
      };
    },
  };

  window.SettingsLayoutLogic = SettingsLayoutLogic;
  if (typeof document === 'undefined') return;

  // A field's name as the person sees it: its <label>, else aria-label,
  // else the card's heading.
  function fieldLabel(field) {
    if (!field || !field.closest) return '';
    if (field.id) {
      const outside = document.querySelector(`label[for="${CSS.escape(field.id)}"]`);
      if (outside) return outside.textContent.trim();
    }
    const label = field.closest('label');
    if (label) {
      const text = [...label.childNodes].filter((child) => child.nodeType === 3).map((child) => child.textContent).join(' ').trim();
      if (text) return text;
    }
    if (field.getAttribute('aria-label')) return field.getAttribute('aria-label');
    const heading = field.closest('.setting-card')?.querySelector('h2');
    return heading ? heading.textContent.trim() : '';
  }

  const bars = new Map();
  function bar(key) {
    if (!bars.has(key)) {
      const element = document.querySelector(`[data-save-bar="${key}"]`);
      bars.set(key, {element, text: element?.querySelector('[role="status"]'), labels: new Set()});
    }
    return bars.get(key);
  }
  function show(key, text, state) {
    const entry = bar(key);
    if (!entry.element) return;
    entry.element.dataset.state = state;
    entry.text.textContent = text;
  }

  window.SettingsSaveBars = {
    fieldLabel,
    /** A field in this tab changed; `field` is the element or a name. */
    changed(key, field) {
      const entry = bar(key);
      const label = typeof field === 'string' ? field : fieldLabel(field);
      if (label) entry.labels.add(label);
      show(key, SettingsLayoutLogic.unsavedText([...entry.labels]), 'dirty');
    },
    note(key, text) { show(key, text, bar(key).labels.size ? 'dirty' : 'clean'); },
    saving(key) { show(key, 'Saving…', 'saving'); },
    saved(key) { bar(key).labels.clear(); show(key, 'Saved just now.', 'clean'); },
    failed(key, error) { show(key, String(error?.message || error), 'error'); },
    /** Fresh values were loaded; nothing is unsaved any more. */
    reset(key) { const entry = bar(key); if (entry.labels.size || entry.element?.dataset.state === 'error') { entry.labels.clear(); show(key, SAVED, 'clean'); } },
  };

  // One small message at the bottom of the window that fades on its own.
  let toast = null;
  let toastTimer = 0;
  window.SettingsToast = {
    show(text, action) {
      if (!toast) {
        toast = document.createElement('div');
        toast.className = 'settings-toast';
        toast.setAttribute('role', 'status');
        document.body.append(toast);
      }
      const dot = document.createElement('i');
      dot.setAttribute('aria-hidden', 'true');
      const words = document.createElement('span');
      words.textContent = text;
      toast.replaceChildren(dot, words);
      if (action) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'link-button';
        button.textContent = action.label;
        button.addEventListener('click', () => { action.run(); window.SettingsToast.hide(); });
        toast.append(button);
      }
      toast.classList.remove('fading');
      toast.classList.add('shown');
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {
        toast.classList.add('fading');
        toastTimer = setTimeout(() => window.SettingsToast.hide(), 900);
      }, 5000);
    },
    hide() { clearTimeout(toastTimer); toast?.classList.remove('shown', 'fading'); },
  };
})();
