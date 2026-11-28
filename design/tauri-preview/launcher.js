// Launcher: the user's own entries on launcher keys 3-9. A key holds an
// action (from an allowed app, or a saved Action) or a group that opens its
// own panel with entries on 1-9. The app checks every change (free keys,
// names, four levels of groups) and returns the whole page; this file only
// shows it. All names come from apps or the user and are set with
// textContent, never as HTML.
(() => {
  const tauriInvoke = window.__TAURI__?.core?.invoke;
  const model = window.PhorminxLauncherTree;
  const node = (id) => document.getElementById(id);
  let page = null;
  let busy = false;
  // The inline form open now: {parent, kind: 'group'|'action'} or a rename.
  let form = null;
  let renaming = null;
  // The panel shown in the preview: [] is the main panel.
  let previewPath = [];
  let toastTimer = null;

  function el(tag, attrs = {}, ...children) {
    const element = document.createElement(tag);
    for (const [name, value] of Object.entries(attrs)) {
      if (name === 'className') element.className = value;
      else if (name === 'text') element.textContent = value;
      else if (name.includes('-') || name === 'role') element.setAttribute(name, value);
      else element[name] = value;
    }
    for (const child of children) if (child) element.append(child);
    return element;
  }

  function button(label, onClick, className = '') {
    const element = el('button', {type: 'button', text: label, className});
    element.disabled = busy;
    element.addEventListener('click', (event) => { event.stopPropagation(); void onClick(); });
    return element;
  }

  function keySelect(digits, current, label, onChange) {
    const select = el('select', {'aria-label': label, disabled: busy, className: 'launcher-key-select'});
    for (const digit of [...new Set([current, ...digits].filter((d) => d != null))].sort()) {
      select.append(el('option', {value: String(digit), text: `Key ${digit}`}));
    }
    select.value = String(current ?? digits[0] ?? '');
    if (onChange) select.addEventListener('change', () => void onChange(Number(select.value)));
    return select;
  }

  // What can go on a key: every approved action of an allowed app, then the
  // saved Actions.
  function actionPicker() {
    const select = el('select', {'aria-label': 'Action', disabled: busy, className: 'launcher-picker'});
    select.append(el('option', {value: '', text: 'Choose an action'}));
    for (const app of page.apps) {
      if (!app.actions.length) continue;
      const optgroup = el('optgroup', {label: app.reason ? `${app.name} (${app.reason})` : app.name});
      for (const action of app.actions) {
        optgroup.append(el('option', {value: JSON.stringify({type: 'integration', app_id: app.id, action_id: action.id}), text: action.label}));
      }
      select.append(optgroup);
    }
    if (page.httpActions.length) {
      const optgroup = el('optgroup', {label: 'Your Actions (speak and send)'});
      for (const action of page.httpActions) {
        optgroup.append(el('option', {value: JSON.stringify({type: 'http_action', id: action.id}), text: action.name}));
      }
      select.append(optgroup);
    }
    return select;
  }

  function addForm(parent) {
    const digits = model.freeDigits(page, parent);
    const key = keySelect(digits, null, 'Key for the new entry');
    const fields = el('div', {className: 'launcher-form', role: 'group'});
    let input;
    if (form.kind === 'group') {
      input = el('input', {type: 'text', maxLength: 40, placeholder: 'Group name, for example Work', 'aria-label': 'Group name'});
      fields.append(input);
    } else {
      input = actionPicker();
      fields.append(input);
    }
    fields.append(key);
    const add = () => {
      if (form.kind === 'group') return edit({op: 'add_group', parent, digit: Number(key.value), name: input.value});
      if (!input.value) { message('Choose an action first.'); return Promise.resolve(); }
      const target = JSON.parse(input.value);
      return edit({op: 'add_action', parent, digit: Number(key.value), target, label: input.selectedOptions[0]?.textContent ?? ''});
    };
    input.addEventListener('keydown', (event) => { if (event.key === 'Enter') void add(); if (event.key === 'Escape') { form = null; render(); } });
    fields.append(button('Add', add, 'primary'), button('Cancel', () => { form = null; render(); return Promise.resolve(); }));
    queueMicrotask(() => input.focus());
    return fields;
  }

  function addButtons(parent, level) {
    if (form && model.pathKey(form.parent) === model.pathKey(parent)) return addForm(parent);
    const digits = model.freeDigits(page, parent);
    if (!digits.length) return el('p', {className: 'launcher-full', text: parent.length ? 'This group has an entry on every key.' : 'Every main key is in use. Put more entries in a group.'});
    const row = el('div', {className: 'launcher-add'});
    if (level < page.maxDepth) row.append(button(parent.length ? 'Add group inside' : 'Add group', () => { form = {parent, kind: 'group'}; render(); return Promise.resolve(); }));
    row.append(button(parent.length ? 'Add action inside' : 'Add action', () => { form = {parent, kind: 'action'}; render(); return Promise.resolve(); }));
    return row;
  }

  function moveSelect(entry) {
    const targets = model.moveTargets(page, entry.path);
    if (!targets.length) return null;
    const select = el('select', {'aria-label': `Move ${entry.name}`, disabled: busy, className: 'launcher-move'});
    select.append(el('option', {value: '', text: 'Move to…'}));
    for (const target of targets) select.append(el('option', {value: JSON.stringify(target.path), text: target.label}));
    select.addEventListener('change', () => {
      if (!select.value) return;
      const parent = JSON.parse(select.value);
      void edit({op: 'move', path: entry.path, parent, digit: null});
    });
    return select;
  }

  function entryRow(entry, usedBy) {
    const parent = entry.path.slice(0, -1);
    const isGroup = entry.kind === 'group';
    const head = el('div', {className: 'launcher-entry-head'});
    head.append(keySelect(model.freeDigits(page, parent), entry.digit, `Key for ${entry.name}`, (digit) => edit({op: 'set_digit', path: entry.path, digit})));
    if (renaming === model.pathKey(entry.path)) {
      const input = el('input', {type: 'text', value: entry.name, maxLength: 40, 'aria-label': 'Group name'});
      const save = () => edit({op: 'rename', path: entry.path, name: input.value});
      input.addEventListener('keydown', (event) => { if (event.key === 'Enter') void save(); if (event.key === 'Escape') { renaming = null; render(); } });
      head.append(input, button('Save', save, 'primary'), button('Cancel', () => { renaming = null; render(); return Promise.resolve(); }));
      queueMicrotask(() => { input.focus(); input.select(); });
    } else {
      const title = el('div', {className: 'launcher-entry-title'});
      title.append(el('strong', {text: isGroup ? entry.name : entry.name}));
      const detail = isGroup
        ? `Group, ${entry.children.length} ${entry.children.length === 1 ? 'entry' : 'entries'}`
        : `${entry.source ?? ''}${entry.reason ? ` · ${entry.reason}, does nothing now` : ''}`;
      title.append(el('span', {className: 'launcher-entry-detail', text: detail}));
      head.append(title);
      const tools = el('div', {className: 'launcher-entry-tools'});
      if (isGroup) tools.append(button('Rename', () => { renaming = model.pathKey(entry.path); form = null; render(); return Promise.resolve(); }));
      const move = moveSelect(entry);
      if (move) tools.append(move);
      tools.append(button('Delete', () => edit({op: 'remove', path: entry.path})));
      head.append(tools);
    }
    const item = el('div', {className: 'launcher-entry', 'data-kind': entry.kind, 'data-stale': entry.reason ? 'true' : 'false', role: 'treeitem', 'aria-level': String(entry.path.length)}, head);
    if (usedBy) item.append(el('p', {className: 'launcher-warning', text: `Key ${entry.digit} is now used by ${usedBy}, so this entry is hidden. Give it another key.`}));
    if (isGroup) {
      head.classList.add('launcher-group-head');
      head.addEventListener('click', () => { previewPath = entry.path; renderPreview(); });
      const children = el('div', {className: 'launcher-children', role: 'group'});
      for (const child of entry.children) children.append(entryRow(child, null));
      children.append(addButtons(entry.path, entry.level + 1));
      item.append(children);
    }
    return item;
  }

  function slotRow(slot) {
    if (slot.node) return entryRow(slot.node, slot.usedBy);
    if (slot.usedBy) {
      return el('div', {className: 'launcher-entry launcher-fixed', role: 'treeitem', 'aria-level': '1'},
        el('div', {className: 'launcher-entry-head'}, el('span', {className: 'launcher-digit', text: String(slot.digit)}),
          el('div', {className: 'launcher-entry-title'}, el('strong', {text: slot.usedBy}), el('span', {className: 'launcher-entry-detail', text: 'Set where it is configured'}))));
    }
    return null;
  }

  function renderTree() {
    const tree = node('launcher-tree');
    if (!page) { tree.replaceChildren(); return; }
    const list = el('div', {className: 'launcher-root', role: 'tree', 'aria-label': 'Launcher keys 3 to 9'});
    for (const slot of page.slots) {
      const row = slotRow(slot);
      if (row) list.append(row);
    }
    list.append(addButtons([], 1));
    tree.replaceChildren(list);
    const unplaced = node('launcher-unplaced');
    unplaced.hidden = !page.notOnLauncher.length;
    const rows = page.notOnLauncher.map((entry) => el('div', {className: 'launcher-unplaced-row'},
      el('span', {text: `${entry.appName}: ${entry.label}`}),
      button('Add to the main panel', () => edit({op: 'add_action', parent: [], digit: null, target: {type: 'integration', app_id: entry.appId, action_id: entry.actionId}, label: entry.label}))));
    node('launcher-unplaced-list').replaceChildren(...rows);
  }

  // A picture of the launcher panel, as the overlay draws it.
  function renderPreview() {
    const preview = node('launcher-preview');
    if (!page) { preview.replaceChildren(); return; }
    if (previewPath.length && !model.findNode(page, previewPath)) previewPath = [];
    const title = previewPath.length ? model.breadcrumb(page, previewPath) : 'PHORMINX';
    const rows = model.panelRows(page, previewPath).map((row) => {
      const item = el('div', {className: 'launcher-preview-row', 'data-dimmed': row.dimmed ? 'true' : 'false'}, el('span', {className: 'launcher-digit', text: String(row.key)}), el('span', {text: row.label}));
      if (row.group) { item.classList.add('is-group'); item.addEventListener('click', () => { previewPath = row.path; renderPreview(); }); }
      return item;
    });
    if (!rows.length) rows.push(el('div', {className: 'launcher-preview-row', 'data-dimmed': 'true'}, el('span', {className: 'launcher-digit', text: '0'}), el('span', {text: 'Nothing here yet'})));
    const foot = el('div', {className: 'launcher-preview-foot'}, el('span', {text: previewPath.length ? 'Backspace to go back' : 'Choose your next action'}), el('span', {text: 'Esc to close'}));
    const back = previewPath.length ? button('Back', () => { previewPath = previewPath.slice(0, -1); renderPreview(); return Promise.resolve(); }, 'launcher-preview-back') : null;
    preview.replaceChildren(el('div', {className: 'launcher-preview-title'}, el('span', {className: 'launcher-preview-mark', 'aria-hidden': 'true'}), el('strong', {text: title}), back), ...rows, foot);
  }

  function render() {
    renderTree();
    renderPreview();
  }

  function message(text) {
    node('launcher-message').textContent = text;
  }

  function showUndo(undo, label) {
    const toast = node('launcher-toast');
    clearTimeout(toastTimer);
    toast.replaceChildren(el('span', {text: `Deleted ${label ?? 'the entry'}.`}), button('Undo', async () => {
      toast.hidden = true;
      await edit(undo);
    }));
    toast.hidden = false;
    toastTimer = setTimeout(() => { toast.hidden = true; }, 10000);
  }

  async function edit(change) {
    if (busy || !tauriInvoke) return;
    busy = true;
    render();
    try {
      page = await tauriInvoke('launcher_tree_edit', {edit: change});
      form = null;
      renaming = null;
      message('');
      if (page.undo) showUndo(page.undo, page.undoLabel);
    } catch (error) {
      message(String(error));
    }
    busy = false;
    render();
  }

  async function refresh() {
    if (!tauriInvoke) { message('The launcher is set up in the Phorminx app.'); return; }
    try {
      page = await tauriInvoke('launcher_tree_get');
      message(page.error ?? '');
    } catch (error) {
      message(String(error));
    }
    render();
  }

  node('launcher-refresh').addEventListener('click', () => void refresh());
  document.addEventListener('phorminx:route', (event) => {
    if (event.detail === 'launcher') void refresh();
  });
})();
