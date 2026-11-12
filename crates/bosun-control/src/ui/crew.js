// The crew: every session in the open session's tree, as the control plane
// builds it and serves it on one stream. The reader talks to the lead, the
// tree's root, and the lead runs the crew. Chat draws the lead's thread, Crew
// draws the chain of command and the flow of orders, reports and questions
// between agents, a member's screen draws one agent's own thread, and Tasks
// and Files draw what the whole crew does. The Log view is the open session's
// own transcript, which session-view.js draws.
//
// Each frame of the stream carries the complete current value of what it
// names, and the crew object here replaces its copy. Nothing is computed from
// earlier frames except a member's live paragraph, which adds up its deltas.

import { $, input, view } from './dom.js';
import { ago, showStatus } from './common.js';
import { closeSession, opened, updateHeader } from './session-view.js';
import { closeMember, markListEntry, openMember, openTreeAt } from './history.js';
import { renderMarkdown } from './markdown.js';
import { avatar, flag, icon, personaLabel } from './signal.js';
import { scheduleAskSync } from './composer.js';
import { closeMemberLog, followMemberLog } from './member-log.js';
import { setView } from './views.js';
import { follow } from './scroll.js';

export {
  closeCrew,
  followCrew,
  hideMember,
  openCrew,
  openQuestion,
  personaChipContent,
  showMember,
  shownMember,
};

const crewBar = $('crew-bar');
const crewBarFaces = $('crew-bar-faces');
const crewBarText = $('crew-bar-text');
const chatDot = $('chat-dot');
const chatList = $('chat-list');
const chatView = $('chat-view');
const crewTree = $('crew-tree');
const crewCount = $('crew-count');
const flowChips = $('flow-chips');
const flowList = $('flow-list');
const memberView = $('member-view');
const memberFace = $('member-face');
const memberTitle = $('member-title');
const memberSub = $('member-sub');
const memberScroll = $('member-scroll');
const memberThread = $('member-thread');
const memberCrew = $('member-crew');
const memberFootText = $('member-foot-text');
const btnAskLead = $('btn-ask-lead');
const btnMemberBack = $('btn-member-back');
const tasksList = $('tasks-list');
const tasksProgress = $('tasks-progress');
const tasksCount = $('tasks-count');
const filesNow = $('files-now');
const filesList = $('files-list');
const filesCount = $('files-count');

// How many items a thread keeps on screen. The store holds everything, and the
// Log reads it back; a thread is the recent conversation.
const MAX_THREAD_ITEMS = 600;
// The control plane's caps on a crew's items and files, so a long connection
// holds no more than a snapshot would.
const MAX_ITEMS = 5000;
const MAX_FILES = 500;
// How many diff lines a chat card shows before the reader taps for the rest.
const CARD_LINES = 6;
// How many orders, reports and questions Flow draws.
const FLOW_ROWS = 80;

// The Flow filter the reader chose, kept across sessions for this page load.
let flowFilter = 'all';

// ---- The crew's members ----

function memberOf(crew, id) {
  return crew.members.find((member) => member.id === id) || null;
}

function nameOf(crew, id) {
  const member = memberOf(crew, id);
  return member ? member.name : String(id || '').slice(0, 8);
}

// The ring a member's face and pill show, in the stylesheet's names.
function ringOf(member) {
  if (!member) return null;
  return member.status.state === 'needs_you' ? 'needs-you' : member.status.state;
}

// The face a member shows: the picture or the robot its avatar names.
function avatarOf(crew, id, size, state) {
  const member = memberOf(crew, id);
  if (!member) return avatar({ seed: id, size });
  return avatar({
    seed: member.avatar.seed,
    persona: member.persona,
    state,
    size,
    src: member.avatar.picture_url,
  });
}

function pill(state, word) {
  const el = document.createElement('span');
  el.className = 'bs-status';
  el.dataset.state = state;
  el.textContent = word;
  return el;
}

function statePill(member) {
  const ring = ringOf(member);
  return pill(ring === 'idle' && member.status.word === 'done' ? 'done' : ring, member.status.word);
}

// The members under `id`, in the order they were created. A member whose
// parent the crew no longer holds stays in the tree under the root.
function childrenOf(members, id, rootId) {
  const known = new Set(members.map((member) => member.id));
  return members.filter((member) =>
    member.id !== rootId
    && (member.parent_id === id || (id === rootId && !known.has(member.parent_id)))
  );
}

// The names from the root down to `id`: "Lead › Builder". The walk stops after
// as many steps as the crew has members.
function pathNames(crew, id) {
  const names = [];
  let member = memberOf(crew, id);
  names.unshift(nameOf(crew, id));
  while (member && member.parent_id && member.id !== crew.rootId && names.length <= crew.members.length) {
    names.unshift(nameOf(crew, member.parent_id));
    member = memberOf(crew, member.parent_id);
  }
  return names;
}

// What a crew screen draws from member to member: names, faces and the shape
// of the tree. A change to any of these redraws the threads.
function membersLook(members) {
  return members
    .map((member) => [member.id, member.name, member.persona, member.parent_id,
      member.avatar.seed, member.avatar.picture_url].join(':'))
    .join('|');
}

// ---- Opening and closing ----

// A thread draws one member's items into `list`: Chat is the root's thread,
// and a member's screen is that member's.
function newThread(list, scroller, memberId) {
  return {
    list,
    scroller,
    memberId,
    // The post a post by the same author joins, and the Orders card the next
    // order joins.
    last: null,
    orders: null,
    // The element each item drew, by item id, which a newer copy replaces.
    pieces: new Map(),
    // Each child's question line, by child: a question the member passes on
    // to the reader replaces it.
    askLines: new Map(),
    // The member's live paragraph.
    live: null,
    // Whether the thread follows its newest item.
    stick: true,
  };
}

function newCrew(rootId) {
  return {
    rootId,
    es: null,
    // The crew as the stream's frames give it.
    members: [],
    look: '',
    items: new Map(),
    tasks: [],
    files: [],
    now: null,
    question: null,
    // Each member's live paragraph, by member id.
    live: new Map(),
    chat: newThread(chatList, chatView, rootId),
    // The open member screen's thread, or null.
    member: null,
    renderTimer: null,
  };
}

