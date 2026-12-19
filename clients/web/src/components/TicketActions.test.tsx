import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { TicketActions } from "./TicketActions";
import { ActionRequestError, HttpError } from "../api/client";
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
    // Focus must not drop to <body> once the reason input is removed.
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("cancel-notice")));
    expect(screen.getByTestId("cancel-notice").textContent).toBe("Cancelled T-1.");
    expect(document.activeElement).not.toBe(document.body);
  });

  it("keeps focus off <body> when the ticket becomes cancelled while the prompt is open", async () => {
    const { rerender } = render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    fireEvent.change(screen.getByLabelText("Reason for cancelling"), { target: { value: "dup" } });
    rerender(<TicketActions overview={overview("cancelled")} />);
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("cancel-notice")));
    expect(screen.getByTestId("cancel-notice").textContent).toContain("T-1 is now cancelled");
    expect(screen.queryByLabelText("Reason for cancelling")).toBeNull();
    expect(act).not.toHaveBeenCalled();
  });

  it("keeps the cancel prompt and typed reason when the ticket stays cancellable", () => {
    const { rerender } = render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    fireEvent.change(screen.getByLabelText("Reason for cancelling"), { target: { value: "dup" } });
    rerender(<TicketActions overview={overview("running")} />);
    const input = screen.getByLabelText("Reason for cancelling") as HTMLInputElement;
    expect(input.value).toBe("dup");
    expect(document.activeElement).toBe(input);
  });

  it("keeps the prompt, reason and focus when the cancel request fails", async () => {
    act.mockRejectedValueOnce(new Error("server down"));
    render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    const input = screen.getByLabelText("Reason for cancelling") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "dup" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect((await screen.findByRole("alert")).textContent).toBe("server down");
    expect(screen.getByLabelText("Reason for cancelling")).toBe(input);
    expect(input.value).toBe("dup");
    expect(document.activeElement).toBe(input);
    expect(screen.queryByTestId("cancel-notice")).toBeNull();
    expect(notify).not.toHaveBeenCalled();
  });

  it("moves focus to the notice once an in-flight cancel settles after a state change", async () => {
    let resolve!: () => void;
    act.mockReturnValueOnce(new Promise<void>((r) => (resolve = r)));
    const { rerender } = render(<TicketActions overview={overview("submitted")} />);
    fireEvent.click(screen.getByTestId("action-cancel"));
    fireEvent.keyDown(screen.getByLabelText("Reason for cancelling"), { key: "Enter" });
    await waitFor(() => expect(act).toHaveBeenCalled());
    rerender(<TicketActions overview={overview("cancelled")} />);
    resolve();
    await waitFor(() => expect(screen.getByTestId("cancel-notice").textContent).toBe("Cancelled T-1."));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("cancel-notice")));
  });

  it("does not steal focus from elsewhere when the prompt closes on a state change", async () => {
    const ui = (state: string) => (
      <>
        <button type="button">outside</button>
        <TicketActions overview={overview(state)} />
      </>
    );
    const { rerender } = render(ui("submitted"));
    fireEvent.click(screen.getByTestId("action-cancel"));
    const outside = screen.getByRole("button", { name: "outside" });
    outside.focus();
    rerender(ui("cancelled"));
    await screen.findByTestId("cancel-notice");
    expect(document.activeElement).toBe(outside);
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

describe("TicketActions conflict handling", () => {
  beforeEach(() => {
    act.mockReset();
    notify.mockReset();
  });

  it("explains the conflict when the follow-up refresh also fails", async () => {
    act.mockRejectedValue(new ActionRequestError(new HttpError(409, "conflict")));
    const onRefreshReview = vi.fn().mockRejectedValue(new Error("Failed to fetch"));
    render(
      <TicketActions
        overview={overview("submitted")}
        reviewReady
        expectedSubmissionSeq={1}
        onRefreshReview={onRefreshReview}
      />,
    );
    fireEvent.click(screen.getByTestId("action-accept"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Couldn't load the latest review.");
    expect(onRefreshReview).toHaveBeenCalled();
  });
});
