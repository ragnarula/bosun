import { describe, expect, it } from "vitest";
import { ApiError, createApiClient } from "./client";

function respondWith(response: Response) {
  const calls: { url: string; init: RequestInit | undefined }[] = [];
  const fetcher = async (url: string | URL | Request, init?: RequestInit) => {
    calls.push({ url: String(url), init });
    return response;
  };
  return { calls, fetcher };
}

describe("createApiClient", () => {
  it("sends JSON to the route under /api/v1 and returns the JSON body", async () => {
    const { calls, fetcher } = respondWith(Response.json({ id: "s1" }));
    const api = createApiClient("http://cp.test/", fetcher);

    const body = await api.post<{ id: string }>("/sessions", { prompt: "hi" });

    expect(body).toEqual({ id: "s1" });
    expect(calls[0]?.url).toBe("http://cp.test/api/v1/sessions");
    expect(calls[0]?.init?.method).toBe("POST");
    expect(calls[0]?.init?.body).toBe('{"prompt":"hi"}');
    expect(new Headers(calls[0]?.init?.headers).get("content-type")).toBe(
      "application/json",
    );
  });

  it("returns undefined for a response with no content", async () => {
    const { fetcher } = respondWith(new Response(null, { status: 204 }));
    const api = createApiClient("http://cp.test", fetcher);

    await expect(api.delete("/sessions/s1")).resolves.toBeUndefined();
  });

  it("returns undefined for an accepted response with an empty body", async () => {
    const { fetcher } = respondWith(new Response("", { status: 202 }));
    const api = createApiClient("http://cp.test", fetcher);

    await expect(api.post("/nodes/n1/update")).resolves.toBeUndefined();
  });

  it("turns an error body into an ApiError with its code", async () => {
    const { fetcher } = respondWith(
      Response.json(
        { error: { code: "session_not_found", message: "no session s1" } },
        { status: 404 },
      ),
    );
    const api = createApiClient("http://cp.test", fetcher);

    const error = await api.get("/sessions/s1").catch((e: unknown) => e);

    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({
      code: "session_not_found",
      message: "no session s1",
      status: 404,
    });
  });

  it("turns an error that is not an error body into an ApiError", async () => {
    const { fetcher } = respondWith(
      new Response("<html>Bad gateway</html>", {
        status: 502,
        statusText: "Bad Gateway",
      }),
    );
    const api = createApiClient("http://cp.test", fetcher);

    const error = await api.get("/trees").catch((e: unknown) => e);

    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({ code: "http_error", status: 502 });
  });
});