// Follows the tree session `id` belongs to on one stream. The crew's view
// state lives on the open session, so closing the session drops it.
function openCrew(s, id) {
  const crew = newCrew(id);
  s.crew = crew;
  clearViews();
  renderTasks(crew);
  renderFiles(crew);
  crew.es = new EventSource('/api/v1/sessions/' + encodeURIComponent(id) + '/crew/stream');
  for (const [name, apply] of Object.entries(FRAMES)) {
    crew.es.addEventListener(name, (event) => {
      if (opened !== s || s.crew !== crew) return;
      try {
        apply(s, crew, JSON.parse(event.data));
      } catch (error) {
        showStatus('crew: ' + error.message);
      }
    });
  }
  crew.es.onerror = () => {
    if (opened === s && s.crew === crew) showStatus('crew: stream lost, reconnecting');
  };
}

function closeCrew(s) {
  if (s && s.crew) {
    if (s.crew.es) s.crew.es.close();
    window.clearTimeout(s.crew.renderTimer);
    s.crew = null;
  }
  hideMember();
  clearViews();
}

function clearViews() {
  crewBar.hidden = true;
  crewBarFaces.textContent = '';
  chatList.textContent = '';
  crewTree.textContent = '';
  flowList.textContent = '';
  tasksList.textContent = '';
  filesList.textContent = '';
  filesNow.textContent = '';
}

// The root's open question to the reader, as its thread item, or null.
function openQuestion(s) {
  const crew = s && s.crew;
  if (!crew || !crew.question) return null;
  const item = crew.items.get(crew.question.item_id);
  return item && item.type === 'question' && item.answer == null ? item : null;
}

// ---- The crew stream ----

function addItem(crew, item) {
  crew.items.set(item.id, item);
  if (crew.items.size > MAX_ITEMS) crew.items.delete(crew.items.keys().next().value);
}

function threadsOf(crew) {
  return crew.member ? [crew.chat, crew.member] : [crew.chat];
}

const FRAMES = {
  snapshot(s, crew, view) {
    // A child's id opens its tree: the root's session with the child's
    // screen over it.
    if (view.root_id !== s.id) {
      openTreeAt(view.root_id, s.id);
      return;
    }
    crew.rootId = view.root_id;
    crew.members = view.members;
    crew.look = membersLook(view.members);
    crew.items = new Map();
    for (const item of view.items) addItem(crew, item);
    crew.tasks = view.tasks;
    crew.files = view.files;
    crew.now = view.now;
    crew.question = view.question;
    crew.live = new Map();
    for (const thread of threadsOf(crew)) drawThread(crew, thread);
    if (s.memberId && !crew.member) buildMember(crew, s.memberId);
    renderMembers(crew);
    renderTasks(crew);
    renderFiles(crew);
    scheduleAskSync();
  },
  members(s, crew, members) {
    const earlier = crew.members;
    crew.members = members;
    // A delta can arrive before the frame that shows its member working, so
    // only a member that stops working, or leaves, loses its paragraph.
    const working = (list, id) => list.some((m) => m.id === id && m.status.state === 'working');
    for (const id of [...crew.live.keys()]) {
      const member = memberOf(crew, id);
      if (member && (working(members, id) || !working(earlier, id))) continue;
      crew.live.delete(id);
      for (const thread of threadsOf(crew)) if (thread.memberId === id) removeLive(thread);
    }
    const look = membersLook(members);
    if (look !== crew.look) {
      crew.look = look;
      for (const thread of threadsOf(crew)) drawThread(crew, thread);
    } else {
      for (const thread of threadsOf(crew)) refreshOrders(crew, thread);
    }
    renderMembers(crew);
    renderTasks(crew);
    renderFiles(crew);
  },
  item(s, crew, item) {
    if (item.type === 'text') crew.live.delete(item.author);
    addItem(crew, item);
    for (const thread of threadsOf(crew)) {
      if (item.threads.includes(thread.memberId)) placeItem(crew, thread, item);
    }
    scheduleRender(crew);
    if (crew.question && crew.question.item_id === item.id) scheduleAskSync();
  },
  tasks(s, crew, tasks) {
    crew.tasks = tasks;
    renderTasks(crew);
  },
  file(s, crew, file) {
    crew.files = [file, ...crew.files.filter((each) => each.path !== file.path)].slice(0, MAX_FILES);
    renderFiles(crew);
  },
  now(s, crew, now) {
    crew.now = now;
    renderNow(crew);
  },
  question(s, crew, question) {
    crew.question = question;
    chatDot.hidden = !question;
    scheduleAskSync();
  },
  delta(s, crew, { member, text }) {
    crew.live.set(member, (crew.live.get(member) || '') + text);
    for (const thread of threadsOf(crew)) if (thread.memberId === member) drawLive(crew, thread);
  },
  ended(s) {
    showStatus('session ' + s.id + ' ended');
    markListEntry();
    closeSession();
  },
};

// Items arrive many times a second while a crew works, so the views that list
// them redraw once per burst.
function scheduleRender(crew) {
  if (crew.renderTimer) return;
  crew.renderTimer = window.setTimeout(() => {
    crew.renderTimer = null;
    if (opened && opened.crew === crew) renderMembers(crew);
  }, 0);
}

// Redraws everything that names members' states.
function renderMembers(crew) {
  const root = memberOf(crew, crew.rootId);
  if (root) updateHeader(root);
  renderBar(crew);
  renderTree(crew);
  renderFlow(crew);
  if (crew.member) renderMemberHead(crew, crew.member.memberId);
  chatDot.hidden = !crew.question;
  followCrew();
}

// The header's label and the crew bar change height as members change, which
// moves the bottom of the transcript and the threads; a reader at the newest
// line stays there.
function followCrew() {
  follow();
  const crew = opened && opened.crew;
  if (!crew) return;
  for (const thread of threadsOf(crew)) followThread(thread);
}

