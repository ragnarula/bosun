// The open session's status label and its activity console.

import { activityLog, viewWaiting } from './dom.js';
import { opened } from './session-view.js';

export {
  MAX_ACTIVITIES,
  appendActivityRow,
  refreshStatusLabel,
  renderActivityConsole,
  updateStatusLabel,
};

// The open session's loop-activity frames, its `activities`, feed the debug
// console. Activity never enters the transcript.
// The buffer is capped and drops the oldest; the store holds the full record.
const MAX_ACTIVITIES = 5000;

// The console's name for a loop-activity phase. Activity detail fields
// flatten beside `phase` on the wire. Mirrors the terminal client's labels.
function phaseLabel(activity) {
  switch (activity.phase) {
    case 'wake_started': return 'working';
    case 'request_sent': return 'awaiting model';
    case 'first_token': return 'receiving reply';
    case 'response_complete': return 'processing reply';
    case 'tool_started': return 'running tool ' + activity.name;
    case 'tool_finished': return 'ran tool ' + activity.name;
    case 'empty_retry':
      return 'retrying empty reply (' + activity.attempt + '/' + activity.limit + ')';
    case 'compaction_started': return 'compacting';
    case 'compaction_finished': return 'finishing compaction';
    default: return null;
  }
}

// The phase's detail, mirroring the terminal console's text.
function phaseDetail(activity) {
  switch (activity.phase) {
    case 'wake_started': return '';
    case 'wake_dropped': return activity.reason;
    case 'request_sent': return activity.model + ' via ' + activity.provider;
    case 'first_token': return activity.latency_ms + 'ms';
    case 'response_complete': return activity.stop_reason;
    case 'tool_started': return activity.name;
    case 'tool_finished':
      return activity.name + ' ' + (activity.ok ? 'ok' : 'failed') + ' ' + activity.elapsed_ms + 'ms';
    case 'empty_retry':
      return activity.attempt + '/' + activity.limit + ' ' + activity.reason;
    case 'compaction_started': return activity.input_tokens + ' in';
    case 'compaction_finished': return activity.retired_messages + ' retired';
    default: return '';
  }
}

// A duration for one console row: milliseconds under a second, whole seconds
// above it, so the row stays short.
function formatDuration(ms) {
  return ms < 1000 ? ms + 'ms' : Math.floor(ms / 1000) + 's';
}

// The console's phase name. The console lists every recorded phase, so a
// dropped wake, which `phaseLabel` does not name, gets a name here.
function activityLabel(activity) {
  return phaseLabel(activity) || 'wake dropped';
}

// One monospace row per activity: the phase label, its detail, and the time
// since the previous row derived from `at_ms`. The first row has no previous
// row, so it carries no duration.
function appendActivityRow(activity, previous) {
  const row = document.createElement('div');
  row.className = 'activity-row';
  const label = document.createElement('span');
  label.className = 'activity-label';
  label.textContent = activityLabel(activity);
  row.appendChild(label);
  const detail = phaseDetail(activity);
  if (detail) {
    const detailEl = document.createElement('span');
    detailEl.className = 'activity-detail';
    detailEl.textContent = detail;
    row.appendChild(detailEl);
  }
  if (previous) {
    const duration = document.createElement('span');
    duration.className = 'activity-duration';
    duration.textContent = '+' + formatDuration(Math.max(0, activity.at_ms - previous.at_ms));
    row.appendChild(duration);
  }
  activityLog.appendChild(row);
}

function renderActivityConsole() {
  activityLog.textContent = '';
  if (!opened) return;
  const activities = opened.activities;
  activities.forEach((activity, index) => {
    appendActivityRow(activity, index > 0 ? activities[index - 1] : null);
  });
  activityLog.scrollTop = activityLog.scrollHeight;
}

// Writes the header's state label from the root's status: what a working
// root does and the seconds since its newest activity, or what a waiting root
// waits on. The state dot names every other state, so the label hides.
function updateStatusLabel(status) {
  const working = !!status && status.state === 'working';
  const shown = working || (!!status && status.state === 'waiting');
  viewWaiting.hidden = !shown;
  viewWaiting.classList.toggle('running', working);
  if (!shown) {
    viewWaiting.textContent = '';
    return;
  }
  const elapsed = working && status.since_ms != null
    ? ' · ' + Math.max(0, Math.floor((Date.now() - status.since_ms) / 1000)) + 's'
    : '';
  viewWaiting.textContent = status.caption + elapsed;
}

// The elapsed counter advances once a second while a session is open; the
// member frames alone would leave it stale.
function refreshStatusLabel() {
  if (opened && opened.status) updateStatusLabel(opened.status);
}
