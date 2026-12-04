// @vitest-environment happy-dom
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { usePoll } from "./usePoll";

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => state,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

// Lets the awaited load settle and the hook schedule its next poll.
async function flush() {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(0);
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  setVisibility("visible");
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("usePoll", () => {
  it("loads at once and again after each interval", async () => {
    const load = vi.fn().mockResolvedValue(["tree"]);
    const { result } = renderHook(() => usePoll("trees", load, 1000));
    await flush();

    expect(load).toHaveBeenCalledTimes(1);
    expect(result.current.data).toEqual(["tree"]);

    await act(() => vi.advanceTimersByTimeAsync(1000));
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("takes a value another request read and keeps polling", async () => {
    const load = vi.fn().mockResolvedValue("polled");
    const { result } = renderHook(() => usePoll("trees", load, 1000));
    await flush();

    act(() => result.current.set("fresh"));
    expect(result.current.data).toBe("fresh");
    expect(result.current.error).toBe(undefined);

    await act(() => vi.advanceTimersByTimeAsync(1000));
    expect(load).toHaveBeenCalledTimes(2);
    expect(result.current.data).toBe("polled");
  });

  it("drops a load that was running when a value was set", async () => {
    let answer: (value: string) => void = () => {};
    const load = vi.fn(
      () => new Promise<string>((resolve) => (answer = resolve)),
    );
    const { result } = renderHook(() => usePoll("trees", load, 1000));
    await flush();

    act(() => result.current.set("fresh"));
    answer("older");
    await flush();
    expect(result.current.data).toBe("fresh");
  });

  it("stops while the page is hidden and loads at once when it shows", async () => {
    const load = vi.fn().mockResolvedValue("value");
    renderHook(() => usePoll("trees", load, 1000));
    await flush();

    act(() => setVisibility("hidden"));
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(load).toHaveBeenCalledTimes(1);

    act(() => setVisibility("visible"));
    await flush();
    expect(load).toHaveBeenCalledTimes(2);

    await act(() => vi.advanceTimersByTimeAsync(1000));
    expect(load).toHaveBeenCalledTimes(3);
  });

  it("keeps the last value and reports the error when a load fails", async () => {
    const failure = new Error("offline");
    const load = vi
      .fn()
      .mockResolvedValueOnce("value")
      .mockRejectedValueOnce(failure);
    const { result } = renderHook(() => usePoll("trees", load, 1000));
    await flush();
    await act(() => vi.advanceTimersByTimeAsync(1000));

    expect(result.current.data).toBe("value");
    expect(result.current.error).toBe(failure);
  });

  it("loads again at once on reload and keeps the value meanwhile", async () => {
    const load = vi
      .fn()
      .mockResolvedValueOnce("old")
      .mockResolvedValueOnce("new");
    const { result } = renderHook(() => usePoll("trees", load, 60_000));
    await flush();

    act(() => result.current.reload());
    expect(result.current.data).toBe("old");
    await flush();

    expect(load).toHaveBeenCalledTimes(2);
    expect(result.current.data).toBe("new");
  });

  it("does not load without a key", async () => {
    const load = vi.fn().mockResolvedValue("value");
    const { result } = renderHook(() => usePoll(null, load, 1000));
    await act(() => vi.advanceTimersByTimeAsync(5000));

    expect(load).not.toHaveBeenCalled();
    expect(result.current.data).toBeUndefined();
  });

  it("drops a late answer for a key it no longer polls", async () => {
    let answerOld: (value: string) => void = () => {};
    const load = vi.fn((key: string) =>
      key === "old"
        ? new Promise<string>((resolve) => (answerOld = resolve))
        : Promise.resolve("new value"),
    );
    const { result, rerender } = renderHook(
      ({ key }) => usePoll(key, () => load(key), 1000),
      { initialProps: { key: "old" } },
    );
    rerender({ key: "new" });
    await flush();
    await act(async () => answerOld("old value"));

    expect(result.current.data).toBe("new value");
  });

  it("drops a value set for a key it no longer polls", async () => {
    const load = vi.fn((key: string) => Promise.resolve(`${key} value`));
    const { result, rerender } = renderHook(
      ({ key }) => usePoll(key, () => load(key), 1000),
      { initialProps: { key: "old" } },
    );
    await flush();
    const setOld = result.current.set;
    rerender({ key: "new" });
    act(() => setOld("old fresh"));
    await flush();

    expect(result.current.data).toBe("new value");
  });

  it("drops the error of a load that was running when a value was set", async () => {
    let fail: (error: Error) => void = () => {};
    const load = vi.fn(
      () => new Promise<string>((_, reject) => (fail = reject)),
    );
    const { result } = renderHook(() => usePoll("trees", load, 1000));
    await flush();

    act(() => result.current.set("fresh"));
    fail(new Error("older"));
    await flush();

    expect(result.current.data).toBe("fresh");
    expect(result.current.error).toBeUndefined();
  });

  it("stops polling once unmounted", async () => {
    const load = vi.fn().mockResolvedValue("value");
    const { unmount } = renderHook(() => usePoll("trees", load, 1000));
    await flush();
    unmount();
    await act(() => vi.advanceTimersByTimeAsync(5000));

    expect(load).toHaveBeenCalledTimes(1);
  });
});