// The crew bar under the header of Chat: the children's faces and who works
// or asks the reader. A tap opens Crew.
function renderBar(crew) {
  const children = crew.members.filter((member) => member.id !== crew.rootId);
  crewBar.hidden = children.length === 0;
  crewBarFaces.textContent = '';
  crewBarText.textContent = '';
  if (!children.length) return;
  for (const child of children.slice(0, 5)) crewBarFaces.appendChild(avatarOf(crew, child.id, 'xs'));
  const working = children.filter((child) => child.status.state === 'working').length;
  const asking = children.filter((child) => child.status.state === 'needs_you').length;
  const parts = [];
  if (working) parts.push(document.createTextNode(working + ' working'));
  if (asking) {
    const ask = document.createElement('span');
    ask.className = 'crew-bar__ask';
    ask.textContent = asking + ' asks you';
    parts.push(ask);
  }
  if (!parts.length) parts.push(document.createTextNode(children.length + (children.length === 1 ? ' agent' : ' agents')));
  parts.forEach((part, index) => {
    if (index) crewBarText.appendChild(document.createTextNode(' · '));
    crewBarText.appendChild(part);
  });
}

crewBar.addEventListener('click', () => setView('crew'));

// ---- Crew: the chain of command ----

function renderTree(crew) {
  const members = crew.members;
  crewTree.textContent = '';
  crewCount.textContent = members.length > 1 ? 'crew of ' + members.length : '';
  const root = memberOf(crew, crew.rootId);
  if (!root) return;
  const you = document.createElement('div');
  you.className = 'tree-node';
  const youRow = document.createElement('div');
  youRow.className = 'tree-you';
  const badge = document.createElement('span');
  badge.className = 'you-badge';
  badge.textContent = 'You';
  youRow.appendChild(badge);
  const youText = document.createElement('span');
  youText.className = 'tree-you__text';
  youText.textContent = 'You give orders to ' + root.name + ' only.';
  youRow.appendChild(youText);
  you.appendChild(youRow);
  const kids = document.createElement('div');
  kids.className = 'tree-kids';
  kids.appendChild(treeNode(crew, root));
  you.appendChild(kids);
  crewTree.appendChild(you);
}

function treeNode(crew, member) {
  const node = document.createElement('div');
  node.className = 'tree-node';
  const row = document.createElement('button');
  row.type = 'button';
  row.className = 'tree-row';
  row.dataset.member = member.id;
  row.appendChild(avatarOf(crew, member.id, 'md', ringOf(member)));
  const body = document.createElement('span');
  body.className = 'tree-row__body';
  const head = document.createElement('span');
  head.className = 'tree-row__head';
  const name = document.createElement('span');
  name.className = 'tree-row__name';
  name.textContent = member.name;
  head.appendChild(name);
  head.appendChild(statePill(member));
  body.appendChild(head);
  const now = document.createElement('span');
  now.className = 'tree-row__line';
  now.textContent = member.status.caption;
  body.appendChild(now);
  if (member.latest) {
    const line = document.createElement('span');
    line.className = 'tree-row__line';
    const kind = document.createElement('b');
    kind.textContent = FLOW_WORDS[member.latest.kind];
    line.appendChild(kind);
    line.appendChild(document.createTextNode(' · ' + member.latest.text));
    body.appendChild(line);
  }
  row.appendChild(body);
  // The root's thread is Chat, so its node opens its Log.
  row.addEventListener('click', () => {
    if (member.id === crew.rootId) setView('log');
    else openMember(member.id);
  });
  node.appendChild(row);
  const children = childrenOf(crew.members, member.id, crew.rootId);
  if (children.length) {
    const kids = document.createElement('div');
    kids.className = 'tree-kids';
    for (const child of children) kids.appendChild(treeNode(crew, child));
    node.appendChild(kids);
  }
  return node;
}

// ---- Crew: the flow ----

const FLOW_WORDS = {
  order: 'Order',
  report: 'Report',
  ask: 'Asked',
  failure: 'Failed',
  question: 'Question',
  answer: 'Answer',
};

const FLOW_KINDS = {
  all: null,
  order: ['order'],
  report: ['report', 'failure'],
  question: ['ask', 'question', 'answer'],
};

// What kind of exchange an item with a flow is.
function flowKind(item) {
  switch (item.type) {
    case 'report': return item.kind;
    case 'question': return 'question';
    case 'answer': return 'answer';
    default: return 'order';
  }
}

function itemText(item) {
  return item.type === 'question' ? item.message : item.text || '';
}

// Flow is the items that pass between two parties, newest first.
function renderFlow(crew) {
  for (const chip of flowChips.querySelectorAll('[data-flow]')) {
    chip.setAttribute('aria-pressed', String(chip.dataset.flow === flowFilter));
  }
  flowList.textContent = '';
  const kinds = FLOW_KINDS[flowFilter];
  const items = [...crew.items.values()];
  const shown = [];
  for (let i = items.length - 1; i >= 0 && shown.length < FLOW_ROWS; i--) {
    const item = items[i];
    if (item.from && item.to && (!kinds || kinds.includes(flowKind(item)))) shown.push(item);
  }
  if (!shown.length) {
    flowList.appendChild(emptyNote('No orders or reports yet.'));
    return;
  }
  for (const item of shown) flowList.appendChild(flowRow(crew, item));
}

function flowRow(crew, item) {
  const kind = flowKind(item);
  const row = document.createElement('button');
  row.type = 'button';
  row.className = 'flow-row';
  row.dataset.kind = kind;
  const time = document.createElement('span');
  time.className = 'flow-row__time';
  time.textContent = clockTime(item.at_ms);
  row.appendChild(time);
  const faces = document.createElement('span');
  faces.className = 'flow-row__faces';
  faces.appendChild(partyFace(crew, item.from));
  const arrow = document.createElement('span');
  arrow.className = 'flow-row__to';
  arrow.textContent = '›';
  arrow.setAttribute('aria-label', 'to');
  faces.appendChild(arrow);
  faces.appendChild(partyFace(crew, item.to));
  row.appendChild(faces);
  const body = document.createElement('span');
  body.className = 'flow-row__body';
  const head = document.createElement('span');
  head.className = 'flow-row__head';
  const word = document.createElement('b');
  word.textContent = FLOW_WORDS[kind];
  head.appendChild(word);
  head.appendChild(document.createTextNode(' ' + partyName(crew, item.from) + ' › ' + partyName(crew, item.to)));
  body.appendChild(head);
  const text = document.createElement('span');
  text.className = 'flow-row__text';
  text.textContent = firstLine(itemText(item));
  body.appendChild(text);
  row.appendChild(body);
  // A tap opens the agent the item is about: the child, not the reader or
  // the root.
  const target = [item.from, item.to]
    .find((party) => party.kind === 'member' && party.id !== crew.rootId);
  row.addEventListener('click', () => {
    if (target) openMember(target.id);
  });
  return row;
}

