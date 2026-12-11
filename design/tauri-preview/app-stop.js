// The faded power icon at the bottom of the sidebar: a small panel, then
// "Are you sure?", then Phorminx quits the way the tray's Quit does.
(() => {
  const tauriInvoke = window.__TAURI__?.core?.invoke;
  const byId = (id) => document.getElementById(id);
  const button = byId('app-stop');
  const panel = byId('app-stop-panel');
  const confirm = byId('app-stop-confirm');
  if (!button || !panel || !confirm) return;

  function closePanel() {
    panel.hidden = true;
    button.setAttribute('aria-expanded', 'false');
  }

  function openPanel() {
    const box = button.getBoundingClientRect();
    panel.style.left = `${Math.round(box.left)}px`;
    panel.style.bottom = `${Math.round(window.innerHeight - box.top + 8)}px`;
    panel.hidden = false;
    button.setAttribute('aria-expanded', 'true');
    byId('app-stop-next').focus();
  }

  // The sidebar's red dot on Meetings shows while a meeting is recording.
  const recording = () => byId('meetings-badge')?.hidden === false;

  button.addEventListener('click', () => (panel.hidden ? openPanel() : closePanel()));
  document.addEventListener('pointerdown', (event) => {
    if (!panel.hidden && !panel.contains(event.target) && !button.contains(event.target)) closePanel();
  });
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !panel.hidden) { closePanel(); button.focus(); }
  });

  byId('app-stop-next').addEventListener('click', () => {
    closePanel();
    const live = recording();
    byId('app-stop-detail').textContent = live
      ? 'A meeting is being recorded. Stopping now ends the recording.'
      : 'Phorminx closes completely. Open it again from the Start menu.';
    byId('app-stop-confirm-button').textContent = live ? 'Stop anyway' : 'Stop';
    byId('app-stop-error').textContent = '';
    confirm.showModal();
  });

  byId('app-stop-confirm-button').addEventListener('click', async () => {
    const stop = byId('app-stop-confirm-button');
    stop.disabled = true;
    try {
      if (!tauriInvoke) throw new Error('Stopping only works in the Phorminx app.');
      await tauriInvoke('host_quit');
    } catch (error) {
      byId('app-stop-error').textContent = String(error?.message || error);
      stop.disabled = false;
    }
  });
})();
