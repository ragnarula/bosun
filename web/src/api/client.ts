import type { ErrorBody } from "./types";

/** A failed request: the server's error code, or `http_error` when the
 * response did not carry an `ErrorBody`. */
export class ApiError extends Error {
  readonly code: string;
  readonly status: number;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.code = code;
    this.status = status;
  }
}

type Fetch = typeof fetch;

/** Calls the client routes under `/api/v1` of the control plane at `baseUrl`.
 * The caller names each response type from `types.ts`. */
export function createApiClient(baseUrl: string, fetcher: Fetch = fetch) {
  const root = `${baseUrl.replace(/\/+$/, "")}/api/v1`;

  async function request<T>(
    method: string,
    path: string,
    body?: unknown,
  ): Promise<T> {
    const init: RequestInit = { method };
    if (body !== undefined) {
      init.headers = { "content-type": "application/json" };
      init.body = JSON.stringify(body);
    }
    const response = await fetcher(`${root}${path}`, init);
    if (!response.ok) throw await toApiError(response);
    // 204 and 202 answers carry no body.
    const text = await response.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }

  return {
    get: <T>(path: string) => request<T>("GET", path),
    post: <T = void>(path: string, body?: unknown) =>
      request<T>("POST", path, body),
    put: <T = void>(path: string, body?: unknown) =>
      request<T>("PUT", path, body),
    patch: <T = void>(path: string, body: unknown) =>
      request<T>("PATCH", path, body),
    delete: <T = void>(path: string, body?: unknown) =>
      request<T>("DELETE", path, body),
  };
}

export type ApiClient = ReturnType<typeof createApiClient>;

async function toApiError(response: Response): Promise<ApiError> {
  const text = await response.text();
  try {
    const { error } = JSON.parse(text) as ErrorBody;
    if (typeof error?.code === "string") {
      return new ApiError(response.status, error.code, error.message);
    }
  } catch {
    // Not JSON: a proxy or the network answered, not the control plane.
  }
  return new ApiError(
    response.status,
    "http_error",
    text || response.statusText || `HTTP ${response.status}`,
  );
}