function partyFace(crew, party) {
  if (party.kind === 'you') {
    const badge = document.createElement('span');
    badge.className = 'you-badge you-badge--xs';
    badge.textContent = 'You';
    return badge;
  }
  if (party.kind === 'persona') return personaFace(party, 'xs');
  return avatarOf(crew, party.id, 'xs');
}

// The face of a persona a spawn names before its child exists.
function personaFace(party, size) {
  return avatar({ seed: party.avatar.seed, persona: party.name, size, src: party.avatar.picture_url });
}

function partyName(crew, party) {
  if (party.kind === 'you') return 'You';
  if (party.kind === 'persona') return personaLabel(party.name) || 'Agent';
  return nameOf(crew, party.id);
}

for (const chip of flowChips.querySelectorAll('[data-flow]')) {
  chip.addEventListener('click', () => {
    flowFilter = chip.dataset.flow;
    if (opened && opened.crew) renderFlow(opened.crew);
  });
}

function firstLine(text) {
  return String(text || '').split('\n').map((line) => line.trim()).find((line) => line) || '';
}

// ---- A crew member's screen ----

function shownMember() {
  return opened ? opened.memberId || null : null;
}

// Shows `id`'s screen over the open session. The root's thread is Chat, so a
// screen for the root opens the root's Log instead.
function showMember(id) {
  const s = opened;
  if (!s) return;
  const rootId = s.crew ? s.crew.rootId : s.id;
  if (id === rootId) {
    hideMember();
    setView('log');
    return;
  }
  if (s.memberId === id && s.crew && s.crew.member) return;
  s.memberId = id;
  if (s.crew) buildMember(s.crew, id);
}

function buildMember(crew, id) {
  closeMemberLog();
  memberCrew.textContent = '';
  crew.member = newThread(memberThread, memberScroll, id);
  drawThread(crew, crew.member);
  setMemberView('thread');
  view.dataset.member = id;
  memberView.hidden = false;
  renderMemberHead(crew, id);
  followThread(crew.member);
}

function hideMember() {
  if (opened) {
    opened.memberId = null;
    if (opened.crew) opened.crew.member = null;
  }
  closeMemberLog();
  delete view.dataset.member;
  memberView.hidden = true;
  memberThread.textContent = '';
  memberCrew.textContent = '';
}

function renderMemberHead(crew, id) {
  const member = memberOf(crew, id);
  memberFace.textContent = '';
  memberFace.appendChild(avatarOf(crew, id, 'md', ringOf(member)));
  const name = nameOf(crew, id);
  memberTitle.textContent = name;
  memberSub.textContent = [pathNames(crew, id).join(' › '), member && member.status.word, member && member.node]
    .filter(Boolean)
    .join(' · ');
  const parent = member && member.parent_id ? nameOf(crew, member.parent_id) : null;
  const lead = nameOf(crew, crew.rootId);
  memberFootText.textContent = parent
    ? name + ' takes orders from ' + parent + '. To change its work, tell ' + lead + '.'
    : '';
  btnAskLead.textContent = 'Ask ' + lead;
  memberCrew.textContent = '';
  const children = childrenOf(crew.members, id, crew.rootId);
  if (!children.length) return;
  const label = document.createElement('div');
  label.className = 'bs-label';
  label.textContent = name + '’s crew';
  memberCrew.appendChild(label);
  for (const child of children) {
    memberCrew.appendChild(memberRow(crew, child, child.latest ? child.latest.text : ''));
  }
}

// A row naming a member: its face, its name, a line of text and its state.
// A tap opens its screen.
function memberRow(crew, member, text) {
  const row = document.createElement('button');
  row.type = 'button';
  row.className = 'bs-order';
  row.dataset.member = member.id;
  row.appendChild(avatarOf(crew, member.id, 'sm'));
  const body = document.createElement('span');
  body.className = 'bs-order__body';
  const name = document.createElement('span');
  name.className = 'bs-order__name';
  name.textContent = member.name;
  body.appendChild(name);
  const line = document.createElement('span');
  line.className = 'bs-order__text';
  line.textContent = text;
  body.appendChild(line);
  row.appendChild(body);
  row.appendChild(statePill(member));
  row.addEventListener('click', () => openMember(member.id));
  return row;
}

function setMemberView(name) {
  memberView.dataset.memberView = name;
  for (const chip of memberView.querySelectorAll('.member-switch [data-member-view]')) {
    chip.setAttribute('aria-pressed', String(chip.dataset.memberView === name));
  }
  if (name === 'log' && opened && opened.memberId) followMemberLog(opened.memberId);
  else closeMemberLog();
}

for (const chip of memberView.querySelectorAll('.member-switch [data-member-view]')) {
  chip.addEventListener('click', () => setMemberView(chip.dataset.memberView));
}

btnMemberBack.addEventListener('click', () => closeMember());

// The reader steers a child only through the lead: the button opens Chat with
// the child named in the message box.
btnAskLead.addEventListener('click', () => {
  const crew = opened && opened.crew;
  const id = shownMember();
  if (!crew || !id) return;
  const name = nameOf(crew, id);
  closeMember();
  setView('chat');
  if (!input.value.trim()) input.value = 'About ' + name + ': ';
  input.focus();
  input.setSelectionRange(input.value.length, input.value.length);
});

// ---- Threads ----

function clockTime(atMs) {
  if (atMs == null) return '';
  return new Date(atMs).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
}

