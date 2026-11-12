// Home's cards, one per session tree, and the poll that refreshes them.

import { $, needsYouPill, sessionListEl, view } from './dom.js';
import { ago, showStatus } from './common.js';
import { openSession } from './history.js';
import { opened } from './session-view.js';
import { followCrew } from './crew.js';
import { home } from './screens.js';
import { memberAvatar, personaLabel } from './signal.js';
import { setBadge } from './device.js';

export { listedMember, refreshTrees, treeMembers, treeOf };

// One card per tree, newest first, as `GET /api/v1/trees` serves them.
let trees = [];

// The card of the tree that holds member `id`, or null.
function treeOf(id) {
  return trees.find((card) => card.members.some((member) => member.id === id)) || null;
}

function listedMember(id) {
  const card = treeOf(id);
  return card ? card.members.find((member) => member.id === id) : null;
}

// The members of the tree whose root is `rootId`, root first.
function treeMembers(rootId) {
  const card = trees.find((each) => each.root.id === rootId);
  return card ? card.members : [];
}

// The groups Home shows, in this order, by the group each card names.
const GROUPS = [
  ['needs_you', 'Needs you'],
  ['working', 'Working'],
  ['idle', 'Idle'],
];

// The working member whose newest activity is the tree's newest.
function newestWork(members) {
  let newest = null;
  for (const member of members) {
    if (member.status.state !== 'working' || member.status.since_ms == null) continue;
    if (!newest || member.status.since_ms > newest.status.since_ms) newest = member;
  }
  return newest;
}

function formatCost(cost) {
  return '$' + cost.toFixed(2);
}

// One card per tree: the crew's faces, what the tree is for, one line on what
// is happening now, its task progress, and where it runs and what it has cost.
// The now line takes the place of the state word: the card never shows both.
function sessionCard({ root, members, group, tasks, cost }) {
  const card = document.createElement('button');
  card.type = 'button';
  card.className = 'bs-session session-row' + (group === 'needs_you' ? ' is-needs-you' : '');
  card.dataset.session = root.id;
  if (opened && (opened.id === root.id || members.some((member) => member.id === opened.id))) {
    card.classList.add('is-selected');
  }
  const top = document.createElement('div');
  top.className = 'bs-session__top';
  const faces = document.createElement('div');
  faces.className = 'bs-avatars';
  for (const member of members.slice(0, 4)) faces.appendChild(memberAvatar(member, 'sm'));
  top.appendChild(faces);
  const title = document.createElement('div');
  title.className = 'bs-session__title';
  title.textContent = root.summary || root.node + ' / ' + root.dir;
  top.appendChild(title);
  card.appendChild(top);

  if (group === 'needs_you') {
    const now = document.createElement('div');
    now.className = 'bs-session__now is-ask';
    const text = document.createElement('span');
    text.textContent = '! ' + personaLabel(root.persona) + ' asks you';
    now.appendChild(text);
    card.appendChild(now);
  } else if (group === 'working') {
    const busy = newestWork(members);
    if (busy) {
      const now = document.createElement('div');
      now.className = 'bs-session__now';
      now.appendChild(memberAvatar(busy, 'xs'));
      const text = document.createElement('span');
      text.textContent = busy.name + ' is ' + busy.status.caption;
      now.appendChild(text);
      card.appendChild(now);
    }
  }
  if (tasks.total > 0) {
    const bar = document.createElement('div');
    bar.className = 'bs-progress';
    bar.setAttribute('aria-label', tasks.done + ' of ' + tasks.total + ' tasks done');
    for (const [className, count] of [['is-done', tasks.done], ['is-doing', tasks.in_progress]]) {
      if (!count) continue;
      const part = document.createElement('i');
      part.className = className;
      part.style.width = (100 * count / tasks.total) + '%';
      bar.appendChild(part);
    }
    card.appendChild(bar);
  }
  const meta = document.createElement('div');
  meta.className = 'bs-session__meta';
  const parts = [];
  if (tasks.total > 0) parts.push(tasks.done + ' of ' + tasks.total + ' tasks');
  if (group === 'idle') parts.push(ago(root.created_at_secs));
  parts.push(root.node);
  if (root.summary) parts.push(root.dir.split('/').filter(Boolean).pop() || root.dir);
  if (cost > 0) parts.push(formatCost(cost));
  for (const part of parts) {
    const span = document.createElement('span');
    span.textContent = part;
    meta.appendChild(span);
  }
  card.appendChild(meta);
  card.addEventListener('click', () => openSession(root.id));
  return card;
}

