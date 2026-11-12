"""Browser checks for the web pane, on a phone-sized Chromium.

Usage: python3 pane.py <base url>

The base url serves the real control-plane router over a store that
`tests/browser.rs` seeds. This script knows the seeded session ids and their
contents, and nothing else about the server. It drives the pane only through
the DOM, the browser's history, a stubbed visual viewport and server responses
it holds back or rewrites, so the checks hold while the pane's code is
restructured. Each check prints PASS or FAIL.
The exit status is 1 when any check fails, and 2 when Chromium cannot be
started: Playwright or its Chromium is not installed, or it cannot run here.
"""

import json
import re
import sys
import traceback
from datetime import datetime
from urllib.parse import quote
from zoneinfo import ZoneInfo

try:
    from playwright.sync_api import Error as PlaywrightError
    from playwright.sync_api import TimeoutError as PlaywrightTimeout
    from playwright.sync_api import sync_playwright
except ImportError:
    PlaywrightError = None

# The exit status when Chromium cannot be started, most often because
# Playwright or its Chromium is not installed. tests/browser.rs names the same
# number.
NO_BROWSER = 2
INSTALL = """The browser tests need the playwright package and its Chromium:
    python3 -m pip install --user playwright
    python3 -m playwright install chromium
See docs/developer/workflows/running-tests.md."""

BASE = sys.argv[1].rstrip('/')

# The seeded sessions, as tests/browser.rs creates them.
LONG = 'long-session'
ASK = 'ask-session'
TURNS = 300
# Found in the list by their summaries.
LONG_ROW = 'the long session'
ASK_ROW = 'the ask session'
RUNNING_ROW = 'the running session'
PENDING_ASK_ROW = 'the pending ask session'
EMPTY_ROW = 'the empty session'
DIAGRAM_ROW = 'the diagram session'
DIAGRAM = 'diagram-session'
RUNNING = 'running-session'
EMPTY = 'empty-session'
CHILD = 'child-session'
ASK_CHILD = 'ask-child'
PENDING_ASK = 'pending-ask-session'
KINDS = 'kinds-session'
KINDS_ROW = 'the kinds session'
REUSE_ROW = 'the reuse session'
OPEN_ASK = 'open-ask-session'
# A tree three deep: Lead orders Reviewer and Builder, Builder orders
# Researcher, and Researcher's question waits on the reader.
CHAIN = 'chain-session'
CHAIN_ROW = 'the chain session'
CHAIN_BUILDER = 'chain-builder'
CHAIN_RESEARCHER = 'chain-researcher'
FILES = 'files-session'
# A child's name when it has no summary: the first line of its instructions.
CHILD_NAME = 'look around'
ASK_BEFORE = 100
ASK_AFTER = 59
LIST_ROWS = 40

PORTRAIT = (390, 844)
LANDSCAPE = (844, 390)

# The pane's elements these checks read. A restructure that renames one changes
# it here only.
HOME = '#home > main'
# The pane's screens. Exactly one is in the page at a time.
HOME_SCREEN = '#home'
TAB_SCREENS = ['#machines-tab', '#skills-tab', '#mcp-tab', '#crew-tab', '#projects-tab']
SESSION_ROW = '.session-row'
VIEW = '#session-view'
TRANSCRIPT = '#transcript'
TRANSCRIPT_LINE = '#transcript .msg'
# Every row the transcript draws, whatever kind: a message is `.msg`, and a
# divider, a tool strip or a warning is `.line`.
TRANSCRIPT_ROWS = '#transcript > *'
USER_LINE = '#transcript .msg.user'
REPLY_LINE = '#transcript .msg.assistant'
EARLIER = '#earlier'
ASK_BOX = '#transcript .ask'
ASK_ANSWER = '.answer'
BOTTOM_CONTROL = '#btn-bottom'
COMPOSER = '#input'
BACK = '#btn-back'
MORE = '#btn-more'
SHEET = '#view-sheet'
SHEET_CLOSE = '#btn-sheet-close'
CLEAR_ROW = '#row-clear'
CLEAR_BTN = '#btn-clear'
CLEAR_NOTE = '#view-clear'
WATCH_CHILD = '#transcript .child-watch'
MEMBER = '#member-view'
MEMBER_THREAD = '#member-thread'
MEMBER_LOG = '#member-view [data-member-view="log"]'
MEMBER_LOG_LINE = '#member-log .msg'
MEMBER_BACK = '#btn-member-back'
CHAT = '#chat-list'
VIEW_TITLE = '#view-title'
STATUS_LABEL = '#view-waiting'
ACTIVITY_ROW = '#activity-log .activity-row'
ASK_COMPOSER = '#ask-sheet'
CHAT_ROW = '#chat-row'
DIAGRAM_DRAWN = '#transcript .md-mermaid svg'
# The boxes meant to scroll sideways: code, tables and diagrams, which are
# wider than a phone by nature. Nothing else may.
SIDEWAYS_SCROLLERS = 'pre, .md-table-wrap, .md-mermaid'

failures = []


def error_body(code, message):
    """An error response's body, in the control plane's error format."""
    return json.dumps({'error': {'code': code, 'message': message}})


def check(name, ok, detail=''):
    print(('PASS ' if ok else 'FAIL ') + name + (f' -- {detail}' if detail and not ok else ''))
    if not ok:
        failures.append(name)


def until(page, condition, arg=None, timeout=5000):
    """Whether the JS `condition` becomes true within `timeout` ms."""
    try:
        page.wait_for_function(condition, arg=arg, timeout=timeout)
        return True
    except PlaywrightTimeout:
        return False


# The screen's layout, as the checks see it. The pane shows one screen at a
# time: the home column with the session list, a session, or a tab. A new
# layout changes these helpers and leaves the checks alone.

SHOWN_SCREENS = """(screens) => screens.filter(sel => getComputedStyle(document.querySelector(sel)).display !== 'none')"""


def screens_shown(page):
    """The screens in the page: home, then the session, then the tabs."""
    return page.evaluate(SHOWN_SCREENS, [HOME_SCREEN, VIEW] + TAB_SCREENS)


def list_showing(page):
    """The session list is on screen, and no other screen is in the page."""
    return page.is_visible(HOME) and screens_shown(page) == [HOME_SCREEN]


def session_showing(page):
    """A session is on screen, and no other screen is in the page."""
    return page.is_visible(VIEW) and screens_shown(page) == [VIEW]


def list_scroll(page):
    return page.eval_on_selector(HOME, 'home => home.scrollTop')


def scroll_list(page, top):
    return page.eval_on_selector(HOME, '(home, top) => { home.scrollTop = top; return home.scrollTop; }', top)


def visible_row(page):
    """A session row wholly inside the visible part of the list, so a tap on
    it does not scroll the list first. The list is its own scroll box."""
    return page.evaluate_handle(
        """([home, sel]) => {
          const box = document.querySelector(home).getBoundingClientRect();
          return [...document.querySelectorAll(sel)].find(r => {
            const rect = r.getBoundingClientRect();
            return rect.top >= box.top && rect.bottom <= box.bottom;
          });
        }""", [HOME, SESSION_ROW]).as_element()


# The session view's box, and the composer row's bottom edge, in the
# coordinates of the visible part of the page, which the viewport stub sets:
# the top is 0 when the view starts at the visible top. The stub fakes a
# document scroll and a viewport offset, and the view is placed in the
# document, so a document scroll carries it with the page: its place is moved
# by the scroll the test set, and the visible part starts at the offset.
VIEW_IN_VISIBLE_PART = f"""() => {{
  const stub = window.__viewportStub;
  const moved = stub.realScrollY() - window.scrollY - window.visualViewport.offsetTop;
  const rect = document.querySelector('{VIEW}').getBoundingClientRect();
  const composer = document.querySelector('#input-row').getBoundingClientRect();
  return {{ top: Math.round(rect.top + moved), height: Math.round(rect.height),
           composerBottom: Math.round(composer.bottom + moved),
           visible: Math.round(window.visualViewport.height) }};
}}"""


def view_covers_visible_part(page, timeout=3000):
    """Whether the view comes to start at the visible top with the visible
    height and the composer at its bottom, and the box it has."""
    ok = until(page, f"""() => {{ const b = ({VIEW_IN_VISIBLE_PART})();
      return b.top === 0 && b.height === b.visible && b.composerBottom === b.visible; }}""",
               timeout=timeout)
    return ok, page.evaluate(VIEW_IN_VISIBLE_PART)


def view_covers_screen(page, timeout=3000):
    """Whether the view comes to cover the whole layout viewport with its
    bottom bars at its bottom, as it does with no keyboard, and the box it
    has. With no field focused the view tabs sit under the composer, so the
    lower of the two is the edge that must meet the screen's."""
    box = f"""() => {{ const r = document.querySelector('{VIEW}').getBoundingClientRect();
      const composer = document.querySelector('#input-row').getBoundingClientRect();
      const tabs = document.querySelector('#view-tabs').getBoundingClientRect();
      const c = tabs.height ? tabs : composer;
      return {{ top: Math.round(r.top), height: Math.round(r.height), composerBottom: Math.round(c.bottom),
               screen: window.innerHeight }}; }}"""
    ok = until(page, f"() => {{ const b = ({box})(); return b.top === 0 && b.height === b.screen && b.composerBottom === b.screen; }}",
               timeout=timeout)
    return ok, page.evaluate(box)


# The document's scroll and the visible part's offset, as the stub holds them.
DOCUMENT_AT_TOP = '() => window.scrollY === 0 && window.visualViewport.offsetTop === 0'


def drop_hidden_list_scroll(page):
    """Does to the hidden list what WebKit does and Chromium does not: a box
    taken out of the page loses its scroll. Chromium keeps the scroll of a
    `display: none` box, so without this a pane that forgot to restore the
    list's scroll would still pass here. Taking the element out of the
    document and putting it back in the same place drops the scroll the same
    way, and calls no pane code."""
    assert not page.is_visible(HOME), 'the list must be hidden to lose its scroll'
    page.eval_on_selector(HOME, """home => {
      const parent = home.parentNode, next = home.nextSibling;
      home.remove();
      parent.insertBefore(home, next);
    }""")


# Replaces the browser's visual viewport with one whose height and offset the
# test sets, and lets the test set the document's scrollY, which Chromium will
# not scroll here because the pane's document never overflows. A change is
# announced with a resize event, as a keyboard's is. A `window.scrollTo` moves
# the visible part to the place it names, which clears the offset as well as
# the scroll: that is how Safari's reveal scroll is expected to answer it, and
# the phone's viewport report is what confirms it. `__viewportStub` gives the
# measuring helpers the real scroll beside the one the test set.
VIEWPORT_STUB = """
(() => {
  const realScrollY = Object.getOwnPropertyDescriptor(window, 'scrollY');
  const realScrollTo = window.scrollTo.bind(window);
  const set = { height: null, offsetTop: 0, scrollY: null };
  const viewport = new EventTarget();
  Object.defineProperties(viewport, {
    height: { get: () => set.height ?? window.innerHeight },
    width: { get: () => window.innerWidth },
    offsetTop: { get: () => set.offsetTop },
    offsetLeft: { get: () => 0 },
    pageTop: { get: () => set.offsetTop },
    pageLeft: { get: () => 0 },
    scale: { get: () => 1 },
  });
  Object.defineProperty(window, 'visualViewport', { configurable: true, get: () => viewport });
  Object.defineProperty(window, 'scrollY', {
    configurable: true,
    get: () => set.scrollY ?? realScrollY.get.call(window),
  });
  window.scrollTo = (x, y) => {
    const top = typeof x === 'object' ? x.top : y;
    if (set.scrollY !== null) set.scrollY = top;
    set.offsetTop = 0;
    realScrollTo(x, y);
  };
  window.__viewportStub = {
    set(height, offsetTop, scrollY) {
      Object.assign(set, { height, offsetTop, scrollY });
      viewport.dispatchEvent(new Event('resize'));
    },
    // A change with no event, as the tail of a keyboard's movement can be.
    quiet(height, offsetTop, scrollY) {
      Object.assign(set, { height, offsetTop, scrollY });
    },
    realScrollY: () => realScrollY.get.call(window),
  };
})();
"""

# Records when the page sends each viewport report, without changing what the
# request does.
RECORD_REPORTS = """
(() => {
  const real = window.fetch.bind(window);
  window.__reportTimes = [];
  window.fetch = (url, ...rest) => {
    if (String(url).endsWith('/viewport-report')) window.__reportTimes.push(performance.now());
    return real(url, ...rest);
  };
})();
"""

# Counts the event streams the page has open, without changing what they do.
COUNT_STREAMS = """
(() => {
  const Real = window.EventSource;
  const all = [];
  window.EventSource = class extends Real {
    constructor(...args) { super(...args); all.push(this); }
  };
  // The crew's one stream is counted apart: the session and panel checks
  // are about the per-session streams.
  const open = () => all.filter(es => es.readyState !== Real.CLOSED).map(es => es.url);
  window.__openStreams = () => open().filter(url => !url.includes('/crew/stream'));
})();
"""

# A browser with no visual viewport API. The pane then never measures the
# viewport, so nothing but its own teardown re-arms the transcript's
# auto-follow for the next session. This page is the only place the
# teardown's own re-arm is visible; no current browser lacks the API.
NO_VISUAL_VIEWPORT = """
Object.defineProperty(window, 'visualViewport', { configurable: true, get: () => undefined });
"""