// Draws every item of the thread's member from the crew, oldest first.
function drawThread(crew, thread) {
  thread.list.textContent = '';
  thread.last = null;
  thread.orders = null;
  thread.pieces = new Map();
  thread.askLines = new Map();
  thread.live = null;
  for (const item of crew.items.values()) {
    if (item.threads.includes(thread.memberId)) placeItem(crew, thread, item);
  }
  drawLive(crew, thread);
  thread.stick = true;
  followThread(thread);
}

// Adds an item to a thread, or replaces the element an earlier copy of it
// drew.
function placeItem(crew, thread, item) {
  const old = thread.pieces.get(item.id);
  if (old) {
    const piece = replacement(crew, thread, item, old);
    if (piece) {
      old.replaceWith(piece);
      thread.pieces.set(item.id, piece);
    }
    return;
  }
  const piece = drawItem(crew, thread, item);
  if (piece) thread.pieces.set(item.id, piece);
  followThread(thread);
}

// The element that takes an earlier copy's place. A post's body, an order's
// row and a whole line are each replaced where they stand, and a card the
// reader opened stays open.
function replacement(crew, thread, item, old) {
  switch (item.type) {
    case 'text': return markdown(item.text);
    case 'received':
      return thread.memberId === crew.rootId ? yourMessage(item.text, item.at_ms) : markdown(item.text);
    case 'tools': return foldLine(item, !old.querySelector('.bs-activity__calls').hidden);
    case 'diff': return diffCard(item, old.dataset.open === 'true');
    case 'order': return orderRow(crew, item);
    case 'question':
      return thread.memberId === crew.rootId ? askCard(crew, item) : childAsk(item);
    case 'report': return reportLine(crew, item);
    default: return null;
  }
}

// Draws one item of the member a thread draws. Chat is the root's thread: the
// reader's messages, the root's text, file changes and questions, its orders
// as cards and its children's reports as lines. A child's thread draws its
// parent's orders as posts by the parent. Everything else is in the Log.
function drawItem(crew, thread, item) {
  const self = thread.memberId;
  const isRoot = self === crew.rootId;
  switch (item.type) {
    case 'received': {
      if (isRoot) return appendAlone(thread, yourMessage(item.text, item.at_ms));
      const parent = (memberOf(crew, self) || {}).parent_id || self;
      return post(crew, thread, parent, item.at_ms, markdown(item.text), 'order');
    }
    case 'text': {
      const body = markdown(item.text);
      const live = thread.live;
      if (live && item.author === self) {
        live.body.replaceWith(body);
        thread.live = null;
        return body;
      }
      return post(crew, thread, item.author, item.at_ms, body);
    }
    case 'tools':
      return appendAlone(thread, foldLine(item, false));
    case 'diff':
      return post(crew, thread, item.author, item.at_ms, diffCard(item, false));
    case 'order':
      return addOrder(crew, thread, item);
    case 'question': {
      if (!isRoot) {
        // A child asks its parent; the answer is drawn under the question.
        const parent = (memberOf(crew, self) || {}).parent_id;
        const body = childAsk(item);
        post(crew, thread, self, item.at_ms, body, 'asked ' + (parent ? nameOf(crew, parent) : ''));
        thread.last = null;
        return body;
      }
      // A question the root passes on takes the place of the child's line.
      const raised = item.raised_from ? thread.askLines.get(item.raised_from) : null;
      if (raised) {
        raised.remove();
        thread.askLines.delete(item.raised_from);
      }
      return appendAlone(thread, askCard(crew, item));
    }
    case 'report': {
      const line = appendAlone(thread, reportLine(crew, item));
      if (item.kind === 'ask') thread.askLines.set(item.child, line);
      return line;
    }
    case 'rejected':
      return appendAlone(thread, note('You dismissed the question', 'muted'));
    case 'cleared':
      return appendAlone(thread, note(nameOf(crew, item.author) + ' started fresh: ' + (item.reason || ''), 'muted'));
    default:
      // An answer is drawn under its question; Flow lists it.
      return null;
  }
}

// Adds an element to a thread, dropping the oldest past the cap, and keeps the
// newest in view for a reader who is at the bottom.
function appendItem(thread, el) {
  thread.list.appendChild(el);
  thread.orders = null;
  while (thread.list.children.length > MAX_THREAD_ITEMS) thread.list.removeChild(thread.list.firstChild);
  followThread(thread);
}

// Adds an element no later post joins.
function appendAlone(thread, el) {
  appendItem(thread, el);
  thread.last = null;
  return el;
}

function followThread(thread) {
  if (thread.stick) thread.scroller.scrollTop = thread.scroller.scrollHeight;
}

for (const [scroller, threadOf] of [
  [chatView, (crew) => crew.chat],
  [memberScroll, (crew) => crew.member],
]) {
  scroller.addEventListener('scroll', () => {
    const thread = opened && opened.crew && threadOf(opened.crew);
    if (!thread) return;
    thread.stick = scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 40;
  });
}

// A post by a member: avatar, a head naming the member, a word saying what
// the post is, and the body. A post by the author of the post above, of the
// same kind, joins that post instead of repeating the head. Returns the body.
function post(crew, thread, authorId, atMs, body, label) {
  const last = thread.last;
  thread.orders = null;
  if (last && last.authorId === authorId && last.label === label) {
    last.body.appendChild(body);
    followThread(thread);
    return body;
  }
  const el = document.createElement('div');
  el.className = 'bs-msg';
  el.dataset.member = authorId;
  el.appendChild(avatarOf(crew, authorId, 'sm'));
  const column = document.createElement('div');
  column.className = 'bs-msg__column';
  const head = document.createElement('div');
  head.className = 'bs-msg__head';
  head.appendChild(document.createTextNode(nameOf(crew, authorId)));
  if (label) {
    const labelEl = document.createElement('span');
    labelEl.className = 'bs-msg__to';
    labelEl.textContent = label;
    head.appendChild(labelEl);
  }
  const time = document.createElement('span');
  time.className = 'bs-msg__time';
  time.textContent = clockTime(atMs);
  head.appendChild(time);
  column.appendChild(head);
  const bodyEl = document.createElement('div');
  bodyEl.className = 'bs-msg__body';
  bodyEl.appendChild(body);
  column.appendChild(bodyEl);
  el.appendChild(column);
  appendItem(thread, el);
  thread.last = { authorId, label, el, body: bodyEl };
  return body;
}

