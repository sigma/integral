import { useEffect, useRef, useState } from "react";
import { registerSW } from "virtual:pwa-register";
import css from "./PwaUpdateBanner.module.css";

/**
 * The plugin reloads the page when the new worker takes control of it, which
 * never happens on a page without a controller (a first visit): reload that one
 * here, once the new worker is active.
 */
async function reloadIfUncontrolled(): Promise<void> {
  const workers = navigator.serviceWorker;
  if (workers.controller) return;
  const waiting = (await workers.getRegistration())?.waiting;
  // None waiting: another tab has already applied the update.
  if (!waiting) return window.location.reload();
  waiting.addEventListener("statechange", () => {
    if (waiting.state === "activated") window.location.reload();
  });
}

/**
 * Mounted once, at the app root: registers the service worker and, when a new
 * deploy is waiting (prompt mode), offers to reload. Reload applies the update;
 * Dismiss keeps the session: the update applies once every tab of the app is
 * closed, and until then a plain reload keeps the old build and asks again.
 */
export function PwaUpdateBanner() {
  const [ready, setReady] = useState(false);
  const [dismissed, setDismissed] = useState(false);
  // registerSW's returned updater: skips waiting, then reloads the page.
  const update = useRef<() => Promise<void>>(() => Promise.resolve());

  useEffect(() => {
    update.current = registerSW({
      onNeedRefresh: () => {
        setReady(true);
        // A second notification is a newer update, worth showing even if an
        // earlier one was dismissed.
        setDismissed(false);
      },
    });
  }, []);

  if (!ready || dismissed) return null;
  return (
    <div className={css.banner} role="status">
      New version available
      <button
        className={css.reload}
        onClick={() =>
          void reloadIfUncontrolled().then(() => update.current())
        }
        aria-label="Reload to update"
      >
        Reload
      </button>
      <button className={css.dismiss} onClick={() => setDismissed(true)}>
        Dismiss
      </button>
    </div>
  );
}
