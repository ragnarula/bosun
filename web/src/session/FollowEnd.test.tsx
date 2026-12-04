// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { grow, page, readerScrollsTo, stubPage } from "../testing/fakePage";
import { FollowEnd } from "./FollowEnd";

beforeEach(stubPage);

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function renderTranscript(withDock = true) {
  render(
    <FollowEnd
      dock={
        withDock ? () => <textarea aria-label="Message the lead" /> : undefined
      }
    >
      <p>Lead words</p>
      <button type="button">Open the work</button>
    </FollowEnd>,
  );
}

const jumpButton = () =>
  screen.queryByRole("button", { name: "Jump to latest" });

function jumpButtonShown() {
  return screen.getByRole("button", { name: "Jump to latest" });
}

describe("FollowEnd", () => {
  it("offers a jump to the latest once the reader scrolls up", () => {
    renderTranscript();
    expect(jumpButton()).toBeNull();

    readerScrollsTo(1000);
    fireEvent.click(jumpButtonShown());

    expect(page.y).toBe(1500);
    expect(jumpButton()).toBeNull();
  });

  it("keeps the end in view when the dock grows", () => {
    renderTranscript();

    grow(300, screen.getByRole("textbox", { name: "Message the lead" }));

    expect(page.y).toBe(1800);
    expect(jumpButton()).toBeNull();
  });

  it("does not move for what the reader opens in the transcript", () => {
    renderTranscript();
    const opener = screen.getByRole("button", { name: "Open the work" });

    fireEvent.pointerDown(opener);
    grow(300, opener);

    expect(page.y).toBe(1500);
    expect(jumpButton()).not.toBeNull();
  });

  it("keeps following after a tap on the transcript's text", () => {
    renderTranscript();
    const words = screen.getByText("Lead words");

    fireEvent.pointerDown(words);
    grow(300, words);

    expect(page.y).toBe(1800);
    expect(jumpButton()).toBeNull();
  });

  it("keeps following while the reader types in the dock", () => {
    renderTranscript();
    const box = screen.getByRole("textbox", { name: "Message the lead" });

    fireEvent.keyDown(box, { key: "a" });
    grow(40, box);

    expect(page.y).toBe(1540);
  });

  it("moves focus to the message box after a jump from the keyboard", () => {
    renderTranscript();
    readerScrollsTo(1000);

    fireEvent.click(jumpButtonShown(), { detail: 0 });

    expect(document.activeElement).toBe(
      screen.getByRole("textbox", { name: "Message the lead" }),
    );
  });

  it("moves focus to the transcript after a jump without a dock", () => {
    renderTranscript(false);
    readerScrollsTo(1000);

    fireEvent.click(jumpButtonShown(), { detail: 0 });

    const focused = document.activeElement;
    expect(focused).not.toBe(document.body);
    expect(focused?.contains(screen.getByText("Lead words"))).toBe(true);
  });
});
