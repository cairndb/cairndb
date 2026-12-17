/** The hooks' options: `keepUnused`, `retry` and `enabled`. */
import { act, render, screen } from "@testing-library/react";
import { Suspense } from "react";
import { createHooks } from "../../src/index.ts";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  equal,
  type NotesDatabase,
  status,
  useCount,
} from "../fixtures.ts";

export const optionCases = {
  async "keepUnused sets how long a query no component uses is kept"() {
    const hooks = createHooks<NotesDatabase>({ keepUnused: 1_500 });
    // The result comes after keepUnused: the query is kept for it, then keepUnused more.
    const counts = standIn({ delay: 2_000 });
    function Counted() {
      const count = hooks.useCount("notes", undefined, { suspense: true });
      return <p>{`count ${count.data}`}</p>;
    }
    // `act` must be awaited around a render that suspends, or React never retries it.
    let view: ReturnType<typeof render> | undefined;
    await act(async () => {
      view = render(
        <hooks.CairnDBProvider database={counts.database}>
          <Suspense fallback={<p>waiting</p>}>
            <Counted />
          </Suspense>
        </hooks.CairnDBProvider>,
      );
    });
    check(screen.getByText("waiting"), "suspended");
    // The component goes before it mounts: the query started for it is used by nobody.
    view?.rerender(
      <hooks.CairnDBProvider database={counts.database}>{null}</hooks.CairnDBProvider>,
    );
    await wait(2_800);
    equal(counts.running, 1, "kept until its result, and after it");
    await wait(1_000);
    equal(counts.running, 0, "stopped keepUnused after its result");
    equal(counts.starts, 1, "started once");
  },

  async "retry starts a failed query again, then gives the error"() {
    const shown: string[] = [];
    function Counted({ times }: { times: number }) {
      const count = useCount("notes", undefined, { retry: { times, delay: 50 } });
      const text = count.status === "ready" ? `count ${count.data}` : status(count);
      shown.push(text);
      return <p>{text}</p>;
    }
    const flaky = standIn({ failures: 2 });
    render(
      <CairnDBProvider database={flaky.database}>
        <Counted times={2} />
      </CairnDBProvider>,
    );
    await screen.findByText("count 3");
    check(!shown.some((text) => text.startsWith("error")), `no error shown: ${shown.join(", ")}`);

    // With Suspense: the fallback shows until a retry gives the result.
    const again = standIn({ failures: 1 });
    function Suspending() {
      const count = useCount("notes", undefined, {
        suspense: true,
        retry: { times: 1, delay: 50 },
      });
      return <p>{`suspended count ${count.data}`}</p>;
    }
    await act(async () => {
      render(
        <CairnDBProvider database={again.database}>
          <Suspense fallback={<p>waiting</p>}>
            <Suspending />
          </Suspense>
        </CairnDBProvider>,
      );
    });
    await screen.findByText("suspended count 2");

    // Out of retries: the error.
    const broken = standIn({ failures: Number.POSITIVE_INFINITY });
    render(
      <CairnDBProvider database={broken.database}>
        <Counted times={1} />
      </CairnDBProvider>,
    );
    await screen.findByText("error: count 2 failed");
    await wait(200);
    equal(broken.starts, 2, "started once and retried once");
  },

  async "enabled: false starts nothing until it is true"() {
    const counts = standIn({});
    function Counted({ enabled }: { enabled: boolean }) {
      return <p>{status(useCount("notes", undefined, { enabled }))}</p>;
    }
    const view = render(
      <CairnDBProvider database={counts.database}>
        <Counted enabled={false} />
      </CairnDBProvider>,
    );
    await wait(100);
    equal(screen.getByRole("paragraph").textContent, "loading", "loading while not enabled");
    equal(counts.starts, 0, "nothing started");
    view.rerender(
      <CairnDBProvider database={counts.database}>
        <Counted enabled={true} />
      </CairnDBProvider>,
    );
    await screen.findByText("ready");
    equal(counts.starts, 1, "started once enabled");
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;

/**
 * A stand-in database whose live counts give how many times a count was started, `delay`
 * milliseconds after the start (as from a Worker), and fail for the first `failures` starts.
 */
function standIn({ failures = 0, delay = 0 }: { failures?: number; delay?: number }) {
  const counts = {
    starts: 0,
    running: 0,
    database: undefined as unknown as NotesDatabase,
  };
  counts.database = {
    collection: () => ({
      count: () => ({
        subscribe(next: (value: number) => void, fail: (error: unknown) => void) {
          counts.starts++;
          counts.running++;
          const starts = counts.starts;
          let stopped = false;
          setTimeout(() => {
            if (stopped) return;
            if (starts > failures) return next(starts);
            // A failed live query has ended.
            stopped = true;
            counts.running--;
            fail(new Error(`count ${starts} failed`));
          }, delay);
          return {
            unsubscribe() {
              if (!stopped) counts.running--;
              stopped = true;
            },
          };
        },
      }),
    }),
  } as unknown as NotesDatabase;
  return counts;
}

/** Waits `ms` milliseconds inside `act`, so React renders what the wait brought. */
function wait(ms: number): Promise<void> {
  return act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));
}
