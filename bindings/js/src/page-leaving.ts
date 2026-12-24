/**
 * What a page does for its databases as it goes away for good: it tells each database's Worker,
 * which closes the database, so that another tab takes over at once (`worker.ts`).
 *
 * **After the app.** An app may save its last changes in its own `pagehide` or `visibilitychange`
 * listeners, and a closed database would refuse them. So the Workers are told last: a page that
 * is shown gets `visibilitychange` after `pagehide`, and there this module's listener on the
 * window runs after every other. A page that is hidden already gets `pagehide` only, where a
 * browser may run no listener added meanwhile; so this module's listener goes behind the others
 * when the page is hidden; one the app adds after that runs too late. A page not seen hidden since
 * its database opened, such as a tab opened in the background, cannot be sure to be last: its
 * Worker is not told.
 *
 * **Staying busy.** A browser may end the Worker about 5 ms after the page, before it has stored
 * the last writes or closed the database, and then keep the files and locks for seconds while
 * other tabs wait. Nothing that waits runs any more in a page that is left, so it keeps its
 * thread busy for `leaveWait`, if a write has no answer yet or other tabs use the database.
 *
 * A page the browser may bring back (`persisted`, its back/forward cache) keeps its databases. In
 * a Worker of the app's there are no such events: the browser frees the locks some time after it
 * has ended the database's Worker.
 */

import type { WorkerPort } from "./worker-client.ts";

/** How long a page that goes away stays busy by default, in milliseconds (`leaveWait`). */
const DEFAULT_LEAVE_WAIT = 60;

/** An open database's Worker. */
interface PageWorker {
  port: WorkerPort;
  leaveWait: number;
  /** Whether this tab holds the database and other tabs use it. */
  shared: boolean;
  /** The writes with no answer yet, by request id. */
  writes: Set<number>;
}

const workers = new Set<PageWorker>();
/** Whether the page is going away: set in `pagehide`, for the `visibilitychange` after it. */
let leaving = false;
/** Whether this module's `pagehide` listener went behind the others when the page was hidden. */
let last = false;
/** Until when the page that goes away stays busy, as `performance.now()` tells it. */
let busyUntil = 0;

/**
 * Runs before every other `pagehide` listener, and does nothing. When a tab closes, Firefox stops
 * the script that runs, once: without this it stops the first listener halfway, the app's or
 * this module's. The stop may still come later, and then does.
 */
function takeTheStop(): void {
  for (let i = 0; i < 1_000; i++);
}

/** Moves this module's `pagehide` listener behind every other. */
function goLast(): void {
  for (const listener of [pageHidden, stayBusy]) {
    removeEventListener("pagehide", listener as EventListener);
    addEventListener("pagehide", listener as EventListener);
  }
}

function pageHidden(event: PageTransitionEvent): void {
  if (event.persisted) return;
  if (document.visibilityState === "hidden") {
    if (last) tellWorkers();
    return;
  }
  leaving = true;
  // For a page that lives on after all. Not at once: Firefox may run timers between the events.
  setTimeout(() => {
    leaving = false;
  }, 1_000);
}

/** On the window, before the event reaches any other listener. */
function visibilityChanged(): void {
  if (leaving) {
    // Added now, it runs after every listener the event has.
    addEventListener("visibilitychange", tellWorkers, { once: true });
    addEventListener("visibilitychange", stayBusy, { once: true });
    return;
  }
  last = document.visibilityState === "hidden";
  if (last) goLast();
}

/** Tells the Workers that the page goes away, and gives them time to store and to close. */
function tellWorkers(): void {
  leaving = false;
  let wait = 0;
  for (const { port, leaveWait, shared, writes } of workers) {
    port.post({ kind: "pageGone" });
    if (shared || writes.size > 0) wait = Math.max(wait, leaveWait);
  }
  busyUntil = performance.now() + wait;
  stayBusy();
}

/** Keeps the page busy. A listener of its own too: it goes on if Firefox stopped `tellWorkers`. */
function stayBusy(): void {
  while (performance.now() < busyUntil);
}

/** `port`, whose Worker is told when the page goes away for good. */
export function toldWhenPageGoes(port: WorkerPort, leaveWait = DEFAULT_LEAVE_WAIT): WorkerPort {
  if (typeof document === "undefined") return port;
  const worker: PageWorker = { port, leaveWait, shared: false, writes: new Set() };
  if (workers.size === 0) {
    last = false;
    addEventListener("pagehide", takeTheStop, { capture: true });
    addEventListener("pagehide", pageHidden);
    addEventListener("pagehide", stayBusy);
    addEventListener("visibilitychange", visibilityChanged, { capture: true });
  }
  workers.add(worker);
  return {
    ...port,
    post(message) {
      port.post(message);
      if (message.kind === "request" && message.request.op === "write") {
        worker.writes.add(message.id);
      }
    },
    listen(message, failure) {
      port.listen((sent) => {
        if (sent.kind === "shared") {
          worker.shared = sent.shared;
          return;
        }
        if (sent.kind === "response") worker.writes.delete(sent.id);
        message(sent);
      }, failure);
    },
    end() {
      workers.delete(worker);
      if (workers.size === 0) {
        removeEventListener("pagehide", takeTheStop, { capture: true });
        removeEventListener("pagehide", pageHidden);
        removeEventListener("pagehide", stayBusy);
        removeEventListener("visibilitychange", visibilityChanged, { capture: true });
      }
      port.end();
    },
  };
}
