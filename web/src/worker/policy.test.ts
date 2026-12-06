import { describe, expect, it } from "vitest";
import { answers, keptCopyAnswers, noticeOf, openPath } from "./policy";

const origin = "https://cp.test";
const shell = ["/index.html", "/manifest.webmanifest"];

function answered(path: string, method = "GET") {
  return answers(method, new URL(path, origin), origin, shell);
}

describe("answers", () => {
  it("answers the page, the shell, built files and client routes", () => {
    for (const path of [
      "/",
      "/index.html",
      "/manifest.webmanifest",
      "/assets/index-x.js",
      "/icons/icon-192.png",
      "/t/team-1/work",
      "/t/team-1/work/s/abc",
      "/t/team-1/setup",
      "/signin",
      "/invite/abc",
      "/work",
      "/work/s/abc",
      "/setup",
    ]) {
      expect(answered(path), path).toBe(true);
    }
  });

  it("leaves every other path, writes and other origins alone", () => {
    for (const path of [
      "/api/v1/trees",
      "/api/v1/teams/team-1/trees",
      "/api/v1/me",
      "/api/v1/auth/start/corp",
      "/api/v1/auth/callback/corp",
      "/node/v1/poll",
      "/mcp/oauth/callback",
      "/oauth/callback",
      "/workshop",
      "/sw.js",
    ]) {
      expect(answered(path), path).toBe(false);
    }
    expect(answered("/work", "POST")).toBe(false);
    expect(
      answers("GET", new URL("https://fonts.test/work"), origin, shell),
    ).toBe(false);
  });
});

describe("keptCopyAnswers", () => {
  it("replaces only a failed, late or server-error answer", () => {
    expect(keptCopyAnswers(null)).toBe(true);
    expect(keptCopyAnswers({ status: 502 })).toBe(true);
    expect(keptCopyAnswers({ status: 200 })).toBe(false);
    expect(keptCopyAnswers({ status: 404 })).toBe(false);
    // A navigation's redirect reaches the worker as an opaque redirect.
    expect(keptCopyAnswers({ status: 0 })).toBe(false);
  });
});

describe("openPath", () => {
  it("keeps a path on this origin", () => {
    expect(openPath("/work/s/s%201?x=1#y", origin)).toBe("/work/s/s%201?x=1#y");
  });

  it("opens the home page for a URL on another origin", () => {
    for (const url of [
      "//evil.test/x",
      "/\\evil.test",
      "https://evil.test/work",
    ]) {
      expect(openPath(url, origin), url).toBe("/");
    }
  });
});

describe("noticeOf", () => {
  it("reads the control plane's notice", () => {
    const notice = noticeOf(
      JSON.stringify({
        title: "lead asks",
        body: "Merge now?",
        tag: "s1",
        url: "/t/team-1/work/s/s1",
      }),
      origin,
    );
    expect(notice).toEqual({
      title: "lead asks",
      body: "Merge now?",
      tag: "s1",
      url: "/t/team-1/work/s/s1",
    });
  });

  it("shows any other message as Bosun, opening the home page", () => {
    expect(noticeOf("not json", origin)).toEqual({
      title: "Bosun",
      body: "not json",
      tag: "bosun",
      url: "/",
    });
    expect(noticeOf(undefined, origin).url).toBe("/");
    expect(noticeOf("null", origin).title).toBe("Bosun");
  });

  it("opens only a path on this origin", () => {
    const notice = noticeOf(
      JSON.stringify({ title: "t", body: "b", tag: "s", url: "/\\evil.test" }),
      origin,
    );
    expect(notice.url).toBe("/");
  });
});
