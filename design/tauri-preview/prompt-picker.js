// Prompt picker: the field for a saved instruction (dictation custom
// formatting, meeting instructions, profiles, meeting plans, Actions).
//
// The field is a read-only box that shows the chosen prompt's name and its
// whole text, scrollable. Clicking it opens a floating panel over the page:
// search, tag filter and the prompt library, "Use this", "New prompt" and
// "Edit". Every prompt comes from the Prompts library, the built-in ones
// too, so the field stores only a reference to one, @{prompt:ID}.
//
// The original <textarea> stays in the form, hidden, and keeps the value, so
// the code that loads and saves each form is unchanged. Setting its value
// redraws the box; choosing a prompt sets it and sends an input event.
(function () {
  'use strict';

  // Pure logic, shared with prompt-picker.test.js.
  const PromptPickerLogic = {
    /** The prompt id when `value` is exactly one @{prompt:ID}, else null. */
    referenceId(value) {
      const match = /^\s*@\{prompt:(\d+)\}\s*$/.exec(String(value || ''));
      const id = match ? Number(match[1]) : 0;
      return id > 0 ? id : null;
    },
    reference(id) { return `@{prompt:${id}}`; },
    /** What the field shows for `value`:
     *  {kind:'prompt', prompt} a chosen prompt,
     *  {kind:'default', prompt} nothing chosen yet, the built-in default,
     *  {kind:'missing', id} a deleted prompt,
     *  {kind:'empty'} nothing chosen and no default,
     *  {kind:'text', text} free text from an older version. */
    state(value, prompts, defaultKey) {
      const text = String(value || '').trim();
      const id = this.referenceId(text);
      if (id !== null) {
        const prompt = (prompts || []).find((entry) => entry.id === id);
        return prompt ? {kind: 'prompt', prompt} : {kind: 'missing', id};
      }
      if (text) return {kind: 'text', text};
      const fallback = defaultKey ? (prompts || []).find((entry) => entry.builtinKey === defaultKey) : null;
      return fallback ? {kind: 'default', prompt: fallback} : {kind: 'empty'};
    },
    /** Tags in use, sorted. */
    tags(prompts) { return [...new Set((prompts || []).flatMap((prompt) => prompt.tags || []))].sort(); },
    /** Prompts matching the search text (name, text or tag) and tag, the
     *  chosen one first, then the user's own, then built-ins, each by name. */
    filter(prompts, query, tag, chosenId) {
      const needle = String(query || '').trim().toLocaleLowerCase();
      return (prompts || [])
        .filter((prompt) => (!tag || (prompt.tags || []).includes(tag))
          && (!needle || prompt.name.toLocaleLowerCase().includes(needle)
            || prompt.body.toLocaleLowerCase().includes(needle)
            || (prompt.tags || []).some((entry) => entry.includes(needle))))
        .sort((left, right) => (right.id === chosenId) - (left.id === chosenId)
          || Boolean(left.builtinKey) - Boolean(right.builtinKey)
          || left.name.localeCompare(right.name, undefined, {sensitivity: 'base'}));
    },
    usedBy(prompt) {
      const places = prompt?.usedBy || [];
      return places.length ? `Used by: ${places.join(', ')}` : 'Not used anywhere yet';
    },
    /** Tags typed as "work, #email" → ['work', 'email']. */
    parseTags(text) {
      return [...new Set(String(text || '').split(',').map((tag) => tag.trim().replace(/^#/, '').toLocaleLowerCase()).filter(Boolean))];
    },
    /** A problem with a new or edited prompt, or '' when it can be saved. */
    problem(name, body, prompts, editingId) {
      const clean = String(name || '').trim().replace(/\s+/g, ' ');
      if (!clean) return 'Give the prompt a name.';
      if (/[\[\]]/.test(clean)) return 'A prompt name cannot contain [ or ].';
      if (clean.length > 80) return 'The name is too long.';
      if ((prompts || []).some((prompt) => prompt.id !== editingId && prompt.name.toLocaleLowerCase() === clean.toLocaleLowerCase())) return 'Another prompt already has this name.';
      if (!String(body || '').trim()) return 'Write the instructions.';
      return '';
    },
  };
  window.PromptPickerLogic = PromptPickerLogic;
  if (typeof document === 'undefined') return;

  const invoke = (command, args) => window.__TAURI__?.core?.invoke(command, args);
  const valueOf = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value');
  let library = [];
  let loaded = false;
  const pickers = [];
  let panel = null;

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }
  function button(text, className, onClick) {
    const node = el('button', className, text);
    node.type = 'button';
    node.addEventListener('click', onClick);
    return node;
  }

  async function load() {
    try { library = (await invoke('prompts_list')) || []; } catch { /* outside Phorminx */ }
    loaded = true;
    for (const picker of pickers) picker.render();
    panel?.refresh();
  }

  class PromptPicker {
    constructor(textarea) {
      this.textarea = textarea;
      this.defaultKey = textarea.dataset.promptDefault || '';
      this.place = textarea.dataset.promptPlace || '';
      this.optional = textarea.hasAttribute('data-prompt-optional');
      this.box = el('div', 'prompt-picker');
      this.box.tabIndex = 0;
      this.box.setAttribute('role', 'button');
      this.box.setAttribute('aria-haspopup', 'dialog');
      const label = textarea.id && document.querySelector(`label[for="${textarea.id}"]`);
      if (label) { this.box.id = `${textarea.id}-picker`; label.htmlFor = this.box.id; }
      this.box.addEventListener('click', () => this.open());
      this.box.addEventListener('keydown', (event) => {
        if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); this.open(); }
      });
      textarea.hidden = true;
      textarea.insertAdjacentElement('afterend', this.box);
      const picker = this;
      Object.defineProperty(textarea, 'value', {
        configurable: true,
        // An empty field means its default built-in, so saving stores that.
        get() {
          const raw = valueOf.get.call(this);
          const state = picker.state();
          return state.kind === 'default' ? PromptPickerLogic.reference(state.prompt.id) : raw;
        },
        set(next) { valueOf.set.call(this, next); picker.render(); },
      });
      this.render();
    }

    get value() { return valueOf.get.call(this.textarea); }
    state() { return PromptPickerLogic.state(this.value, library, this.defaultKey); }

    /** Stores the chosen prompt (or none) and tells the form. */
    choose(id) {
      valueOf.set.call(this.textarea, id === null ? '' : PromptPickerLogic.reference(id));
      this.render();
      this.textarea.dispatchEvent(new Event('input', {bubbles: true}));
      this.textarea.dispatchEvent(new Event('change', {bubbles: true}));
    }

    render() {
      const state = this.state();
      const head = el('span', 'prompt-picker-head');
      const body = el('span', 'prompt-picker-text');
      this.box.classList.toggle('missing', state.kind === 'missing' || state.kind === 'text');
      this.box.classList.toggle('empty', state.kind === 'empty');
      if (state.kind === 'prompt' || state.kind === 'default') {
        head.append(el('strong', '', state.prompt.name));
        if (state.prompt.builtinKey) head.append(el('span', 'prompt-badge', 'Built-in'));
        if (state.kind === 'default') head.append(el('span', 'prompt-picker-note', 'default'));
        body.textContent = state.prompt.body;
      } else if (state.kind === 'missing') {
        head.append(el('strong', '', 'Prompt missing, choose one'));
        body.textContent = 'The prompt chosen here was deleted, so these instructions add nothing until you choose another.';
      } else if (state.kind === 'text') {
        head.append(el('strong', '', 'Not in Prompts yet, choose one'));
        body.textContent = state.text;
      } else {
        head.append(el('strong', '', loaded ? 'No prompt chosen' : 'Loading prompts…'));
        body.textContent = this.optional ? 'Optional. Choose a prompt from Prompts or write a new one.' : 'Choose a prompt from Prompts or write a new one.';
      }
      head.append(el('span', 'prompt-picker-change', 'Change'));
      this.box.setAttribute('aria-label', `${head.textContent.replace(/Change$/, '')}. Opens Prompts to choose or edit.`);
      this.box.replaceChildren(head, body);
    }

    open() { openPanel(this); }
  }

  // The panel floats over the page under (or above) the field.
  function openPanel(picker) {
    closePanel();
    const state = picker.state();
    const chosen = state.prompt?.id ?? null;
    const node = el('div', 'prompt-panel');
    node.setAttribute('role', 'dialog');
    node.setAttribute('aria-label', 'Prompts');
    document.body.append(node);
    panel = {
      node, picker, chosen, selected: chosen, query: '', tag: null, mode: 'list', editing: null, notice: '',
      refresh() { render(); },
    };
    render();
    place();
    node.querySelector('input')?.focus();
    setTimeout(() => {
      document.addEventListener('mousedown', outside, true);
      window.addEventListener('resize', place);
      document.addEventListener('keydown', escape, true);
    });
  }

  function closePanel(focus = false) {
    if (!panel) return;
    const {picker, node} = panel;
    node.remove();
    panel = null;
    document.removeEventListener('mousedown', outside, true);
    window.removeEventListener('resize', place);
    document.removeEventListener('keydown', escape, true);
    if (focus) picker.box.focus();
  }
  function outside(event) { if (panel && !panel.node.contains(event.target) && !panel.picker.box.contains(event.target)) closePanel(); }
  function escape(event) { if (event.key === 'Escape' && panel) { event.preventDefault(); closePanel(true); } }

  function place() {
    if (!panel) return;
    const rect = panel.picker.box.getBoundingClientRect();
    const width = Math.min(600, window.innerWidth - 24);
    const left = Math.max(12, Math.min(rect.left, window.innerWidth - width - 12));
    panel.node.style.width = `${width}px`;
    panel.node.style.left = `${left}px`;
    const below = window.innerHeight - rect.bottom - 12;
    const above = rect.top - 12;
    const height = Math.min(520, Math.max(below, above) - 6);
    panel.node.style.maxHeight = `${Math.max(260, height)}px`;
    if (below >= Math.min(420, height) || below >= above) {
      panel.node.style.top = `${Math.min(rect.bottom + 6, window.innerHeight - 272)}px`;
      panel.node.style.bottom = '';
    } else {
      panel.node.style.top = '';
      panel.node.style.bottom = `${Math.min(window.innerHeight - rect.top + 6, window.innerHeight - 272)}px`;
    }
  }

  function notice(text) { if (panel) { panel.notice = text; const status = panel.node.querySelector('.prompt-panel-status'); if (status) status.textContent = text; } }

  function render() {
    if (!panel) return;
    const {node} = panel;
    const head = el('div', 'prompt-panel-head');
    const titles = el('div');
    titles.append(el('small', '', 'PROMPTS'), el('h2', '', panel.mode === 'new' ? 'New prompt' : panel.mode === 'edit' ? 'Edit prompt' : 'Choose a prompt'));
    head.append(titles, button('×', 'prompt-panel-close', () => closePanel(true)));
    head.lastChild.setAttribute('aria-label', 'Close');
    const content = panel.mode === 'list' ? listView() : editView();
    const status = el('p', 'prompt-panel-status', panel.notice);
    status.setAttribute('role', 'status');
    node.replaceChildren(head, ...content, status);
  }

  function listView() {
    const search = el('input', 'prompt-panel-search');
    search.placeholder = 'Search prompts…';
    search.setAttribute('aria-label', 'Search prompts');
    search.value = panel.query;
    search.addEventListener('input', () => {
      panel.query = search.value;
      const caret = search.selectionStart;
      render();
      const again = panel.node.querySelector('.prompt-panel-search');
      again.focus();
      again.setSelectionRange(caret, caret);
    });
    const tags = el('div', 'prompt-panel-tags');
    for (const tag of PromptPickerLogic.tags(library)) {
      const chip = button(`#${tag}`, tag === panel.tag ? 'active' : '', () => { panel.tag = tag === panel.tag ? null : tag; render(); });
      chip.setAttribute('aria-pressed', String(tag === panel.tag));
      tags.append(chip);
    }
    const shown = PromptPickerLogic.filter(library, panel.query, panel.tag, panel.chosen);
    const list = el('div', 'prompt-panel-list');
    list.setAttribute('role', 'listbox');
    for (const prompt of shown) {
      const row = el('div', `prompt-panel-row${prompt.id === panel.selected ? ' selected' : ''}`);
      row.setAttribute('role', 'option');
      row.setAttribute('aria-selected', String(prompt.id === panel.selected));
      row.tabIndex = 0;
      const title = el('span', 'prompt-panel-row-title');
      title.append(el('strong', '', prompt.name));
      if (prompt.builtinKey) title.append(el('span', 'prompt-badge', 'Built-in'));
      if (prompt.id === panel.chosen) title.append(el('span', 'prompt-picker-note', 'in use here'));
      row.append(title, el('span', 'prompt-panel-row-body', prompt.body));
      const pick = () => { panel.selected = prompt.id; panel.notice = ''; render(); panel.node.querySelector('.prompt-panel-row.selected')?.focus(); };
      row.addEventListener('click', pick);
      row.addEventListener('dblclick', () => use(prompt.id));
      row.addEventListener('keydown', (event) => {
        if (event.key === 'Enter') { event.preventDefault(); use(prompt.id); }
        if (event.key === ' ') { event.preventDefault(); pick(); }
      });
      list.append(row);
    }
    if (!shown.length) list.append(el('p', 'prompt-panel-empty', library.length ? 'No prompts match.' : 'No prompts yet.'));
    const selected = library.find((prompt) => prompt.id === panel.selected);
    const preview = el('div', 'prompt-panel-preview');
    if (selected) {
      preview.append(el('small', '', PromptPickerLogic.usedBy(selected)), el('p', 'prompt-panel-preview-body', selected.body));
    } else {
      preview.append(el('small', '', 'Select a prompt to see all of it.'));
    }
    const foot = el('div', 'prompt-panel-foot');
    foot.append(button('New prompt', '', () => { panel.mode = 'new'; panel.editing = null; panel.notice = ''; render(); panel.node.querySelector('input')?.focus(); }));
    if (panel.picker.optional && panel.chosen !== null) foot.append(button('Use none', '', () => use(null)));
    const open = button('Open Prompts page', 'link', () => {
      const id = panel.selected;
      closePanel();
      window.dispatchEvent(new CustomEvent('prompts:open', {detail: {id}}));
    });
    foot.append(open, el('span', 'spacer'));
    const edit = button('Edit', '', () => { panel.mode = 'edit'; panel.editing = selected; panel.notice = ''; render(); panel.node.querySelector('textarea')?.focus(); });
    edit.disabled = !selected;
    const useThis = button('Use this', 'primary', () => use(panel.selected));
    useThis.disabled = !selected;
    foot.append(edit, useThis);
    return [search, tags, list, preview, foot];
  }

  function editView() {
    const editing = panel.mode === 'edit' ? panel.editing : null;
    const form = el('form', 'prompt-panel-form');
    const name = el('input');
    name.maxLength = 80;
    name.value = editing?.name || '';
    name.placeholder = 'Meeting notes';
    name.disabled = Boolean(editing?.builtinKey);
    const nameLabel = el('label', '', 'Name');
    nameLabel.append(name);
    if (editing?.builtinKey) nameLabel.append(el('span', 'prompt-panel-hint', 'Built-in prompts keep their name.'));
    const tags = el('input');
    tags.value = editing ? editing.tags.join(', ') : (panel.picker.place ? panel.picker.place.toLocaleLowerCase() : '');
    tags.placeholder = 'work, email';
    const tagsLabel = el('label', '', 'Tags');
    tagsLabel.append(tags);
    const body = el('textarea');
    body.rows = 9;
    body.maxLength = 32000;
    body.value = editing?.body || '';
    body.placeholder = 'What the model should do. Type @[Prompt name] to include another prompt.';
    const bodyLabel = el('label', 'wide', 'Instructions');
    bodyLabel.append(body);
    const foot = el('div', 'prompt-panel-foot');
    foot.append(button('Back', '', () => { panel.mode = 'list'; panel.notice = ''; render(); }));
    if (editing?.builtinKey && editing.builtinEdited) {
      foot.append(button('Reset to original', '', async () => {
        try {
          await invoke('prompt_reset', {id: editing.id});
          await changed();
          panel.editing = library.find((prompt) => prompt.id === editing.id) || null;
          render();
          notice('The original text is back, saved as a new version.');
        } catch (error) { notice(String(error)); }
      }));
    }
    foot.append(el('span', 'spacer'));
    const save = el('button', 'primary', editing ? 'Save and use' : 'Create and use');
    save.type = 'submit';
    foot.append(save);
    if (editing) {
      const only = button('Save', '', () => submit(false));
      foot.insertBefore(only, save);
    }
    form.append(nameLabel, tagsLabel, bodyLabel, foot);
    form.addEventListener('submit', (event) => { event.preventDefault(); void submit(true); });

    async function submit(andUse) {
      const problem = PromptPickerLogic.problem(name.value, body.value, library, editing?.id ?? null);
      if (problem) { notice(problem); return; }
      notice('Saving…');
      try {
        const id = await invoke('prompt_save', {
          id: editing?.id ?? null,
          name: editing?.builtinKey ? editing.name : name.value,
          tags: PromptPickerLogic.parseTags(tags.value),
          body: body.value,
        });
        await changed();
        if (andUse) { use(id); return; }
        panel.mode = 'list';
        panel.selected = id;
        render();
        notice('Saved as a new version.');
      } catch (error) { notice(String(error)); }
    }
    return [form];
  }

  async function changed() {
    window.dispatchEvent(new Event('prompts:changed'));
    await load();
  }

  function use(id) {
    if (!panel) return;
    const {picker} = panel;
    closePanel();
    picker.choose(id);
    picker.box.focus();
  }

  function upgrade(root = document) {
    for (const textarea of root.querySelectorAll('textarea[data-prompt-picker]')) {
      if (!textarea.promptPicker) {
        textarea.promptPicker = new PromptPicker(textarea);
        pickers.push(textarea.promptPicker);
      }
    }
  }

  window.PromptPicker = {upgrade, refresh: load};
  window.addEventListener('prompts:changed', () => { void load(); });
  window.addEventListener('prompts:show', () => { void load(); });
  upgrade();
  void load();
})();
