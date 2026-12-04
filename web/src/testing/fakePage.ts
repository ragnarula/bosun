import { act } from "@testing-library/react";
import { vi } from "vitest";

/** The scroll state of a fake page, in pixels. */
export const page = { height: 2000, viewport: 500, y: 0 };

let reducedMotion = false;

export const scrollTo = vi.fn((options: ScrollToOptions) => {
  page.y = Math.min(options.top ?? 0, page.height - page.viewport);
  window.dispatchEvent(new Event("scroll"));
});

const observers = new Set<FakeResizeObserver>();

class FakeResizeObserver {
  targets: Element[] = [];
  constructor(readonly callback: () => void) {
    observers.add(this);
  }
  observe(target: Element) {
    this.targets.push(target);
  }
  disconnect() {
    observers.delete(this);
    this.targets = [];
  }
}

/** Replaces the browser's page scrolling, element resizing and the
 * reduced-motion setting with fakes the test drives. */
export function stubPage() {
  Object.assign(page, { height: 2000, viewport: 500, y: 0 });
  reducedMotion = false;
  scrollTo.mockClear();
  observers.clear();
  Object.defineProperty(document.documentElement, "scrollHeight", {
    configurable: true,
    get: () => page.height,
  });
  Object.defineProperty(window, "innerHeight", {
    configurable: true,
    get: () => page.viewport,
  });
  Object.defineProperty(window, "scrollY", {
    configurable: true,
    get: () => page.y,
  });
  vi.stubGlobal("scrollTo", scrollTo);
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query.includes("reduce") && reducedMotion,
  }));
}

export function setReducedMotion(value: boolean) {
  reducedMotion = value;
}

/** How many resize observers watch an element. */
export function observedCount(): number {
  return observers.size;
}

/** Grows the page by `by` pixels at `node`, which tells each observer of an
 * element that holds `node`; without `node` it tells every observer. */
export function grow(by: number, node?: Node) {
  page.height += by;
  act(() => {
    for (const observer of [...observers]) {
      if (node === undefined || observer.targets.some((t) => t.contains(node)))
        observer.callback();
    }
  });
}

export function readerScrollsTo(y: number) {
  page.y = y;
  act(() => {
    window.dispatchEvent(new Event("scroll"));
  });
}
