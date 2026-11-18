// Integrations: local apps that add their own panel to the launcher. Each app
// is allowed twice: once by pairing (the app shows the same code in its own
// window) and once by ticking the actions that may appear in the launcher.
// Nothing spoken or typed is ever sent to an app; a launcher key only fires
// the action. All text from apps is set with textContent, never as HTML.
(() => {
  const tauriInvoke = window.__TAURI__?.core?.invoke;
  const node = (id) => document.getElementById(id);
  let apps = [];
  let busy = false;
  let pollTimer = null;
  // Ticks the user changed but has not saved, per app.
  const drafts = new Map();

  const stateText = {
    new: 'Wants to join your launcher',
    pairing: 'Waiting for you to confirm in the app',
    review_actions: 'Choose what appears in your launcher',
    ready: 'In your launcher',
    key_changed: 'Key changed since you paired',
    pair_again: 'Needs to be paired again',
    offline: 'Not running',
  };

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

  function button(label, onClick, primary = false) {
    const element = el('button', {type: 'button', text: label, className: primary ? 'primary' : ''});
    element.disabled = busy;
    element.addEventListener('click', () => void onClick());
    return element;
  }

  function spacedCode(code) {
    return code.length === 6 ? `${code.slice(0, 3)} ${code.slice(3)}` : code;
  }

  function details(app) {
    const parts = [];
    if (app.port) parts.push(`Local port ${app.port}`);
    if (app.fingerprint) parts.push(`Key ${app.fingerprint}`);
    if (app.version) parts.push(`Version ${app.version}`);
    if (app.locked != null) parts.push(app.locked ? 'Locked' : 'Unlocked');
    return el('p', {className: 'integration-meta', text: parts.join(' · ')});
  }

  function actionList(app, editable) {
    const draft = drafts.get(app.id);
    const list = el('div', {className: 'integration-actions', role: 'list'});
    for (const action of app.actions) {
      const checked = draft ? draft.has(action.id) : action.approved;
      const box = el('input', {type: 'checkbox', checked, disabled: !editable || busy});
      box.addEventListener('change', () => {
        const next = new Set(drafts.get(app.id) ?? app.actions.filter((a) => a.approved).map((a) => a.id));
        if (box.checked) next.add(action.id); else next.delete(action.id);
        drafts.set(app.id, next);
      });
      const when = action.when === 'locked' ? ' (shown while locked)' : action.when === 'unlocked' ? ' (shown while unlocked)' : '';
      const fresh = !action.approved && app.state !== 'new' ? el('span', {className: 'integration-new', text: 'New'}) : null;
      list.append(el('label', {className: 'check-row', role: 'listitem'}, box, el('span', {text: `${action.label}${when}`}), fresh));
    }
    if (!app.actions.length) list.append(el('p', {className: 'setting-hint', text: 'This app lists no actions right now.'}));
    return list;
  }

  function keyChoice(app) {
    const select = el('select', {'aria-label': `Launcher key for ${app.name}`, disabled: busy});
    select.append(el('option', {value: '', text: 'Any free key'}));
    for (let key = 3; key <= 9; key += 1) select.append(el('option', {value: String(key), text: `Key ${key}`}));
    select.value = app.launcherKey ? String(app.launcherKey) : '';
    select.addEventListener('change', () => void run('integrations_set_key', {id: app.id, key: select.value ? Number(select.value) : null}));
    return el('label', {className: 'integration-key'}, el('span', {text: 'Launcher key'}), select);
  }

  function card(app) {
    const body = [];
    const name = el('h2', {text: app.name});
    const status = el('span', {className: 'integration-state', 'data-state': app.state, text: stateText[app.state] ?? app.state});
    body.push(el('div', {className: 'integration-head'}, name, status));
    body.push(details(app));
    const buttons = [];
    switch (app.state) {
      case 'new':
        body.push(el('p', {text: `${app.name} is running on this computer and offers its own panel in the Phorminx launcher. Allowing it starts pairing: ${app.name} shows a code in its own window, and you approve it there.`}));
        buttons.push(button(`Allow and pair`, () => run('integrations_pair', {id: app.id}), true));
        break;
      case 'pairing':
        body.push(el('p', {text: `Check that ${app.name} shows this code, then approve it in ${app.name}:`}));
        body.push(el('div', {className: 'integration-code', text: spacedCode(app.pairCode ?? '')}));
        buttons.push(button('Cancel', () => run('integrations_cancel_pair', {id: app.id})));
        break;
      case 'review_actions':
      case 'ready':
        body.push(el('p', {className: 'setting-hint', text: app.state === 'review_actions'
          ? `Tick what may appear in your launcher. Anything ${app.name} adds later waits here until you tick it.`
          : 'Ticked actions appear in the launcher panel for this app. Lock is always listed first.'}));
        body.push(actionList(app, true));
        buttons.push(button('Save', () => run('integrations_approve', {id: app.id, actions: [...(drafts.get(app.id) ?? app.actions.filter((a) => a.approved).map((a) => a.id))]}), app.state === 'review_actions'));
        body.push(keyChoice(app));
        break;
      case 'key_changed':
        body.push(el('p', {text: `The program registered as ${app.name} now has a different key from the one you paired with. Phorminx stopped sending it anything. Pair again only if you just reinstalled ${app.name}.`}));
        buttons.push(button('Pair again', () => run('integrations_pair', {id: app.id})));
        break;
      case 'pair_again':
        body.push(el('p', {text: `${app.name} no longer accepts Phorminx, for example because you revoked it there.`}));
        buttons.push(button('Pair again', () => run('integrations_pair', {id: app.id}), true));
        break;
      default:
        body.push(el('p', {className: 'setting-hint', text: `Start ${app.name} to use it from the launcher.`}));
    }
    if (app.state !== 'new' && app.state !== 'pairing') {
      const enabled = el('input', {type: 'checkbox', checked: app.enabled, disabled: busy});
      enabled.addEventListener('change', () => void run('integrations_set_enabled', {id: app.id, enabled: enabled.checked}));
      body.push(el('label', {className: 'check-row'}, enabled, el('span', {text: 'Show in the launcher'})));
      buttons.push(button('Remove', () => {
        if (!window.confirm(`Remove ${app.name}? Phorminx deletes its token and asks ${app.name} to revoke it.`)) return Promise.resolve();
        drafts.delete(app.id);
        return run('integrations_remove', {id: app.id});
      }));
    }
    if (app.notice) body.push(el('p', {className: 'integration-notice', role: 'status', text: app.notice}));
    body.push(el('div', {className: 'integration-buttons'}, ...buttons));
    return el('section', {className: 'setting-card integration-card', 'data-state': app.state}, ...body);
  }

  function render() {
    const list = node('integrations-list');
    list.replaceChildren(...apps.map(card));
    node('integrations-empty').hidden = apps.length > 0;
    clearTimeout(pollTimer);
    // While a pairing waits for the app, check once a second.
    pollTimer = apps.some((app) => app.state === 'pairing') ? setTimeout(() => void refresh(false), 1000) : null;
  }

  async function refresh(check = true) {
    if (!tauriInvoke) { node('integrations-message').textContent = 'Integrations work in the Phorminx app.'; return; }
    try {
      apps = await tauriInvoke('integrations_list', {check});
      node('integrations-message').textContent = '';
    } catch (error) {
      node('integrations-message').textContent = String(error);
    }
    render();
  }

  async function run(command, args) {
    if (busy || !tauriInvoke) return;
    busy = true;
    render();
    try {
      apps = await tauriInvoke(command, args);
      if (command === 'integrations_approve') drafts.delete(args.id);
      node('integrations-message').textContent = '';
    } catch (error) {
      node('integrations-message').textContent = String(error);
    }
    busy = false;
    render();
  }

  node('integrations-refresh').addEventListener('click', () => void refresh(true));
  document.addEventListener('phorminx:route', (event) => {
    if (event.detail === 'integrations') void refresh(true);
    else clearTimeout(pollTimer);
  });
})();
