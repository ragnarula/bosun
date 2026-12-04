// @vitest-environment happy-dom
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  grow,
  observedCount,
  page,
  readerScrollsTo,
  scrollTo,
  setReducedMotion,
  stubPage,
} from "../testing/fakePage";
import { useFollowEnd } from "./useFollowEnd";

beforeEach(stubPage);

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function open() {
  const hook = renderHook(() => useFollowEnd());
  act(() => hook.result.current.contentRef(document.createElement("div")));
  return hook;
}

describe("useFollowEnd", () => {
  it("opens at the end of the content", () => {
    open();

    expect(page.y).toBe(1500);
  });

  it("keeps the end in view while the content grows", () => {
    const { result } = open();

    grow(300);

    expect(page.y).toBe(1800);
    expect(result.current.following).toBe(true);
  });

  it("stays where the reader scrolled up to", () => {
    const { result } = open();

    readerScrollsTo(1000);
    grow(300);

    expect(page.y).toBe(1000);
    expect(result.current.following).toBe(false);
  });

  it("stops following when the reader scrolls up only a little", () => {
    const { result } = open();

    readerScrollsTo(1490);
    grow(300);

    expect(page.y).toBe(1490);
    expect(result.current.following).toBe(false);
  });

  it("follows again after a jump to the end", () => {
    const { result } = open();
    readerScrollsTo(1000);

    act(() => result.current.jumpToEnd());
    grow(300);

    expect(page.y).toBe(1800);
    expect(result.current.following).toBe(true);
  });

  it("follows again when the reader scrolls back near the end", () => {
    const { result } = open();
    readerScrollsTo(1000);

    readerScrollsTo(1480);
    grow(300);

    expect(page.y).toBe(1800);
    expect(result.current.following).toBe(true);
  });

  it("keeps following when the content shrinks under the reader", () => {
    const { result } = open();

    page.height -= 200;
    readerScrollsTo(1300);
    grow(100);

    expect(page.y).toBe(1400);
    expect(result.current.following).toBe(true);
  });

  it("does not move for growth the reader caused, and stops following", () => {
    const { result } = open();

    act(() => result.current.pause());
    grow(300);

    expect(page.y).toBe(1500);
    expect(result.current.following).toBe(false);
  });

  it("follows again after a pause once the reader scrolls at the end", () => {
    const { result } = open();
    act(() => result.current.pause());

    readerScrollsTo(1500);
    grow(300);

    expect(page.y).toBe(1800);
    expect(result.current.following).toBe(true);
  });

  it("jumps smoothly unless the reader asks for reduced motion", () => {
    const { result } = open();

    act(() => result.current.jumpToEnd());
    expect(scrollTo).toHaveBeenLastCalledWith(
      expect.objectContaining({ behavior: "smooth" }),
    );

    setReducedMotion(true);
    act(() => result.current.jumpToEnd());
    expect(scrollTo).toHaveBeenLastCalledWith(
      expect.objectContaining({ behavior: "instant" }),
    );
  });

  it("stops watching the page once unmounted", () => {
    const { unmount } = open();
    readerScrollsTo(1000);
    scrollTo.mockClear();
    const removed = vi.spyOn(window, "removeEventListener");

    unmount();
    readerScrollsTo(1500);
    grow(300);

    expect(observedCount()).toBe(0);
    expect(removed).toHaveBeenCalledWith("scroll", expect.any(Function));
    expect(scrollTo).not.toHaveBeenCalled();
  });
});
