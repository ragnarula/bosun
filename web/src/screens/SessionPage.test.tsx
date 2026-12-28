// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import type { SessionView } from "../routes";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, Route, Routes, useParams } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ReactNode } from "react";
import type { CrewView, Item, SessionChanges } from "../api/types";
import { PlatformContext } from "../platform/context";
import { FakeEventSource } from "../testing/fakeEventSource";
import {
  testAccount,
  changedFile,
  decision,
  emptyPlace,
  member,
  noDecisions,
  sessionChanges,
  testPlatform,
} from "../testing/fixtures";
import { SessionPage } from "./SessionScreen";

interface Call {
  method: string;
  path: string;
  body: unknown;
}

let calls: Call[] = [];

function item(id: string, author: string, body: Record<string, unknown>): Item {
  return { id, author, threads: [author], ...body } as Item;
}

const versions = {
  message: "Which version?",
  options: [{ label: "2.12" }, { label: "3" }],
};

const question = item("3", "root", {
  type: "question",
  questions: [versions],
  path: ["root"],
  answers: [],
  to: { kind: "you" },
});

const twoQuestions = item("3", "root", {
  type: "question",
  questions: [
    {
      message: "After how many missed beats?",
      options: [
        { label: "3 beats", detail: "Fastest to spot a failure." },
        {
          label: "5 beats",
          detail: "Rides out most network blips.",
          recommended: true,
        },
      ],
    },
    {
      message: "When should the count reset?",
      options: [{ label: "At the first good beat" }],
    },
  ],
  path: ["root"],
  answers: [],
  to: { kind: "you" },
});

function crewOf(fields: Partial<CrewView> = {}): CrewView {
  return {
    root_id: "root",
    decisions: noDecisions,
    cost: 0,
    members: [
      member("root", { name: "Lead", summary: "Build the service" }),
      member("child", { name: "Builder", parent_id: "root" }),
    ],
    items: [
      item("1", "root", { type: "text", text: "Lead words" }),
      item("2", "child", { type: "text", text: "Builder words" }),
    ],
    tasks: [],
    files: [],
    ...fields,
  };
}

function Opened({ page }: { page: ReactNode }) {
  const { id } = useParams();
  return id === "forked" ? <p>Opened {id}</p> : page;
}

function renderPage(
  id: string,
  crew: CrewView,
  platform = testPlatform,
  changes?: SessionChanges,
  view: SessionView = "chat",
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <MemoryRouter initialEntries={[`/t/team-1/work/s/${id}`]}>
          <Routes>
            <Route
              path="/t/team-1/work/s/:id"
              element={
                <Opened
                  page={
                    <SessionPage
                      id={id}
                      view={view}
                      state={{ crew, live: {}, ended: false, missing: false }}
                      changes={{
                        data: changes,
                        reload: () => {},
                        set: () => {},
                      }}
                    />
                  }
                />
              }
            />
            <Route path="/t/team-1/work" element={<p>Work list</p>} />
          </Routes>
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>,
  );
}

