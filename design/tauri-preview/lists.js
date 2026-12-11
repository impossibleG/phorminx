// The shared list (layout round 3). Every list in Phorminx is built from
// these pieces, so they all look and behave the same:
//   - a search box inside the list, with an optional filter button whose
//     panel floats over the rows (aria-controls names the panel);
//   - rows with a small line, a title, an optional badge and one status line;
//   - Up and Down move through the rows, Enter opens one;
//   - coexisting lists (.co[data-list]) hide with ‹ and come back with ›,
//     and stay hidden until Phorminx restarts.
(function () {
  // Pages whose list is hidden. Kept for as long as Phorminx runs; the main
  // window only hides when closed, so this resets when Phorminx restarts.
  const hiddenLists = new Set();

  function fold(text) {
    return String(text ?? '').toLocaleLowerCase();
  }

  // True when every word of the query appears in one of the fields.
  function matches(query, ...fields) {
    const words = fold(query).split(/\s+/).filter(Boolean);
    if (!words.length) return true;
    const haystack = fields.map(fold).join('\n');
    return words.every((word) => haystack.includes(word));
  }

  function emptyText(query, emptyMessage) {
    const text = String(query ?? '').trim();
    return text ? `Nothing matches “${text}”.` : emptyMessage;
  }

  // The row index Up or Down moves to; -1 is the search box.
  function step(index, delta, count) {
    if (!count) return -1;
    if (index < 0) return delta > 0 ? 0 : -1;
    const next = index + delta;
    if (next < 0) return -1;
    return Math.min(next, count - 1);
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = text;
    return node;
  }

  // One row. Options:
  //   key, meta, title, badge {text, kind}, live, status, statusKind
  //   ('ok' | 'warn' | 'bad'), right, rightTitle,
  //   trailing (buttons kept outside the open button), chevron, active, dim,
  //   label (accessible name), onOpen.
  function row(options) {
    const item = el('div', 'lr');
    item.setAttribute('role', 'listitem');
    if (options.key !== undefined) item.dataset.key = String(options.key);
    item.classList.toggle('active', Boolean(options.active));
    item.classList.toggle('dim', Boolean(options.dim));
    const open = el('button', 'lr-open');
    open.type = 'button';
    if (options.active) open.setAttribute('aria-current', 'true');
    if (options.label) open.setAttribute('aria-label', options.label);
    const main = el('span', 'lr-main');
    if (options.meta) main.append(el('small', '', options.meta));
    const title = el('strong');
    if (options.live) title.append(el('span', 'lc-live'));
    title.append(el('span', 't', options.title || ''));
    if (options.badge) title.append(el('span', `lc-badge${options.badge.kind ? ` ${options.badge.kind}` : ''}`, options.badge.text));
    main.append(title);
    if (options.status) main.append(el('span', `lr-status${options.statusKind ? ` ${options.statusKind}` : ''}`, options.status));
    open.append(main);
    if (options.right) {
      const time = el('time', '', options.right);
      if (options.rightTitle) time.title = options.rightTitle;
      open.append(time);
    }
    item.append(open);
    if (options.trailing && options.trailing.length) {
      const trail = el('span', 'lr-trail');
      trail.append(...options.trailing);
      item.append(trail);
    }
    if (options.chevron) {
      const chevron = el('span', 'lr-chev', '›');
      chevron.setAttribute('aria-hidden', 'true');
      item.append(chevron);
    }
    item.addEventListener('click', (event) => {
      if (event.target.closest('.lr-trail')) return;
      options.onOpen?.(event);
    });
    return item;
  }

  function empty(text) {
    return el('p', 'lc-empty', text);
  }

  // Replaces a list's rows; a row that had the keyboard focus keeps it.
  function render(container, rows, emptyMessage) {
    const focused = container.contains(document.activeElement) ? document.activeElement.closest('.lr')?.dataset.key : undefined;
    container.replaceChildren(...(rows.length ? rows : [empty(emptyMessage)]));
    if (focused !== undefined) {
      const again = [...container.querySelectorAll('.lr')].find((item) => item.dataset.key === focused);
      again?.querySelector('.lr-open')?.focus({preventScroll: true});
    }
  }

  function setFilterCount(button, count) {
    let badge = button.querySelector('i');
    if (!badge) {
      badge = el('i');
      button.append(badge);
    }
    badge.textContent = count ? String(count) : '';
    badge.hidden = !count;
    button.setAttribute('aria-label', count ? `${button.title} (${count} on)` : button.title);
  }

  function panelFor(button) {
    return document.getElementById(button.getAttribute('aria-controls'));
  }

  function setPanel(button, open) {
    const panel = panelFor(button);
    if (!panel) return;
    panel.hidden = !open;
    button.setAttribute('aria-expanded', String(open));
  }

  function closePanels(except) {
    for (const button of document.querySelectorAll('.lc-filter[aria-expanded="true"]')) {
      if (button !== except) setPanel(button, false);
    }
  }

  function setHidden(grid, hidden, focus = true) {
    grid.classList.toggle('collapsed', hidden);
    if (grid.dataset.list) {
      if (hidden) hiddenLists.add(grid.dataset.list);
      else hiddenLists.delete(grid.dataset.list);
    }
    if (hidden) closePanels();
    if (focus) grid.querySelector(hidden ? '[data-list-show]' : '[data-list-hide]')?.focus();
  }

  function isHidden(name) {
    return hiddenLists.has(name);
  }

  function onKeyDown(event) {
    if (event.key === 'Escape') {
      const open = document.querySelector('.lc-filter[aria-expanded="true"]');
      if (open) {
        setPanel(open, false);
        open.focus();
        event.preventDefault();
      }
      return;
    }
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    const list = event.target.closest?.('.lc');
    if (!list || event.target.closest('.lc-panel')) return;
    const search = list.querySelector('.lc-search > input');
    const rows = [...list.querySelectorAll('.lc-rows .lr-open')];
    const index = event.target === search ? -1 : rows.indexOf(event.target);
    if (event.target !== search && index < 0) return;
    const next = step(index, event.key === 'ArrowDown' ? 1 : -1, rows.length);
    const target = next < 0 ? search : rows[next];
    if (!target || target === event.target) return;
    event.preventDefault();
    target.focus();
    target.closest('.lr')?.scrollIntoView({block: 'nearest'});
  }

  function wire() {
    for (const grid of document.querySelectorAll('.co[data-list]')) {
      grid.classList.toggle('collapsed', hiddenLists.has(grid.dataset.list));
    }
    document.addEventListener('click', (event) => {
      const hide = event.target.closest('[data-list-hide]');
      const show = event.target.closest('[data-list-show]');
      const filter = event.target.closest('.lc-filter');
      if (hide) setHidden(hide.closest('.co'), true);
      else if (show) setHidden(show.closest('.co'), false);
      if (filter) {
        const open = filter.getAttribute('aria-expanded') !== 'true';
        closePanels(filter);
        setPanel(filter, open);
        if (open) panelFor(filter)?.querySelector('button, input, select')?.focus();
        return;
      }
      if (!event.target.closest('.lc-panel')) closePanels();
    });
    document.addEventListener('keydown', onKeyDown);
  }

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', wire);
    else wire();
    window.PhorminxList = {row, empty, render, matches, emptyText, setFilterCount, closePanels, setHidden, isHidden};
  }
  if (typeof module !== 'undefined') module.exports = {matches, emptyText, step};
})();