function markdown(text) {
  const holder = document.createElement('div');
  holder.className = 'bs-md';
  holder.appendChild(renderMarkdown(text));
  return holder;
}

function plain(text) {
  const p = document.createElement('p');
  p.className = 'bs-plain';
  p.textContent = text;
  return p;
}

// Your own message: the only bubble in the chat.
function yourMessage(text, atMs) {
  const el = document.createElement('div');
  el.className = 'bs-msg bs-msg--you';
  el.dataset.member = 'you';
  const column = document.createElement('div');
  const body = document.createElement('div');
  body.className = 'bs-msg__body';
  body.textContent = text;
  body.title = clockTime(atMs);
  column.appendChild(body);
  el.appendChild(column);
  return el;
}

// A note across a thread: a cleared context, a dismissed question.
function note(text, kind) {
  const el = document.createElement('div');
  el.className = 'chat-note' + (kind ? ' ' + kind : '');
  el.textContent = text;
  return el;
}

// The tool calls a member made between two messages, as one quiet line. A
// tap lists them.
function foldLine(item, open) {
  const el = document.createElement('div');
  el.className = 'bs-activity-wrap';
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'bs-activity';
  button.appendChild(icon('read'));
  const label = document.createElement('span');
  label.textContent = item.text;
  button.appendChild(label);
  const list = document.createElement('div');
  list.className = 'bs-activity__calls';
  list.hidden = !open;
  for (const call of item.calls) {
    const line = document.createElement('div');
    line.className = 'bs-activity__call';
    line.textContent = call.name + (call.target ? ' ' + call.target : '');
    list.appendChild(line);
  }
  if (item.more_calls) {
    const more = document.createElement('div');
    more.className = 'bs-activity__call';
    more.textContent = 'and ' + item.more_calls + ' more';
    list.appendChild(more);
  }
  button.addEventListener('click', () => {
    list.hidden = !list.hidden;
  });
  el.appendChild(button);
  el.appendChild(list);
  return el;
}

// Line counts as the record prints them: a sign before each number, so the
// change reads without its colour.
function countEl(added, removed) {
  const count = document.createElement('span');
  count.className = 'bs-count';
  if (added != null && added > 0) {
    const add = document.createElement('span');
    add.className = 'add';
    add.textContent = '+' + added;
    count.appendChild(add);
  }
  if (removed != null && removed > 0) {
    if (count.childNodes.length) count.appendChild(document.createTextNode(' '));
    const del = document.createElement('span');
    del.className = 'del';
    del.textContent = '−' + removed;
    count.appendChild(del);
  }
  return count;
}

// A changed file's card: its path, its counts and the lines its edit changed.
// An edit still running has no counts yet, and a failed one says so in their
// place.
function diffCard(item, open) {
  const card = document.createElement('div');
  card.className = 'bs-diff';
  const head = document.createElement('div');
  head.className = 'bs-diff__head';
  head.appendChild(icon('edit'));
  const pathEl = document.createElement('span');
  pathEl.className = 'bs-diff__path';
  pathEl.textContent = item.path;
  head.appendChild(pathEl);
  if (item.failed) {
    const failed = document.createElement('span');
    failed.className = 'bs-count error';
    failed.textContent = 'failed';
    head.appendChild(failed);
  } else {
    head.appendChild(countEl(item.added, item.removed));
  }
  card.appendChild(head);
  card.dataset.open = String(open);
  const openAll = () => {
    card.dataset.open = 'true';
    card.lastChild.replaceWith(diffBody(item.diff, true, null));
  };
  card.appendChild(diffBody(item.diff, open, openAll));
  return card;
}

// A diff's lines, the first few until the reader taps for the rest. The
// lines the control plane left out are counted at the end.
function diffBody(diff, open, openAll) {
  const body = document.createElement('div');
  const shown = open ? diff.lines : diff.lines.slice(0, CARD_LINES);
  for (const line of shown) {
    const el = document.createElement('div');
    el.className = 'bs-diff__line is-' + (line.added ? 'add' : 'del');
    el.textContent = line.text;
    body.appendChild(el);
  }
  const hidden = diff.lines.length - shown.length;
  if (hidden > 0) {
    const more = document.createElement('button');
    more.type = 'button';
    more.className = 'bs-diff__more';
    more.textContent = (hidden + diff.more) + ' more lines';
    more.addEventListener('click', openAll);
    body.appendChild(more);
  } else if (diff.more > 0) {
    const more = document.createElement('div');
    more.className = 'bs-diff__more';
    more.textContent = diff.more + ' more lines not shown';
    body.appendChild(more);
  }
  return body;
}

// ---- Orders ----

const OUTCOMES = {
  done: ['done', 'done'],
  asked: ['waiting', 'asked'],
  failed: ['stopped', 'failed'],
};

// The orders a member gives in a row are one card under its text, a row per
// child.
function addOrder(crew, thread, item) {
  if (!thread.orders) {
    const card = document.createElement('div');
    card.className = 'bs-orders';
    const label = document.createElement('div');
    label.className = 'bs-label';
    card.appendChild(label);
    post(crew, thread, thread.memberId, item.at_ms, card);
    thread.orders = { card, label, count: 0 };
  }
  const orders = thread.orders;
  orders.count += 1;
  orders.label.textContent = orders.count === 1 ? 'Order' : 'Orders · ' + orders.count;
  const row = orderRow(crew, item);
  orders.card.appendChild(row);
  followThread(thread);
  return row;
}

