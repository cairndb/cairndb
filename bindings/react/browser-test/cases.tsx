/**
 * The browser test cases. Each renders components with React Testing Library against test
 * databases (in memory, in their Worker) and throws if a check fails.
 */
import {
  act,
  cleanup,
  configure,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { createDatabase } from "cairndb";
import { createTestDatabase, sync } from "cairndb/testing";
import { Component, memo, type ReactNode, StrictMode, Suspense, useState } from "react";
import { hydrateRoot } from "react-dom/client";
import { renderToString } from "react-dom/server";
import { createHooks, type LiveResult } from "../src/index.ts";
import type { CaseName } from "./case-names.ts";

configure({ asyncUtilTimeout: 10_000 });

let next = 0;
const opened: { close(): Promise<void> }[] = [];

/** A test database with one collection, `notes`. */
async function notesDatabase(device = "A") {
  const db = await createTestDatabase({
    device,
    name: `notes${next++}`,
    collections: {
      notes: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            title: { type: "string", required: true },
            tag: { type: "string" },
            views: { type: "counter" },
          },
          indexes: [["title"], ["tag"]],
        },
      },
    },
  });
  opened.push(db);
  return db;
}

type NotesDatabase = Awaited<ReturnType<typeof notesDatabase>>;
const { CairnDBProvider, useQuery, useRecord, useCount, useConflicts, useDatabase } =
  createHooks<NotesDatabase>();

function check(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(`check failed: ${message}`);
}

function equal(actual: unknown, expected: unknown, message: string): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`check failed: ${message}: got ${a}, expected ${e}`);
}

function texts(role: string): string[] {
  return screen.queryAllByRole(role).map((element) => element.textContent ?? "");
}

/** Waits for the Worker to answer everything sent before, then for React to render. */
async function settle(db: NotesDatabase): Promise<void> {
  await db.notes.count().exec();
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
}

function status(result: LiveResult<unknown>): string {
  return result.status === "error" ? `error: ${result.error.message}` : result.status;
}

