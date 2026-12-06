import { vi } from "vitest";

/** One request the front end sent, with its path below `/api/v1`, or below
 * `/api/v1/teams/{team}` for a team's route. A test that checks the team
 * reads the URLs `fetch` was called with. */
export interface Call {
  method: string;
  path: string;
  /** The query string with its `?`, when the request has one. */
  search?: string;
  body?: unknown;
}

export function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status });
}

/** Replaces `fetch` with one that records each call and answers it with
 * `answer`, or with `not_found` when `answer` returns nothing. */
export function stubFetch(
  answer: (call: Call) => Response | undefined,
): Call[] {
  const calls: Call[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init?: RequestInit) => {
      const { pathname, search } = new URL(url);
      const below = pathname.replace(/^\/api\/v1/, "");
      const call: Call = {
        method: init?.method ?? "GET",
        path: below.replace(/^\/teams\/[^/]+/, ""),
      };
      if (search !== "") call.search = search;
      if (init?.body !== undefined) call.body = JSON.parse(String(init.body));
      calls.push(call);
      return (
        answer(call) ??
        json({ error: { code: "not_found", message: call.path } }, 404)
      );
    }),
  );
  return calls;
}
