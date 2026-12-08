// AI link setup, shared by the meeting companion and the investigations page:
// whether Claude Code and the Codex CLI are installed and signed in, and the
// in-app Install and Sign in flows. The processes run hidden in Phorminx; the
// user never needs a terminal. Backend: `ai_link_setup` (ai_setup.rs).
//
// "Your AI" (key `connected`) is any AI the user connects by pasting the
// instructions Phorminx copies (ai_connect.rs). It is ready while connected.
(function () {
  const invoke = window.__TAURI__?.core?.invoke;
  const NAMES = {claude: 'Claude', codex: 'ChatGPT', connected: 'Your AI'};
  const PRODUCTS = {claude: 'Claude Code', codex: 'the Codex CLI'};
  // The translation "model" that sends phrases to the connected AI.
  const CONNECTED_TRANSLATION = '@connected-ai';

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
    // The instructions last copied, kept to show again.
    let instructions = '';
    let copied = false;
    let wasConnected = false;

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
      const connected = stateOf('connected') === 'ready';
      if (connected && !wasConnected && chosen === 'connected') onReady('connected');
      wasConnected = connected;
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
      // Waiting for an AI to connect, or watching that it stays connected.
      else if (view && chosen === 'connected') timer = setTimeout(() => { void call('status'); }, connected ? 5000 : 1500);
    }

    async function copyInstructions() {
      const next = await call('connect');
      if (next?.instructions) {
        instructions = next.instructions;
        copied = Boolean(next.copied);
        if (!copied) {
          try { await navigator.clipboard.writeText(instructions); copied = true; } catch (_) { copied = false; }
        }
      }
      renderedKey = '';
      render();
    }

    function renderConnected(parts) {
      const state = stateOf('connected');
      const actions = node('div', 'ai-setup-actions');
      if (state === 'ready') {
        const name = view.connect?.name || NAMES.connected;
        parts.push(message(`${name} is connected${view.connect?.listening ? ' and listening' : ' (answering)'}.`));
        parts.push(node('p', 'ai-setup-hint', 'It keeps one conversation of its own for everything Phorminx sends it.'));
        actions.append(
          button('Copy instructions again', () => { void copyInstructions(); }),
          button('Disconnect', () => { void call('disconnect'); }),
          button('Turn off', () => { instructions = ''; void call('connect_off'); }),
        );
        parts.push(actions);
        return;
      }
      if (!instructions) {
        parts.push(message('Connect any AI that can run commands on this computer, such as Claude Code, Codex, Cursor or Gemini CLI.'));
        parts.push(node('p', 'ai-setup-hint', 'Phorminx copies a short text; paste it into your AI and it connects by itself. Only programs on this computer can reach it.'));
        actions.append(button('Copy instructions', () => { void copyInstructions(); }, true));
        if (state === 'waiting') actions.append(button('Turn off', () => { void call('connect_off'); }));
        parts.push(actions);
        return;
      }
      parts.push(message(copied ? 'Copied. Paste it into your AI. Waiting for it to connect…' : 'Copy this text and paste it into your AI. Waiting for it to connect…'));
      const text = node('textarea', 'ai-setup-instructions');
      text.readOnly = true;
      text.rows = 5;
      text.value = instructions;
      text.setAttribute('aria-label', 'Instructions to paste into your AI');
      text.addEventListener('focus', () => text.select());
      parts.push(text);
      actions.append(
        button('Copy again', () => { void copyInstructions(); }),
        button('Turn off', () => { instructions = ''; void call('connect_off'); }),
      );
      parts.push(actions);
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
      if (key === 'connected') { renderConnected(parts); return; }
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
      const key = JSON.stringify([chosen, confirming, view, instructions, copied]);
      if (key === renderedKey) return;
      const focused = root.contains(document.activeElement) && ['INPUT', 'TEXTAREA'].includes(document.activeElement.tagName);
      if (focused && chosen === 'connected' && stateOf('connected') !== 'ready') return; // Keep a selection.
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
        if (chosen === 'connected') void call('status');
      },
      chosen: () => chosen,
      state: stateOf,
      usable,
      busy: () => view?.task?.phase === 'running',
    };
  }

  // The name a translation model is shown under.
  function translationModelName(model) {
    return model === CONNECTED_TRANSLATION ? 'Your AI' : model;
  }

  window.PhorminxAiSetup = {create, NAMES, CONNECTED_TRANSLATION, translationModelName};
})();