const cases: Record<CaseName, () => Promise<void>> = {
  async "useQuery follows writes and keeps unchanged records"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple" });
    await db.notes.insert({ id: "b", title: "Banana" });
    const results: unknown[][] = [];
    const rows: Record<string, number> = {};
    const Row = memo(function Row({ note }: { note: { id: string; title: string } }) {
      rows[note.id] = (rows[note.id] ?? 0) + 1;
      return <li>{note.title}</li>;
    });
    function List() {
      const notes = useQuery("notes", { sort: [{ title: "asc" }] });
      if (notes.status !== "ready") return <p>{status(notes)}</p>;
      results.push(notes.data);
      return (
        <ul>
          {notes.data.map((note) => (
            <Row key={note.id} note={note} />
          ))}
        </ul>
      );
    }
    render(
      <CairnDBProvider database={db}>
        <List />
      </CairnDBProvider>,
    );
    check(screen.getByText("loading"), "the first render shows loading");
    await waitFor(() => equal(texts("listitem"), ["Apple", "Banana"], "first result"));

    await db.notes.insert({ id: "c", title: "Cherry" });
    await waitFor(() => equal(texts("listitem"), ["Apple", "Banana", "Cherry"], "after insert"));
    await db.notes.update("b", { title: "Blueberry" });
    await waitFor(() => equal(texts("listitem"), ["Apple", "Blueberry", "Cherry"], "after update"));
    await db.notes.update("a", { title: "Damson" });
    await waitFor(() => equal(texts("listitem"), ["Blueberry", "Cherry", "Damson"], "after move"));
    await db.notes.delete("c");
    await waitFor(() => equal(texts("listitem"), ["Blueberry", "Damson"], "after delete"));

    // Records that did not change keep their objects, so their rows did not render again.
    const [before, after] = [results.at(-2), results.at(-1)];
    check(before && after, "two results");
    check(before[0] === after[0], "Blueberry kept its object across the delete");
    check(before[2] === after[1], "Damson kept its object across the delete");
    equal(rows, { a: 2, b: 2, c: 1 }, "rows rendered once per change of their record");
  },

  async "useQuery does not render for writes outside its result"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple", tag: "fruit" });
    let renders = 0;
    function Fruit() {
      renders++;
      const fruit = useQuery("notes", { where: { tag: "fruit" } });
      const count = useCount("notes", { where: { tag: "fruit" } });
      if (fruit.status !== "ready" || count.status !== "ready") return <p>loading</p>;
      return <p>{`${fruit.data.map((n) => n.title).join(",")} (${count.data})`}</p>;
    }
    render(
      <CairnDBProvider database={db}>
        <Fruit />
      </CairnDBProvider>,
    );
    await screen.findByText("Apple (1)");
    await settle(db);
    const before = renders;
    await db.notes.insert({ id: "k", title: "Kale", tag: "veg" });
    await db.notes.update("k", { title: "Curly kale" });
    await db.notes.add("k", "views", 3);
    await settle(db);
    equal(renders, before, "no render for writes to records outside the query");
    await db.notes.insert({ id: "p", title: "Pear", tag: "fruit" });
    await screen.findByText("Apple,Pear (2)");
  },

  async "useRecord follows one record"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple" });
    await db.notes.insert({ id: "b", title: "Banana" });
    let renders = 0;
    function Note({ id }: { id: string | undefined }) {
      renders++;
      const note = useRecord("notes", id);
      if (note.status !== "ready") return <p>{status(note)}</p>;
      return <p>{note.data ? `${note.data.title} ${note.data.views}` : "none"}</p>;
    }
    const view = render(
      <CairnDBProvider database={db}>
        <Note id="a" />
      </CairnDBProvider>,
    );
    await screen.findByText("Apple 0");
    await db.notes.add("a", "views", 2);
    await screen.findByText("Apple 2");
    await settle(db);
    const before = renders;
    await db.notes.update("b", { title: "Blueberry" });
    await settle(db);
    equal(renders, before, "no render for another record");
    await db.notes.delete("a");
    await screen.findByText("none");
    view.rerender(
      <CairnDBProvider database={db}>
        <Note id={undefined} />
      </CairnDBProvider>,
    );
    check(screen.getByText("none"), "no key gives no record at once");
    view.rerender(
      <CairnDBProvider database={db}>
        <Note id="b" />
      </CairnDBProvider>,
    );
    await screen.findByText("Blueberry 0");
  },

  async "useCount follows the number"() {
    const db = await notesDatabase();
    function Count() {
      const count = useCount("notes");
      return <p>{count.status === "ready" ? `${count.data} notes` : status(count)}</p>;
    }
    render(
      <CairnDBProvider database={db}>
        <Count />
      </CairnDBProvider>,
    );
    await screen.findByText("0 notes");
    await db.transaction((tx) => {
      tx.notes.insert({ id: "a", title: "Apple" });
      tx.notes.insert({ id: "b", title: "Banana" });
    });
    await screen.findByText("2 notes");
    await db.notes.delete("a");
    await screen.findByText("1 notes");
  },

  async "useConflicts shows and resolves a conflict"() {
    const a = await notesDatabase("A");
    const b = await notesDatabase("B");
    await a.notes.insert({ id: "n", title: "Plan" });
    await sync(a, b);
    await a.notes.update("n", { title: "Plan A" });
    await b.notes.update("n", { title: "Plan B" });
    await sync(a, b);
    let renders = 0;
    function Conflicts() {
      renders++;
      const conflicts = useConflicts("notes", "n");
      if (conflicts.status !== "ready") return <p>{status(conflicts)}</p>;
      const found = conflicts.data;
      if (!found) return <p>no record</p>;
      const title = found.fields.title;
      return (
        <div>
          <p>{found.inConflict ? `conflict: ${title?.versions.length} versions` : "no conflict"}</p>
          <button type="button" onClick={() => void found.resolve("title", "Plan C")}>
            Resolve
          </button>
        </div>
      );
    }
    render(
      <CairnDBProvider database={a}>
        <Conflicts />
      </CairnDBProvider>,
    );
    await screen.findByText("conflict: 2 versions");
    await settle(a);
    const before = renders;
    await a.notes.add("n", "views", 1);
    await settle(a);
    equal(renders, before, "no render when the record changes but its conflicts do not");
    fireEvent.click(screen.getByRole("button", { name: "Resolve" }));
    await screen.findByText("no conflict");
    equal((await a.notes.get("n"))?.title, "Plan C", "the resolved value is stored");
  },

  async "Suspense shows the fallback, then the result"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple" });
    function List() {
      const notes = useQuery("notes", undefined, { suspense: true });
      const count = useCount("notes", undefined, { suspense: true });
      return <p>{`${notes.data.map((n) => n.title).join(",")} of ${count.data}`}</p>;
    }
    // A promise the provider has not seen: the hooks suspend until the database is open.
    let open: (value: NotesDatabase) => void = () => {};
    const later = new Promise<NotesDatabase>((resolve) => {
      open = resolve;
    });
    // `act` must be awaited around a render that suspends, or React never retries it.
    await act(async () => {
      render(
        <CairnDBProvider database={later}>
          <Suspense fallback={<p>waiting</p>}>
            <List />
          </Suspense>
        </CairnDBProvider>,
      );
    });
    check(screen.getByText("waiting"), "the fallback shows while the database opens");
    await act(async () => {
      open(db);
      await later;
    });
    await screen.findByText("Apple of 1");
    await db.notes.insert({ id: "b", title: "Banana" });
    await screen.findByText("Apple,Banana of 2");
  },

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
    const reported: unknown[] = [];
    const onError = (event: ErrorEvent) => {
      // React reports errors an error boundary caught; they are expected here.
      reported.push(event.error);
      event.preventDefault();
    };
    window.addEventListener("error", onError);
    const consoleError = console.error;
    console.error = () => {};
    try {
      render(
        <CairnDBProvider database={db}>
          <Boundary>
            <Suspense fallback={<p>waiting</p>}>
              <Suspending />
            </Suspense>
          </Boundary>
        </CairnDBProvider>,
      );
      await screen.findByText(/^caught: /);
    } finally {
      window.removeEventListener("error", onError);
      console.error = consoleError;
    }
  },

  async "a database that fails to open gives the error state"() {
    const failing = createTestDatabase({
      name: `bad${next++}`,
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

  async "Strict Mode, unmounting and mounting again"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple" });
    function List() {
      const notes = useQuery("notes");
      if (notes.status !== "ready") return <p>{status(notes)}</p>;
      return <p>{notes.data.map((n) => n.title).join(",")}</p>;
    }
    function App() {
      const [shown, setShown] = useState(true);
      return (
        <>
          <button type="button" onClick={() => setShown(!shown)}>
            Toggle
          </button>
          {shown && <List />}
          {shown && <List />}
        </>
      );
    }
    render(
      <StrictMode>
        <CairnDBProvider database={db}>
          <App />
        </CairnDBProvider>
      </StrictMode>,
    );
    await waitFor(() => equal(texts("paragraph"), ["Apple", "Apple"], "both lists"));
    fireEvent.click(screen.getByRole("button", { name: "Toggle" }));
    await settle(db);
    await db.notes.insert({ id: "b", title: "Banana" });
    fireEvent.click(screen.getByRole("button", { name: "Toggle" }));
    await waitFor(() =>
      equal(texts("paragraph"), ["Apple,Banana", "Apple,Banana"], "both lists again"),
    );
    await db.notes.insert({ id: "c", title: "Cherry" });
    await waitFor(() =>
      equal(texts("paragraph"), ["Apple,Banana,Cherry", "Apple,Banana,Cherry"], "still live"),
    );
  },

  async "markup rendered without a database hydrates, then shows the data"() {
    const db = await notesDatabase();
    await db.notes.insert({ id: "a", title: "Apple" });
    function Page({ database }: { database: NotesDatabase | undefined }) {
      return (
        <CairnDBProvider database={database}>
          <Notes />
        </CairnDBProvider>
      );
    }
    function Notes() {
      const db = useDatabase();
      const notes = useQuery("notes");
      const note = useRecord("notes", "a");
      if (notes.status !== "ready" || note.status !== "ready") {
        return <p>{db ? "opening" : "loading"}</p>;
      }
      return <p>{`${notes.data.length} notes, first ${note.data?.title}`}</p>;
    }
    // As a server would: no database, so the markup shows the loading state.
    const container = document.createElement("div");
    container.innerHTML = renderToString(<Page database={undefined} />);
    equal(container.innerHTML, "<p>loading</p>", "the server's markup");
    document.body.append(container);
    const errors: unknown[] = [];
    const root = hydrateRoot(container, <Page database={db} />, {
      onRecoverableError: (error) => errors.push(error),
    });
    try {
      await waitFor(() => equal(container.textContent, "1 notes, first Apple", "after hydrating"));
      equal(errors, [], "no hydration mismatch");
    } finally {
      act(() => root.unmount());
      container.remove();
    }
  },

  async "a stored database opened by the provider, with writes through useDatabase"() {
    const name = `stored${Date.now()}`;
    const opening = createDatabase({
      name,
      collections: {
        notes: {
          schema: {
            primaryKey: "id",
            fields: {
              id: { type: "string" },
              title: { type: "string", required: true },
              tag: { type: "string" },
              views: { type: "counter" },
            },
            indexes: [["title"], ["tag"]],
          },
        },
      },
    });
    function Notes() {
      const db = useDatabase();
      const notes = useQuery("notes", { sort: [{ title: "asc" }] });
      return (
        <>
          <button
            type="button"
            disabled={!db}
            onClick={() => void db?.notes.insert({ title: `Note ${Date.now()}` })}
          >
            Add
          </button>
          <p>{notes.status === "ready" ? `${notes.data.length} notes` : status(notes)}</p>
        </>
      );
    }
    render(
      <CairnDBProvider database={opening}>
        <Notes />
      </CairnDBProvider>,
    );
    check(screen.getByText("loading"), "loading while the database opens");
    await screen.findByText("0 notes");
    fireEvent.click(screen.getByRole("button", { name: "Add" }));
    await screen.findByText("1 notes");
    const db = await opening;
    opened.push(db);
    equal(await db.notes.count().exec(), 1, "the note is stored");
  },
};

class Boundary extends Component<{ children: ReactNode }, { error: Error | undefined }> {
  override state = { error: undefined as Error | undefined };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  override render() {
    return this.state.error ? <p>{`caught: ${this.state.error.message}`}</p> : this.props.children;
  }
}

/** Runs one case, then unmounts what it rendered and closes its databases. */
export async function runCase(name: CaseName): Promise<void> {
  const run = cases[name];
  if (!run) throw new Error(`no case named ${name}`);
  try {
    await run();
  } finally {
    cleanup();
    await Promise.all(opened.splice(0).map((db) => db.close().catch(() => {})));
  }
}