// One order: the child's face and name, the order's first line, and the
// child's state until the child reports, asks or fails, then that outcome.
function orderRow(crew, item) {
  const el = document.createElement('button');
  el.type = 'button';
  el.className = 'bs-order';
  const face = document.createElement('span');
  face.className = 'bs-order__face';
  face.appendChild(item.to.kind === 'persona' ? personaFace(item.to, 'sm') : avatarOf(crew, item.child, 'sm'));
  el.appendChild(face);
  const body = document.createElement('span');
  body.className = 'bs-order__body';
  const name = document.createElement('span');
  name.className = 'bs-order__name';
  name.textContent = item.child ? nameOf(crew, item.child) : personaLabel(item.persona) || 'Agent';
  body.appendChild(name);
  const line = document.createElement('span');
  line.className = 'bs-order__text';
  line.textContent = firstLine(item.text);
  body.appendChild(line);
  el.appendChild(body);
  // A child the crew no longer holds has no state to show.
  const child = item.child ? memberOf(crew, item.child) : null;
  if (item.outcome) el.appendChild(pill(...OUTCOMES[item.outcome]));
  else if (child) el.appendChild(statePill(child));
  else if (!item.child) el.appendChild(pill('working', 'starting'));
  if (item.child) {
    el.dataset.member = item.child;
    el.addEventListener('click', () => openMember(item.child));
  }
  return el;
}

// The open order rows follow their child's state as the members change.
function refreshOrders(crew, thread) {
  for (const [id, piece] of thread.pieces) {
    const item = crew.items.get(id);
    if (!item || item.type !== 'order' || item.outcome) continue;
    const row = orderRow(crew, item);
    piece.replaceWith(row);
    thread.pieces.set(id, row);
  }
}

// ---- Reports and questions ----

const REPORT_VERBS = {
  report: 'reported to',
  ask: 'asked',
};

// A child's report, question or failure, as one line. A long text shows its
// first lines until the reader taps it.
function reportLine(crew, item) {
  const line = document.createElement('div');
  line.className = 'bs-signal' + (item.kind === 'failure' ? ' is-failure' : '');
  line.dataset.member = item.child;
  line.appendChild(avatarOf(crew, item.child, 'xs'));
  const text = document.createElement('span');
  text.className = 'bs-signal__text is-clamped';
  text.title = clockTime(item.at_ms);
  const who = document.createElement('b');
  who.textContent = nameOf(crew, item.child);
  text.appendChild(who);
  const verb = item.kind === 'failure'
    ? ' failed: '
    : ' ' + REPORT_VERBS[item.kind] + ' ' + partyName(crew, item.to) + ': ';
  text.appendChild(document.createTextNode(verb + item.text));
  text.addEventListener('click', () => text.classList.toggle('is-clamped'));
  line.appendChild(text);
  return line;
}

// A child's own question to its parent, with the answer under it once the
// parent gives one.
function childAsk(item) {
  const body = document.createElement('div');
  body.appendChild(plain(item.message));
  if (item.answer != null) body.appendChild(askAnswer('Answer: ' + item.answer));
  return body;
}

// The root asks the reader: its own question, or one a child raised to it,
// which names the member that first asked it and the way it came up.
function askCard(crew, item) {
  const origin = item.origin || crew.rootId;
  const el = document.createElement('div');
  el.className = 'bs-ask';
  el.dataset.member = origin;
  const who = document.createElement('div');
  who.className = 'bs-ask__who';
  who.appendChild(avatarOf(crew, origin, 'xs'));
  who.appendChild(document.createTextNode(nameOf(crew, origin) + ' asks you'));
  el.appendChild(who);
  if (origin !== crew.rootId) {
    const path = document.createElement('div');
    path.className = 'bs-ask__path';
    path.textContent = item.path.map((id) => nameOf(crew, id)).concat('You').join(' › ');
    el.appendChild(path);
  }
  const question = document.createElement('div');
  question.className = 'bs-ask__q';
  question.textContent = item.message;
  el.appendChild(question);
  if (item.answer != null) {
    el.appendChild(askAnswer('You answered: ' + item.answer));
  } else if (origin !== crew.rootId) {
    const route = document.createElement('div');
    route.className = 'bs-ask__route';
    route.textContent = 'Your answer goes to ' + nameOf(crew, origin) + ' word for word.';
    el.appendChild(route);
  }
  return el;
}

function askAnswer(text) {
  const answer = document.createElement('div');
  answer.className = 'bs-ask__answer';
  answer.textContent = text;
  return answer;
}

// ---- Live paragraphs ----

// The member's live paragraph, as a post its next text item replaces.
function drawLive(crew, thread) {
  const text = crew.live.get(thread.memberId);
  if (text == null) return;
  if (!thread.live) {
    const body = plain('');
    body.classList.add('is-live');
    post(crew, thread, thread.memberId, Date.now(), body);
    thread.live = { body, post: thread.last };
  }
  thread.live.body.textContent = text;
  followThread(thread);
}

function removeLive(thread) {
  const live = thread.live;
  if (!live) return;
  live.body.remove();
  if (live.post && !live.post.body.childNodes.length) {
    live.post.el.remove();
    if (thread.last === live.post) thread.last = null;
  }
  thread.live = null;
}

// ---- Tasks ----

const KIND_ICONS = { build: 'build', test: 'test', review: 'review', design: 'design', research: 'research' };
const TASK_GROUPS = [
  ['in_progress', 'In progress'],
  ['todo', 'To do'],
  ['done', 'Done'],
];