# Chromium keeps the lines on screen still when content is inserted above them
# (scroll anchoring). iOS Safari does not, so the pane keeps the reader's place
# itself, and the checks turn anchoring off to see that it does.
NO_SCROLL_ANCHORING = """
document.addEventListener('DOMContentLoaded', () => {
  const style = document.createElement('style');
  style.textContent = '* { overflow-anchor: none !important; }';
  document.head.appendChild(style);
});
"""

# What makes the page wider than the screen, in two kinds:
# - escaped: an element whose right edge passes the screen's and which no
#   sideways scroller holds;
# - scrolls sideways: a box that clips or scrolls content wider than itself
#   while it is not meant to. A box that scrolls only up and down still
#   computes overflow-x to auto, so content wider than it shows here, not as
#   an escaped element. A box that ends its text with an ellipsis clips on
#   purpose.
OVERFLOW = """
(sideways) => {
  const width = document.documentElement.clientWidth;
  const escaped = [], scrolls = [];
  const name = (el) => `${el.tagName.toLowerCase()}#${el.id}.${el.className}`;
  for (const el of document.body.querySelectorAll('*')) {
    const rect = el.getBoundingClientRect();
    if (!rect.width && !rect.height) continue;
    const inScroller = el.parentElement && el.parentElement.closest(sideways);
    if (rect.right > width + 1 && !inScroller) escaped.push(`${name(el)} right=${Math.round(rect.right)}`);
    const style = getComputedStyle(el);
    const meant = el.matches(sideways) || style.textOverflow === 'ellipsis';
    if (!meant && !inScroller && style.overflowX !== 'visible' && el.scrollWidth > el.clientWidth + 1) {
      scrolls.push(`${name(el)} ${el.scrollWidth}>${el.clientWidth}`);
    }
  }
  return {
    scrollWidth: document.documentElement.scrollWidth,
    width,
    escaped: escaped.slice(0, 5),
    scrollsSideways: scrolls.slice(0, 5),
  };
}
"""

AT_BOTTOM = """
(sel) => {
  const t = document.querySelector(sel);
  return t.scrollTop + t.clientHeight >= t.scrollHeight - 2;
}
"""


def new_page(browser, errors, size=PORTRAIT, stub_viewport=False, visual_viewport=True,
             touch=True, http_errors=False, view='log', service_workers='block',
             **context_options):
    """A phone page. `touch=False` gives a desktop page with a fine pointer.
    `http_errors=True` is for a check whose routes answer with an error
    status on purpose: the browser logs each such response to the console.
    `view` is the session view the pane opens on: the transcript checks read
    the Log view, which is the session's own transcript. The pane's service
    worker is blocked unless `service_workers='allow'`: Playwright's routes do
    not see a request the worker answers, and the checks hold and rewrite
    requests through them."""
    context = browser.new_context(
        viewport={'width': size[0], 'height': size[1]},
        is_mobile=touch,
        has_touch=touch,
        device_scale_factor=3,
        service_workers=service_workers,
        **context_options,
    )
    context.add_init_script(NO_SCROLL_ANCHORING)
    context.add_init_script(COUNT_STREAMS)
    context.add_init_script(
        "try { localStorage.setItem('bosun.view', %s); } catch (error) {}" % json.dumps(view))
    if stub_viewport:
        context.add_init_script(VIEWPORT_STUB)
    if not visual_viewport:
        context.add_init_script(NO_VISUAL_VIEWPORT)
    page = context.new_page()
    page.set_default_timeout(15000)
    page.on('pageerror', lambda error: errors.append(f'page error: {error}'))

    def console(msg):
        if msg.type != 'error':
            return
        if http_errors and msg.text.startswith('Failed to load resource'):
            return
        errors.append(f'console: {msg.text}')
    page.on('console', console)
    return page


def open_session(page, session_id):
    page.goto(f'{BASE}/#s={quote(session_id)}')
    page.wait_for_selector(TRANSCRIPT_LINE)


def open_from_list(page, summary):
    """Opens the session whose row shows `summary`, by tapping the row, so the
    pane opens it in the same document as the session before it."""
    page.locator(SESSION_ROW, has_text=summary).first.tap()
    page.wait_for_selector(VIEW, state='visible')


def leave_session(page):
    page.tap(BACK)
    page.wait_for_selector(VIEW, state='hidden')


def shown(selector):
    return f"() => {{ const el = document.querySelector('{selector}'); return !!el && el.checkVisibility(); }}"


def open_list(page):
    page.goto(BASE + '/')
    page.wait_for_function(
        """([sel, n]) => document.querySelectorAll(sel).length >= n""", arg=[SESSION_ROW, LIST_ROWS])


def numbers(page, selector, prefix):
    """The number after `prefix` in each matching line, in document order."""
    texts = page.eval_on_selector_all(selector, 'els => els.map(e => e.textContent)')
    found = []
    for text in texts:
        match = re.match(re.escape(prefix) + r' (\d+)', text.strip())
        if match:
            found.append(int(match.group(1)))
    return found


def drawn_lines(page):
    return page.locator(TRANSCRIPT_LINE).count()


def settled_rows(page):
    """How many rows the transcript holds once the tail replay has stopped
    drawing: the count is read until two reads in a row agree, so a check does
    not mistake the replay's own arrivals for a row a control drew."""
    rows = -1
    for _ in range(50):
        counted = page.locator(TRANSCRIPT_ROWS).count()
        if counted == rows:
            return counted
        rows = counted
        page.wait_for_timeout(100)
    return rows


def page_drawn(page, lines_before):
    """Whether a read-back adds lines and leaves the earlier row idle."""
    return until(page, """([sel, before]) => document.querySelectorAll(sel).length > before""",
                 [TRANSCRIPT_LINE, lines_before]) and until(
        page, """(sel) => { const row = document.querySelector(sel); return !row || !row.disabled; }""", EARLIER)


def read_back_one_page(page, how):
    """Reads one older page, by scrolling the transcript to its top or by
    tapping the row there. Returns whether the page was drawn."""
    lines_before = drawn_lines(page)
    if how == 'tap':
        page.tap(EARLIER)
    else:
        page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = 0; }')
    return page_drawn(page, lines_before)


def read_back_everything(page):
    """Scrolls to the top until the earlier row goes or a scroll draws
    nothing more. The caller checks what was drawn and whether the row went."""
    for _ in range(100):
        if not page.locator(EARLIER).count() or not read_back_one_page(page, 'scroll'):
            return


def overflow(page):
    return page.evaluate(OVERFLOW, SIDEWAYS_SCROLLERS)


def fits(result):
    return (result['scrollWidth'] <= result['width']
            and not result['escaped'] and not result['scrollsSideways'])


def check_tail_and_read_back(browser, errors):
    page = new_page(browser, errors)
    open_session(page, LONG)
    check('the transcript opens at its bottom', until(page, AT_BOTTOM, TRANSCRIPT))

    users = numbers(page, USER_LINE, 'user message')
    check('a session opens at its newest messages only',
          users and users[-1] == TURNS - 1 and len(users) < TURNS, f'{len(users)} of {TURNS}')
    check('the earlier row shows while older messages exist',
          page.locator(EARLIER).is_visible() and 'earlier' in page.inner_text(EARLIER).lower())
    check('an open session covers the list', session_showing(page))

    # The scroll and the reading of the line's place are one synchronous step,
    # so the page cannot land between them.
    anchor = f'user message {users[0]}'
    place = """([transcript, lines, text, scroll]) => {
      if (scroll !== null) document.querySelector(transcript).scrollTop = scroll;
      const line = [...document.querySelectorAll(lines)].find(e => e.textContent.trim() === text);
      return line.getBoundingClientRect().top;
    }"""
    lines_before = drawn_lines(page)
    before = page.evaluate(place, [TRANSCRIPT, USER_LINE, anchor, 100])
    drawn = page_drawn(page, lines_before)
    check('scrolling near the top reads an older page back', drawn)
    if not drawn:
        page.context.close()
        return
    after = page.evaluate(place, [TRANSCRIPT, USER_LINE, anchor, None])
    check('a read-back keeps the reader\'s line in place', abs(after - before) <= 1, f'{before} -> {after}')
    order = numbers(page, USER_LINE, 'user message')
    check('a read-back keeps the messages in order',
          order == list(range(order[0], TURNS)), order[:3])

    check('tapping the earlier row reads an older page back', read_back_one_page(page, 'tap'))

    read_back_everything(page)
    users = numbers(page, USER_LINE, 'user message')
    replies = numbers(page, REPLY_LINE, 'reply')
    check('reading everything back shows every message once, in order',
          users == list(range(TURNS)) and replies == list(range(TURNS)),
          f'{len(users)} user lines, {len(replies)} replies')
    check('the earlier row goes once nothing older is left', not page.locator(EARLIER).count())
    page.context.close()


def check_ask_across_a_page_boundary(browser, errors):
    page = new_page(browser, errors)
    pages = []
    page.on('response', lambda response: '/history?' in response.url and pages.append(response))
    open_session(page, ASK)
    read_back_everything(page)
    # The seed puts the page boundary between the question and its answered
    # copy for the pane's page size: the first page read back ends with the
    # unanswered question. If the page size changes, this fails rather than
    # the checks below passing with no boundary to cross.
    first = [e['event'] for e in pages[0].json()['events']] if pages else []
    messages = [e['message']['block'] for e in first if e['kind'] == 'message']
    check('the seeded page boundary falls between a question and its answered copy',
          messages and messages[-1]['kind'] == 'ask' and messages[-1].get('answer') is None,
          messages[-1:] if messages else 'no page was read back')
    asks = page.locator(ASK_BOX)
    check('a question cut from its answered copy shows once',
          asks.count() == 1, f'{asks.count()} question boxes')
    check('the question shows with its answer',
          asks.count() == 1 and asks.first.locator(ASK_ANSWER).count() == 1)
    before = numbers(page, USER_LINE, 'before')
    after = numbers(page, USER_LINE, 'after')
    check('the lines around the question are all there, in order',
          before == list(range(ASK_BEFORE)) and after == list(range(ASK_AFTER)))
    page.context.close()


def check_history(browser, errors):
    page = new_page(browser, errors)
    open_list(page)
    check('the list shows with no session open', list_showing(page))

    scrolled = scroll_list(page, 600)
    check('the list scrolls', scrolled > 0, scrolled)
    visible_row(page).tap()
    page.wait_for_selector(VIEW, state='visible')
    opened = page.evaluate('location.hash')
    check('opening a session covers the list and names the session in the address',
          session_showing(page) and opened.startswith('#s='), opened)

    drop_hidden_list_scroll(page)
    page.tap(BACK)
    page.wait_for_selector(VIEW, state='hidden')
    check('the header back control returns to the list',
          list_showing(page) and page.evaluate('location.hash') == '')
    check('the list keeps its scroll after back', list_scroll(page) == scrolled, list_scroll(page))

    page.go_forward()
    page.wait_for_selector(VIEW, state='visible')
    check('forward reopens the session', page.evaluate('location.hash') == opened and session_showing(page))

    drop_hidden_list_scroll(page)
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    check('the browser back returns to the list with its scroll',
          list_showing(page) and list_scroll(page) == scrolled, list_scroll(page))
    page.context.close()

    # A link opened in a new tab: the pane writes the list under the session,
    # so back stays in the pane.
    page = new_page(browser, errors)
    open_session(page, LONG)
    check('a link to a session opens it', session_showing(page))
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    check('back from a session loaded by its link lands on the list',
          list_showing(page) and page.url.startswith(BASE), page.url)
    page.go_forward()
    page.wait_for_selector(VIEW, state='visible')
    check('forward from there reopens the linked session',
          page.evaluate('location.hash') == '#s=' + quote(LONG) and session_showing(page))
    page.context.close()


def check_widths(browser, errors):
    page = new_page(browser, errors)
    open_session(page, LONG)
    for size in (PORTRAIT, LANDSCAPE):
        label = f'{size[0]}x{size[1]}'
        page.set_viewport_size({'width': size[0], 'height': size[1]})
        result = overflow(page)
        check(f'the session view with wide lines fits the screen at {label}', fits(result), result)

        page.tap(WATCH_CHILD)
        page.wait_for_selector(f'{MEMBER_THREAD} >> text=child reply 4')
        result = overflow(page)
        check(f'a crew member\'s screen fits the screen at {label}',
              page.is_visible(MEMBER) and fits(result), result)
        page.tap(MEMBER_LOG)
        page.wait_for_selector(MEMBER_LOG_LINE)
        result = overflow(page)
        check(f'a crew member\'s Log fits the screen at {label}', fits(result), result)
        page.tap(MEMBER_BACK)
        page.wait_for_selector(MEMBER, state='hidden')

        page.tap(MORE)
        page.wait_for_selector(SHEET, state='visible')
        result = overflow(page)
        check(f'the actions sheet fits the screen at {label}', fits(result), result)
        page.tap(SHEET_CLOSE)
        page.wait_for_selector(SHEET, state='hidden')
    page.context.close()

    page = new_page(browser, errors)
    open_list(page)
    for size in (PORTRAIT, LANDSCAPE):
        label = f'{size[0]}x{size[1]}'
        page.set_viewport_size({'width': size[0], 'height': size[1]})
        result = overflow(page)
        check(f'the list with unbroken summaries fits the screen at {label}', fits(result), result)
    page.context.close()


