/** Failed queries and databases: the error state, the error boundary, and starting again. */
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createTestDatabase } from "cairndb/testing";
import { Component, type ReactNode, Suspense } from "react";
import { ERROR_KEPT_MS } from "../../src/live.ts";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  equal,
  type NotesDatabase,
  notesDatabase,
  status,
  testName,
  useCount,
  useQuery,
} from "../fixtures.ts";

export const errorCases = {
  async "errors end in the error state or the error boundary"() {
    const db = await notesDatabase();
    function Bad() {
      const bad = useQuery("notes", { where: { title: { $nope: 1 } } });
      const missing = useCount("missing" as "notes");
      return <p>{`${status(bad)} | ${status(missing)}`}</p>;
    }
    render(
      <CairnDBProvider database={db}>
        <Bad />
      </CairnDBProvider>,
    );
    await waitFor(() => {
      const text = screen.getByRole("paragraph").textContent ?? "";
      check(/^error: .+ \| error: .+missing/.test(text), `both fail: ${text}`);
    });
    cleanup();

    function Suspending() {
      const bad = useQuery("notes", { where: { title: { $nope: 1 } } }, { suspense: true });
      return <p>{bad.data.length}</p>;
    }
    // React reports each error a boundary caught; `onCaughtError` collects them here instead of
    // logging them to the console.
    const reported: unknown[] = [];
    render(
      <CairnDBProvider database={db}>
        <Boundary>
          <Suspense fallback={<p>waiting</p>}>
            <Suspending />
          </Suspense>
        </Boundary>
      </CairnDBProvider>,
      { onCaughtError: (error) => reported.push(error) },
    );
    const caught = await screen.findByText(/^caught: /);
    check(reported.length > 0, "React reported the caught error");
    for (const error of reported) {
      check(
        error instanceof Error && caught.textContent === `caught: ${error.message}`,
        `only the query's error was reported: ${String(error)}`,
      );
    }
  },

  async "after an error, a component mounted again starts the query again"() {
    const flaky = flakyDatabase();
    const database = flaky as unknown as NotesDatabase;
    function Counted() {
      const count = useCount("notes", undefined, { suspense: true });
      return <p>{`count ${count.data}`}</p>;
    }
    const reported: unknown[] = [];
    // `act` must be awaited around a render that suspends, or React never retries it.
    await act(async () => {
      render(
        <CairnDBProvider database={database}>
          <Boundary>
            <Suspense fallback={<p>waiting</p>}>
              <Counted />
            </Suspense>
          </Boundary>
        </CairnDBProvider>,
        { onCaughtError: (error) => reported.push(error) },
      );
    });
    await screen.findByText("caught: count 1 failed");
    equal(flaky.starts, 1, "React's own retry after the error did not start the query again");
    // The error boundary's "Try again", a moment later: the query starts again.
    flaky.failing = false;
    await wait(ERROR_KEPT_MS + 100);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    });
    await screen.findByText("count 2");
    equal(reported.length, 1, "one caught error");
    cleanup();
    await wait(50);

    // The same without Suspense: the component shows the error; mounted again, it starts anew.
    flaky.failing = true;
    function Plain() {
      const count = useCount("notes");
      return <p>{count.status === "ready" ? `count ${count.data}` : status(count)}</p>;
    }
    const view = render(
      <CairnDBProvider database={database}>
        <Plain />
      </CairnDBProvider>,
    );
    await screen.findByText("error: count 3 failed");
    flaky.failing = false;
    view.rerender(<CairnDBProvider database={database}>{null}</CairnDBProvider>);
    view.rerender(
      <CairnDBProvider database={database}>
        <Plain />
      </CairnDBProvider>,
    );
    await screen.findByText("count 4");
    await wait(50);
    equal(flaky.running, 1, "one live query running");
  },

  async "a database that fails to open gives the error state"() {
    const failing = createTestDatabase({
      name: testName("bad"),
      collections: { bad: { schema: { primaryKey: "missing", fields: {} } } },
    });
    function Count() {
      const count = useCount("notes");
      return <p>{status(count)}</p>;
    }
    render(
      <CairnDBProvider database={failing as unknown as Promise<NotesDatabase>}>
        <Count />
      </CairnDBProvider>,
    );
    await screen.findByText(/^error: /);
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;

/** An error boundary that shows the error it caught, with a button to render its children again. */
class Boundary extends Component<{ children: ReactNode }, { error: Error | undefined }> {
  override state = { error: undefined as Error | undefined };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  override render() {
    if (!this.state.error) return this.props.children;
    return (
      <>
        <p>{`caught: ${this.state.error.message}`}</p>
        <button type="button" onClick={() => this.setState({ error: undefined })}>
          Try again
        </button>
      </>
    );
  }
}

/**
 * A stand-in database whose live counts fail while `failing` is set, and otherwise give how many
 * times a count was started. Results come after the start returns, as from a Worker.
 */
function flakyDatabase() {
  const flaky = {
    failing: true,
    starts: 0,
    running: 0,
    collection: () => ({
      count: () => ({
        subscribe(next: (value: number) => void, fail: (error: unknown) => void) {
          flaky.starts++;
          flaky.running++;
          const starts = flaky.starts;
          const failing = flaky.failing;
          let stopped = false;
          setTimeout(() => {
            if (stopped) return;
            if (!failing) return next(starts);
            // A failed live query has ended.
            stopped = true;
            flaky.running--;
            fail(new Error(`count ${starts} failed`));
          });
          return {
            unsubscribe() {
              if (!stopped) flaky.running--;
              stopped = true;
            },
          };
        },
      }),
    }),
  };
  return flaky;
}

/** Waits `ms` milliseconds inside `act`, so React renders what the wait brought. */
function wait(ms: number): Promise<void> {
  return act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));
}