beforeEach(() => {
  calls = [];
  FakeEventSource.created = [];
  vi.stubGlobal("EventSource", FakeEventSource);
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const path = new URL(url).pathname.replace(
        /^\/api\/v1(\/teams\/team-1)?/,
        "",
      );
      // The screen reads the conversation's place on a timer, apart from
      // what the reader does.
      if (path === "/sessions/root/place") return Response.json(emptyPlace);
      calls.push({
        method: init.method ?? "GET",
        path,
        body: init.body ? JSON.parse(String(init.body)) : undefined,
      });
      if (path.endsWith("/fork")) {
        return new Response('{"id":"forked"}', { status: 200 });
      }
      if (path === "/personas") {
        return new Response(
          '[{"name":"coder","default":true,"description":"","state":"default"},{"name":"reviewer","default":false,"description":"","state":"default"}]',
          { status: 200 },
        );
      }
      return new Response(null, { status: 204 });
    }),
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("SessionPage", () => {
  it("links the decisions that need the reader from the header", () => {
    renderPage(
      "root",
      crewOf({
        decisions: {
          decisions: [decision(1), decision(2)],
          need_you: 2,
          settled: 0,
          made_alone: 2,
        },
      }),
    );

    const header = screen.getByRole("banner");
    const link = within(header).getByRole("link", {
      name: "2 decisions need you",
    });
    expect(link.getAttribute("href")).toBe("/t/team-1/work/s/root/decisions");
  });

  it("links settled decisions from the header too", () => {
    renderPage(
      "root",
      crewOf({
        decisions: {
          decisions: [decision(1)],
          need_you: 0,
          settled: 1,
          made_alone: 1,
        },
      }),
    );

    const header = screen.getByRole("banner");
    const link = within(header).getByRole("link", { name: "1 decision" });
    expect(link.getAttribute("href")).toBe("/t/team-1/work/s/root/decisions");
  });

  it("says when the conversation has no machines yet", async () => {
    renderPage(
      "root",
      crewOf({
        members: [member("root", { name: "Lead", node: "", dir: "" })],
      }),
    );

    expect(
      await screen.findByText(/^No machines yet\. .* Sandboxes: 0 of 3$/),
    ).toBeTruthy();
  });

  it("goes back to Work from the transcript", () => {
    renderPage("root", crewOf({}));

    const back = within(screen.getByRole("banner")).getByRole("link", {
      name: "‹ Work",
    });
    expect(back.getAttribute("href")).toBe("/t/team-1/work");
  });

  it("goes back to the transcript from the decisions", () => {
    renderPage("root", crewOf({}), testPlatform, undefined, "decisions");

    const back = within(screen.getByRole("banner")).getByRole("link", {
      name: "‹ Transcript",
    });
    expect(back.getAttribute("href")).toBe("/t/team-1/work/s/root");
  });

  it("links all the decisions from the top of the lead's chat", () => {
    renderPage(
      "root",
      crewOf({
        decisions: {
          decisions: [decision(1)],
          need_you: 1,
          settled: 0,
          made_alone: 1,
        },
      }),
    );

    const chat = screen.getByRole("region", { name: "Chat with the lead" });
    const link = within(chat).getByRole("link", { name: /All decisions/ });
    expect(link.getAttribute("href")).toBe("/t/team-1/work/s/root/decisions");
  });

  it("shows the lead's goal and thread, and sends a message to the root", async () => {
    renderPage("root", crewOf());

    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe(
      "Build the service",
    );
    expect(screen.getByText("Lead words")).toBeTruthy();
    expect(screen.queryByText("Builder words")).toBeNull();

    fireEvent.change(
      screen.getByRole("textbox", { name: "Message the lead" }),
      {
        target: { value: "Carry on" },
      },
    );
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    await waitFor(() =>
      expect(calls).toEqual([
        {
          method: "POST",
          path: "/sessions/root/messages",
          body: { content: "Carry on", redirect: false },
        },
      ]),
    );
  });

  it("shows the tree's cost as the server gives it and its active subagents", () => {
    renderPage(
      "root",
      crewOf({
        cost: 1.5,
        members: [
          member("root", { name: "Lead", cost: 9 }),
          member("a", {
            parent_id: "root",
            status: { caption: "", state: "waiting", word: "waiting" },
          }),
          member("b", {
            parent_id: "root",
            status: { caption: "", state: "idle", word: "ready" },
          }),
        ],
      }),
    );

    expect(screen.getByText("$1.50")).toBeTruthy();
    expect(screen.getByText(/1 subagent active/)).toBeTruthy();
  });

  it("adds unknown to the tree's cost when a member's calls have no cost", () => {
    renderPage(
      "root",
      crewOf({
        cost: 1.5,
        members: [
          member("root", { name: "Lead" }),
          member("a", { parent_id: "root", unknown_cost_calls: 1 }),
        ],
      }),
    );

    expect(screen.getByText("$1.50 + unknown")).toBeTruthy();
  });

  it("counts the working copy's changes in the header, linked to Edits", () => {
    renderPage(
      "root",
      crewOf(),
      testPlatform,
      sessionChanges([changedFile("a.rs", 690, 0), changedFile("b.rs", 4, 0)]),
    );

    const fact = screen.getByRole("link", { name: "+694 −0 in 2 files" });
    expect(fact.getAttribute("href")).toBe("/t/team-1/work/s/root/edits");
  });

  it("counts no edits in the header from the agents' own file edits", () => {
    renderPage(
      "root",
      crewOf({
        files: [
          {
            path: "a.rs",
            by: "root",
            op: "edited",
            lines: [3, 1],
            diff: { lines: [], more: 0 },
          },
        ],
      }),
    );

    expect(screen.queryByRole("link", { name: /in 1 file/ })).toBeNull();
  });

  it("shows a child's own thread, read-only, with a link to the lead", () => {
    renderPage("child", crewOf());

    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe(
      "Builder",
    );
    expect(screen.getByText("Builder words")).toBeTruthy();
    expect(screen.queryByText("Lead words")).toBeNull();
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(
      screen.getByRole("link", { name: "‹ Lead" }).getAttribute("href"),
    ).toBe("/t/team-1/work/s/root");
  });

  it("opens the Log over the session's events only while it is shown", () => {
    renderPage("child", crewOf());
    expect(FakeEventSource.created).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Log" }));
    const source = FakeEventSource.last();
    expect(source.url).toBe(
      "http://cp.test/api/v1/teams/team-1/sessions/child/events?tail=50",
    );

    fireEvent.click(screen.getByRole("button", { name: "Thread" }));
    expect(source.closed).toBe(true);
  });

  describe("the open question", () => {
    const asking = (asked = question) =>
      crewOf({
        items: [asked],
        question: {
          caption: "Which version?",
          item_id: "3",
          origin: "root",
          path: ["root"],
          questions: asked.type === "question" ? asked.questions : [],
        },
      });

    it("answers with the chosen option", async () => {
      renderPage("root", asking());

      expect(
        screen.queryByRole("textbox", { name: "Message the lead" }),
      ).toBeNull();
      fireEvent.click(screen.getByRole("radio", { name: "3" }));
      fireEvent.click(screen.getByRole("button", { name: "Send answer" }));

      await waitFor(() =>
        expect(calls).toEqual([
          {
            method: "POST",
            path: "/sessions/root/messages",
            body: { answers: [{ question: 0, option: 1 }] },
          },
        ]),
      );
    });

    it("answers in the reader's own words", async () => {
      renderPage("root", asking());

      fireEvent.click(screen.getByRole("radio", { name: "2.12" }));
      fireEvent.change(
        screen.getByRole("textbox", {
          name: /Other: answer in your own words/,
        }),
        { target: { value: "Neither" } },
      );
      fireEvent.click(screen.getByRole("button", { name: "Send answer" }));

      await waitFor(() =>
        expect(calls[0]?.body).toEqual({
          answers: [{ question: 0, text: "Neither" }],
        }),
      );
    });

    it("answers every part of a question with several parts", async () => {
      renderPage("root", asking(twoQuestions));

      expect(screen.getByText("Question 1 of 2")).toBeTruthy();
      expect(screen.getByText("Question 2 of 2")).toBeTruthy();
      expect(
        screen.getByRole("radio", { name: /5 beats Recommended/ }),
      ).toBeTruthy();
      expect(screen.getAllByText("More context")).toHaveLength(2);
      expect(screen.getByText("Rides out most network blips.")).toBeTruthy();
      expect(screen.getByText("0 of 2 answered")).toBeTruthy();
      const send = screen.getByRole("button", { name: "Send answers" });
      expect((send as HTMLButtonElement).disabled).toBe(true);

      fireEvent.click(screen.getByRole("radio", { name: /5 beats/ }));
      expect(screen.getByText("1 of 2 answered")).toBeTruthy();
      expect((send as HTMLButtonElement).disabled).toBe(true);

      const others = screen.getAllByRole("textbox", {
        name: /Other: answer in your own words/,
      });
      expect(others).toHaveLength(2);
      const [, second] = others;
      if (!second) throw new Error("the second part has an Other field");
      fireEvent.change(second, { target: { value: "After 3 good beats" } });
      expect(screen.getByText("2 of 2 answered")).toBeTruthy();
      expect((send as HTMLButtonElement).disabled).toBe(false);
      fireEvent.click(send);

      await waitFor(() =>
        expect(calls).toEqual([
          {
            method: "POST",
            path: "/sessions/root/messages",
            body: {
              answers: [
                { question: 0, option: 1 },
                { question: 1, text: "After 3 good beats" },
              ],
            },
          },
        ]),
      );
    });

    it("dismisses the question", async () => {
      renderPage("root", asking());

      fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));

      await waitFor(() =>
        expect(calls).toEqual([
          { method: "POST", path: "/sessions/root/reject", body: undefined },
        ]),
      );
      expect(
        await screen.findByRole("textbox", { name: "Message the lead" }),
      ).toBeTruthy();
    });
  });

  describe("the actions", () => {
    function openMenu() {
      fireEvent.click(screen.getByRole("button", { name: "Session actions" }));
    }

    it("switches the permission", async () => {
      renderPage("root", crewOf());
      fireEvent.click(screen.getByRole("button", { name: /Can edit/ }));
      await waitFor(() =>
        expect(calls).toEqual([
          {
            method: "PATCH",
            path: "/sessions/root",
            body: { permission: "read_only" },
          },
        ]),
      );
    });

    it("stops the session", async () => {
      renderPage("root", crewOf());
      fireEvent.click(screen.getByRole("button", { name: "Stop" }));
      await waitFor(() =>
        expect(calls[0]).toMatchObject({
          method: "POST",
          path: "/sessions/root/interrupt",
        }),
      );
    });

    it("forks the session and opens the fork", async () => {
      renderPage("root", crewOf());
      openMenu();
      fireEvent.click(screen.getByRole("button", { name: "Fork" }));
      expect(await screen.findByText("Opened forked")).toBeTruthy();
      expect(calls[0]).toMatchObject({
        method: "POST",
        path: "/sessions/root/fork",
      });
    });

    it("clears the context only after the reader confirms", async () => {
      const confirm = vi.fn<() => boolean>(() => false);
      renderPage("root", crewOf(), { ...testPlatform, confirm });
      openMenu();
      fireEvent.click(screen.getByRole("button", { name: "Clear context" }));
      expect(confirm).toHaveBeenCalledOnce();
      expect(calls).toEqual([]);

      confirm.mockReturnValue(true);
      fireEvent.click(screen.getByRole("button", { name: "Clear context" }));
      await waitFor(() =>
        expect(calls[0]).toMatchObject({
          method: "POST",
          path: "/sessions/root/clear",
        }),
      );
    });

    it("ends the session after the reader confirms and opens Work", async () => {
      renderPage("root", crewOf());
      openMenu();
      fireEvent.click(screen.getByRole("button", { name: "End session" }));
      expect(await screen.findByText("Work list")).toBeTruthy();
      expect(calls[0]).toMatchObject({
        method: "DELETE",
        path: "/sessions/root",
      });
    });

    it("closes on Escape and gives the focus back to its button", () => {
      renderPage("root", crewOf());
      openMenu();
      expect(screen.getByRole("button", { name: "Fork" })).toBeTruthy();

      fireEvent.keyDown(document, { key: "Escape" });

      expect(screen.queryByRole("button", { name: "Fork" })).toBeNull();
      const button = screen.getByRole("button", { name: "Session actions" });
      expect(button.getAttribute("aria-expanded")).toBe("false");
      expect(document.activeElement).toBe(button);
    });

    it("closes on a press outside it", () => {
      renderPage("root", crewOf());
      openMenu();
      fireEvent.pointerDown(document.body);
      expect(screen.queryByRole("button", { name: "Fork" })).toBeNull();
    });

    it("changes the agent", async () => {
      renderPage("root", crewOf());
      openMenu();
      fireEvent.click(screen.getByRole("button", { name: "Change agent…" }));
      fireEvent.click(await screen.findByRole("button", { name: "reviewer" }));
      await waitFor(() =>
        expect(calls.at(-1)).toEqual({
          method: "PATCH",
          path: "/sessions/root",
          body: { persona: "reviewer" },
        }),
      );
    });
  });
});
