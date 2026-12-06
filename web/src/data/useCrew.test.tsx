// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CrewView } from "../api/types";
import { PlatformContext } from "../platform/context";
import { FakeEventSource } from "../testing/fakeEventSource";
import {
  testAccount,
  member,
  testPlatform,
  noDecisions,
} from "../testing/fixtures";
import { useCrew } from "./useCrew";

const wrapper = ({ children }: { children: ReactNode }) => (
  <PlatformContext value={testPlatform}>
    <AccountContext value={testAccount}>{children}</AccountContext>
  </PlatformContext>
);

const view: CrewView = {
  root_id: "root",
  decisions: noDecisions,
  cost: 0,
  members: [member("root")],
  items: [],
  tasks: [],
  files: [],
};

beforeEach(() => {
  FakeEventSource.created = [];
  vi.stubGlobal("EventSource", FakeEventSource);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("useCrew", () => {
  it("opens the crew stream of the session and applies its frames", () => {
    const { result } = renderHook(() => useCrew("s 1"), { wrapper });
    const source = FakeEventSource.last();
    expect(source.url).toBe(
      "http://cp.test/api/v1/teams/team-1/sessions/s%201/crew/stream",
    );

    act(() => source.emit("snapshot", JSON.stringify(view)));
    act(() => source.emit("delta", '{"member":"root","text":"Hi"}'));

    expect(result.current.crew?.root_id).toBe("root");
    expect(result.current.live).toEqual({ root: "Hi" });
  });

  it("a new id in the held tree keeps the crew until the new snapshot", () => {
    const tree: CrewView = {
      ...view,
      members: [member("root"), member("child")],
    };
    const { result, rerender } = renderHook(({ id }) => useCrew(id), {
      wrapper,
      initialProps: { id: "child" },
    });
    act(() => FakeEventSource.last().emit("snapshot", JSON.stringify(tree)));

    rerender({ id: "root" });
    expect(result.current.crew?.members.map((m) => m.id)).toEqual([
      "root",
      "child",
    ]);

    const renamed = { ...tree, cost: 2 };
    act(() => FakeEventSource.last().emit("snapshot", JSON.stringify(renamed)));
    expect(result.current.crew?.cost).toBe(2);
  });

  it("a new id outside the held tree starts from no crew", () => {
    const { result, rerender } = renderHook(({ id }) => useCrew(id), {
      wrapper,
      initialProps: { id: "root" },
    });
    act(() => FakeEventSource.last().emit("snapshot", JSON.stringify(view)));

    rerender({ id: "other" });
    expect(result.current.crew).toBeUndefined();
  });

  it("closes the stream at ended and on unmount", () => {
    const { result, unmount } = renderHook(() => useCrew("s1"), { wrapper });
    const source = FakeEventSource.last();

    act(() => source.emit("snapshot", JSON.stringify(view)));
    act(() => source.emit("ended", "{}"));
    expect(result.current.ended).toBe(true);
    expect(source.closed).toBe(true);

    const { unmount: unmountSecond } = renderHook(() => useCrew("s2"), {
      wrapper,
    });
    const second = FakeEventSource.last();
    unmountSecond();
    unmount();
    expect(second.closed).toBe(true);
  });

  it("reads the crew once after an error, and stops at a session that does not exist", async () => {
    const fetch = vi.fn(
      async () =>
        new Response(
          '{"error":{"code":"session_not_found","message":"no session"}}',
          { status: 404 },
        ),
    );
    vi.stubGlobal("fetch", fetch);
    const { result } = renderHook(() => useCrew("gone"), { wrapper });
    const source = FakeEventSource.last();

    act(() => source.emit("error"));
    await waitFor(() => expect(result.current.missing).toBe(true));
    expect(source.closed).toBe(true);
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("opens nothing for a null id", () => {
    const { result } = renderHook(() => useCrew(null), { wrapper });
    expect(FakeEventSource.created).toHaveLength(0);
    expect(result.current.crew).toBeUndefined();
  });
});
