import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import css from "./PwaUpdateBanner.module.css";
import { PwaUpdateBanner } from "./PwaUpdateBanner";
import { button, cleanup, click, render } from "./test/dom";

interface RegisterOptions {
  onNeedRefresh?: () => void;
}

// The virtual module's registration and its updater, controllable per test.
const { register, updateSW } = vi.hoisted(() => ({
  register: vi.fn<(options: RegisterOptions) => void>(),
  updateSW: vi.fn<() => Promise<void>>(() => Promise.resolve()),
}));

vi.mock("virtual:pwa-register", () => ({
  registerSW: (options: RegisterOptions) => {
    register(options);
    return updateSW;
  },
}));

const reload = vi.fn();

/** Stub the page's service worker container and its `location.reload`. */
function stubWorkers(controller: object | null, waiting: object | null): void {
  vi.stubGlobal("navigator", {
    serviceWorker: {
      controller,
      getRegistration: () => Promise.resolve({ waiting }),
    },
  });
  vi.stubGlobal("location", { reload });
}

beforeEach(() => {
  vi.clearAllMocks();
  stubWorkers({}, {});
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

/** Report a waiting update through the last registration's callback. */
function needRefresh(): void {
  const last = register.mock.calls[register.mock.calls.length - 1];
  act(() => last?.[0].onNeedRefresh?.());
}

describe("PwaUpdateBanner", () => {
  it("registers the service worker and stays hidden until an update is ready", () => {
    const { container } = render(<PwaUpdateBanner />);
    expect(register).toHaveBeenCalledOnce();
    expect(container.textContent).not.toContain("New version available");
    expect(updateSW).not.toHaveBeenCalled();
  });

  it("shows the banner when a new version is waiting; Reload applies it", async () => {
    const { container } = render(<PwaUpdateBanner />);

    needRefresh();
    expect(container.querySelector(`.${css.banner}`)).not.toBeNull();

    click(button(container, "Reload"));
    await vi.waitFor(() => expect(updateSW).toHaveBeenCalledOnce());
    // The plugin reloads a controlled page.
    expect(reload).not.toHaveBeenCalled();
  });

  it("Reload reloads an uncontrolled page once the new worker is active", async () => {
    const worker = Object.assign(new EventTarget(), { state: "installed" });
    stubWorkers(null, worker);
    const { container } = render(<PwaUpdateBanner />);

    needRefresh();
    click(button(container, "Reload"));
    await vi.waitFor(() => expect(updateSW).toHaveBeenCalledOnce());

    worker.state = "activating";
    worker.dispatchEvent(new Event("statechange"));
    expect(reload).not.toHaveBeenCalled();
    worker.state = "activated";
    worker.dispatchEvent(new Event("statechange"));
    expect(reload).toHaveBeenCalledOnce();
  });

  it("Reload reloads an uncontrolled page whose update another tab applied", async () => {
    stubWorkers(null, null);
    const { container } = render(<PwaUpdateBanner />);

    needRefresh();
    click(button(container, "Reload"));
    await vi.waitFor(() => expect(reload).toHaveBeenCalledOnce());
  });

  it("Dismiss hides the banner without applying the update", () => {
    const { container } = render(<PwaUpdateBanner />);

    needRefresh();
    click(button(container, "Dismiss"));
    expect(container.textContent).not.toContain("New version available");
    expect(updateSW).not.toHaveBeenCalled();
  });

  it("shows again for a newer update after a Dismiss", () => {
    const { container } = render(<PwaUpdateBanner />);

    needRefresh();
    click(button(container, "Dismiss"));
    needRefresh();
    expect(container.querySelector(`.${css.banner}`)).not.toBeNull();
  });
});
