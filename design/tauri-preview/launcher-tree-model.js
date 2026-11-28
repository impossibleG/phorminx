// Pure helpers for the Launcher page: walking the tree the app returns
// (launcher_tree_get), the places an entry may move to, and the rows the
// launcher shows for a panel. The rules themselves are checked in the app;
// these only decide what the page offers.
(function (global) {
  'use strict';

  const pathKey = (path) => path.join('.');
  const isPrefix = (prefix, path) => prefix.length <= path.length && prefix.every((digit, i) => path[i] === digit);

  /// Every node in the page, depth first.
  function nodes(page) {
    const out = [];
    const walk = (node) => {
      out.push(node);
      for (const child of node.children ?? []) walk(child);
    };
    for (const slot of page.slots ?? []) if (slot.node) walk(slot.node);
    return out;
  }

  function findNode(page, path) {
    return nodes(page).find((node) => pathKey(node.path) === pathKey(path)) ?? null;
  }

  /// Levels of groups in a node (0 for an action).
  function groupLevels(node) {
    if (node.kind !== 'group') return 0;
    return 1 + Math.max(0, ...(node.children ?? []).map(groupLevels));
  }

  /// Free main-panel keys: no entry and not used by anything else.
  function freeRoot(page) {
    return (page.slots ?? []).filter((slot) => !slot.node && !slot.usedBy).map((slot) => slot.digit);
  }

  /// Free keys where a new entry can go: the main panel for [], else a group.
  function freeDigits(page, parent) {
    if (!parent.length) return freeRoot(page);
    const group = findNode(page, parent);
    return group?.kind === 'group' ? group.freeDigits : [];
  }

  /// "Work › Tools" for a group path.
  function breadcrumb(page, path) {
    const names = [];
    for (let end = 1; end <= path.length; end += 1) {
      const node = findNode(page, path.slice(0, end));
      if (node?.kind === 'group') names.push(node.name);
    }
    return names.join(' › ');
  }

  /// Places the entry at `path` may move to: the main panel and every group
  /// with a free key that is not the entry itself, inside it, or its current
  /// group, and that keeps groups within the depth limit.
  function moveTargets(page, path) {
    const node = findNode(page, path);
    if (!node) return [];
    const parent = path.slice(0, -1);
    const levels = groupLevels(node);
    const targets = [];
    if (parent.length && freeRoot(page).length) targets.push({path: [], label: 'Main panel'});
    for (const group of nodes(page)) {
      if (group.kind !== 'group') continue;
      if (isPrefix(path, group.path)) continue;
      if (pathKey(group.path) === pathKey(parent)) continue;
      if (!group.freeDigits.length) continue;
      if (group.level + levels > page.maxDepth) continue;
      targets.push({path: group.path, label: `Key ${group.path.join(' › ')}: ${breadcrumb(page, group.path)}`});
    }
    return targets;
  }

  /// Rows the launcher shows for the group at `path`, or for the main panel
  /// with []: [{key, label, dimmed, group}].
  function panelRows(page, path) {
    if (!path.length) {
      const rows = [{key: 1, label: 'Dictate'}, {key: 2, label: 'Start meeting'}];
      for (const slot of page.slots ?? []) {
        if (slot.usedBy) rows.push({key: slot.digit, label: slot.usedBy});
        else if (slot.node) rows.push(row(slot.node));
      }
      rows.push({key: 0, label: 'Give feedback'});
      return rows;
    }
    const group = findNode(page, path);
    return group?.kind === 'group' ? group.children.map(row) : [];
  }

  function row(node) {
    if (node.kind === 'group') return {key: node.digit, label: `${node.name} ›`, group: true, path: node.path};
    return {key: node.digit, label: node.reason ? `${node.name} (${node.reason})` : node.name, dimmed: Boolean(node.reason)};
  }

  const api = {pathKey, nodes, findNode, groupLevels, freeRoot, freeDigits, breadcrumb, moveTargets, panelRows};
  global.PhorminxLauncherTree = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);