function renderTasks(crew) {
  const items = crew.tasks;
  const done = items.filter((item) => item.status === 'done').length;
  const doing = items.filter((item) => item.status === 'in_progress').length;
  tasksCount.textContent = items.length ? done + ' of ' + items.length + ' done' : '';
  tasksProgress.textContent = '';
  tasksProgress.hidden = items.length === 0;
  if (items.length) {
    tasksProgress.setAttribute('aria-label', done + ' of ' + items.length + ' tasks done, ' + doing + ' in progress');
    for (const [className, count] of [['is-done', done], ['is-doing', doing]]) {
      if (!count) continue;
      const bar = document.createElement('i');
      bar.className = className;
      bar.style.width = (100 * count / items.length) + '%';
      tasksProgress.appendChild(bar);
    }
  }
  tasksList.textContent = '';
  if (!items.length) {
    tasksList.appendChild(emptyNote('No tasks yet. The lead writes its plan here as it works.'));
    return;
  }
  for (const [status, title] of TASK_GROUPS) {
    const group = items.filter((item) => item.status === status);
    if (!group.length) continue;
    const label = document.createElement('div');
    label.className = 'bs-label';
    label.textContent = title + ' · ' + group.length;
    tasksList.appendChild(label);
    for (const item of group) {
      const row = document.createElement('div');
      row.className = 'bs-task' + (status === 'done' ? ' is-done' : '');
      const kind = document.createElement('span');
      kind.className = 'bs-kind';
      kind.appendChild(icon(KIND_ICONS[item.kind] || 'tasks'));
      row.appendChild(kind);
      const text = document.createElement('div');
      const title = document.createElement('div');
      title.className = 'bs-task__title';
      title.textContent = item.content;
      text.appendChild(title);
      const owner = item.owner ? memberOf(crew, item.owner) : null;
      const meta = document.createElement('div');
      meta.className = 'bs-task__meta';
      meta.textContent = [item.kind, owner ? owner.name : null].filter(Boolean).join(' · ');
      if (meta.textContent) text.appendChild(meta);
      row.appendChild(text);
      if (status === 'done') {
        row.appendChild(pill('done', 'Done'));
      } else if (owner) {
        row.appendChild(avatarOf(crew, owner.id, 'sm', ringOf(owner)));
      } else {
        row.appendChild(document.createElement('span'));
      }
      tasksList.appendChild(row);
    }
  }
}

function emptyNote(text) {
  const empty = document.createElement('div');
  empty.className = 'bs-empty';
  empty.textContent = text;
  return empty;
}

// ---- Files ----

const OP_LETTERS = { created: 'C', edited: 'E', deleted: 'D' };

function renderFiles(crew) {
  const entries = crew.files;
  let added = 0;
  let removed = 0;
  for (const entry of entries) {
    if (!entry.lines) continue;
    added += entry.lines[0];
    removed += entry.lines[1];
  }
  filesCount.textContent = '';
  if (entries.length) {
    filesCount.appendChild(document.createTextNode(entries.length + (entries.length === 1 ? ' file ' : ' files ')));
    filesCount.appendChild(countEl(added, removed));
  }
  renderNow(crew);
  filesList.textContent = '';
  if (!entries.length) {
    filesList.appendChild(emptyNote('No files changed yet.'));
    return;
  }
  for (const entry of entries) {
    const row = document.createElement('button');
    row.type = 'button';
    row.className = 'bs-file';
    const op = document.createElement('span');
    op.className = 'bs-op';
    op.dataset.op = entry.op;
    op.textContent = OP_LETTERS[entry.op];
    op.title = entry.op;
    row.appendChild(op);
    const text = document.createElement('div');
    text.style.minWidth = '0';
    const path = document.createElement('div');
    path.className = 'bs-file__path';
    const slash = entry.path.lastIndexOf('/');
    if (slash >= 0) {
      const dir = document.createElement('span');
      dir.className = 'bs-file__dir';
      dir.textContent = entry.path.slice(0, slash + 1);
      path.appendChild(dir);
    }
    path.appendChild(document.createTextNode(entry.path.slice(slash + 1)));
    text.appendChild(path);
    const meta = document.createElement('div');
    meta.className = 'bs-file__meta';
    // A path only shell commands changed has no line counts.
    meta.textContent = [nameOf(crew, entry.by), entry.lines ? null : 'by a command',
      entry.at_ms != null ? ago(Math.floor(entry.at_ms / 1000)) : null]
      .filter(Boolean)
      .join(' · ');
    text.appendChild(meta);
    row.appendChild(text);
    row.appendChild(entry.lines ? countEl(entry.lines[0], entry.lines[1]) : countEl(null, null));
    if (entry.diff.lines.length) {
      row.addEventListener('click', () => {
        const next = row.nextElementSibling;
        if (next && next.classList.contains('bs-diff')) {
          next.remove();
          return;
        }
        row.after(diffCard({ path: entry.path, diff: entry.diff, added: null, removed: null }, true));
      });
    }
    filesList.appendChild(row);
  }
}

function basename(path) {
  const parts = String(path).split('/').filter(Boolean);
  return parts.length ? parts[parts.length - 1] : String(path);
}

// The newest edit, shown the way a person sees a colleague type: the member,
// the file, and the new text ending in a caret while the edit runs. The text
// is the real change, never invented keystrokes.
function renderNow(crew) {
  filesNow.textContent = '';
  const now = crew.now;
  if (!now) return;
  const typing = !now.finished;
  const label = document.createElement('div');
  label.className = 'bs-label';
  label.textContent = typing ? 'Now' : 'Latest';
  filesNow.appendChild(label);
  const live = document.createElement('div');
  live.className = 'bs-live';
  const who = document.createElement('div');
  who.className = 'bs-live__who';
  who.appendChild(avatarOf(crew, now.by, 'sm', typing ? 'working' : null));
  const words = document.createElement('span');
  const name = document.createElement('b');
  name.textContent = nameOf(crew, now.by);
  words.appendChild(name);
  words.appendChild(document.createTextNode(typing ? ' is editing ' : ' edited '));
  const file = document.createElement('span');
  file.className = 'bs-mono';
  file.textContent = basename(now.path);
  words.appendChild(file);
  who.appendChild(words);
  live.appendChild(who);
  const code = document.createElement('div');
  code.className = 'bs-live__code';
  now.tail.forEach((text, index) => {
    const line = document.createElement('div');
    line.className = 'is-add';
    line.textContent = text;
    if (typing && index === now.tail.length - 1) {
      const caret = document.createElement('span');
      caret.className = 'bs-caret';
      line.appendChild(caret);
    }
    code.appendChild(line);
  });
  live.appendChild(code);
  filesNow.appendChild(live);
}

// The persona chip on a desktop header names the session's persona with its
// flag; the session view draws it.
function personaChipContent(persona) {
  const frag = document.createDocumentFragment();
  if (persona) frag.appendChild(flag(persona));
  frag.appendChild(document.createTextNode(personaLabel(persona) || 'No persona'));
  return frag;
}