function renderTrees() {
  sessionListEl.textContent = '';
  sessionListEl.hidden = false;
  if (trees.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'empty bs-empty';
    empty.textContent = 'No sessions yet. Start one with New.';
    sessionListEl.appendChild(empty);
    return;
  }
  for (const [key, label] of GROUPS) {
    const cards = trees.filter((card) => card.group === key);
    if (!cards.length) continue;
    const heading = document.createElement('div');
    heading.className = 'bs-label session-group';
    heading.textContent = label + ' · ' + cards.length;
    sessionListEl.appendChild(heading);
    for (const card of cards) sessionListEl.appendChild(sessionCard(card));
  }
}

// The newest list the control plane served, kept on the device so a pane
// that opens while the control plane cannot be reached still shows it.
const KEPT_LIST = 'bosun.trees';
const offlineEl = $('offline');

function keepList(text) {
  try {
    localStorage.setItem(KEPT_LIST, JSON.stringify({ at_ms: Date.now(), text }));
    // The list an earlier build kept, in another shape.
    localStorage.removeItem('bosun.sessions');
  } catch (error) {
    // A browser that keeps nothing shows no list until it can reach the
    // control plane.
  }
}

// Shows the kept list, when the pane has drawn no list yet, and says that
// the control plane cannot be reached.
function showUnreachable() {
  let kept = null;
  let keptTrees = null;
  try {
    kept = JSON.parse(localStorage.getItem(KEPT_LIST) || 'null');
    keptTrees = kept && JSON.parse(kept.text);
  } catch (error) {
    kept = null;
  }
  let note = 'Cannot reach the control plane.';
  if (keptTrees && sessionListEl.hidden) {
    trees = keptTrees;
    renderTrees();
  }
  if (kept && !sessionListEl.hidden) {
    const at = new Date(kept.at_ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    note += ' The list is from ' + at + '.';
  }
  offlineEl.textContent = note;
  offlineEl.hidden = false;
}

let treesFetching = false;
// While a session screen covers Home, the cards feed only the pill and the
// app badge: the screen draws its crew from the crew stream.
async function refreshTrees() {
  if (treesFetching) return;
  treesFetching = true;
  let response;
  try {
    response = await fetch('/api/v1/trees');
  } catch (error) {
    // fetch rejects only when no answer came: the control plane or the
    // network is down.
    showUnreachable();
    treesFetching = false;
    return;
  }
  try {
    if (!response.ok) throw new Error('HTTP ' + response.status);
    const text = await response.text();
    trees = JSON.parse(text);
    keepList(text);
    offlineEl.hidden = true;
    if (view.hidden || !home.hidden) renderTrees();
    updateNeedsYouPill();
    // The pill sits above an open session's views and changes their height.
    followCrew();
    setBadge(trees.filter((card) => card.group === 'needs_you').length);
  } catch (error) {
    showStatus('sessions: ' + error.message);
  } finally {
    treesFetching = false;
  }
}

// The pill above the view tabs that names other trees that need the reader.
function updateNeedsYouPill() {
  if (!needsYouPill) return;
  const openTree = opened ? treeOf(opened.id) : null;
  const openRootId = openTree ? openTree.root.id : opened ? opened.id : null;
  const count = trees.filter((card) => card.group === 'needs_you' && card.root.id !== openRootId).length;
  if (count > 0) {
    needsYouPill.hidden = false;
    const label = ' ' + count + ' session' + (count !== 1 ? 's' : '')
      + ' need' + (count === 1 ? 's' : '') + ' you';
    // The first child is the bell icon (prepended by main.js). Replace the
    // text node that follows it, or append one.
    for (const child of needsYouPill.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        child.textContent = label;
        return;
      }
    }
    needsYouPill.appendChild(document.createTextNode(label));
  } else {
    needsYouPill.hidden = true;
  }
}

// Tap the pill to go home: the \"Needs you\" group is at the top there.
needsYouPill.addEventListener('click', () => history.back());
