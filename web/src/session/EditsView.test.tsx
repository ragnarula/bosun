// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  BranchPullRequest,
  ChangedFile,
  ConversationPlaceView,
  FileDiff,
  SessionChanges,
} from "../api/types";
import { useChanges } from "../data/queries";
import { PlatformContext } from "../platform/context";
import { json, stubFetch, type Call } from "../testing/fakeFetch";
import {
  cloneOf,
  member,
  placeWith,
  testAccount,
  testPlatform,
} from "../testing/fixtures";
import { EditsView, FileEdit } from "./EditsView";

const changes: SessionChanges = {
  branch: "fix/heartbeat-retry",
  main_ref: "origin/main",
  base: "fork_point",
  has_origin: true,
  added: 119,
  removed: 31,
  files: [
    {
      path: "node/health.rs",
      op: "edited",
      added: 88,
      removed: 31,
      uncommitted: false,
    },
    {
      path: "tests/health_drops.rs",
      op: "created",
      added: 31,
      removed: 0,
      uncommitted: true,
    },
  ],
  commits: [
    {
      sha: "c2",
      subject: "Config for max misses",
      author: "Ann",
      time_secs: 1,
      pushed: false,
    },
    {
      sha: "c1",
      subject: "Retry in the sender",
      author: "Ann",
      time_secs: 1,
      pushed: true,
    },
  ],
  not_pushed: 1,
  uncommitted: 1,
  can_push: true,
  read_at_ms: Date.now(),
};

const pullRequest: BranchPullRequest = {
  unavailable: null,
  pull_request: null,
  can_open: true,
};

const diff: FileDiff = {
  path: "node/health.rs",
  lines: [
    { kind: "hunk", old_line: null, new_line: null, text: "@@ -40,2 +40,2 @@" },
    { kind: "removed", old_line: 42, new_line: null, text: "if !beat.ok() {" },
    { kind: "added", old_line: null, new_line: 42, text: "match beat {" },
  ],
  truncated: false,
  binary: false,
};

function answer(
  read: BranchPullRequest,
  current: SessionChanges = changes,
  fileDiff: FileDiff = diff,
) {
  return (call: Call): Response | undefined => {
    if (call.path === "/sessions/root/changes") return json(current);
    if (call.path === "/sessions/root/pull-request" && call.method === "GET") {
      return json(read);
    }
    if (call.path === "/sessions/root/changes/diff") return json(fileDiff);
    if (call.path === "/sessions/root/push") {
      return json({ output: "To github.com:o/r.git" });
    }
    if (call.path === "/sessions/root/pull-request") {
      return json({
        number: 61,
        title: "t",
        url: "u",
        state: "open",
        checks: [],
        checks_state: null,
        review: null,
      });
    }
    if (call.path === "/sessions/root/changes/messages") {
      return new Response(null, { status: 204 });
    }
    return undefined;
  };
}

function ReadChanges({ place }: { place?: ConversationPlaceView }) {
  return (
    <EditsView
      root={member("root", { summary: "Add retry with backoff" })}
      changes={useChanges("root")}
      place={place}
    />
  );
}

