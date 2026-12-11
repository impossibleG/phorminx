// Prompts page (layout round 3): the list fills the page and filters behind
// one button (tags that must all match, and Built-in only / Mine only); a
// click opens the editor page, which has tags as pills and a Back button.
(function () {
  'use strict';

  const SOURCES = ['all', 'builtin', 'mine'];
  // Every built-in carries this tag. The list shows a Built-in badge and the
  // filter has its own Built-in switch, so the tag is left out of both; the
  // editor still shows it as a pill.
  const BUILTIN_TAG = 'built-in';

  function fold(text) { return String(text ?? '').toLocaleLowerCase(); }

  const PromptsLogic = {
    /** Every word of the query appears in the name, the text or the tags. */
    matches(prompt, query) {
      const words = fold(query).split(/\s+/).filter(Boolean);
      if (!words.length) return true;
      const haystack = [prompt.name, prompt.body, ...(prompt.tags || []).map((tag) => `#${tag}`)].map(fold).join('\n');
      return words.every((word) => haystack.includes(word));
    },

    /** The prompts the search and the filter panel let through. Tags: a
     *  prompt shows only when it has all of the chosen tags. */
    filtered(library, {query = '', tags = [], source = 'all'} = {}) {
      return (library || []).filter((prompt) => {
        if (source === 'builtin' && !prompt.builtinKey) return false;
        if (source === 'mine' && prompt.builtinKey) return false;
        const own = (prompt.tags || []).map(fold);
        if (!tags.every((tag) => own.includes(fold(tag)))) return false;
        return PromptsLogic.matches(prompt, query);
      });
    },

    /** Each tag with how many prompts have it, most used first. */
    tagCounts(library) {
      const counts = new Map();
      for (const prompt of library || []) {
        for (const tag of new Set(prompt.tags || [])) {
        if (fold(tag) !== BUILTIN_TAG) counts.set(tag, (counts.get(tag) || 0) + 1);
      }
      }
      return [...counts].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
    },

    /** The number on the filter button: chosen tags, plus one for a source. */
    filterCount({tags = [], source = 'all'} = {}) {
      return tags.length + (source === 'all' ? 0 : 1);
    },

    source(value) { return SOURCES.includes(value) ? value : 'all'; },

    date(ms) {
      return new Date(ms).toLocaleDateString('en-GB', {day: 'numeric', month: 'short', year: 'numeric'});
    },

    /** "Dec 9, 18:12" for the editor and its versions. */
    stamp(ms) {
      const date = new Date(ms);
      const day = date.toLocaleDateString('en-US', {month: 'short', day: 'numeric'});
      return `${day}, ${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
    },

    /** The row's small line: "v3 · 9 Dec 2026 · #meetings #email". */
    meta(prompt) {
      const tags = (prompt.tags || []).filter((tag) => fold(tag) !== BUILTIN_TAG).map((tag) => `#${tag}`).join(' ');
      return [`v${prompt.version}`, PromptsLogic.date(prompt.updatedAtMs), tags].filter(Boolean).join(' · ');
    },

    /** The row's status line. */
    status(prompt) {
      const places = prompt.usedBy || [];
      return places.length ? `Used by: ${places.join(', ')}` : 'Not used yet';
    },

    /** Tags typed into the pill box: comma separated, without "#", each once. */
    addTags(existing, text) {
      const out = [...(existing || [])];
      for (const part of String(text || '').split(',')) {
        const tag = part.trim().replace(/^#+/, '').replace(/\s+/g, ' ');
        if (tag && !out.some((have) => fold(have) === fold(tag))) out.push(tag);
      }
      return out;
    },

    /** The label after a version's number: current, original or none. */
    versionKind(version, index, prompt) {
      if (index === 0) return 'current';
      if (prompt?.builtinKey && version.version === 1) return 'original';
      return '';
    },

    /** True when the form differs from the saved prompt (or, for a new
     *  prompt, when anything has been typed). */
    dirty(prompt, form) {
      const tags = (list) => (list || []).map(fold).join(',');
      if (!prompt) return Boolean(form.name.trim() || form.body.trim() || form.tags.length);
      return form.body !== prompt.body || tags(form.tags) !== tags(prompt.tags)
        || (!prompt.builtinKey && form.name.trim() !== prompt.name);
    },
  };

  if (typeof window !== 'undefined') window.PromptsLogic = PromptsLogic;
  if (typeof module !== 'undefined') module.exports = PromptsLogic;
  if (typeof document === 'undefined') return;

  const invoke = (command, args) => window.__TAURI__?.core?.invoke(command, args);
  const byId = (id) => document.getElementById(id);
  let library = [];
  let selectedId = null;
  let editing = false;
  let chosenTags = [];
  let source = 'all';
  let formTags = [];
  let pendingDelete = false;
  let pendingRename = null;

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }
  const notice = (text) => { byId('prompt-result').textContent = text; };
  const current = () => library.find((prompt) => prompt.id === selectedId) || null;

  async function load() {
    try { library = (await invoke('prompts_list')) || []; } catch (error) { notice(String(error)); return; }
    const names = new Set(library.flatMap((prompt) => prompt.tags.map(fold)));
    chosenTags = chosenTags.filter((tag) => names.has(fold(tag)));
    renderList();
    if (editing && selectedId !== null && !current()) showList();
  }

  // ---------- list ----------
  function renderList() {
    const filter = {query: byId('prompt-query').value, tags: chosenTags, source};
    const shown = PromptsLogic.filtered(library, filter);
    const rows = shown.map((prompt) => window.PhorminxList.row({
      key: prompt.id,
      meta: PromptsLogic.meta(prompt),
      title: prompt.name,
      badge: prompt.builtinKey ? {text: 'Built-in'} : null,
      status: PromptsLogic.status(prompt),
      chevron: true,
      label: `${prompt.name}${prompt.builtinKey ? ', built-in' : ''}`,
      onOpen: () => void open(prompt.id),
    }));
    const empty = library.length
      ? (PromptsLogic.filterCount(filter) ? 'No prompts match these filters.' : window.PhorminxList.emptyText(filter.query, 'No prompts match.'))
      : 'No prompts yet. Create one to use it in any instruction field.';
    window.PhorminxList.render(byId('prompt-list'), rows, filter.query.trim() && library.length ? window.PhorminxList.emptyText(filter.query, empty) : empty);
    window.PhorminxList.setFilterCount(byId('prompt-filter'), PromptsLogic.filterCount(filter));
    renderPanel(shown.length);
  }

  function renderPanel(shownCount) {
    byId('prompt-tags').replaceChildren(...PromptsLogic.tagCounts(library).map(([tag, count]) => {
      const on = chosenTags.some((chosen) => fold(chosen) === fold(tag));
      const button = el('button', `pf-tag${on ? ' pf-on' : ''}`, `#${tag} `);
      button.type = 'button';
      button.setAttribute('aria-pressed', String(on));
      button.dataset.tag = tag;
      button.append(el('i', '', String(count)));
      button.addEventListener('click', () => {
        chosenTags = on ? chosenTags.filter((chosen) => fold(chosen) !== fold(tag)) : [...chosenTags, tag];
        renderList();
        // The panel was redrawn: keep the keyboard on the same tag.
        [...byId('prompt-tags').children].find((other) => other.dataset.tag === tag)?.focus();
      });
      return button;
    }));
    if (!PromptsLogic.tagCounts(library).length) byId('prompt-tags').append(el('span', 'pf-none', 'No prompt has tags yet.'));
    for (const button of document.querySelectorAll('[data-prompt-source]')) {
      button.setAttribute('aria-pressed', String(button.dataset.promptSource === source));
    }
    byId('prompt-filter-count').textContent = `${shownCount} of ${library.length} ${library.length === 1 ? 'prompt' : 'prompts'}`;
  }

  function showList() {
    editing = false;
    byId('prompts-editor-view').hidden = true;
    byId('prompts-list-view').hidden = false;
    renderList();
  }

  // ---------- editor ----------
  async function open(id) {
    selectedId = id;
    editing = true;
    pendingDelete = false;
    pendingRename = null;
    window.PhorminxList.closePanels();
    byId('prompts-list-view').hidden = true;
    byId('prompts-editor-view').hidden = false;
    const prompt = current();
    byId('prompt-id').value = prompt ? String(prompt.id) : '';
    byId('prompt-name').value = prompt?.name || '';
    byId('prompt-body').value = prompt?.body || '';
    formTags = [...(prompt?.tags || [])];
    byId('prompt-tags-input').value = '';
    // Built-ins keep their name and cannot be deleted; they can be reset.
    const builtin = Boolean(prompt?.builtinKey);
    byId('prompt-name').hidden = builtin;
    byId('prompt-name').disabled = builtin;
    byId('prompt-name-locked').hidden = !builtin;
    byId('prompt-name-locked').firstElementChild.textContent = prompt?.name || '';
    byId('prompt-editor-title').textContent = prompt ? prompt.name : 'New prompt';
    byId('prompt-editor-badge').hidden = !builtin;
    byId('delete-prompt').hidden = !prompt || builtin;
    byId('delete-prompt').textContent = 'Delete prompt';
    byId('reset-prompt').hidden = !builtin || !prompt.builtinEdited;
    renderMeta(prompt);
    renderPills();
    markDirty();
    notice('');
    await renderVersions();
  }

  function renderMeta(prompt) {
    const meta = byId('prompt-meta');
    meta.replaceChildren();
    if (!prompt) {
      meta.append(el('span', '', 'Saving keeps version 1; every later save keeps another.'));
      return;
    }
    const version = el('span', '', 'Version ');
    version.append(el('b', '', String(prompt.version)), ` (${prompt.version === 1 && prompt.builtinKey ? 'as shipped' : `edited ${PromptsLogic.stamp(prompt.updatedAtMs)}`})`);
    const used = el('span');
    const places = prompt.usedBy || [];
    if (!places.length) used.textContent = 'Not used yet';
    else {
      used.append('Used by ');
      places.forEach((place, index) => {
        if (index) used.append(index === places.length - 1 ? ' and ' : ', ');
        used.append(el('b', '', place));
      });
    }
    meta.append(version, used);
  }

  function renderPills() {
    const box = byId('prompt-pills');
    const input = byId('prompt-tags-input');
    box.replaceChildren(...formTags.map((tag) => {
      const pill = el('span', 'pe-pill', tag);
      const remove = el('button', '', '×');
      remove.type = 'button';
      remove.setAttribute('aria-label', `Remove tag ${tag}`);
      remove.addEventListener('click', () => {
        formTags = formTags.filter((have) => have !== tag);
        renderPills();
        markDirty();
        input.focus();
      });
      pill.append(remove);
      return pill;
    }), input);
  }

  function takeTypedTags() {
    const input = byId('prompt-tags-input');
    if (!input.value.trim()) return false;
    formTags = PromptsLogic.addTags(formTags, input.value);
    input.value = '';
    renderPills();
    markDirty();
    input.focus();
    return true;
  }

  function formState() {
    return {name: byId('prompt-name').value, body: byId('prompt-body').value, tags: PromptsLogic.addTags(formTags, byId('prompt-tags-input').value)};
  }

  function markDirty() {
    byId('prompt-dirty').hidden = !PromptsLogic.dirty(current(), formState());
  }

  async function renderVersions() {
    const container = byId('prompt-versions');
    const prompt = current();
    if (!prompt) { container.replaceChildren(el('p', 'pe-empty', 'Each save keeps a version you can restore.')); return; }
    let versions = [];
    try { versions = (await invoke('prompt_versions', {id: prompt.id})) || []; } catch (error) { notice(String(error)); }
    container.replaceChildren(...versions.map((version, index) => {
      const kind = PromptsLogic.versionKind(version, index, prompt);
      const row = el('div', `pe-ver${kind ? ` pe-${kind}` : ''}`);
      const name = el('strong', '', `Version ${version.version}`);
      if (kind) name.append(el('span', `pe-ver-tag pe-ver-${kind}`, kind));
      const when = el('small', '', kind === 'original' ? 'Shipped with Phorminx' : PromptsLogic.stamp(version.createdAtMs));
      const body = el('pre', 'pe-ver-body', version.body);
      body.hidden = true;
      let button;
      if (index === 0) {
        button = el('button', 'pe-sm', 'View');
        button.addEventListener('click', () => { body.hidden = !body.hidden; button.textContent = body.hidden ? 'View' : 'Hide'; });
      } else {
        button = el('button', 'pe-sm', 'Restore');
        button.addEventListener('click', async () => {
          try {
            await invoke('prompt_restore', {id: prompt.id, version: version.version});
            await changed(prompt.id);
            notice(`Version ${version.version} restored as the newest version.`);
          } catch (error) { notice(String(error)); }
        });
      }
      button.type = 'button';
      row.append(name, when, button, body);
      return row;
    }));
  }

  async function changed(id) {
    window.dispatchEvent(new Event('prompts:changed'));
    await load();
    await open(id);
  }

  byId('prompt-form').addEventListener('submit', async (event) => {
    event.preventDefault();
    takeTypedTags();
    const id = byId('prompt-id').value ? Number(byId('prompt-id').value) : null;
    const name = byId('prompt-name').value.trim().replace(/\s+/g, ' ');
    const prompt = library.find((entry) => entry.id === id);
    // Fields refer to a prompt by name, so a rename leaves them pointing at
    // the old one. Say where, and save only on a second press.
    if (prompt && !prompt.builtinKey && name.toLocaleLowerCase() !== prompt.name.toLocaleLowerCase() && pendingRename !== name) {
      let usages = [];
      try { usages = (await invoke('prompt_usages', {id})) || []; } catch (error) { notice(String(error)); return; }
      if (usages.length) {
        pendingRename = name;
        notice(`Used as @[${prompt.name}] in: ${usages.join('; ')}. After renaming, those references show as missing until you change them to @[${name}]. Press Save again to rename.`);
        return;
      }
    }
    pendingRename = null;
    notice('Saving…');
    try {
      const saved = await invoke('prompt_save', {
        id,
        name: prompt?.builtinKey ? prompt.name : byId('prompt-name').value,
        tags: formTags,
        body: byId('prompt-body').value,
      });
      await changed(saved);
      notice(id === null ? 'Prompt created.' : 'Saved as a new version.');
    } catch (error) { notice(String(error)); }
  });

  byId('delete-prompt').addEventListener('click', async () => {
    if (selectedId === null) return;
    if (!pendingDelete) {
      let usages = [];
      try { usages = (await invoke('prompt_usages', {id: selectedId})) || []; } catch (error) { notice(String(error)); return; }
      pendingDelete = true;
      byId('delete-prompt').textContent = 'Delete anyway';
      notice(usages.length
        ? `In use by: ${usages.join('; ')}. Those places will show “Prompt missing, choose one” and add nothing until you choose another prompt. Press again to delete.`
        : 'Not used anywhere. Press again to delete this prompt and its history.');
      return;
    }
    try {
      await invoke('prompt_delete', {id: selectedId});
      window.dispatchEvent(new Event('prompts:changed'));
      selectedId = null;
      await load();
      showList();
    } catch (error) { notice(String(error)); }
  });

  byId('reset-prompt').addEventListener('click', async () => {
    if (selectedId === null) return;
    try {
      await invoke('prompt_reset', {id: selectedId});
      await changed(selectedId);
      notice('The original text is back, saved as a new version.');
    } catch (error) { notice(String(error)); }
  });

  // Tag pills: Enter or comma makes a pill; Backspace in the empty box
  // removes the last one.
  byId('prompt-tags-input').addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ',') {
      event.preventDefault();
      takeTypedTags();
    } else if (event.key === 'Backspace' && !event.target.value && formTags.length) {
      event.preventDefault();
      formTags = formTags.slice(0, -1);
      renderPills();
      markDirty();
      byId('prompt-tags-input').focus();
    }
  });
  byId('prompt-tags-input').addEventListener('input', (event) => {
    if (event.target.value.includes(',')) takeTypedTags();
    else markDirty();
  });
  byId('prompt-tags-input').addEventListener('blur', () => { takeTypedTags(); });
  byId('prompt-pills').addEventListener('click', (event) => { if (event.target === byId('prompt-pills')) byId('prompt-tags-input').focus(); });
  byId('prompt-name').addEventListener('input', markDirty);
  byId('prompt-body').addEventListener('input', markDirty);

  byId('new-prompt').addEventListener('click', () => { void open(null).then(() => byId('prompt-name').focus()); });
  byId('prompt-back').addEventListener('click', () => { showList(); byId('prompt-query').focus(); });
  byId('prompt-query').addEventListener('input', renderList);
  for (const button of document.querySelectorAll('[data-prompt-source]')) {
    button.addEventListener('click', () => { source = PromptsLogic.source(button.dataset.promptSource); renderList(); });
  }
  byId('prompt-filter-clear').addEventListener('click', () => { chosenTags = []; source = 'all'; renderList(); });
  const closePanel = () => { window.PhorminxList.closePanels(); byId('prompt-filter').focus(); };
  byId('prompt-filter-done').addEventListener('click', closePanel);
  byId('prompt-filter-close').addEventListener('click', closePanel);

  // The Prompts entry in the side bar always lands on the list.
  let opening = false;
  document.addEventListener('phorminx:route', (event) => {
    if (event.detail === 'prompts' && !opening) { void load(); showList(); }
  });
  window.addEventListener('prompts:show', () => { void load(); });
  window.addEventListener('prompts:open', (event) => {
    opening = true;
    try { if (typeof showRoute === 'function') showRoute('prompts'); } finally { opening = false; }
    void load().then(() => open(event.detail.id));
  });
  // Another window (the review panel) asked to edit a prompt here.
  setInterval(async () => {
    try {
      const id = await invoke('prompt_take_focus');
      if (id !== null && id !== undefined) window.dispatchEvent(new CustomEvent('prompts:open', {detail: {id}}));
    } catch { /* not inside Phorminx */ }
  }, 1000);
  void load();
})();
