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

export interface ApiClientOptions {
  fetcher?: Fetch;
  /** Called when the control plane answers 401: the sign-in has ended. */
  onUnauthenticated?: () => void;
}

/** Calls the client routes of the control plane at `baseUrl`: the routes of
 * `team` under `/api/v1/teams/{team}`, or with a `team` of `null` the routes
 * outside a team under `/api/v1`. The caller names each response type from
 * `types.ts`. */
export function createApiClient(
  baseUrl: string,
  team: string | null,
  { fetcher = fetch, onUnauthenticated }: ApiClientOptions = {},
) {
  const plain = `${baseUrl.replace(/\/+$/, "")}/api/v1`;
  const root =
    team === null ? plain : `${plain}/teams/${encodeURIComponent(team)}`;

  async function request<T>(
    method: string,
    path: string,
    body?: unknown,
  ): Promise<T> {
    // The sign-in cookie goes with every request to the control plane.
    const init: RequestInit = { method, credentials: "same-origin" };
    if (body !== undefined) {
      init.headers = { "content-type": "application/json" };
      init.body = JSON.stringify(body);
    }
    const response = await fetcher(`${root}${path}`, init);
    if (response.status === 401) onUnauthenticated?.();
    if (!response.ok) throw await toApiError(response);
    // 204 and 202 answers carry no body.
    const text = await response.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }

  return {
    /** The full URL of `path`, for a stream or a full-page navigation. */
    url: (path: string) => `${root}${path}`,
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
