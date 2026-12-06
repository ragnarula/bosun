// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AccountContext } from "../account/account";
import type { CrewView, Item } from "../api/types";
import { member, noDecisions, testAccount } from "../testing/fixtures";
import { Thread } from "./Thread";

vi.mock("mermaid", () => ({
  default: {
    initialize: vi.fn(),
    render: vi.fn(async (_id: string, source: string) => {
      if (source.includes("broken")) throw new Error("parse error");
      return {
        svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>drawn</text></svg>',
      };
    }),
  },
}));

const MIN = 60_000;

function item(id: string, author: string, body: Record<string, unknown>): Item {
  return {
    id,
    author,
    threads: [author],
    at_ms: Number(id) * MIN,
    ...body,
  } as Item;
}

function crewOf(items: Item[]): CrewView {
  return {
    root_id: "root",
    decisions: noDecisions,
    cost: 0,
    members: [
      member("root", { name: "Coordinator" }),
      member("tester", { name: "Tester", parent_id: "root" }),
    ],
    items,
    tasks: [],
    files: [],
  };
}

function renderThread(items: Item[], live: Record<string, string> = {}) {
  return render(<Thread crew={crewOf(items)} live={live} memberId="root" />);
}

afterEach(() => {
  cleanup();
});

describe("Thread", () => {
  it("shows a missing key error with a link to Setup, Models", () => {
    render(
      <AccountContext value={testAccount}>
        <MemoryRouter>
          <Thread
            crew={crewOf([
              item("1", "root", {
                type: "error",
                code: "provider_key_missing",
                text: "This team has no key for anthropic.",
              }),
            ])}
            live={{}}
            memberId="root"
          />
        </MemoryRouter>
      </AccountContext>,
    );

    expect(screen.getByRole("alert").textContent).toContain(
      "This team has no key for anthropic.",
    );
    expect(
      screen
        .getByRole("link", { name: "Open Setup, Models" })
        .getAttribute("href"),
    ).toBe("/t/team-1/setup#setup-models");
  });

  it("links to Setup, Models for a model that is not set up and to Connections for a refused URL", () => {
    for (const [code, name, href] of [
      [
        "model_not_set_up",
        "Open Setup, Models",
        "/t/team-1/setup#setup-models",
      ],
      [
        "model_url_refused",
        "Open Setup, Connections",
        "/t/team-1/setup#setup-connections",
      ],
    ]) {
      render(
        <AccountContext value={testAccount}>
          <MemoryRouter>
            <Thread
              crew={crewOf([
                item("1", "root", {
                  type: "error",
                  code,
                  text: "Model flash is not set up for this team.",
                }),
              ])}
              live={{}}
              memberId="root"
            />
          </MemoryRouter>
        </AccountContext>,
      );

      expect(screen.getByRole("link", { name }).getAttribute("href")).toBe(
        href,
      );
      cleanup();
    }
  });

  it("shows another error without the Setup link", () => {
    renderThread([
      item("1", "root", { type: "error", code: "other", text: "It failed." }),
    ]);

    expect(screen.getByRole("alert").textContent).toBe("It failed.");
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("shows the reader's message and the lead's Markdown", () => {
    renderThread([
      item("1", "root", { type: "received", text: "Fix #188." }),
      item("2", "root", { type: "text", text: "I will **add** a retry." }),
    ]);

    expect(screen.getByText("Fix #188.")).toBeTruthy();
    expect(screen.getByText("add").tagName).toBe("STRONG");
    expect(screen.getByText("Coordinator")).toBeTruthy();
  });

  it("drops raw HTML and does not follow an unsafe link", () => {
    const { container } = renderThread([
      item("1", "root", {
        type: "text",
        text: '<img src=x onerror="alert(1)"> [run](javascript:alert(1)) [docs](https://example.com)',
      }),
    ]);

    expect(container.querySelector("img")).toBeNull();
    expect(screen.queryByRole("link", { name: "run" })).toBeNull();
    expect(screen.getByText("run")).toBeTruthy();
    const docs = screen.getByRole("link", { name: "docs" });
    expect(docs.getAttribute("href")).toBe("https://example.com");
    expect(docs.getAttribute("rel")).toBe("noopener noreferrer");
  });

  it("shows an image as its text and loads nothing", () => {
    const { container } = renderThread([
      item("1", "root", {
        type: "text",
        text: "![a chart](https://example.com/c.png)",
      }),
    ]);
    expect(container.querySelector("img")).toBeNull();
    expect(screen.getByText("a chart")).toBeTruthy();
  });

  it("folds work into one line that a tap opens", () => {
    renderThread([
      item("1", "root", {
        type: "tools",
        text: "Read 2 files",
        calls: [
          { name: "file_read", target: "health.rs" },
          { name: "file_read", target: "client.rs" },
        ],
        more_calls: 0,
      }),
      item("2", "root", {
        type: "order",
        child: "tester",
        text: "Write the test",
        outcome: "done",
      }),
      item("3", "tester", {
        type: "tools",
        text: "Ran 1 command",
        calls: [{ name: "shell", target: "cargo test" }],
        more_calls: 0,
      }),
      item("6", "root", { type: "text", text: "Done." }),
    ]);

    const fold = screen.getByRole("button", {
      name: /Worked 5 min · 1 subagent · 3 tool calls/,
    });
    expect(fold.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByText("Read 2 files")).toBeNull();

    fireEvent.click(fold);
    fireEvent.click(screen.getByRole("button", { name: /Read 2 files/ }));
    expect(screen.getByText("health.rs")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /Tester/ }));
    expect(screen.getByText("Write the test")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Ran 1 command/ }));
    expect(screen.getByText("cargo test")).toBeTruthy();
  });

  it("folds a diff with its counts", () => {
    renderThread([
      item("1", "root", {
        type: "diff",
        path: "node/health.rs",
        added: 2,
        removed: 1,
        failed: false,
        diff: {
          lines: [
            { added: false, text: "old line" },
            { added: true, text: "new line" },
          ],
          more: 0,
        },
      }),
    ]);

    fireEvent.click(screen.getByRole("button", { name: /Worked/ }));
    fireEvent.click(screen.getByRole("button", { name: /node\/health\.rs/ }));
    expect(screen.getByText(/new line/)).toBeTruthy();
  });

  it("shows a question with its options and answer", () => {
    renderThread([
      item("1", "root", {
        type: "question",
        questions: [
          {
            message: "After how many beats?",
            options: [{ label: "3 beats" }, { label: "5 beats" }],
          },
        ],
        path: ["root"],
        answer: "5 beats",
        answers: [],
        to: { kind: "you" },
      }),
    ]);

    expect(screen.getByText("Coordinator asks You")).toBeTruthy();
    expect(screen.getByText("3 beats")).toBeTruthy();
    expect(screen.getByText("Answer: 5 beats")).toBeTruthy();
  });

  it("shows each part of an answered question with its own answer", () => {
    renderThread([
      item("1", "root", {
        type: "question",
        questions: [
          {
            message: "After how many beats?",
            options: [
              { label: "3 beats" },
              { label: "5 beats", recommended: true },
            ],
          },
          { message: "When does the count reset?", options: [] },
        ],
        path: ["root"],
        answer: "both",
        answers: ["5 beats", "After 3 good beats"],
        to: { kind: "you" },
      }),
    ]);

    expect(screen.getByText("When does the count reset?")).toBeTruthy();
    expect(screen.getByText("Recommended")).toBeTruthy();
    expect(screen.getByText("Answer: 5 beats")).toBeTruthy();
    expect(screen.getByText("Answer: After 3 good beats")).toBeTruthy();
    expect(screen.queryByText("Answer: both")).toBeNull();
  });

  it("shows the lead's live paragraph at the end", () => {
    renderThread([item("1", "root", { type: "text", text: "First." })], {
      root: "Writing **now**",
    });
    expect(screen.getByText("now").tagName).toBe("STRONG");
  });

  it("draws a mermaid fence as a diagram, and its source when it fails", async () => {
    const { container } = renderThread([
      item("1", "root", {
        type: "text",
        text: "```mermaid\ngraph TD; A-->B\n```\n\n```mermaid\nbroken\n```",
      }),
    ]);

    expect(await screen.findByRole("img", { name: "Diagram" })).toBeTruthy();
    await vi.waitFor(() =>
      expect(container.querySelector("svg text")?.textContent).toBe("drawn"),
    );
    await vi.waitFor(() =>
      expect(container.querySelector("pre")?.textContent).toContain("broken"),
    );
  });
});