def check_field_sizes(browser, errors):
    # iOS zooms the page into any field under 16px when it takes the focus.
    sizes = """() => [...document.querySelectorAll('input, textarea, select')]
      .map(e => [e.id || e.name || e.tagName, parseFloat(getComputedStyle(e).fontSize)])
      .filter(([, size]) => size < 16)"""
    page = new_page(browser, errors)
    for size in (PORTRAIT, LANDSCAPE):
        label = f'{size[0]}x{size[1]}'
        page.set_viewport_size({'width': size[0], 'height': size[1]})
        open_list(page)
        small = page.evaluate(sizes)
        check(f'every field on the list is at least 16px at {label}', not small, small)
        open_session(page, LONG)
        small = page.evaluate(sizes)
        check(f'every field in a session is at least 16px at {label}', not small, small)
    page.context.close()


def check_bottom_control(browser, errors):
    page = new_page(browser, errors)
    open_session(page, LONG)
    hidden = f"() => !document.querySelector('{BOTTOM_CONTROL}').checkVisibility()"
    shown = f"() => document.querySelector('{BOTTOM_CONTROL}').checkVisibility()"
    scroll_up = 't => { t.scrollTop = t.scrollHeight / 2; }'
    check('the bottom control is hidden at the bottom',
          until(page, AT_BOTTOM, TRANSCRIPT) and page.is_hidden(BOTTOM_CONTROL))

    page.eval_on_selector(TRANSCRIPT, scroll_up)
    showed = until(page, shown)
    check('the bottom control shows once the reader scrolls up', showed)

    if showed:
        page.tap(BOTTOM_CONTROL)
    check('the bottom control returns the transcript to the bottom',
          showed and until(page, AT_BOTTOM, TRANSCRIPT) and until(page, hidden))

    page.eval_on_selector(TRANSCRIPT, scroll_up)
    until(page, shown)
    page.tap(COMPOSER)
    page.keyboard.type('x')
    check('typing in the composer returns the transcript to the bottom',
          until(page, AT_BOTTOM, TRANSCRIPT) and until(page, hidden))
    page.context.close()


def check_keyboard_ride(browser, errors):
    """With a field focused, the session view covers exactly the visible part
    of the page, however the browser moved that part. Leaving the field gives
    the view the whole screen back at once, before the keyboard reports that
    it has gone."""
    page = new_page(browser, errors, stub_viewport=True)
    open_session(page, LONG)

    def keyboard(visible, offset_top, scroll_y):
        """Moves the visible part and returns whether the view covers it. The
        view is first brought to a different box, so a view still showing
        the previous step cannot pass for this one."""
        page.evaluate('(a) => window.__viewportStub.set(...a)', [600, 0, 0])
        settled, _ = view_covers_visible_part(page)
        page.evaluate('(a) => window.__viewportStub.set(...a)', [visible, offset_top, scroll_y])
        ok, box = view_covers_visible_part(page)
        return settled and ok, box

    page.tap(COMPOSER)
    ok, box = keyboard(500, 0, 344)
    check('a document scroll with the composer focused: the view covers the visible part', ok, box)
    scrolled_back = until(page, DOCUMENT_AT_TOP)
    ok, box = keyboard(500, 344, 0)
    check('a viewport offset with the composer focused: the view covers the visible part', ok, box)
    offset_back = until(page, DOCUMENT_AT_TOP)
    check('with the composer focused, the document is kept at its top: a scroll and an offset are both undone',
          scrolled_back and offset_back, page.evaluate('() => [window.scrollY, window.visualViewport.offsetTop]'))
    ok, box = keyboard(500, 0, 0)
    check('a keyboard that pushes nothing: the view covers the visible part', ok, box)

    # The stub still reports the keyboard, and sends no resize: only leaving
    # the field can give the view its height back here.
    page.evaluate('() => document.activeElement.blur()')
    ok, box = view_covers_screen(page)
    check('leaving the field gives the view the whole screen back', ok, box)
    page.evaluate('() => window.__viewportStub.set(null, 0, 200)')
    check('with no field focused, the document is kept at its top too', until(page, DOCUMENT_AT_TOP),
          page.evaluate('() => window.scrollY'))
    page.evaluate('() => window.__viewportStub.set(null, 0, null)')
    page.context.close()


