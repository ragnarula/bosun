// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CrewView, Item } from "../api/types";
import { PlatformContext } from "../platform/context";
import { FakeEventSource } from "../testing/fakeEventSource";
import { json, stubFetch, type Call } from "../testing/fakeFetch";
import {
  testAccount,
  decision,
  keptMoves,
  member,
  noDecisions,
  testPlatform,
} from "../testing/fixtures";
import { DecisionsView } from "./DecisionsView";
import { Thread } from "./Thread";

const decisions = [
  decision(4, {
    title: "Read the miss limit from config",
    why: "config, so ops can tune it",
    made: "with_reader",
    ...keptMoves,
  }),
  decision(3, { title: "Retry in the sender", ...keptMoves }),
  decision(2, {
    title: "Exponential backoff with jitter",
    why: "It matches the client's retry policy.\n\n- one jitter source\n- one cap",
    options_considered: ["a fixed 5 s delay", "linear backoff"],
    files: ["node/health.rs"],
  }),
];

const question = {
  id: "9",
  author: "root",
  threads: ["root"],
  type: "question",
  questions: [{ message: "Which log level?\n\n- info\n- debug", options: [] }],
  path: ["root"],
  answers: [],
  to: { kind: "you" },
} as Item;

function crewOf(fields: Partial<CrewView> = {}): CrewView {
  return {
    root_id: "root",
    cost: 0,
    members: [member("root", { name: "Lead" })],
    items: [],
    tasks: [],
    files: [],
    decisions: { decisions, need_you: 1, settled: 2, made_alone: 2 },
    ...fields,
  };
}

function answer(call: Call): Response | undefined {
  if (call.method === "PATCH" && call.path === "/decisions/2") {
    return json({ ...decisions[2], state: "kept" });
  }
  if (call.method === "POST" && call.path === "/decisions/2/change") {
    return json({ ...decisions[2], state: "changed" });
  }
  if (call.method === "POST" && call.path === "/decisions/2/messages") {
    return json({ ...decisions[2], chat_session_id: "chat-2" });
  }
  return undefined;
}

/** The crew of a decision's chat: the reader's message and the answer. */
function chatCrew(): CrewView {
  const said = (id: string, type: string, text: string) =>
    ({ id, author: "chat-2", threads: ["chat-2"], type, text }) as Item;
  return {
    root_id: "chat-2",
    cost: 0,
    members: [member("chat-2", { name: "Lead", status: idle })],
    items: [
      said("1", "received", "Why not 10 s?"),
      said("2", "text", "A 10 s cap hides a dead node."),
    ],
    tasks: [],
    files: [],
    decisions: noDecisions,
  };
}

const idle = { caption: "", state: "idle", word: "ready" } as const;

beforeEach(() => {
  FakeEventSource.created = [];
  vi.stubGlobal("EventSource", FakeEventSource);
});

