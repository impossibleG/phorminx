// AI link setup, shared by the meeting companion and the investigations page:
// whether Claude Code and the Codex CLI are installed and signed in, and the
// in-app Install and Sign in flows. The processes run hidden in Phorminx; the
// user never needs a terminal. Backend: `ai_link_setup` (ai_setup.rs).
(function () {
  const invoke = window.__TAURI__?.core?.invoke;
  const NAMES = {claude: 'Claude', codex: 'ChatGPT'};
  const PRODUCTS = {claude: 'Claude Code', codex: 'the Codex CLI'};

  function node(tag, className, text) {
    const element = document.createElement(tag);
    if (className) element.className = className;
    if (text !== undefined) element.textContent = text;
    return element;
  }

  function button(label, onClick, primary = false) {
    const element = node('button', primary ? 'ai-setup-primary' : '', label);
    element.type = 'button';
    element.addEventListener('click', onClick);
    return element;
  }

  // `root` is an empty element the panel renders into. `onReady(provider)`
  // runs once when a sign-in finished and the provider can be used.
  function create(root, {onReady = () => {}, onError = () => {}} = {}) {
    let view = null;
    let chosen = '';
    let confirming = '';
    let timer = null;
    let lastRefresh = 0;
    let handledTask = '';
    let renderedKey = '';

    function stateOf(key) {
      return view?.providers?.find((provider) => provider.key === key)?.state || 'checking';
    }

    function usable(key) {
      const state = stateOf(key);
      return state === 'ready' || state === 'unknown';
    }

    async function call(action, provider = null, text = null) {
      if (!invoke) return view;
      try {
        const next = await invoke('ai_link_setup', {action, provider, text});
        if (next) {
          if (next.plan) confirming = next.plan.provider;
          view = next;
        }
      } catch (error) {
        onError(String(error));
      }
      afterUpdate();
      return view;
    }

    function afterUpdate() {
      const task = view?.task;
      if (task && task.phase !== 'running') {
        const key = `${task.kind}:${task.provider}:${task.phase}:${task.message}`;
        if (key !== handledTask) {
          handledTask = key;
          if (task.kind === 'sign_in' && task.phase === 'succeeded' && usable(task.provider)) onReady(task.provider);
        }
      }
      render();
      clearTimeout(timer);
      if (view && (view.checking || view.task?.phase === 'running')) timer = setTimeout(() => { void call('status'); }, 700);
    }

    function message(text) { return node('p', 'ai-setup-text', text); }

    function renderTask(task, parts) {
      const name = NAMES[task.provider];
      parts.push(message(task.message));
      const actions = node('div', 'ai-setup-actions');
      if (task.phase === 'running' && task.kind === 'sign_in') {
        if (task.url) actions.append(button('Open the sign-in page again', () => { void call('open_sign_in_page'); }));
        actions.append(button('Cancel', () => { void call('cancel'); }));
        parts.push(actions);
        if (task.acceptsCode) {
          const form = node('form', 'ai-setup-code');
          const input = node('input');
          input.type = 'text';
          input.autocomplete = 'off';
          input.spellcheck = false;
          input.placeholder = 'Paste the code here';
          input.setAttribute('aria-label', `Code from the ${name} sign-in page`);
          const send = node('button', '', 'Send code');
          send.type = 'submit';
          form.append(node('span', 'ai-setup-hint', 'Did the browser show a code?'), input, send);
          form.addEventListener('submit', (event) => {
            event.preventDefault();
            const code = input.value.trim();
            if (!code) return;
            input.value = '';
            void call('code', null, code);
          });
          parts.push(form);
        }
        return;
      }
      if (task.phase === 'running') {
        parts.push(node('p', 'ai-setup-hint', 'This runs in the background. You can keep working.'));
        return;
      }
      if (task.phase === 'failed') {
        actions.append(button('Try again', () => {
          if (task.kind === 'install') void call('install_plan', task.provider);
          else void call('sign_in', task.provider);
        }, true));
      } else if (task.kind === 'install' && !usable(task.provider) && stateOf(task.provider) !== 'not_installed') {
        actions.append(button(`Sign in to ${name}`, () => { void call('sign_in', task.provider); }, true));
      }
      actions.append(button(task.phase === 'failed' ? 'Close' : 'OK', () => { void call('dismiss'); }));
      parts.push(actions);
    }

    function renderState(key, parts) {
      const name = NAMES[key];
      const state = stateOf(key);
      const actions = node('div', 'ai-setup-actions');
      if (confirming === key && view?.plan?.provider === key) {
        parts.push(message(view.plan.summary));
        actions.append(
          button(view.plan.installs ? 'Install' : 'Open the page', () => { confirming = ''; void call('install', key); }, true),
          button('Cancel', () => { confirming = ''; view.plan = null; render(); }),
        );
        parts.push(actions);
        return;
      }
      if (state === 'not_installed') {
        parts.push(message(`${PRODUCTS[key][0].toUpperCase()}${PRODUCTS[key].slice(1)} is not installed on this computer. ${name} answers through it.`));
        actions.append(button(`Install ${PRODUCTS[key].replace('the ', '')}`, () => { void call('install_plan', key); }, true));
      } else if (state === 'signed_out') {
        parts.push(message(`Sign in to ${name} to use the AI link.`));
        actions.append(button('Sign in', () => { void call('sign_in', key); }, true));
      } else if (state === 'expired') {
        parts.push(message(`${name} needs you to sign in again.`));
        actions.append(button('Sign in', () => { void call('sign_in', key); }, true));
      } else if (state === 'checking') {
        parts.push(message(`Checking ${name}…`));
      } else {
        return;
      }
      if (actions.childElementCount) parts.push(actions);
    }

    function render() {
      const parts = [];
      const task = view?.task;
      // A running sign-in or install is shown wherever it was started from.
      if (task && (task.phase === 'running' || task.provider === chosen || !chosen)) renderTask(task, parts);
      else if (chosen) renderState(chosen, parts);
      const key = JSON.stringify([chosen, confirming, view]);
      if (key === renderedKey) return;
      const focused = root.contains(document.activeElement) && document.activeElement.tagName === 'INPUT';
      if (focused && task?.phase === 'running') return; // Do not wipe a code being typed.
      renderedKey = key;
      root.replaceChildren(...parts);
      root.hidden = parts.length === 0;
    }

    return {
      // Reads the cached status (checking once at the start).
      status: () => call('status'),
      // Checks again, at most every few seconds: when the picker opens.
      refresh() {
        if (Date.now() - lastRefresh < 4000) return Promise.resolve(view);
        lastRefresh = Date.now();
        return call('refresh');
      },
      // The provider the user picked or is linked to ('' for none).
      choose(key) {
        if (key === chosen) return;
        chosen = key || '';
        if (confirming && confirming !== chosen) confirming = '';
        render();
      },
      chosen: () => chosen,
      state: stateOf,
      usable,
      busy: () => view?.task?.phase === 'running',
    };
  }

  window.PhorminxAiSetup = {create, NAMES};
})();