def check_what_a_closed_session_leaves_behind(browser, errors):
    """Each session opened after another starts from nothing the first one
    left: its scroll, a read-back still in flight, its state, its activity,
    its question and its streamed paragraph."""
    # At the very top the teardown moves no scroll, so no scroll event can
    # re-arm auto-follow on the closing session's behalf.
    page = new_page(browser, errors, visual_viewport=False)
    open_session(page, ASK)
    read_back_everything(page)
    page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = 0; }')
    until(page, shown(BOTTOM_CONTROL))
    leave_session(page)
    open_from_list(page, LONG_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    check('a session opened after one left at its top follows its newest line',
          until(page, AT_BOTTOM, TRANSCRIPT) and until(page, f'() => !({shown(BOTTOM_CONTROL)})()'))
    page.context.close()

    page = new_page(browser, errors)
    open_session(page, LONG)
    page.wait_for_selector(EARLIER)

    # A read-back held until the next session is open, so its page lands there.
    held = []
    page.route('**/history?*', lambda route: held.append(route))
    page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = 0; }')
    for _ in range(50):
        if held:
            break
        page.wait_for_timeout(100)
    leave_session(page)
    open_from_list(page, ASK_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    for route in held:
        with page.expect_response(lambda response: '/history?' in response.url):
            route.continue_()
    page.unroute('**/history?*')
    foreign = f"""() => [...document.querySelectorAll('{USER_LINE}')]
      .some(e => e.textContent.trim().startsWith('user message'))"""
    check('a read-back that lands after its session closed draws nothing',
          held and not until(page, foreign, timeout=1500), f'{len(held)} read-backs held')

    # The label counts every second, not only when a member frame arrives.
    # The crew stream is held after its snapshot, so the next check can send
    # the state that follows.
    crew = page.request.get(f'{BASE}/api/v1/sessions/{RUNNING}/crew').json()
    waiting = json.loads(json.dumps(crew))
    for member in waiting['members']:
        if member['id'] == RUNNING:
            member['session_state'] = 'waiting_for_input'
            member['status'].update({'state': 'idle', 'word': 'ready', 'caption': 'ready'})
    release = staged_crew_stream(page, RUNNING, [('snapshot', crew)], [('snapshot', waiting)])
    leave_session(page)
    open_from_list(page, RUNNING_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    page.evaluate("""(sel) => {
      const label = document.querySelector(sel);
      window.__labels = new Set();
      new MutationObserver(() => {
        if (/· \\d+s$/.test(label.textContent)) window.__labels.add(label.textContent);
      }).observe(label, { childList: true, characterData: true, subtree: true });
    }""", STATUS_LABEL)
    check('a running session counts the seconds since its newest activity',
          until(page, '() => window.__labels.size >= 3', timeout=5000),
          page.evaluate('() => [...window.__labels]'))

    # The crew stream reports a state the session had not when it opened. The
    # label's one-second count must follow the stream, not the state the
    # session opened with.
    release()
    page.wait_for_function(f"() => document.querySelector('{STATUS_LABEL}').hidden", timeout=5000)
    check('the header follows a state the crew stream reports',
          not until(page, f"() => !document.querySelector('{STATUS_LABEL}').hidden", timeout=2500))
    page.unroute(f'**/api/v1/sessions/{RUNNING}/crew/stream')

    leave_session(page)
    open_from_list(page, ASK_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    page.tap(VIEW_TITLE)
    page.wait_for_selector('#activity-log', state='visible')
    rows = page.locator(ACTIVITY_ROW).count()
    check('the activity console holds none of the last session\'s activity', rows == 0, f'{rows} rows')
    page.tap(VIEW_TITLE)

    # The composer holds the focus when a session opens, and the ask composer
    # waits for it to leave. The pending question has the same text and child
    # as the ask session's, so a record of it left behind would take the ask
    # session's answered copy for its own answer.
    leave_session(page)
    open_from_list(page, PENDING_ASK_ROW)
    page.wait_for_selector(ASK_BOX)
    page.evaluate('() => document.activeElement.blur()')
    check('the ask composer shows for a pending question', until(page, shown(ASK_COMPOSER)))

    leave_session(page)
    open_from_list(page, EMPTY_ROW)
    page.evaluate('() => document.activeElement.blur()')
    check('a session with no question shows the chat box, not the last session\'s question',
          not until(page, shown(ASK_COMPOSER), timeout=1500) and page.is_visible(CHAT_ROW))

    leave_session(page)
    open_from_list(page, ASK_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    check('a session opens with its own answered question, whatever the last session asked',
          until(page, f"() => !!document.querySelector('{ASK_BOX} {ASK_ANSWER}')"))

    # A stream that sends one delta and ends: the streamed paragraph is the
    # session's, and the next session's first reply does not replace it.
    page.route('**/api/v1/sessions/empty-session/events*', lambda route: route.fulfill(
        status=200, content_type='text/event-stream', body=sse(delta_frame('streamed words'))))
    leave_session(page)
    open_from_list(page, EMPTY_ROW)
    streamed = until(page, f"""() => [...document.querySelectorAll('{REPLY_LINE}')]
      .some(e => e.textContent.includes('streamed words'))""")
    leave_session(page)
    page.unroute('**/api/v1/sessions/empty-session/events*')
    open_from_list(page, DIAGRAM_ROW)
    check('a session opens with its own first reply after one that was streaming',
          streamed and until(page, f"""() => [...document.querySelectorAll('{REPLY_LINE}')]
            .some(e => e.textContent.includes('Here it is'))"""), f'streamed: {streamed}')
    page.context.close()


def check_diagram(browser, errors):
    page = new_page(browser, errors)
    open_session(page, DIAGRAM)
    check('a mermaid fence draws as a diagram', until(page, shown(DIAGRAM_DRAWN), timeout=20000))
    page.context.close()


def sse(*frames, retry=600000):
    """An event-stream body carrying `frames`, each a frame name and its body.
    The long retry keeps the browser from replaying the body while a check
    reads what it drew."""
    return f'retry: {retry}\n\n' + ''.join(
        f'event: {kind}\ndata: {json.dumps(body)}\n\n' for kind, body in frames)


def staged_stream(page, session_id, first, later):
    """Answers the session's event stream with `first` at once, and holds the
    reconnect that follows it. The returned function answers the held
    reconnect with `later`, so a check can act on the screen in between."""
    held = []
    served = [0]

    def handle(route):
        served[0] += 1
        if served[0] == 1:
            body = sse(*first, retry=50)
        elif served[0] == 2:
            held.append(route)
            return
        else:
            body = sse()
        route.fulfill(status=200, content_type='text/event-stream', body=body)
    page.route(f'**/api/v1/sessions/{session_id}/events*', handle)

    def release():
        wait_for(page, lambda: held)
        held[0].fulfill(status=200, content_type='text/event-stream', body=sse(*later))
    return release


def staged_crew_stream(page, session_id, first, later):
    """Answers the session's crew stream with `first` at once, and holds the
    reconnect that follows it. The returned function answers the held
    reconnect with `later`."""
    held = []
    served = [0]

    def handle(route):
        served[0] += 1
        if served[0] == 1:
            body = sse(*first, retry=50)
        elif served[0] == 2:
            held.append(route)
            return
        else:
            body = sse()
        route.fulfill(status=200, content_type='text/event-stream', body=body)
    page.route(f'**/api/v1/sessions/{session_id}/crew/stream', handle)

    def release():
        wait_for(page, lambda: held)
        held[0].fulfill(status=200, content_type='text/event-stream', body=sse(*later))
    return release


def message_frame(role, block, at_ms=None):
    event = {'kind': 'message', 'message': {'role': role, 'block': block}}
    if at_ms is not None:
        event['at_ms'] = at_ms
    return ('event', {'event': event})


def delta_frame(text):
    return ('delta', {'text': text})


def route_stream(page, session_id, *frames):
    """Answers the session's event stream with `frames` instead of the store's."""
    page.route(f'**/api/v1/sessions/{session_id}/events*', lambda route: route.fulfill(
        status=200, content_type='text/event-stream', body=sse(*frames)))


def wait_for(page, condition, timeout=5000):
    """Whether the Python `condition` becomes true within `timeout` ms."""
    for _ in range(timeout // 100):
        if condition():
            return True
        page.wait_for_timeout(100)
    return condition()


def wait_for_poll(page):
    """Waits for Home's next poll to answer and be drawn."""
    try:
        with page.expect_response(lambda r: r.url.endswith('/api/v1/trees'), timeout=6000):
            pass
    except PlaywrightTimeout:
        return False
    page.wait_for_timeout(300)
    return True


def texts(page, selector):
    return page.eval_on_selector_all(selector, 'els => els.map(e => e.textContent)')


def focused_id(page):
    return page.evaluate('() => document.activeElement ? document.activeElement.id : null')


def rect(page, selector):
    return page.eval_on_selector(
        selector, 'e => { const r = e.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; }')


def check_list(browser, errors):
    page = new_page(browser, errors)
    open_list(page)
    card = page.locator('.bs-session', has_text=LONG_ROW).first
    title = card.locator('.bs-session__title').inner_text()
    check('a summarized tree\'s card leads with its summary', title == LONG_ROW, title)
    faces = card.locator('.bs-avatars .bs-avatar').count()
    check('a tree\'s card shows its crew, the child folded into it', faces == 2, faces)
    check('a child has no card of its own on Home',
          page.locator('.bs-session[data-session="%s"]' % CHILD).count() == 0)
    groups = page.evaluate("() => [...document.querySelectorAll('.session-group')].map(e => e.textContent.split(' · ')[0])")
    check('the groups read Needs you, Working, Idle, in that order, when present',
          groups == [g for g in ['Needs you', 'Working', 'Idle'] if g in groups] and len(groups) > 0, groups)
    asking = page.locator('.bs-session.is-needs-you').count()
    check('a tree with an open question sits under Needs you with its border', asking >= 1, asking)
    polled = wait_for_poll(page)
    check('the cards survive a refresh of the list',
          polled and page.locator('.bs-session', has_text=LONG_ROW).count() == 1)

    def long_needs_you(route):
        response = route.fetch()
        cards = response.json()
        for card in cards:
            if card['root']['id'] == LONG:
                card['group'] = 'needs_you'
        route.fulfill(response=response, json=cards)
    page.route('**/api/v1/trees', long_needs_you)
    polled = wait_for_poll(page)
    first = page.evaluate("""() => {
      const heading = document.querySelector('.session-group');
      const card = heading && heading.nextElementSibling;
      return [heading && heading.textContent.split(' · ')[0], card && card.dataset.session];
    }""")
    check('Home puts each card in the group the control plane names',
          polled and first[0] == 'Needs you'
          and page.locator('.bs-session.is-needs-you[data-session="%s"]' % LONG).count() == 1, first)
    page.unroute('**/api/v1/trees')
    page.context.close()


def check_stamps(browser, errors):
    zone = 'Asia/Kolkata'
    page = new_page(browser, errors, locale='en-US', timezone_id=zone)
    open_session(page, KINDS)
    page.wait_for_selector(f'{REPLY_LINE} >> text=kinds end')
    events = page.request.get(f'{BASE}/api/v1/sessions/{KINDS}/events/history?before=1000000000&messages=200').json()['events']
    first = next(e['event'] for e in events
                 if e['event']['kind'] == 'message' and e['event']['message']['block'].get('text') == 'kinds start')
    local = datetime.fromtimestamp(first['at_ms'] / 1000, ZoneInfo(zone))
    shown_time = page.evaluate("""(sel) => {
      const line = [...document.querySelectorAll(sel)].find(e => e.textContent.trim() === 'kinds start');
      const row = line.closest('.stamp-row');
      return row ? row.querySelector('.ts').textContent : null;
    }""", USER_LINE)
    match = re.fullmatch(r'(\d{1,2}):(\d\d):(\d\d)', shown_time or '')
    check('a line\'s time is the reader\'s local time on a 00-23 clock',
          match and tuple(int(g) for g in match.groups()) == (local.hour, local.minute, local.second),
          f'{shown_time} for {local:%H:%M:%S}')

    unstamped = page.evaluate("""(sel) => [...document.querySelector(sel).children]
      .filter(e => !(e.classList.contains('stamp-row') && e.querySelector(':scope > .ts')))
      .map(e => e.className || e.tagName)""", TRANSCRIPT)
    check('every durable entry carries its time, except a warning, whose event has none',
          unstamped == ['line warning'], unstamped)

    layout = page.evaluate("""(sel) => {
      const line = [...document.querySelectorAll(sel)].find(e => e.textContent.trim() === 'kinds start');
      const row = line.closest('.stamp-row').getBoundingClientRect();
      const ts = line.closest('.stamp-row').querySelector('.ts').getBoundingClientRect();
      const entry = line.getBoundingClientRect();
      return { tsRight: ts.right, tsTop: ts.top, entryLeft: entry.left, entryTop: entry.top,
               entryRight: entry.right, rowRight: row.right };
    }""", USER_LINE)
    check('the time stands in a column beside its entry, on its first line, and the entry takes the rest of the row',
          layout['tsRight'] <= layout['entryLeft'] + 0.5
          and abs(layout['entryRight'] - layout['rowRight']) <= 1
          and abs(layout['tsTop'] - layout['entryTop']) <= 16, layout)

    # A message whose event carries no stamp, then a streamed paragraph.
    route_stream(page, EMPTY,
                 message_frame('user', {'kind': 'text', 'text': 'no stamp'}),
                 delta_frame('streaming words'))
    leave_session(page)
    open_from_list(page, EMPTY_ROW)
    page.wait_for_selector(f'{REPLY_LINE} >> text=streaming words')
    placed = page.evaluate("""([user, reply]) => {
      const bare = [...document.querySelectorAll(user)].find(e => e.textContent === 'no stamp');
      const live = [...document.querySelectorAll(reply)].find(e => e.textContent === 'streaming words');
      const alone = (e) => !!e && e.parentElement.id === 'transcript' && !e.closest('.stamp-row');
      return [alone(bare), alone(live), document.querySelectorAll('#transcript .ts').length];
    }""", [USER_LINE, REPLY_LINE])
    check('an entry whose event has no time draws with no time column', placed[0] and placed[2] == 0, placed)
    check('a streamed paragraph carries no time', placed[1] and placed[2] == 0, placed)
    page.unroute(f'**/api/v1/sessions/{EMPTY}/events*')
    page.context.close()


def check_kinds(browser, errors):
    page = new_page(browser, errors)
    # From the list, so the child's line is drawn with the child's name.
    open_list(page)
    open_from_list(page, KINDS_ROW)
    page.wait_for_selector(f'{REPLY_LINE} >> text=kinds end')
    lines = texts(page, '#transcript .line.mono')
    check('a model call draws as one line with its counts and its cost',
          lines == ['test-model completion (10 in, 3 cached, 5 out, $0.5000)'], lines)
    lines = texts(page, '#transcript .line.context')
    check('a context size note states the count, the window, the percentage and the compaction point',
          lines == ['context: 50000 / 100000 tokens (50%), compaction at 80000'], lines)
    lines = texts(page, '#transcript .line.cleared')
    border = page.eval_on_selector('#transcript .line.cleared', 'e => getComputedStyle(e).borderTopStyle')
    check('a cleared context draws as a break that names its reason and not the fresh instructions',
          len(lines) == 1 and 'starting over' in lines[0] and 'fresh instructions' not in page.inner_text(TRANSCRIPT)
          and border == 'dashed', [lines, border])

    tables = page.evaluate("""() => [...document.querySelectorAll('#transcript table')].map(t => ({
      head: [...t.querySelectorAll('th')].map(c => [c.textContent, getComputedStyle(c).textAlign]),
      rows: [...t.querySelectorAll('tr')].filter(r => r.querySelector('td'))
        .map(r => [...r.querySelectorAll('td')].map(c => [c.textContent, getComputedStyle(c).textAlign])),
    }))""")
    aligned = next((t for t in tables if t['head'] and t['head'][0][0] == 'left'), None)
    check('a table draws each column with the alignment its delimiter row asks for, and the delimiter row is no row',
          aligned is not None
          and [c[0] for c in aligned['head']] == ['left', 'centre', 'right']
          and aligned['head'][1][1] == 'center' and aligned['head'][2][1] == 'right'
          and len(aligned['rows']) == 1
          and [c[0] for c in aligned['rows'][0]] == ['l', 'c', 'r']
          and aligned['rows'][0][0][1] in ('start', 'left')
          and aligned['rows'][0][1][1] == 'center' and aligned['rows'][0][2][1] == 'right', tables)
    prose = page.evaluate("""() => [...document.querySelectorAll('#transcript .msg.assistant p')]
      .some(p => p.textContent === 'a | b')""")
    check('a lone pipe in prose stays prose', prose and len(tables) == 2, len(tables))
    holder = page.evaluate("""() => {
      const wrap = [...document.querySelectorAll('#transcript .md-table-wrap')]
        .find(w => w.querySelector('th') && w.querySelector('th').textContent === 'wide');
      return [wrap.scrollWidth > wrap.clientWidth, getComputedStyle(wrap).overflowX];
    }""")
    result = overflow(page)
    check('a wide table scrolls sideways inside its own holder, and the page does not',
          holder == [True, 'auto'] and fits(result), [holder, result])
    cells = page.evaluate("""() => {
      const th = document.querySelector('#transcript th'), td = document.querySelector('#transcript td');
      const s = (e) => getComputedStyle(e);
      return [s(th).borderTopStyle, s(th).borderTopWidth, s(td).borderTopStyle,
              s(th).backgroundColor !== s(td).backgroundColor];
    }""")
    check('a table\'s cells are ruled and its header row is shaded', cells == ['solid', '1px', 'solid', True], cells)

    results = page.evaluate("""() => [...document.querySelectorAll('#transcript .tool-result')]
      .map(r => [r.textContent, !!r.querySelector('.child-watch')])""")
    by_text = {text.replace('watch', ''): watched for text, watched in results}
    check('a message_child result carries the watch control of the child its call named',
          by_text.get('ok: true') is True, results)
    check('a failed spawn, and another tool\'s result that carries a child id, carry no watch control',
          by_text.get('spawn failedno node') is False
          and any(t.startswith('child_id: ') and w is False for t, w in by_text.items()), results)
    link = page.eval_on_selector('#transcript .line.child-report .child-link', 'e => [e.textContent, e.title]')
    watch = page.locator('#transcript .line.child-report .child-watch').count()
    check('a child\'s line leads with its name, keeps its id in the tooltip, and carries the watch control',
          link[0] == CHILD_NAME and link[1].startswith(CHILD) and watch == 1, [link, watch])

    leave_session(page)
    open_from_list(page, REUSE_ROW)
    page.wait_for_selector('#transcript .tool-result')
    check('a call the last session left unanswered names no child in the next session\'s result',
          page.locator('#transcript .tool-result .child-watch').count() == 0)

    leave_session(page)
    open_from_list(page, ASK_ROW)
    page.wait_for_selector(ASK_BOX)
    check('a child\'s question carries the watch control', page.locator(f'{ASK_BOX} .child-watch').count() == 1)

    leave_session(page)
    open_from_list(page, RUNNING_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    page.tap(VIEW_TITLE)
    page.wait_for_selector('#activity-log', state='visible')
    labels = texts(page, f'{ACTIVITY_ROW} .activity-label')
    check('the activity console lists the session\'s activity', labels == ['working'], labels)
    page.context.close()


def check_member(browser, errors):
    page = new_page(browser, errors)
    open_session(page, LONG)
    check('no crew member\'s screen is open until one is chosen', page.is_hidden(MEMBER))
    length = page.evaluate('history.length')
    page.tap(WATCH_CHILD)
    page.wait_for_selector(MEMBER, state='visible')
    check('a child\'s watch control opens its screen on an entry of its own, named in the address',
          page.evaluate('location.hash') == f'#s={quote(LONG)}&m={quote(CHILD)}'
          and page.evaluate('history.length') == length + 1, page.evaluate('location.hash'))
    page.wait_for_selector(f'{MEMBER_THREAD} >> text=child reply 4')
    labels = page.eval_on_selector_all(f'{MEMBER_THREAD} .bs-msg',
                                       "els => els.map(m => (m.querySelector('.bs-msg__to') || {}).textContent || '')")
    check('a child\'s thread draws its parent\'s instructions as orders and its own replies as posts',
          labels.count('order') == 5 and labels.count('') == 5, labels)
    covered = page.evaluate("""() => ({
      member: document.querySelector('#member-view').checkVisibility(),
      header: document.querySelector('.view-header').checkVisibility(),
      composer: document.querySelector('#input-row').checkVisibility(),
      foot: document.querySelector('#member-foot-text').textContent })""")
    check('on a phone the screen covers the session view, with no message box and a bar that sends the reader to the lead',
          covered['member'] and not covered['header'] and not covered['composer']
          and 'takes orders from' in covered['foot'], covered)
    page.tap(MEMBER_LOG)
    page.wait_for_selector(MEMBER_LOG_LINE)
    streams = page.evaluate('window.__openStreams()')
    check('the member\'s Log follows its own stream beside the session\'s',
          len(streams) == 2 and any(url.endswith(f'/api/v1/sessions/{CHILD}/events') for url in streams), streams)
    page.go_back()
    page.wait_for_selector(MEMBER, state='hidden')
    streams = page.evaluate('window.__openStreams()')
    check('back closes the member\'s screen and its stream and leaves the session open',
          session_showing(page) and page.evaluate('location.hash') == '#s=' + quote(LONG)
          and len(streams) == 1 and not any(CHILD in url for url in streams), streams)
    page.tap(WATCH_CHILD)
    page.wait_for_selector(MEMBER, state='visible')
    page.tap(MEMBER_BACK)
    page.wait_for_selector(MEMBER, state='hidden')
    check('the member\'s ‹ takes the same step back', page.evaluate('location.hash') == '#s=' + quote(LONG))
    page.context.close()

    page = new_page(browser, errors)
    page.goto(f'{BASE}/#s={quote(CHILD)}')
    page.wait_for_selector(MEMBER, state='visible')
    check('a child\'s address opens its tree\'s session with the child\'s screen over it',
          until(page, "(hash) => location.hash === hash", f'#s={quote(LONG)}&m={quote(CHILD)}'),
          page.evaluate('location.hash'))
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    check('back from a child opened by its address lands on the list',
          list_showing(page) and page.evaluate('location.hash') == '')
    page.context.close()

    page = new_page(browser, errors)
    route_stream(page, CHILD,
                 ('event', {'event': {'kind': 'state', 'state': 'running', 'at_ms': 1}}),
                 ('event', {'event': {'kind': 'activity', 'phase': 'wake_started', 'at_ms': 1}}),
                 message_frame('assistant', {'kind': 'ask', 'message': 'Child question?', 'options': ['a', 'b']}, 1),
                 message_frame('assistant', {'kind': 'ask', 'message': 'Child question?', 'options': ['a', 'b'],
                                             'answer': 'a'}, 2))
    open_session(page, LONG)
    before = page.evaluate(f"""() => [document.querySelector('#view-state-dot').className,
      document.querySelector('{STATUS_LABEL}').textContent,
      document.querySelectorAll('#transcript > *').length]""")
    page.tap(WATCH_CHILD)
    page.wait_for_selector(MEMBER, state='visible')
    page.tap(MEMBER_LOG)
    page.wait_for_selector('#member-log .ask .answer')
    asks = page.eval_on_selector_all('#member-log .ask', 'els => els.map(e => e.querySelectorAll(".answer").length)')
    check('a child\'s question and its answered copy are one box in its Log', asks == [1], asks)
    after = page.evaluate(f"""() => [document.querySelector('#view-state-dot').className,
      document.querySelector('{STATUS_LABEL}').textContent,
      document.querySelectorAll('#transcript > *').length]""")
    check('a child\'s frames leave the session\'s header and transcript alone', after == before, [before, after])
    page.context.close()


def tree_rows(page):
    """Each Crew row's name, state word, and the name of the row it hangs under."""
    return page.eval_on_selector_all('#crew-tree .tree-row', """rows => rows.map(row => {
      const kids = row.parentElement.parentElement;
      const above = kids.classList.contains('tree-kids')
        ? kids.parentElement.querySelector(':scope > .tree-row .tree-row__name') : null;
      return [row.querySelector('.tree-row__name').textContent,
              row.querySelector('.bs-status').textContent,
              above ? above.textContent : null];
    })""")


def check_chain(browser, errors):
    page = new_page(browser, errors, view='chat')
    page.goto(f'{BASE}/#s={quote(CHAIN)}')
    page.wait_for_selector(f'{CHAT} .bs-ask')
    chat = page.inner_text(CHAT)
    check('Chat holds the lead\'s conversation and none of a child\'s own text',
          'Build the Windows service' in chat and 'I split the work two ways.' in chat
          and 'builder is mapping' not in chat, chat)
    rows = page.eval_on_selector_all(f'{CHAT} .bs-order', """rows => rows.map(r => [
      r.querySelector('.bs-order__name').textContent, r.querySelector('.bs-status').textContent])""")
    check('the lead\'s orders are one card, each row ending on what its child did with it',
          rows == [['Reviewer', 'done'], ['Builder', 'asked']], rows)
    lines = texts(page, f'{CHAT} .bs-signal')
    check('a child\'s report to the lead is one line, and a question the lead passed on leaves no line',
          lines == ['Reviewer reported to Lead: Task 2 passes. One P2 on the log line.'], lines)
    card = page.evaluate(f"""() => {{
      const card = document.querySelector('{CHAT} .bs-ask');
      const text = (sel) => (card.querySelector(sel) || {{}}).textContent;
      return [text('.bs-ask__who'), text('.bs-ask__path'), text('.bs-ask__route')];
    }}""")
    check('a passed-on question names the member that asked it and the way it came up',
          card == ['Researcher asks you', 'Researcher › Builder › Lead › You',
                   'Your answer goes to Researcher word for word.'], card)
    check('the message box names the lead', page.get_attribute(COMPOSER, 'placeholder') == 'Message Lead…',
          page.get_attribute(COMPOSER, 'placeholder'))
    bar = page.inner_text('#crew-bar-text')
    check('the crew bar says who asks the reader', '1 asks you' in bar, bar)

    page.tap('#crew-bar')
    page.wait_for_selector('#crew-tree .tree-row')
    rows = tree_rows(page)
    check('Crew hangs each member under the member that ordered it, at any depth',
          rows == [['Lead', 'needs you', None], ['Reviewer', 'done', 'Lead'], ['Builder', 'waiting', 'Lead'],
                   ['Researcher', 'asks you', 'Builder']], rows)
    flow = page.eval_on_selector_all('#flow-list .flow-row', 'rows => rows.map(r => r.dataset.kind)')
    check('Flow lists every order, report and question, newest first',
          flow == ['question', 'ask', 'ask', 'order', 'report', 'order', 'order', 'order'], flow)
    page.tap('#flow-chips [data-flow="report"]')
    reports = page.eval_on_selector_all('#flow-list .flow-row', 'rows => rows.map(r => r.dataset.kind)')
    check('the Reports chip shows only reports', reports == ['report'], reports)
    page.tap('#flow-chips [data-flow="all"]')

    page.tap(f'#crew-tree .tree-row[data-member="{CHAIN_RESEARCHER}"]')
    page.wait_for_selector(MEMBER, state='visible')
    head = page.evaluate("""() => [document.querySelector('#member-title').textContent,
      document.querySelector('#member-sub').textContent, document.querySelector('#member-foot-text').textContent,
      document.querySelector('#btn-ask-lead').textContent]""")
    check('a grandchild\'s screen names its path and the parent it takes orders from',
          head[0] == 'Researcher' and head[1].startswith('Lead › Builder › Researcher')
          and head[2] == 'Researcher takes orders from Builder. To change its work, tell Lead.'
          and head[3] == 'Ask Lead', head)
    labels = page.eval_on_selector_all(f'{MEMBER_THREAD} .bs-msg', """els => els.map(m => [
      m.querySelector('.bs-msg__head').firstChild.textContent, (m.querySelector('.bs-msg__to') || {}).textContent])""")
    check('a member\'s thread shows the order it received and the question it asked its parent',
          labels == [['Builder', 'order'], ['Researcher', 'asked Builder']], labels)
    page.tap('#btn-ask-lead')
    page.wait_for_selector(MEMBER, state='hidden')
    check('Ask Lead opens Chat with the member named in the message box',
          page.get_attribute(VIEW, 'data-view') == 'chat' and page.input_value(COMPOSER) == 'About Researcher: ',
          page.input_value(COMPOSER))

    page.tap('#view-tabs [data-view="crew"]')
    page.tap(f'#crew-tree .tree-row[data-member="{CHAIN_BUILDER}"]')
    page.wait_for_selector(MEMBER, state='visible')
    crew = page.eval_on_selector_all('#member-crew .bs-order', """rows => rows.map(r => [
      r.querySelector('.bs-order__name').textContent, r.querySelector('.bs-status').textContent])""")
    check('a member\'s screen lists the crew it ordered', crew == [['Researcher', 'asks you']], crew)
    page.go_back()
    page.wait_for_selector(MEMBER, state='hidden')
    page.tap(f'#crew-tree .tree-row[data-member="{CHAIN}"]')
    check('the lead\'s node opens its Log', until(page, f"() => document.querySelector('{VIEW}').dataset.view === 'log'"))
    page.context.close()

    page = new_page(browser, errors, size=(1280, 800), touch=False, view='chat')
    page.goto(f'{BASE}/#s={quote(CHAIN)}')
    page.wait_for_selector('#crew-tree .tree-row')
    shown_now = page.evaluate("""() => ['crew-view', 'tasks-view', 'files-view', 'chat-view']
      .map(id => document.getElementById(id).checkVisibility())""")
    check('from 900px Crew stands beside Chat in its own column', shown_now == [True, False, False, True], shown_now)
    page.click('.side-switch [data-side="tasks"]')
    shown_now = page.evaluate("""() => ['crew-view', 'tasks-view', 'files-view']
      .map(id => document.getElementById(id).checkVisibility())""")
    check('the column\'s chips switch it to Tasks', shown_now == [False, True, False], shown_now)
    page.context.close()


def check_files(browser, errors):
    """Chat folds tool calls into a line that lists them on a tap, shows a
    write's lines with a tap for the rest, and says an edit failed. Files
    opens the written file's lines."""
    page = new_page(browser, errors, view='chat')
    page.goto(f'{BASE}/#s={quote(FILES)}')
    page.wait_for_selector(f'{CHAT} .bs-count.error')
    fold = page.locator(f'{CHAT} .bs-activity').first
    check('tool calls fold into one line', fold.inner_text() == 'read 2 files', fold.inner_text())
    fold.tap()
    calls = texts(page, f'{CHAT} .bs-activity__call')
    check('a tap on the folded line lists each call and what it works on',
          calls == ['file_read a.md', 'file_read b.md'], calls)
    card = f'{CHAT} .bs-diff:has(.bs-diff__path:text-is("notes.md"))'
    lines = texts(page, f'{card} .bs-diff__line')
    more = texts(page, f'{card} .bs-diff__more')
    check('a write\'s card shows its first lines and how many more there are',
          lines == [f'note line {i}' for i in range(1, 7)] and more == ['2 more lines'], [lines, more])
    page.tap(f'{card} .bs-diff__more')
    lines = texts(page, f'{card} .bs-diff__line')
    check('a tap on the card shows every line', len(lines) == 8, lines)
    failed_card = f'{CHAT} .bs-diff:has(.bs-diff__path:text-is("a.md"))'
    failed = texts(page, f'{failed_card} .bs-count')
    lines = texts(page, f'{failed_card} .bs-diff__line')
    check('a failed edit\'s card says it failed in place of its counts and keeps its lines',
          failed == ['failed'] and lines == ['x', 'y'], [failed, lines])
    page.tap('#view-tabs [data-view="files"]')
    page.tap('#files-list .bs-file')
    page.wait_for_selector('#files-list .bs-diff')
    lines = texts(page, '#files-list .bs-diff .bs-diff__line')
    check('a tap on a written file in Files shows its lines', len(lines) == 8, lines)
    page.context.close()


def check_addresses(browser, errors):
    page = new_page(browser, errors)
    page.goto(f'{BASE}/#s=%E0%A4%A')
    page.wait_for_function("""([sel, n]) => document.querySelectorAll(sel).length >= n""", arg=[SESSION_ROW, LIST_ROWS])
    check('an address whose session id does not decode shows the list', list_showing(page))
    page.context.close()

    # Safari copies the entry's state onto an address pasted over it, so the
    # new entry carries another session's state. Chromium does not, so the
    # check writes that entry itself, and a load opens it.
    page = new_page(browser, errors)
    open_session(page, LONG)
    page.evaluate("(id) => history.pushState(history.state, '', '#s=' + encodeURIComponent(id))", ASK)
    page.reload()
    moved = until(page, """(sel) => [...document.querySelectorAll(sel)]
      .some(e => e.textContent.trim().startsWith('after'))""", USER_LINE)
    page.go_back()
    check('an address that carries another session\'s entry opens its own session, with the list under it',
          moved and until(page, f"() => document.querySelector('{VIEW}').hidden && location.hash === ''")
          and list_showing(page))
    page.context.close()

    page = new_page(browser, errors)
    open_list(page)
    open_from_list(page, LONG_ROW)
    page.wait_for_selector(TRANSCRIPT_LINE)
    length = page.evaluate('history.length')
    page.reload()
    page.wait_for_selector(TRANSCRIPT_LINE)
    kept = session_showing(page) and page.evaluate('history.length') == length
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    check('a reload keeps the open session and adds no entry', kept and list_showing(page))
    page.context.close()

    closed = "() => location.hash === '' && document.querySelector('#session-view').hidden"
    page = new_page(browser, errors, http_errors=True)
    page.on('dialog', lambda dialog: dialog.accept())
    open_list(page)
    page.route(f'**/api/v1/sessions/{EMPTY}', lambda route: route.fulfill(status=404, content_type='application/json', body=error_body('session_not_found', 'no such session')))
    page.locator(SESSION_ROW, has_text=EMPTY_ROW).first.tap()
    check('a session the control plane no longer has closes, and the address stops naming it',
          until(page, closed) and list_showing(page) and 'ended' in page.inner_text('#status'))
    page.unroute(f'**/api/v1/sessions/{EMPTY}')

    crew = page.request.get(f'{BASE}/api/v1/sessions/{EMPTY}/crew').json()
    release = staged_crew_stream(page, EMPTY, [('snapshot', crew)], [('ended', {})])
    open_from_list(page, EMPTY_ROW)
    release()
    check('a session whose crew ends closes, and the address stops naming it',
          until(page, closed, timeout=7000) and list_showing(page))
    page.unroute(f'**/api/v1/sessions/{EMPTY}/crew/stream')

    def stopped(route):
        if route.request.method == 'DELETE':
            route.fulfill(status=204, body='')
        else:
            route.continue_()
    page.route(f'**/api/v1/sessions/{EMPTY}', stopped)
    open_from_list(page, EMPTY_ROW)
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.tap('#btn-stop')
    check('a stopped session closes, and the address stops naming it', until(page, closed) and list_showing(page))
    page.unroute(f'**/api/v1/sessions/{EMPTY}')

    # A detail reply held until the pane has moved on to another session.
    for late, what in [('body', 'a late reply for a session the pane left leaves the header alone'),
                       ('404', 'a late "no such session" for a session the pane left closes nothing'),
                       ('abort', 'a late failure for a session the pane left writes nothing to the status line')]:
        held = []
        page.route(f'**/api/v1/sessions/{ASK}', lambda route: held.append(route))
        open_from_list(page, ASK_ROW)
        wait_for(page, lambda: held)
        leave_session(page)
        open_from_list(page, EMPTY_ROW)
        for route in held:
            if late == 'body':
                response = route.fetch()
                body = response.json()
                body.update({'node': 'other-node', 'dir': '/elsewhere'})
                route.fulfill(response=response, json=body)
            elif late == '404':
                route.fulfill(status=404, content_type='application/json', body=error_body('session_not_found', 'no such session'))
            else:
                route.abort()
        page.unroute(f'**/api/v1/sessions/{ASK}')
        page.wait_for_timeout(800)
        header = page.evaluate("() => [document.querySelector('#view-node').textContent, document.querySelector('#view-dir').textContent]")
        status = page.inner_text('#status')
        check(what, held and session_showing(page) and page.evaluate('location.hash') == '#s=' + quote(EMPTY)
              and header == ['node-1', '/work/repo'] and not status.startswith('session: '),
              [len(held), header, status])
        leave_session(page)
    page.context.close()


def check_leaving_clears_the_view(browser, errors):
    # The fork's route is held and then aborted, so the browser logs the failed
    # request it was made to fail: this page declares its own error responses.
    page = new_page(browser, errors, http_errors=True)
    # A request the reader walks away from must not hold the next screen's
    # control or leave its note there. The fork's request is held open, so
    # nothing but the teardown can give the control back: the handler's own
    # re-enable belongs to the screen the request was made for.
    held = []
    page.route('**/fork', lambda route: held.append(route))
    open_session(page, LONG)
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.tap('#btn-fork')
    check('a fork in flight turns the control off and names what it waits for',
          until(page, "() => document.querySelector('#view-fork').textContent === 'forking…'")
          and page.is_disabled('#btn-fork'), page.inner_text('#view-fork'))
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    open_from_list(page, LONG_ROW)
    left_behind = page.evaluate("""() => {
      const $ = (id) => document.getElementById(id);
      return {
        disabled: [$('btn-fork').disabled, $('btn-clear').disabled],
        notes: [$('view-fork').textContent, $('view-clear').textContent],
      };
    }""")
    check('a request left behind holds no control and leaves no note on the next session',
          left_behind == {'disabled': [False, False], 'notes': ['', '']}, left_behind)
    for route in held:
        route.abort()
    page.unroute('**/fork')

    page.tap(WATCH_CHILD)
    page.wait_for_selector(MEMBER, state='visible')
    page.go_back()
    page.wait_for_selector(MEMBER, state='hidden')
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    state = page.evaluate("""() => {
      const $ = (id) => document.getElementById(id);
      return {
        sheets: [$('view-sheet').hidden, $('ask-sheet').hidden],
        text: ['view-node', 'view-dir', 'view-id-copy', 'view-sheet-meta', 'view-waiting', 'view-permission', 'view-fork', 'view-clear']
          .map(id => $(id).textContent).join(''),
        waiting: $('view-waiting').hidden,
        footer: [$('input-row').hidden, $('member-view').hidden],
        rows: ['row-permission', 'row-persona', 'row-fork', 'row-clear', 'row-stop'].map(id => $(id).hidden),
        permission: $('btn-permission').textContent,
        dot: $('view-state-dot').className,
        persona: $('persona-name').value,
      };
    }""")
    check('leaving a session clears its header and sheet, closes its sheets and gives the footer back', state == {
        'sheets': [True, True], 'text': '', 'waiting': True, 'footer': [False, True],
        'rows': [False] * 5, 'permission': 'Switch to read-only', 'dot': 'dot', 'persona': '',
    }, state)
    page.context.close()


def check_composer(browser, errors):
    for touch in (True, False):
        label = 'a touch screen' if touch else 'a fine pointer'
        page = new_page(browser, errors, touch=touch)
        press = page.tap if touch else page.click
        posts = []

        def sent(route):
            posts.append(route.request.post_data_json)
            route.fulfill(status=200, content_type='application/json', body='{}')
        page.route('**/messages', sent)
        open_session(page, LONG)
        check(f'opening a session focuses the chat box on {label}',
              until(page, "() => document.activeElement && document.activeElement.id === 'input'"))

        page.fill(COMPOSER, 'hello')
        page.evaluate('() => document.activeElement.blur()')
        page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = t.scrollHeight / 2; }')
        until(page, shown(BOTTOM_CONTROL))
        press('#btn-send')
        delivered = wait_for(page, lambda: posts) and posts[0].get('content') == 'hello'
        check(f'sending returns the transcript to the bottom on {label}',
              delivered and until(page, AT_BOTTOM, TRANSCRIPT)
              and until(page, "(sel) => document.querySelector(sel).value === ''", COMPOSER), posts)
        if touch:
            check('on a touch screen, sending leaves the focus where the tap put it', focused_id(page) != 'input')
        else:
            check('on a fine pointer, sending gives the focus back to the chat box',
                  until(page, "() => document.activeElement.id === 'input'"))

        page.fill(COMPOSER, 'again')
        page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = t.scrollHeight / 2; }')
        until(page, shown(BOTTOM_CONTROL))
        page.focus(COMPOSER)
        page.keyboard.press('Control+Enter')
        check(f'Ctrl+Enter sends the chat box on {label}',
              wait_for(page, lambda: len(posts) == 2) and posts[1].get('content') == 'again'
              and until(page, AT_BOTTOM, TRANSCRIPT), posts)

        page.evaluate('() => document.activeElement.blur()')
        page.dispatch_event('#input-row', 'click')
        check(f'a tap on the chat box\'s row focuses the field on {label}', focused_id(page) == 'input')

        page.goto(f'{BASE}/#s={quote(PENDING_ASK)}')
        page.wait_for_selector(ASK_BOX)
        if touch:
            check('the ask composer waits while the chat box holds the focus',
                  not until(page, shown(ASK_COMPOSER), timeout=1000) and page.is_visible(CHAT_ROW)
                  and focused_id(page) == 'input')
        page.evaluate('() => document.activeElement.blur()')
        until(page, shown(ASK_COMPOSER))
        press('#btn-ask-type')
        page.wait_for_selector('#ask-free', state='visible')
        if touch:
            check('on a touch screen, answering in your own words leaves the focus where the tap put it',
                  focused_id(page) != 'ask-input')
        else:
            check('on a fine pointer, answering in your own words focuses the answer field',
                  until(page, "() => document.activeElement.id === 'ask-input'"))

        page.goto(f'{BASE}/#s={quote(OPEN_ASK)}')
        page.wait_for_selector(ASK_BOX)
        page.evaluate('() => document.activeElement.blur()')
        page.wait_for_selector('#ask-free', state='visible')
        if touch:
            check('on a touch screen, a question with no options does not take the focus',
                  not until(page, "() => document.activeElement.id === 'ask-input'", timeout=1000))
        else:
            check('on a fine pointer, a question with no options focuses its answer field',
                  until(page, "() => document.activeElement.id === 'ask-input'"))
        page.context.close()

    page = new_page(browser, errors)
    route_stream(page, EMPTY, *[delta_frame(f'streamed line {i}\n') for i in range(200)])
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    grew = until(page, "(sel) => { const t = document.querySelector(sel); return t.scrollHeight > t.clientHeight * 2; }",
                 TRANSCRIPT)
    check('a transcript at its newest line follows the lines that arrive', grew and until(page, AT_BOTTOM, TRANSCRIPT))
    page.context.close()


def check_layout(browser, errors):
    page = new_page(browser, errors)
    open_session(page, LONG)
    page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = t.scrollHeight / 2; }')
    until(page, shown(BOTTOM_CONTROL))
    place = page.evaluate("""() => {
      const r = (sel) => document.querySelector(sel).getBoundingClientRect();
      const b = r('#btn-bottom'), t = r('#transcript'), c = r('#input-row');
      return { w: b.width, h: b.height, right: t.right - b.right, above: c.top - b.bottom,
               inside: b.top >= t.top && b.left >= t.left };
    }""")
    check('the bottom control floats in the transcript\'s lower corner above the chat box, at thumb size',
          place['w'] >= 44 and place['h'] >= 44 and 0 <= place['right'] <= 32 and 0 <= place['above'] <= 32
          and place['inside'], place)
    page.context.close()

    hidden_shown = """() => [...document.querySelectorAll('[hidden]')]
      .filter(e => getComputedStyle(e).display !== 'none').map(e => e.id || e.className || e.tagName)"""
    page = new_page(browser, errors)
    for size in (PORTRAIT, LANDSCAPE):
        label = f'{size[0]}x{size[1]}'
        page.set_viewport_size({'width': size[0], 'height': size[1]})
        open_list(page)
        on_list = page.evaluate(hidden_shown)
        open_session(page, LONG)
        in_session = page.evaluate(hidden_shown)
        check(f'every hidden element is off the screen at {label}', not on_list and not in_session,
              [on_list, in_session])

    page.set_viewport_size({'width': PORTRAIT[0], 'height': PORTRAIT[1]})
    open_list(page)
    doc = page.evaluate('() => [document.scrollingElement.scrollHeight, window.innerHeight]')
    screens = []
    for strip, tab, listing, back in [
        ('#health-strip', '#machines-tab', '#machines-list', '#btn-machines-back'),
        ('#skills-strip', '#skills-tab', '#skills-list', '#btn-skills-back'),
        ('#mcp-strip', '#mcp-tab', '#mcp-list', '#btn-mcp-back'),
    ]:
        page.tap(strip)
        page.wait_for_selector(tab, state='visible')
        screens.append(page.evaluate("""([tab, listing]) => {
          const t = document.querySelector(tab).getBoundingClientRect();
          const l = document.querySelector(listing);
          return [Math.round(t.bottom) <= window.innerHeight, getComputedStyle(l).overflowY,
                  Math.round(l.getBoundingClientRect().bottom) <= window.innerHeight];
        }""", [tab, listing]))
        page.tap(back)
        page.wait_for_selector(tab, state='hidden')
    check('the document never scrolls, and each tab scrolls its own list inside the screen',
          doc[0] <= doc[1] and all(s == [True, 'auto', True] for s in screens), [doc, screens])

    page.goto(f'{BASE}/ui#s={quote(DIAGRAM)}')
    check('a mermaid fence draws as a diagram on the page served at /ui',
          until(page, shown(DIAGRAM_DRAWN), timeout=20000))
    page.context.close()


def check_keyboard_limits(browser, errors):
    page = new_page(browser, errors, stub_viewport=True)
    open_session(page, LONG)
    page.tap(COMPOSER)
    raw = """() => { const r = document.querySelector('#session-view').getBoundingClientRect();
                    return [Math.round(r.top), Math.round(r.height)]; }"""

    def viewport(height, offset_top, scroll_y, quiet=False):
        page.evaluate('(a) => window.__viewportStub.' + ('quiet' if quiet else 'set') + '(...a)',
                      [height, offset_top, scroll_y])

    def settles_at(box, timeout=3000):
        return until(page, f'(box) => JSON.stringify(({raw})()) === JSON.stringify(box)', box, timeout=timeout)

    viewport(500, 0, 0)
    settled = settles_at([0, 500])
    viewport(200, 0, 0)
    ok, box = view_covers_visible_part(page)
    check('a keyboard that leaves a small part of the screen: the view covers that part, composer included',
          settled and ok, box)

    viewport(500, 0, 0)
    settled = settles_at([0, 500])
    viewport(PORTRAIT[1] + 100, 0, 0)
    taller = not until(page, f'() => ({raw})()[1] !== 500', timeout=800)
    viewport(0, 0, 0)
    empty = not until(page, f'() => ({raw})()[1] !== 500', timeout=800)
    check('a viewport report taller than the screen, or empty, is not a keyboard',
          settled and taller and empty, page.evaluate(raw))

    viewport(500, 600, 200)
    ok, box = view_covers_visible_part(page)
    check('an offset past the short viewport, with a document scroll: both are undone and the view covers the visible part',
          ok and until(page, DOCUMENT_AT_TOP), box)

    viewport(600, 0, 0)
    settled, _ = view_covers_visible_part(page)
    page.wait_for_timeout(100)
    viewport(500, 344, 0, quiet=True)
    ok, box = view_covers_visible_part(page, timeout=1500)
    check('a keyboard still moving after its last report: the view catches up once it settles',
          settled and ok, box)

    viewport(500, 0, 0)
    settles_at([0, 500])
    page.evaluate("() => document.getElementById('btn-copy-id').click()")
    page.wait_for_selector('#toast', state='visible')
    toast = page.evaluate("""() => { const t = document.querySelector('#toast');
      return [t.getBoundingClientRect().bottom, getComputedStyle(t).pointerEvents]; }""")
    check('a toast stands above the keyboard and takes no tap', toast[0] <= 500 and toast[1] == 'none', toast)
    page.evaluate('() => window.__viewportStub.set(null, 0, null)')
    page.context.close()


def screen_in_flow(page, screen):
    """Whether `screen` is a child of the body in its normal flow, covering
    the whole screen."""
    return page.eval_on_selector(screen, """s => {
      const r = s.getBoundingClientRect();
      return s.parentElement === document.body && getComputedStyle(s).position === 'static'
        && Math.round(r.top) === 0 && Math.round(r.height) === window.innerHeight;
    }""")


def check_screens(browser, errors):
    """The list, a session and each tab are screens: exactly one is in the
    page at a time, in the body's flow, and it covers the screen."""
    page = new_page(browser, errors)
    open_list(page)
    check('the list is the only screen in the page, in flow over the whole screen',
          list_showing(page) and screen_in_flow(page, HOME_SCREEN), screens_shown(page))
    for strip, tab, back in [
        ('#health-strip', '#machines-tab', '#btn-machines-back'),
        ('#skills-strip', '#skills-tab', '#btn-skills-back'),
        ('#mcp-strip', '#mcp-tab', '#btn-mcp-back'),
        ('#crew-strip-btn', '#crew-tab', '#btn-crew-back'),
        ('#projects-strip', '#projects-tab', '#btn-projects-back'),
    ]:
        page.tap(strip)
        page.wait_for_selector(tab, state='visible')
        check(f'{tab} is the only screen in the page, in flow over the whole screen',
              screens_shown(page) == [tab] and screen_in_flow(page, tab), screens_shown(page))
        page.tap(back)
        page.wait_for_selector(tab, state='hidden')
        check(f'leaving {tab} leaves the list as the only screen', list_showing(page), screens_shown(page))

    open_from_list(page, LONG_ROW)
    check('a session is the only screen in the page, in flow over the whole screen',
          session_showing(page) and screen_in_flow(page, VIEW), screens_shown(page))
    # A session reached by forward while a tab shows replaces the tab.
    leave_session(page)
    page.tap('#health-strip')
    page.wait_for_selector('#machines-tab', state='visible')
    page.go_forward()
    page.wait_for_selector(VIEW, state='visible')
    check('a session opened while a tab shows is the only screen in the page',
          session_showing(page), screens_shown(page))
    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    check('back from it leaves the list as the only screen', list_showing(page), screens_shown(page))
    page.context.close()


def check_projects(browser, errors):
    """The Projects tab opens on the one seeded project: two lanes off main,
    the file both change, the branch only on GitHub, and why pull requests
    are off. A lane opens on its files and commits, Live names who did what,
    and a session's header opens the map on its own lane and returns to it.
    From 900px the lanes are drawn off main, with Live beside them."""
    page = new_page(browser, errors)
    open_list(page)
    page.tap('#projects-strip')
    page.wait_for_selector('.pm-lane .pm-branch')
    branches = texts(page, '.pm-lane .pm-branch')
    check('one project opens on its map, a card per lane',
          sorted(branches) == ['crew-view', 'project-map'], branches)
    check('the title names the repository', page.inner_text('#project-title') == 'bosun')
    warn = page.inner_text('#project-warn')
    check('a file two lanes change is named above the lanes',
          'api.rs is changing on crew-view and project-map' in warn, warn)
    moving = page.locator('.bs-label', has_text='Moving').count()
    check('the running session\'s lane is under Moving', moving == 1, moving)
    main = page.inner_text('#project-main')
    check('a branch only on GitHub is one quiet line', '1 more branch is only on GitHub' in main, main)
    check('without a token the map says why it has no pull requests', 'no github_token' in main, main)
    meta = page.locator('.pm-lane', has_text='project-map').locator('.pm-meta').inner_text()
    check('a lane counts ahead, behind, not pushed and not committed',
          all(part in meta for part in ['2 ahead', '1 behind', '1 not pushed', '1 not committed']), meta)

    page.locator('.pm-lane', has_text='project-map').tap()
    page.wait_for_selector('.pm-detail')
    detail = page.eval_on_selector('#project-side', 'side => side.textContent')
    check('a lane opens on its files not committed and its commits',
          'Not committed · 1' in detail and 'watch.rs' in detail and 'Draw the lanes' in detail, detail)
    check('the open lane takes the list\'s place on a phone', not page.is_visible('#project-main'))
    page.tap('#btn-projects-back')
    page.wait_for_selector('#project-main', state='visible')
    page.tap('[data-pm="live"]')
    page.wait_for_selector('.pm-event')
    feed = texts(page, '.pm-event__text')
    check('Live names the edit and who made it',
          any('created watch.rs' in line for line in feed), feed)
    check('Live names the overlap', any('api.rs is changing on two branches' in line for line in feed), feed)
    page.tap('#btn-projects-back')
    page.wait_for_selector('#projects-tab', state='hidden')
    check('back from the map returns Home', list_showing(page), screens_shown(page))

    open_from_list(page, 'the map session')
    page.wait_for_selector('#btn-project', state='visible')
    page.tap('#btn-project')
    page.wait_for_selector('.pm-detail')
    head = page.inner_text('.pm-detail__head')
    check('the session\'s header opens the map on its own lane', 'project-map' in head, head)
    page.tap('#btn-projects-back')
    page.tap('#btn-projects-back')
    page.wait_for_selector(VIEW, state='visible')
    check('back from the map returns to the session', session_showing(page), screens_shown(page))
    page.context.close()

    page = new_page(browser, errors, size=(1280, 800), touch=False)
    open_list(page)
    page.click('#projects-strip')
    page.wait_for_selector('.pm-map svg')
    lanes = page.locator('.pm-map svg .m-lane').count()
    check('from 900px the lanes are drawn off main', lanes >= 2, lanes)
    check('the two lanes that share a file are joined', page.locator('.m-overlap').count() == 1)
    check('Live stands beside the map', page.is_visible('#project-side .pm-event'))
    page.locator('.pm-card', has_text='crew-view').click()
    page.wait_for_selector('#project-side .pm-detail')
    check('a lane opens beside the map, which stays', page.is_visible('.pm-map'))
    page.click('.pm-detail__close')
    page.wait_for_selector('#project-side .pm-event')
    check('closing the lane brings Live back', True)
    page.context.close()


def check_viewport_report(browser, errors):
    """With `?viewport-report` in the address the pane sends what it sees of
    the viewport as each event arrives, in batches at most four a second;
    without it, nothing."""
    keys = {'at', 'event', 'inner_width', 'inner_height', 'visual', 'scroll_y', 'scroll_height',
            'view', 'composer', 'focused'}

    def record(page):
        page.add_init_script(RECORD_REPORTS)
        sent = []
        page.on('response', lambda response: response.url.endswith('/viewport-report') and sent.append(
            (response.request.post_data_json, response.status)))
        return sent

    def samples(sent):
        return [sample for body, _ in sent for sample in body['samples']]

    for query in ('?viewport-report', ''):
        page = new_page(browser, errors)
        sent = record(page)
        page.goto(f'{BASE}/{query}#s={quote(LONG)}')
        page.wait_for_selector(TRANSCRIPT_LINE)
        page.tap(COMPOSER)
        # A burst of resizes, as a keyboard's movement sends.
        for height in range(844, 500, -20):
            page.set_viewport_size({'width': PORTRAIT[0], 'height': height})
        if query:
            focused = until(page, '() => document.activeElement.id === "input"')
            page.wait_for_timeout(1200)
            taken = samples(sent)
            pages = {body['page'] for body, _ in sent}
            check('with ?viewport-report the pane sends its viewport samples from one page load, each batch taken with 204',
                  focused and taken and all(set(sample) == keys for sample in taken) and len(pages) == 1
                  and all(status == 204 for _, status in sent)
                  and any(sample['focused'] == 'textarea#input' and sample['composer'] for sample in taken),
                  sent[:2])
            # Chromium sends one resize per frame, so a burst gives fewer events
            # than steps.
            check('the burst\'s resizes are sampled, and the samples arrive in the order they were taken',
                  any(sample['event'] == 'resize' for sample in taken)
                  and [s['at'] for s in taken] == sorted(s['at'] for s in taken),
                  [s['event'] for s in taken])
            starts = page.evaluate('() => window.__reportTimes')
            gaps = [round(b - a) for a, b in zip(starts, starts[1:])]
            check('the batches come at most four a second', gaps and min(gaps) >= 240, gaps)
        else:
            page.wait_for_timeout(1200)
            check('without ?viewport-report the pane sends no report', not sent, len(sent))
        page.context.close()

    # A scroll the pane undoes reaches the report as it arrived.
    page = new_page(browser, errors, stub_viewport=True)
    sent = record(page)
    page.goto(f'{BASE}/?viewport-report#s={quote(LONG)}')
    page.wait_for_selector(TRANSCRIPT_LINE)
    page.tap(COMPOSER)
    page.evaluate('(a) => window.__viewportStub.set(...a)', [500, 0, 344])
    undone = until(page, DOCUMENT_AT_TOP)
    seen = False
    for _ in range(30):
        if any(sample['scroll_y'] == 344 for sample in samples(sent)):
            seen = True
            break
        page.wait_for_timeout(100)
    check('a document scroll the pane undoes still reaches the report with its scroll',
          undone and seen, [(s['event'], s['scroll_y']) for s in samples(sent)][-5:])
    page.evaluate('() => window.__viewportStub.set(null, 0, null)')
    page.context.close()


def check_fork(browser, errors):
    page = new_page(browser, errors, http_errors=True)
    held = []
    page.route('**/fork', lambda route: held.append(route))
    open_session(page, LONG)
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.tap('#btn-fork')
    wait_for(page, lambda: held)
    check('the fork control is off while the clone runs', held and page.is_disabled('#btn-fork'))
    for route in held:
        route.fulfill(status=200, content_type='application/json', body=json.dumps({'id': EMPTY}))
    page.unroute('**/fork')
    check('a fork opens the fork',
          until(page, "(hash) => location.hash === hash", '#s=' + quote(EMPTY))
          and page.is_hidden(SHEET) and not page.is_disabled('#btn-fork'))

    page.route('**/fork', lambda route: route.fulfill(
        status=409, content_type='application/json', body=error_body('not_forkable', 'no repository')))
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.tap('#btn-fork')
    refused = until(page, "() => document.querySelector('#view-fork').textContent === 'fork: no repository'")
    check('a refused fork says so in the sheet, and the control comes back',
          refused and page.is_visible(SHEET) and not page.is_disabled('#btn-fork'))
    page.context.close()


def check_clear(browser, errors):
    page = new_page(browser, errors, http_errors=True)
    # The control asks before it posts, so every press here answers the
    # browser's own confirm box.
    page.on('dialog', lambda dialog: dialog.accept())
    open_session(page, LONG)
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    check('a root session offers the clear control in its actions sheet',
          page.is_visible(CLEAR_ROW) and page.inner_text(CLEAR_BTN).startswith('Clear context'),
          page.inner_text(CLEAR_BTN))

    # The pane draws nothing for a clear: the break is the marker's own durable
    # event on the session's stream, and this route sends none. Every row the
    # transcript holds is counted, the divider kind included, so a handler that
    # drew the break itself fails here.
    rows = settled_rows(page)
    page.route('**/clear', lambda route: route.fulfill(status=204, body=''))
    page.tap(CLEAR_BTN)
    check('a clear closes the sheet, toasts, and draws no row of its own',
          until(page, "() => document.querySelector('#toast').textContent === 'context cleared'")
          and page.is_hidden(SHEET) and settled_rows(page) == rows,
          settled_rows(page))
    # The answer leaves nothing to wait for: the sheet that opens next has no
    # note and a live control, not the `clearing…` the request wrote.
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    check('a clear that answered leaves no note behind and a live control',
          page.inner_text(CLEAR_NOTE) == '' and not page.is_disabled(CLEAR_BTN),
          [page.inner_text(CLEAR_NOTE), page.is_disabled(CLEAR_BTN)])
    page.unroute('**/clear')

    page.route('**/clear', lambda route: route.fulfill(
        status=409, content_type='application/json',
        body=error_body('session_running', 'the session is running; interrupt it first')))
    page.tap(MORE)
    page.wait_for_selector(SHEET, state='visible')
    page.tap(CLEAR_BTN)
    refused = until(page, f"() => document.querySelector('{CLEAR_NOTE}').textContent"
                          " === 'clear: the session is running; interrupt it first'")
    check('a refused clear says so beside the control, and the control comes back',
          refused and page.is_visible(SHEET) and not page.is_disabled(CLEAR_BTN),
          page.inner_text(CLEAR_NOTE))
    page.unroute('**/clear')

    # A request that never answers must not leave a control stuck: it names what
    # it waits for while it runs, and the session change that follows gives the
    # control and the note back. The route is held open, so nothing but the
    # session change can answer for it.
    held = []
    page.route('**/clear', lambda route: held.append(route))
    page.wait_for_selector(SHEET, state='visible')
    page.tap(CLEAR_BTN)
    check('a clear in flight turns the control off and names what it waits for',
          until(page, f"() => document.querySelector('{CLEAR_NOTE}').textContent === 'clearing…'")
          and page.is_disabled(CLEAR_BTN), page.inner_text(CLEAR_NOTE))

    page.go_back()
    page.wait_for_selector(VIEW, state='hidden')
    open_from_list(page, LONG_ROW)
    # The sheet is hidden again, so the control and its note are read from the
    # document rather than through a visible-locator call.
    after = page.evaluate(
        f"() => [document.querySelector('{CLEAR_BTN}').disabled, "
        f"document.querySelector('{CLEAR_NOTE}').textContent]")
    check('leaving the session gives the clear control and its note back',
          after == [False, ''], after)
    # The held request is aborted before the route is dropped, so it never
    # reaches the server and cannot clear the session the later checks read.
    for route in held:
        route.abort()
    page.unroute('**/clear')
    page.context.close()


def text_frame(role, text):
    return message_frame(role, {'kind': 'text', 'text': text}, 1)


def ask_block(message, answer=None, child_id=None):
    block = {'kind': 'ask', 'message': message, 'options': ['a', 'b']}
    if answer is not None:
        block['answer'] = answer
    if child_id is not None:
        block['child_id'] = child_id
    return block


def check_following(browser, errors):
    # Lines that arrive while the reader is scrolled up leave them where they
    # are.
    page = new_page(browser, errors)
    release = staged_stream(page, EMPTY, [text_frame('user', f'early {i}') for i in range(80)],
                            [text_frame('user', 'late line'), delta_frame('late words')])
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    page.wait_for_selector(f'{USER_LINE} >> text=early 79')
    until(page, AT_BOTTOM, TRANSCRIPT)
    page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = t.scrollHeight / 2; }')
    until(page, shown(BOTTOM_CONTROL))
    top = page.eval_on_selector(TRANSCRIPT, 't => t.scrollTop')
    release()
    page.wait_for_selector(f'{REPLY_LINE} >> text=late words')
    after = page.eval_on_selector(TRANSCRIPT, 't => t.scrollTop')
    check('lines that arrive while the reader is scrolled up leave the reader where they are',
          top > 0 and abs(after - top) <= 1 and page.locator(f'{USER_LINE} >> text=late line').count() == 1,
          [top, after])
    page.context.close()

    # A streamed paragraph is replaced by its durable text, and dropped by a
    # durable block of another kind.
    page = new_page(browser, errors)
    route_stream(page, EMPTY,
                 delta_frame('streamed then stored'),
                 message_frame('assistant', {'kind': 'text', 'text': 'streamed then stored'}, 1),
                 delta_frame('streamed then dropped'),
                 message_frame('assistant', {'kind': 'tool_call', 'id': 'call-x', 'name': 'shell',
                                             'args': {'command': 'true'}}, 2))
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    page.wait_for_selector('#transcript .line.tool')
    stored = texts(page, REPLY_LINE)
    check('a streamed paragraph followed by its durable text shows the text once',
          stored.count('streamed then stored') == 1, stored)
    check('a streamed paragraph followed by a tool call leaves no streamed paragraph',
          not any('streamed then dropped' in t for t in texts(page, TRANSCRIPT)), stored)
    page.context.close()

    # Opening a line makes the transcript taller: a reader at the newest line
    # stays there, and a reader scrolled up is not moved.
    page = new_page(browser, errors)
    open_session(page, LONG)
    until(page, AT_BOTTOM, TRANSCRIPT)
    open_line = """([sel, which]) => {
      const lines = [...document.querySelectorAll(sel)].filter(l => l.textContent.includes('/very/long/path'));
      const line = which === 'last' ? lines[lines.length - 1] : lines[Math.floor(lines.length / 2)];
      const t = document.querySelector('#transcript');
      const before = t.scrollHeight;
      line.click();
      return t.scrollHeight - before;
    }"""
    grew = page.evaluate(open_line, ['#transcript .line.tool', 'last'])
    check('opening a line at the newest line keeps the reader at the newest line',
          grew > 0 and until(page, AT_BOTTOM, TRANSCRIPT), grew)
    page.eval_on_selector(TRANSCRIPT, 't => { t.scrollTop = t.scrollHeight / 2; }')
    until(page, shown(BOTTOM_CONTROL))
    top = page.eval_on_selector(TRANSCRIPT, 't => t.scrollTop')
    grew = page.evaluate(open_line, ['#transcript .line.tool', 'middle'])
    page.wait_for_timeout(300)
    after = page.eval_on_selector(TRANSCRIPT, 't => t.scrollTop')
    check('opening a line while scrolled up does not move the reader',
          grew > 0 and top > 0 and abs(after - top) <= 1,
          [grew, top, after])
    page.context.close()


def check_ask_records(browser, errors):
    # A member's Log keeps its own ask record: the session's question still
    # takes its own answered copy after a child's question is drawn.
    page = new_page(browser, errors)
    release = staged_stream(page, EMPTY,
                            [message_frame('assistant', ask_block('Session question?', child_id=CHILD), 1)],
                            [message_frame('assistant', ask_block('Session question?', 'a', CHILD), 2)])
    route_stream(page, CHILD, message_frame('assistant', ask_block('Child question?'), 1))
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    page.wait_for_selector(ASK_BOX)
    page.tap(f'{ASK_BOX} .child-watch')
    page.wait_for_selector(MEMBER, state='visible')
    page.tap(MEMBER_LOG)
    page.wait_for_selector('#member-log .ask')
    release()
    # The member's screen covers the session's transcript, so the answer lands
    # out of sight.
    page.wait_for_selector(f'{ASK_BOX} {ASK_ANSWER}', state='attached')
    boxes = page.eval_on_selector_all(ASK_BOX, 'els => els.map(e => e.querySelectorAll(".answer").length)')
    check('a child\'s question in its Log leaves the session\'s question to take its own answer', boxes == [1], boxes)
    page.context.close()

    # A page read back draws with an ask record of its own: the session's
    # question still takes its own answered copy after the page is drawn.
    page = new_page(browser, errors)
    release = staged_stream(page, EMPTY,
                            [('history', {'before': 1000, 'more': True})]
                            + [text_frame('user', f'recent {i}') for i in range(3)]
                            + [message_frame('assistant', ask_block('Tail question?'), 1)],
                            [message_frame('assistant', ask_block('Tail question?', 'a'), 2)])
    older = {'events': [{'seq': 500 + i, 'event': {'kind': 'message', 'at_ms': 1, 'message': {
        'role': 'user', 'block': {'kind': 'text', 'text': f'older {i}'}}}} for i in range(3)], 'more': False}
    page.route(f'**/api/v1/sessions/{EMPTY}/events/history*', lambda route: route.fulfill(
        status=200, content_type='application/json', body=json.dumps(older)))
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    page.wait_for_selector(ASK_BOX)
    page.tap(EARLIER)
    page.wait_for_selector(f'{USER_LINE} >> text=older 0')
    release()
    page.wait_for_selector(f'{ASK_BOX} {ASK_ANSWER}')
    boxes = page.eval_on_selector_all(ASK_BOX, 'els => els.map(e => e.querySelectorAll(".answer").length)')
    check('a page read back leaves the session\'s question to take its own answer', boxes == [1], boxes)
    page.context.close()


# Lets a check hide and show the page: Chromium reports a page in a test as
# visible whatever happens to it.
VISIBILITY_SWITCH = """
(() => {
  let hidden = false;
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });
  Object.defineProperty(document, 'visibilityState', {
    configurable: true, get: () => (hidden ? 'hidden' : 'visible') });
  window.setPageHidden = (value) => {
    hidden = value;
    document.dispatchEvent(new Event('visibilitychange'));
  };
})();
"""


def check_installable(browser, errors):
    """The pane can be installed: its manifest names icons that load, its
    worker keeps the build, and a pane opened with no network shows the last
    list and says the control plane cannot be reached."""
    # Offline, the browser logs each request that cannot leave.
    page = new_page(browser, errors, service_workers='allow', http_errors=True)
    open_list(page)
    manifest = page.evaluate("""async () => {
      const link = document.querySelector('link[rel=manifest]');
      const manifest = await (await fetch(link.href)).json();
      const icons = await Promise.all(manifest.icons.map(async (icon) => (await fetch(icon.src)).status));
      return { name: manifest.name, display: manifest.display, icons };
    }""")
    check('the manifest names the app, a standalone window and icons that load',
          manifest['name'] == 'Bosun' and manifest['display'] == 'standalone'
          and manifest['icons'] and all(status == 200 for status in manifest['icons']), manifest)
    build = page.get_attribute('meta[name=bosun-version]', 'content')
    kept = page.evaluate("""async (build) => {
      await navigator.serviceWorker.ready;
      const cache = await caches.open('bosun-pane-' + build);
      return (await cache.keys()).map((request) => new URL(request.url).pathname);
    }""", build)
    check('the worker keeps the page, its modules, its fonts and its icons',
          all(path in kept for path in ['/', '/ui/main.js', '/ui/pane.css', '/ui/device.js',
                                        '/ui/fonts/geist.woff2', '/ui/icons/icon-192.png']), kept)

    # The worker controls the pages loaded after it activates.
    page.reload()
    page.wait_for_function('() => !!navigator.serviceWorker.controller')
    page.wait_for_selector(SESSION_ROW)
    page.context.set_offline(True)
    page.reload()
    page.wait_for_selector('#offline', state='visible')
    rows = page.locator(SESSION_ROW).count()
    note = page.text_content('#offline')
    check('with no network the pane opens from the worker and shows the list it last had',
          rows >= LIST_ROWS and 'Cannot reach the control plane' in note, (rows, note))
    page.context.set_offline(False)
    page.wait_for_selector('#offline', state='hidden', timeout=10000)
    check('the note goes when the control plane answers again', True)
    page.context.close()


def check_needs_you_pill(browser, errors):
    """While a session is open, the pill names the other trees that need the
    reader, and follows a tree that starts asking."""
    page = new_page(browser, errors)
    open_list(page)
    open_from_list(page, EMPTY_ROW)
    pill = '#needs-you-pill'
    count = "(sel) => { const m = /(\\d+) sessions? needs? you/.exec(document.querySelector(sel).textContent); return m ? +m[1] : 0; }"
    page.wait_for_function(f'() => ({count})("{pill}") > 0')
    before = page.evaluate(count, pill)

    def asking(route):
        response = route.fetch()
        cards = response.json()
        for card in cards:
            if card['root']['id'] == DIAGRAM:
                card['group'] = 'needs_you'
        route.fulfill(response=response, json=cards)
    page.route('**/api/v1/trees', asking)
    check('another tree that starts asking while a session is open shows in the pill',
          until(page, f'(n) => ({count})("{pill}") === n', before + 1, timeout=7000)
          and session_showing(page), [before, page.inner_text(pill)])
    page.unroute('**/api/v1/trees')
    page.context.close()


def check_polls_follow_visibility(browser, errors):
    """A hidden pane polls nothing, and one that comes back reads the list at
    once."""
    page = new_page(browser, errors)
    page.context.add_init_script(VISIBILITY_SWITCH)
    reads = []
    page.on('request', lambda request: reads.append(request.url)
            if request.url.endswith('/api/v1/trees') and request.method == 'GET' else None)
    open_list(page)
    page.evaluate('setPageHidden(true)')
    before = len(reads)
    # Longer than the list's 3-second poll.
    page.wait_for_timeout(4000)
    check('a hidden pane does not poll the session list', len(reads) == before, len(reads) - before)
    page.evaluate('setPageHidden(false)')
    page.wait_for_timeout(500)
    check('a pane that comes back reads the list at once', len(reads) > before, len(reads) - before)
    page.context.close()


def check_shortcuts(browser, errors):
    """The installed app's shortcuts open the new-session sheet and the
    Projects tab, and leave an address that reloads to the list."""
    page = new_page(browser, errors)
    page.goto(BASE + '/?open=new')
    page.wait_for_selector('#new-session-form', state='visible')
    check('the New session shortcut opens the sheet, with its query off the address',
          'open=' not in page.url, page.url)
    page.goto(BASE + '/?open=projects')
    page.wait_for_selector('#projects-tab', state='visible')
    check('the Projects shortcut opens the Projects tab', 'open=' not in page.url, page.url)
    page.context.close()


def check_plain_http(browser, errors):
    """Over plain HTTP to another machine's name the pane is a page: it works,
    registers no worker, and the notifications control says why it is off."""
    other = browser.browser_type.launch(
        args=['--host-resolver-rules=MAP bosun.test 127.0.0.1'])
    try:
        page = new_page(other, errors)
        base = BASE.replace('127.0.0.1', 'bosun.test')
        page.goto(base + '/')
        page.wait_for_selector(SESSION_ROW)
        secure = page.evaluate("() => [window.isSecureContext, 'serviceWorker' in navigator]")
        check('a page on plain HTTP has no secure context and no worker', secure == [False, False], secure)
        page.tap('#btn-notify')
        page.wait_for_selector('#toast', state='visible')
        check('the notifications control says it needs HTTPS',
              'HTTPS' in page.text_content('#toast'), page.text_content('#toast'))
        page.context.close()
    finally:
        other.close()


CHECKS = [
    check_tail_and_read_back,
    check_ask_across_a_page_boundary,
    check_history,
    check_widths,
    check_field_sizes,
    check_bottom_control,
    check_keyboard_ride,
    check_what_a_closed_session_leaves_behind,
    check_diagram,
    check_list,
    check_stamps,
    check_kinds,
    check_member,
    check_chain,
    check_files,
    check_addresses,
    check_leaving_clears_the_view,
    check_composer,
    check_layout,
    check_keyboard_limits,
    check_screens,
    check_viewport_report,
    check_fork,
    check_clear,
    check_following,
    check_ask_records,
    check_projects,
    check_installable,
    check_needs_you_pill,
    check_polls_follow_visibility,
    check_shortcuts,
    check_plain_http,
]


def main():
    if PlaywrightError is None:
        print(INSTALL)
        return NO_BROWSER
    errors = []
    with sync_playwright() as playwright:
        try:
            browser = playwright.chromium.launch()
        except PlaywrightError as error:
            # Any launch failure lands here. The hint below is wrong when
            # Chromium is installed but cannot run; the error above says which.
            print(f'{error}\n\nChromium could not be started. If it is not installed:\n{INSTALL}')
            return NO_BROWSER
        for run in CHECKS:
            try:
                run(browser, errors)
            except Exception:
                check(run.__name__ + ' ran to the end', False, traceback.format_exc(limit=2))
        browser.close()
    check('no page errors or console errors', not errors, errors[:5])
    print(f'{len(failures)} failed' if failures else 'all checks passed')
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
