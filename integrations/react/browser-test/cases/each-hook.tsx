/** Each hook on its own: what it gives, and that it renders again only when its result changes. */
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { sync } from "cairndb/testing";
import { memo } from "react";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  equal,
  notesDatabase,
  settle,
  status,
  texts,
  useConflicts,
  useCount,
  useQuery,
  useRecord,
} from "../fixtures.ts";

export const eachHookCases = {
  async "useQuery follows writes and keeps unchanged records"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
    await db.collections.notes.insert({ id: "b", title: "Banana" });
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

    await db.collections.notes.insert({ id: "c", title: "Cherry" });
    await waitFor(() => equal(texts("listitem"), ["Apple", "Banana", "Cherry"], "after insert"));
    await db.collections.notes.update("b", { title: "Blueberry" });
    await waitFor(() => equal(texts("listitem"), ["Apple", "Blueberry", "Cherry"], "after update"));
    await db.collections.notes.update("a", { title: "Damson" });
    await waitFor(() => equal(texts("listitem"), ["Blueberry", "Cherry", "Damson"], "after move"));
    await db.collections.notes.delete("c");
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
    await db.collections.notes.insert({ id: "a", title: "Apple", tag: "fruit" });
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
    await db.collections.notes.insert({ id: "k", title: "Kale", tag: "veg" });
    await db.collections.notes.update("k", { title: "Curly kale" });
    await db.collections.notes.add("k", "views", 3);
    await settle(db);
    equal(renders, before, "no render for writes to records outside the query");
    await db.collections.notes.insert({ id: "p", title: "Pear", tag: "fruit" });
    await screen.findByText("Apple,Pear (2)");
  },

  async "useRecord follows one record"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
    await db.collections.notes.insert({ id: "b", title: "Banana" });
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
    await db.collections.notes.add("a", "views", 2);
    await screen.findByText("Apple 2");
    await settle(db);
    const before = renders;
    await db.collections.notes.update("b", { title: "Blueberry" });
    await settle(db);
    equal(renders, before, "no render for another record");
    await db.collections.notes.delete("a");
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
    await db.collections.notes.delete("a");
    await screen.findByText("1 notes");
  },

  async "useConflicts shows and resolves a conflict"() {
    const a = await notesDatabase("A");
    const b = await notesDatabase("B");
    await a.collections.notes.insert({ id: "n", title: "Plan" });
    await sync(a, b);
    await a.collections.notes.update("n", { title: "Plan A" });
    await b.collections.notes.update("n", { title: "Plan B" });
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
    await a.collections.notes.add("n", "views", 1);
    await settle(a);
    equal(renders, before, "no render when the record changes but its conflicts do not");
    fireEvent.click(screen.getByRole("button", { name: "Resolve" }));
    await screen.findByText("no conflict");
    equal((await a.collections.notes.get("n"))?.title, "Plan C", "the resolved value is stored");
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;
