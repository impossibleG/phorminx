// Messages compose box: the text column grows with the message up to six
// lines, then scrolls; the count under it shows how much room is left.
// The logic is pure and shared with messages-compose.test.js.
(function () {
  'use strict';

  const MAX_LINES = 6;

  const ComposeLogic = {
    MAX_LINES,
    /** The textarea's height in px: at least `minHeight`, at most six lines. */
    fitHeight(contentHeight, lineHeight, padding, minHeight = 0) {
      const most = Math.ceil(MAX_LINES * lineHeight + padding);
      return Math.max(minHeight, Math.min(Math.ceil(contentHeight), most));
    },
    /** Whether the text is taller than six lines and must scroll. */
    overflows(contentHeight, lineHeight, padding) {
      return contentHeight > MAX_LINES * lineHeight + padding + 1;
    },
    countText(length, max) { return `${length} / ${max}`; },
  };

  window.ComposeLogic = ComposeLogic;
  if (typeof document === 'undefined') return;

  const text = document.getElementById('messaging-text');
  const count = document.getElementById('messaging-count');
  if (!text) return;

  function fit() {
    const style = getComputedStyle(text);
    const lineHeight = parseFloat(style.lineHeight) || 19;
    const padding = (parseFloat(style.paddingTop) || 0) + (parseFloat(style.paddingBottom) || 0);
    // The buttons column sets the box's least height; the text fills it.
    const least = text.parentElement.querySelector('.messaging-compose-buttons')?.offsetHeight || 0;
    text.style.height = '0px';
    const content = text.scrollHeight;
    text.style.height = `${ComposeLogic.fitHeight(content, lineHeight, padding, least)}px`;
    text.style.overflowY = ComposeLogic.overflows(content, lineHeight, padding) ? 'auto' : 'hidden';
    if (count) count.textContent = ComposeLogic.countText(text.value.length, Number(text.maxLength) || 4000);
  }

  text.addEventListener('input', fit);
  // Sending clears the field from code; catch that and any other value set.
  const own = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value');
  Object.defineProperty(text, 'value', {
    get() { return own.get.call(this); },
    set(value) { own.set.call(this, value); fit(); },
  });
  // Refit when the box gets narrower or wider (window, details panel).
  let width = 0;
  new ResizeObserver((entries) => {
    const next = Math.round(entries[0].contentRect.width);
    if (next !== width) { width = next; fit(); }
  }).observe(text.parentElement);
  fit();
})();
