import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeEventSource } from "../testing/fakeEventSource";
import { openStream } from "./stream";
import type { CrewFrame } from "./types";

const createEventSource = (url: string) => new FakeEventSource(url);

beforeEach(() => {
  FakeEventSource.created = [];
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("openStream", () => {
  it("routes each frame to the handler of its event type", () => {
    const members = vi.fn();
    const tasks = vi.fn();
    openStream<CrewFrame>(
      "http://cp.test/api/v1/sessions/s1/crew/stream",
      { members, tasks },
      { createEventSource },
    );

    FakeEventSource.last().emit("tasks", '[{"content":"a","status":"todo"}]');
    FakeEventSource.last().emit("now", "null");

    expect(tasks).toHaveBeenCalledWith([{ content: "a", status: "todo" }]);
    expect(members).not.toHaveBeenCalled();
  });

  it("reports a frame that is not JSON through onError", () => {
    const onError = vi.fn();
    const tasks = vi.fn();
    openStream<CrewFrame>(
      "http://cp.test/s",
      { tasks },
      { createEventSource, onError },
    );

    FakeEventSource.last().emit("tasks", "not json");

    expect(onError).toHaveBeenCalledOnce();
    expect(tasks).not.toHaveBeenCalled();
  });

  it("reconnects after an error with a growing delay", () => {
    openStream<CrewFrame>("http://cp.test/s", {}, { createEventSource });
    const first = FakeEventSource.last();

    first.emit("error");
    expect(first.closed).toBe(true);
    vi.advanceTimersByTime(999);
    expect(FakeEventSource.created).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(FakeEventSource.created).toHaveLength(2);

    FakeEventSource.last().emit("error");
    vi.advanceTimersByTime(1000);
    expect(FakeEventSource.created).toHaveLength(2);
    vi.advanceTimersByTime(1000);
    expect(FakeEventSource.created).toHaveLength(3);
  });

  it("resets the delay once a connection opens", () => {
    openStream<CrewFrame>("http://cp.test/s", {}, { createEventSource });
    FakeEventSource.last().emit("error");
    vi.advanceTimersByTime(1000);
    FakeEventSource.last().emit("error");
    vi.advanceTimersByTime(2000);

    FakeEventSource.last().emit("open");
    FakeEventSource.last().emit("error");
    vi.advanceTimersByTime(1000);

    expect(FakeEventSource.created).toHaveLength(4);
  });

  it("asks a url function for each connection's address", () => {
    let n = 0;
    openStream<CrewFrame>(
      () => `http://cp.test/s?after=${n}`,
      {},
      { createEventSource },
    );
    n = 7;
    FakeEventSource.last().emit("error");
    vi.advanceTimersByTime(1000);

    expect(FakeEventSource.created.map((each) => each.url)).toEqual([
      "http://cp.test/s?after=0",
      "http://cp.test/s?after=7",
    ]);
  });

  it("stops reconnecting once closed", () => {
    const stream = openStream<CrewFrame>(
      "http://cp.test/s",
      {},
      { createEventSource },
    );
    FakeEventSource.last().emit("error");

    stream.close();
    vi.advanceTimersByTime(60_000);

    expect(FakeEventSource.created).toHaveLength(1);
  });
});