function renderView(crew: CrewView) {
  render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={testAccount}>
        <MemoryRouter>
          <DecisionsView crew={crew} />
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>,
  );
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("DecisionsView", () => {
  it("leads with the counts and the open question, then the open and settled decisions", async () => {
    stubFetch(answer);
    renderView(crewOf({ items: [question], question: questionOf() }));

    expect(screen.getByText("3 decisions", { selector: "b" })).toBeTruthy();
    expect(screen.getByText("1 need you")).toBeTruthy();
    expect(screen.getByText(/2 made without you/)).toBeTruthy();

    const open = screen.getByRole("article", { name: "Open question" });
    expect(within(open).getByText("Which log level?")).toBeTruthy();
    expect(
      within(open)
        .getAllByRole("listitem")
        .map((each) => each.textContent),
      "the question is Markdown",
    ).toEqual(["info", "debug"]);
    expect(
      within(open)
        .getByRole("link", { name: "Answer in the session" })
        .getAttribute("href"),
    ).toBe("/t/team-1/work/s/root");

    const backoff = screen.getByRole("article", {
      name: "Exponential backoff with jitter",
    });
    expect(within(backoff).getByText(/Decided without you/)).toBeTruthy();
    expect(
      within(backoff).getByText("It matches the client's retry policy."),
    ).toBeTruthy();
    expect(
      within(backoff)
        .getByRole("list", { name: "Other options looked at" })
        .querySelectorAll("li"),
    ).toHaveLength(2);
    expect(
      within(backoff)
        .getAllByRole("listitem")
        .map((each) => each.textContent),
      "the reason is Markdown, and the options are a list",
    ).toEqual([
      "one jitter source",
      "one cap",
      "a fixed 5 s delay",
      "linear backoff",
    ]);
    expect(
      within(backoff)
        .getByRole("link", { name: "node/health.rs" })
        .getAttribute("href"),
    ).toBe("/t/team-1/work/s/root/edits");

    const articles = screen.getAllByRole("article");
    expect(articles.map((each) => each.getAttribute("aria-label"))).toEqual([
      "Open question",
      "Exponential backoff with jitter",
      "Read the miss limit from config",
      "Retry in the sender",
    ]);
    const config = screen.getByRole("article", {
      name: "Read the miss limit from config",
    });
    expect(
      within(config).getByText("You answered: “config, so ops can tune it”"),
    ).toBeTruthy();
    expect(within(config).queryByRole("button", { name: "Keep" })).toBe(null);
    expect(
      within(config).getByRole("button", { name: "Change…" }),
      "the server allows a change of the reader's own answer",
    ).toBeTruthy();
    const kept = screen.getByRole("article", { name: "Retry in the sender" });
    expect(within(kept).getByText(/you kept it/)).toBeTruthy();
    expect(within(kept).queryByRole("button", { name: "Keep" })).toBe(null);
    expect(within(kept).getByRole("button", { name: "Change…" })).toBeTruthy();
  });

  it("filters by need you, without you and with you", async () => {
    stubFetch(answer);
    renderView(crewOf({ items: [question], question: questionOf() }));
    const labels = () =>
      screen
        .getAllByRole("article")
        .map((each) => each.getAttribute("aria-label"));

    fireEvent.click(screen.getByRole("button", { name: "Need you" }));
    expect(labels()).toEqual([
      "Open question",
      "Exponential backoff with jitter",
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Without you" }));
    expect(labels()).toEqual([
      "Exponential backoff with jitter",
      "Retry in the sender",
    ]);
    fireEvent.click(screen.getByRole("button", { name: "With you" }));
    expect(labels()).toEqual(["Read the miss limit from config"]);
    expect(
      screen
        .getByRole("button", { name: "With you" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("keeps, changes and chats about a decision with the bodies the routes take", async () => {
    const calls = stubFetch(answer);
    renderView(crewOf());
    const card = screen.getByRole("article", {
      name: "Exponential backoff with jitter",
    });

    fireEvent.click(within(card).getByRole("button", { name: "Keep" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "PATCH",
        path: "/decisions/2",
        body: { state: "kept" },
      }),
    );

    fireEvent.click(within(card).getByRole("button", { name: "Change…" }));
    fireEvent.change(
      within(card).getByRole("textbox", { name: "What should change?" }),
      { target: { value: "Cap it at 10 s" } },
    );
    fireEvent.click(within(card).getByRole("button", { name: "Send change" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/decisions/2/change",
        body: { instruction: "Cap it at 10 s" },
      }),
    );

    const chat = within(card).getByRole("textbox", {
      name: "Chat about this decision",
    });
    fireEvent.change(chat, { target: { value: "Why not 10 s?" } });
    fireEvent.click(within(card).getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/decisions/2/messages",
        body: { content: "Why not 10 s?" },
      }),
    );
    await waitFor(() => expect((chat as HTMLInputElement).value).toBe(""));
    await waitFor(() =>
      expect(
        FakeEventSource.last().url,
        "the first message's answer names the chat, which the card follows",
      ).toBe("http://cp.test/api/v1/teams/team-1/sessions/chat-2/crew/stream"),
    );
  });

  it("folds the chat, shows it when opened, and revises with it", async () => {
    const calls = stubFetch(answer);
    const chatting = decision(2, {
      ...decisions[2],
      chat_session_id: "chat-2",
    });
    renderView(
      crewOf({
        decisions: {
          decisions: [chatting],
          need_you: 1,
          settled: 0,
          made_alone: 1,
        },
      }),
    );
    const card = screen.getByRole("article", {
      name: "Exponential backoff with jitter",
    });
    expect(
      FakeEventSource.created,
      "a folded chat holds no stream",
    ).toHaveLength(0);
    fireEvent.click(within(card).getByRole("button", { name: /Chat/ }));
    const source = FakeEventSource.last();
    expect(source.url).toBe(
      "http://cp.test/api/v1/teams/team-1/sessions/chat-2/crew/stream",
    );
    act(() => source.emit("snapshot", JSON.stringify(chatCrew())));

    const chat = within(card).getByRole("region", { name: "Chat" });
    expect(within(chat).getByText("Why not 10 s?")).toBeTruthy();
    expect(
      within(chat).getByText("A 10 s cap hides a dead node."),
    ).toBeTruthy();
    expect(
      within(card).getByRole("textbox", { name: "Chat about this decision" }),
    ).toBeTruthy();

    fireEvent.click(within(card).getByRole("button", { name: "Revise…" }));
    fireEvent.change(
      within(card).getByRole("textbox", { name: "What should change?" }),
      { target: { value: "Cap it at 30 s" } },
    );
    fireEvent.click(within(card).getByRole("button", { name: "Revise" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/decisions/2/change",
        body: { instruction: "Cap it at 30 s" },
      }),
    );
  });

  it("folds an ended chat and opens its stream only when the reader opens it", () => {
    stubFetch(answer);
    const revised = decision(2, {
      ...decisions[2],
      chat_session_id: "chat-2",
      state: "changed",
      needs_reader: false,
      can_keep: false,
      can_change: false,
    });
    renderView(
      crewOf({
        decisions: {
          decisions: [revised],
          need_you: 0,
          settled: 1,
          made_alone: 1,
        },
      }),
    );
    const card = screen.getByRole("article", {
      name: "Exponential backoff with jitter",
    });
    expect(within(card).queryByRole("textbox")).toBe(null);
    expect(within(card).queryByRole("button", { name: "Revise…" })).toBe(null);
    expect(FakeEventSource.created).toHaveLength(0);

    fireEvent.click(within(card).getByRole("button", { name: /Chat/ }));
    const source = FakeEventSource.last();
    act(() => source.emit("snapshot", JSON.stringify(chatCrew())));
    expect(
      within(card).getByText("A 10 s cap hides a dead node."),
    ).toBeTruthy();
  });
});

describe("Thread", () => {
  it("shows a decision made alone as a card with Keep and Change, and leaves out one made with the reader", () => {
    stubFetch(answer);
    const items = [
      {
        id: "5",
        author: "root",
        threads: ["root"],
        type: "decision",
        decision: decisions[2],
      },
      {
        id: "6",
        author: "root",
        threads: ["root"],
        type: "decision",
        decision: decisions[0],
      },
    ] as Item[];
    render(
      <PlatformContext value={testPlatform}>
        <AccountContext value={testAccount}>
          <MemoryRouter>
            <Thread
              crew={crewOf({ items, decisions: noDecisions })}
              live={{}}
              memberId="root"
            />
          </MemoryRouter>
        </AccountContext>
      </PlatformContext>,
    );
    const card = screen.getByRole("article", {
      name: "Exponential backoff with jitter",
    });
    expect(within(card).getByText(/Lead decided without you/)).toBeTruthy();
    expect(within(card).getByRole("button", { name: "Keep" })).toBeTruthy();
    expect(within(card).getByRole("button", { name: "Change…" })).toBeTruthy();
    expect(within(card).queryByRole("textbox")).toBe(null);
    expect(screen.queryByText("Read the miss limit from config")).toBe(null);
  });
});

function questionOf(): CrewView["question"] {
  return {
    item_id: "9",
    origin: "root",
    path: ["root"],
    caption: "Which log level?",
    questions: [
      { message: "Which log level?\n\n- info\n- debug", options: [] },
    ],
  };
}
