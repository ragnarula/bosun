import type { EventSourceLike } from "../api/stream";

/** An `EventSource` a test drives: `emit` sends a frame or an `open` or
 * `error` event to the listeners. */
export class FakeEventSource implements EventSourceLike {
  static created: FakeEventSource[] = [];
  readonly listeners = new Map<string, ((event: MessageEvent) => void)[]>();
  closed = false;

  constructor(readonly url: string) {
    FakeEventSource.created.push(this);
  }

  static last(): FakeEventSource {
    const source = FakeEventSource.created.at(-1);
    if (!source) throw new Error("no EventSource was opened");
    return source;
  }

  addEventListener(type: string, listener: (event: MessageEvent) => void) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  close() {
    this.closed = true;
  }

  emit(type: string, data?: string) {
    for (const listener of this.listeners.get(type) ?? []) {
      listener(new MessageEvent(type, { data }));
    }
  }
}
