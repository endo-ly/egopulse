import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@testing-library/react";
import { AgentAvatarEditor } from "../AgentAvatarEditor";

const { putAgentAvatar, deleteAgentAvatar } = vi.hoisted(() => ({
  putAgentAvatar: vi.fn(),
  deleteAgentAvatar: vi.fn(),
}));

vi.mock("../../../shared/api/agents", () => ({ putAgentAvatar, deleteAgentAvatar }));

vi.mock("../AvatarCropModal", () => ({
  AvatarCropModal: ({ onApply }: { onApply: (blob: Blob) => void }) => (
    <button type="button" onClick={() => onApply(new Blob(["cropped"], { type: "image/webp" }))}>
      crop-save-stub
    </button>
  ),
}));

function renderEditor(avatarUrl: string | undefined) {
  const onChanged = vi.fn();
  const { container } = render(
    <AgentAvatarEditor agentId="lyre" label="Lyre" avatarUrl={avatarUrl} authToken="token" onChanged={onChanged} />,
  );
  const input = container.querySelector('input[type="file"]') as HTMLInputElement;
  return { onChanged, input };
}

const trigger = () => screen.getByRole("button", { name: "Change Lyre's picture" });

function chooseFile(input: HTMLInputElement) {
  fireEvent.change(input, { target: { files: [new File(["png"], "icon.png", { type: "image/png" })] } });
}

describe("AgentAvatarEditor", () => {
  beforeEach(() => {
    putAgentAvatar.mockReset().mockResolvedValue({ ok: true, avatar_url: "/v=2" });
    deleteAgentAvatar.mockReset().mockResolvedValue(undefined);
  });

  afterEach(cleanup);

  it("opens_the_file_picker_directly_without_a_picture", () => {
    // Arrange
    const { input } = renderEditor(undefined);
    const openPicker = vi.spyOn(input, "click");

    // Act
    fireEvent.click(trigger());

    // Assert
    expect(openPicker).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("uploads_the_cropped_picture", async () => {
    // Arrange
    const { input, onChanged } = renderEditor("blob:lyre-avatar");

    // Act
    chooseFile(input);
    expect(putAgentAvatar).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("crop-save-stub"));

    // Assert
    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    expect(putAgentAvatar).toHaveBeenCalledWith("lyre", expect.any(Blob), "token");
    await waitFor(() => expect(screen.queryByText("crop-save-stub")).toBeNull());
  });

  it("removes_the_picture_from_the_menu", async () => {
    // Arrange
    const { onChanged } = renderEditor("blob:lyre-avatar");

    // Act
    fireEvent.click(trigger());
    fireEvent.click(screen.getByRole("menuitem", { name: "Remove picture" }));

    // Assert
    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    expect(deleteAgentAvatar).toHaveBeenCalledWith("lyre", "token");
  });

  it("reports_a_failed_upload_and_closes_the_dialog", async () => {
    // Arrange
    putAgentAvatar.mockRejectedValue(new Error("image too large"));
    const { input, onChanged } = renderEditor("blob:lyre-avatar");

    // Act
    chooseFile(input);
    fireEvent.click(screen.getByText("crop-save-stub"));

    // Assert
    expect((await screen.findByRole("alert")).textContent).toBe("image too large");
    expect(screen.queryByText("crop-save-stub")).toBeNull();
    expect(onChanged).not.toHaveBeenCalled();
  });

  it.each([
    ["an_outside_click", () => fireEvent.mouseDown(document.body)],
    ["escape", () => fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" })],
  ])("closes_the_menu_on_%s", (_name, dismiss) => {
    // Arrange
    renderEditor("blob:lyre-avatar");
    fireEvent.click(trigger());
    expect(screen.getByRole("menu")).toBeTruthy();

    // Act
    dismiss();

    // Assert
    expect(screen.queryByRole("menu")).toBeNull();
  });
});