function renderView(place?: ConversationPlaceView) {
  render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={testAccount}>
        <MemoryRouter>
          <ReadChanges place={place} />
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>,
  );
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("EditsView", () => {
  it("leads with the counts, the branch and the checks, and lists the files and commits", async () => {
    stubFetch(
      answer({
        unavailable: null,
        can_open: false,
        pull_request: {
          number: 60,
          title: "Back off",
          url: "https://github.com/o/r/pull/60",
          state: "open",
          checks: [
            { name: "tests", state: "running" },
            { name: "build", state: "passed" },
          ],
          checks_state: "running",
          review: "approved",
        },
      }),
    );
    renderView();

    expect(
      await screen.findByText(
        /in 2 files · 2 commits, 1 not pushed · 1 file not committed/,
      ),
    ).toBeTruthy();
    expect(screen.getByText("fix/heartbeat-retry")).toBeTruthy();
    const checks = await screen.findByRole("group", { name: "Checks" });
    expect(within(checks).getByText("Running:")).toBeTruthy();
    expect(within(checks).getByText("Passed:")).toBeTruthy();
    expect(screen.getByRole("link", { name: "PR #60" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Open PR" })).toBe(null);
    expect(screen.getByText("not committed")).toBeTruthy();
    expect(screen.getByText("Commits · 2, 1 not pushed")).toBeTruthy();
  });

  it("shows a fresh read when it opens and on Refresh, and says when it was read", async () => {
    let fresh = 0;
    const calls = stubFetch((call) => {
      if (call.path === "/sessions/root/changes" && call.search) {
        fresh += 1;
        return json({ ...changes, branch: `fresh-${fresh}` });
      }
      return answer(pullRequest)(call);
    });
    renderView();
    const changesCalls = () =>
      calls.filter((call) => call.path === "/sessions/root/changes");

    expect(await screen.findByText("fresh-1")).toBeTruthy();
    expect(screen.getByText("Read just now")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByText("fresh-2")).toBeTruthy();
    expect(
      changesCalls()
        .map((call) => call.search ?? "poll")
        .sort(),
    ).toEqual(["?refresh=true", "?refresh=true", "poll"]);
  });

  it("reads a file's diff when it opens and chats about the file", async () => {
    const calls = stubFetch(answer(pullRequest));
    renderView();
    const name = await screen.findByText("node/health.rs");
    const details = name.closest("details") as HTMLDetailsElement;

    details.open = true;
    fireEvent(details, new Event("toggle"));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "GET",
        path: "/sessions/root/changes/diff",
        search: "?path=node%2Fhealth.rs",
      }),
    );
    expect(await within(details).findByText("match beat {")).toBeTruthy();

    const chat = within(details).getByRole("textbox", {
      name: "Chat about the edit to node/health.rs",
    });
    fireEvent.change(chat, { target: { value: "Does misses reset?" } });
    fireEvent.click(within(details).getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/sessions/root/changes/messages",
        body: { path: "node/health.rs", content: "Does misses reset?" },
      }),
    );
    expect(await within(details).findByText("Sent to the lead.")).toBeTruthy();
  });

  it("pushes and opens a pull request with the lead's summary as its title", async () => {
    const calls = stubFetch(answer(pullRequest));
    renderView();

    fireEvent.click(await screen.findByRole("button", { name: "Push" }));
    expect(await screen.findByText("To github.com:o/r.git")).toBeTruthy();
    expect(calls).toContainEqual({
      method: "POST",
      path: "/sessions/root/push",
    });

    fireEvent.click(await screen.findByRole("button", { name: "Open PR" }));
    const form = screen.getByRole("form", { name: "Open a pull request" });
    expect(
      (within(form).getByRole("textbox", { name: "Title" }) as HTMLInputElement)
        .value,
    ).toBe("Add retry with backoff");
    fireEvent.click(
      within(form).getByRole("button", { name: "Open pull request" }),
    );
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/sessions/root/pull-request",
        body: {
          title: "Add retry with backoff",
          body: "- Retry in the sender\n- Config for max misses",
        },
      }),
    );
  });

  it("reads an open file's diff again when its counts change", async () => {
    const calls = stubFetch(answer(pullRequest));
    const file = changes.files[0] as ChangedFile;
    const view = (added: number) => (
      <PlatformContext value={testPlatform}>
        <AccountContext value={testAccount}>
          <MemoryRouter>
            <FileEdit rootId="root" file={{ ...file, added }} />
          </MemoryRouter>
        </AccountContext>
      </PlatformContext>
    );
    const { rerender } = render(view(88));
    const details = screen
      .getByText("node/health.rs")
      .closest("details") as HTMLDetailsElement;
    const diffReads = () =>
      calls.filter((call) => call.path === "/sessions/root/changes/diff");

    details.open = true;
    fireEvent(details, new Event("toggle"));
    await waitFor(() => expect(diffReads()).toHaveLength(1));
    rerender(view(88));
    rerender(view(90));
    await waitFor(() => expect(diffReads()).toHaveLength(2));
  });

  it("says where to add the token when there is none", async () => {
    stubFetch(
      answer({ unavailable: "no_token", pull_request: null, can_open: false }),
    );
    renderView();
    expect(
      await screen.findByText(/Add the GITHUB_TOKEN secret in/),
    ).toBeTruthy();
  });

  it("says when every commit is shown and the copy has no origin", async () => {
    stubFetch(
      answer(
        { unavailable: "no_origin", pull_request: null, can_open: false },
        {
          ...changes,
          base: "whole_history",
          has_origin: false,
          not_pushed: 0,
          can_push: false,
        },
      ),
    );
    renderView();
    expect(
      await screen.findByText(
        "No main branch has a commit in common with this branch, so every commit on the branch is shown.",
      ),
    ).toBeTruthy();
    expect(screen.queryByText(/not pushed/)).toBe(null);
    expect(
      await screen.findByText(
        "The working copy has no origin, so there are no checks.",
      ),
    ).toBeTruthy();
  });

  it("marks the lines that are not committed and explains the mark", async () => {
    stubFetch(
      answer(pullRequest, changes, {
        ...diff,
        lines: [
          ...diff.lines,
          {
            kind: "added",
            old_line: null,
            new_line: 43,
            text: "Ok(beat) => {",
            uncommitted: true,
          },
        ],
      }),
    );
    renderView();
    const details = (await screen.findByText("node/health.rs")).closest(
      "details",
    ) as HTMLDetailsElement;
    details.open = true;
    fireEvent(details, new Event("toggle"));

    const uncommitted = await within(details).findByText("Ok(beat) => {");
    expect(uncommitted.parentElement?.textContent).toContain("not committed");
    const committed = within(details).getByText("match beat {");
    expect(committed.parentElement?.textContent).not.toContain("not committed");
    expect(within(details).getByText("Not committed yet")).toBeTruthy();
  });

  it("reads one clone at a time and names it in every request", async () => {
    const calls = stubFetch((call) => {
      const clone = new URLSearchParams(call.search).get("clone");
      if (call.path === "/sessions/root/changes") {
        return json({ ...changes, branch: `branch-of-${clone}` });
      }
      return answer(pullRequest)(call);
    });
    renderView(placeWith([cloneOf("c1", "bosun"), cloneOf("c2", "docs")]));

    const clones = screen.getByRole("group", { name: "Clones" });
    expect(
      within(clones)
        .getByRole("button", { name: "bosun" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
    expect(await screen.findByText("branch-of-c1")).toBeTruthy();

    fireEvent.click(within(clones).getByRole("button", { name: "docs" }));
    expect(await screen.findByText("branch-of-c2")).toBeTruthy();
    fireEvent.click(await screen.findByRole("button", { name: "Push" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/sessions/root/push",
        search: "?clone=c2",
      }),
    );

    const details = (await screen.findByText("node/health.rs")).closest(
      "details",
    ) as HTMLDetailsElement;
    details.open = true;
    fireEvent(details, new Event("toggle"));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "GET",
        path: "/sessions/root/changes/diff",
        search: "?path=node%2Fhealth.rs&clone=c2",
      }),
    );

    // The shared read names no clone; every read of the view does.
    const own = calls.filter(
      (call) =>
        call.path !== "/sessions/root/changes" || call.search !== undefined,
    );
    expect(own.every((call) => call.search?.includes("clone=") === true)).toBe(
      true,
    );
  });

  it("names no clone when the conversation has one", async () => {
    const calls = stubFetch(answer(pullRequest));
    renderView(placeWith([cloneOf("c1", "bosun")]));

    expect(await screen.findByText("fix/heartbeat-retry")).toBeTruthy();
    expect(screen.queryByRole("group", { name: "Clones" })).toBeNull();
    fireEvent.click(await screen.findByRole("button", { name: "Push" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "POST",
        path: "/sessions/root/push",
      }),
    );
  });
});
