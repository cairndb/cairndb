/** The hooks with `suspense: true`: the fallback while the first result loads, then the result. */
import { act, render, screen } from "@testing-library/react";
import { Suspense } from "react";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  type NotesDatabase,
  notesDatabase,
  useCount,
  useQuery,
} from "../fixtures.ts";

export const suspenseCases = {
  async "Suspense shows the fallback, then the result"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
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
    await db.collections.notes.insert({ id: "b", title: "Banana" });
    await screen.findByText("Apple,Banana of 2");
  },

  async "Suspense with an open database, not a promise, shows the result and follows writes"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
    function List() {
      const notes = useQuery("notes", undefined, { suspense: true });
      return <p>{notes.data.map((n) => n.title).join(",")}</p>;
    }
    await act(async () => {
      render(
        <CairnDBProvider database={db}>
          <Suspense fallback={<p>waiting</p>}>
            <List />
          </Suspense>
        </CairnDBProvider>,
      );
    });
    await screen.findByText("Apple");
    await db.collections.notes.insert({ id: "b", title: "Banana" });
    await screen.findByText("Apple,Banana");
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;
