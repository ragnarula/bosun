/** One Server-Sent Events frame as the schema names it: `event` is the SSE
 * `event:` field and `data` the parsed JSON of the `data:` field. */
export interface Frame {
  event: string;
  data: unknown;
}

/** One optional handler per frame type of the stream `F`. */
export type FrameHandlers<F extends Frame> = {
  [E in F["event"]]?: (data: Extract<F, { event: E }>["data"]) => void;
};

/** The part of `EventSource` a stream uses, so tests can pass a fake. */
export interface EventSourceLike {
  addEventListener(type: string, listener: (event: MessageEvent) => void): void;
  close(): void;
}

export interface StreamOptions {
  createEventSource?: (url: string) => EventSourceLike;
  /** Called with the error event of each failed connection, before the next
   * attempt, and with the parse error of a frame that is not JSON. */
  onError?: (error: unknown) => void;
}

const FIRST_DELAY_MS = 1_000;
const MAX_DELAY_MS = 30_000;

/** Opens the stream at `url` and passes each frame's data to the handler of
 * its type. After an error it closes the connection and opens a new one,
 * waiting twice as long after each failure in a row. A `url` function is
 * called for each connection, so a stream can resume where it stopped. */
export function openStream<F extends Frame>(
  url: string | (() => string),
  handlers: FrameHandlers<F>,
  options: StreamOptions = {},
): { close(): void } {
  const createEventSource =
    options.createEventSource ?? ((u: string) => new EventSource(u));
  let source: EventSourceLike | undefined;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let delay = FIRST_DELAY_MS;
  let closed = false;

  function connect() {
    const current = createEventSource(typeof url === "string" ? url : url());
    source = current;
    current.addEventListener("open", () => {
      delay = FIRST_DELAY_MS;
    });
    // The browser's own retry waits a fixed time and gives up on an HTTP
    // error, so the stream closes the connection and retries itself.
    current.addEventListener("error", (event) => {
      current.close();
      if (closed) return;
      options.onError?.(event);
      retry = setTimeout(connect, delay);
      delay = Math.min(delay * 2, MAX_DELAY_MS);
    });
    // The server names no frame `open`, `error` or `message`, the
    // EventSource's own events; a test in schema.rs holds this.
    for (const [event, handler] of Object.entries(handlers)) {
      current.addEventListener(event, (message) => {
        let data: unknown;
        try {
          data = JSON.parse(message.data);
        } catch (error) {
          options.onError?.(error);
          return;
        }
        (handler as (data: unknown) => void)(data);
      });
    }
  }

  connect();
  return {
    close() {
      closed = true;
      clearTimeout(retry);
      source?.close();
    },
  };
}
