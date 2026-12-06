// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CrewView, Item } from "../api/types";
import { PlatformContext } from "../platform/context";
import { stubFetch, type Call } from "../testing/fakeFetch";
import {
  testAccount,
  member,
  noDecisions,
  testPlatform,
} from "../testing/fixtures";
import { Composer } from "./Composer";

const question = {
  id: "3",
  author: "root",
  threads: ["root"],
  type: "question",
  questions: [{ message: "Which version?", options: [{ label: "3" }] }],
  path: ["root"],
  answers: [],
  to: { kind: "you" },
} as unknown as Item;

function crewOf(asking: boolean): CrewView {
  return {
    root_id: "root",
    decisions: noDecisions,
    cost: 0,
    members: [member("root", { name: "Lead" })],
    items: asking ? [question] : [],
    tasks: [],
    files: [],
    question: asking
      ? {
          caption: "Which version?",
          item_id: "3",
          origin: "root",
          path: ["root"],
          questions: [{ message: "Which version?", options: [{ label: "3" }] }],
        }
      : null,
  };
}

let calls: Call[];
const onSend = vi.fn();

function renderComposer(asking = false) {
  render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={testAccount}>
        <Composer crew={crewOf(asking)} onSend={onSend} />
      </AccountContext>
    </PlatformContext>,
  );
}

beforeEach(() => {
  onSend.mockClear();
  calls = stubFetch(() => new Response(null, { status: 204 }));
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("Composer onSend", () => {
  it("runs when the reader sends a message", async () => {
    renderComposer();

    fireEvent.change(
      screen.getByRole("textbox", { name: "Message the lead" }),
      {
        target: { value: "Go on" },
      },
    );
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    expect(onSend).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(calls).toHaveLength(1));
  });

  it("does not run for an empty message", () => {
    renderComposer();

    fireEvent.keyDown(
      screen.getByRole("textbox", { name: "Message the lead" }),
      { key: "Enter", ctrlKey: true },
    );

    expect(onSend).not.toHaveBeenCalled();
  });

  it("runs when the reader sends a complete answer", async () => {
    renderComposer(true);

    fireEvent.click(screen.getByRole("radio", { name: "3" }));
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));

    expect(onSend).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(calls).toHaveLength(1));
  });
});
