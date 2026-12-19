import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConnectionBanner } from "./Notices";

let retryAt = 0;

vi.mock("../hooks/useTicketmaster", () => ({
  useTicketmaster: () => ({
    status: "reconnecting",
    error: "The event stream closed.",
    retryAt,
    loaded: true,
    retryNow: vi.fn(),
  }),
}));

/** What a screen reader is told: the alert's text without its aria-hidden parts. */
function announced(node: HTMLElement): string {
  const copy = node.cloneNode(true) as HTMLElement;
  copy.querySelectorAll('[aria-hidden="true"]').forEach((hidden) => hidden.remove());
  return copy.textContent ?? "";
}

describe("ConnectionBanner", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    retryAt = Date.now() + 5000;
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("counts down without changing what the alert announces", () => {
    render(<ConnectionBanner />);
    const banner = screen.getByRole("alert");
    const before = announced(banner);
    expect(banner.textContent).toContain("Retrying in 5s.");
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(banner.textContent).toContain("Retrying in 3s.");
    expect(announced(banner)).toBe(before);
  });
});
