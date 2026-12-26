import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup } from "@testing-library/react";
import { MobileMenuButton } from "../MobileMenuButton";

afterEach(cleanup);

describe("MobileMenuButton", () => {
  it("opens_the_sidebar", () => {
    // Arrange
    const onOpen = vi.fn();
    render(<MobileMenuButton onOpen={onOpen} sidebarOpen={false} healthStatus="ok" />);

    // Act
    fireEvent.click(screen.getByRole("button", { name: "Open sidebar" }));

    // Assert
    expect(onOpen).toHaveBeenCalledTimes(1);
  });

  it("names_a_connection_problem", () => {
    // Arrange / Act
    render(<MobileMenuButton onOpen={vi.fn()} sidebarOpen={false} healthStatus="down" />);

    // Assert
    expect(screen.getByRole("button", { name: "Open sidebar (Offline)" })).toBeTruthy();
  });
});
