import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { TicketActions } from "./TicketActions";
import type { TicketOverview } from "../views/ticketsModel";

const act = vi.fn();
const notify = vi.fn();

vi.mock("../hooks/useTicketmaster", () => ({
  useTicketmaster: () => ({ act, notify }),
}));

function overview(state: string): TicketOverview {
  return { id: "T-1", state, title: "t", objective: "o" } as unknown as TicketOverview;
}

describe("TicketActions keyboard behavior", () => {
  beforeEach(() => {
    act.mockReset().mockResolvedValue(undefined);
    notify.mockReset();
  });

  it("focuses the cancel reason input on open", () => {
    render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    expect(document.activeElement).toBe(screen.getByLabelText("Reason for cancelling"));
  });

  it("Escape closes cancel confirmation and restores focus to the trigger", async () => {
    render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    fireEvent.keyDown(screen.getByLabelText("Reason for cancelling"), { key: "Escape" });
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("action-cancel")));
    expect(act).not.toHaveBeenCalled();
  });

  it("Enter submits the cancel with the typed reason", async () => {
    render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    const input = screen.getByLabelText("Reason for cancelling");
    fireEvent.change(input, { target: { value: "no longer needed" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() =>
      expect(act).toHaveBeenCalledWith("T-1", { type: "cancel", reason: "no longer needed" }),
    );
  });

  it("reject still focuses the textarea and closes on Escape", () => {
    render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-reject"));
    const area = screen.getByRole("textbox");
    expect(document.activeElement).toBe(area);
    fireEvent.keyDown(area, { key: "Escape" });
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(act).not.toHaveBeenCalled();
  });

  it("guidance still focuses the textarea and Ctrl+Enter sends", async () => {
    render(<TicketActions overview={overview("escalated")} />);
    fireEvent.click(screen.getByTestId("action-retry_with_guidance"));
    const area = screen.getByRole("textbox");
    expect(document.activeElement).toBe(area);
    fireEvent.change(area, { target: { value: "use helper" } });
    fireEvent.keyDown(area, { key: "Enter", ctrlKey: true });
    await waitFor(() =>
      expect(act).toHaveBeenCalledWith("T-1", { type: "retry", guidance: "use helper" }),
    );
  });
});
