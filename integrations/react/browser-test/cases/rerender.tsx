/** What a mounted component sees when its query, its provider's database or its mounting changes. */
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useState } from "react";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  equal,
  notesDatabase,
  settle,
  status,
  texts,
  useCount,
  useQuery,
} from "../fixtures.ts";

export const rerenderCases = {
  async "changing a mounted query shows the new query's results only"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple", tag: "fruit" });
    await db.collections.notes.insert({ id: "k", title: "Kale", tag: "veg" });
    const shown: string[] = [];
    function Tagged({ tag }: { tag: string }) {
      const notes = useQuery("notes", { where: { tag } });
      const count = useCount("notes", { where: { tag } });
      const text =
        notes.status === "ready" && count.status === "ready"
          ? `${tag}: ${notes.data.map((n) => n.title).join(",")} (${count.data})`
          : `${tag}: ${notes.status}`;
      shown.push(text);
      return <p>{text}</p>;
    }
    const view = render(
      <CairnDBProvider database={db}>
        <Tagged tag="fruit" />
      </CairnDBProvider>,
    );
    await screen.findByText("fruit: Apple (1)");
    view.rerender(
      <CairnDBProvider database={db}>
        <Tagged tag="veg" />
      </CairnDBProvider>,
    );
    await screen.findByText("veg: Kale (1)");
    await db.collections.notes.insert({ id: "p", title: "Pea", tag: "veg" });
    await screen.findByText("veg: Kale,Pea (2)");
    await db.collections.notes.insert({ id: "b", title: "Banana", tag: "fruit" });
    await settle(db);
    check(
      screen.getByText("veg: Kale,Pea (2)"),
      "a write to the old query's records shows nothing",
    );
    const wrong = shown.filter((text) => text.startsWith("veg:") && /Apple|Banana/.test(text));
    equal(wrong, [], "no render showed the old query's records for the new one");
  },

  async "changing the provider's database shows the new database's records only"() {
    const first = await notesDatabase();
    const second = await notesDatabase();
    await first.collections.notes.insert({ id: "a", title: "Apple" });
    await second.collections.notes.insert({ id: "b", title: "Banana" });
    const shown: string[] = [];
    function Notes({ label }: { label: string }) {
      const notes = useQuery("notes");
      const text =
        notes.status === "ready"
          ? `${label}: ${notes.data.map((n) => n.title).join(",")}`
          : `${label}: ${notes.status}`;
      shown.push(text);
      return <p>{text}</p>;
    }
    const view = render(
      <CairnDBProvider database={first}>
        <Notes label="first" />
      </CairnDBProvider>,
    );
    await screen.findByText("first: Apple");
    view.rerender(
      <CairnDBProvider database={second}>
        <Notes label="second" />
      </CairnDBProvider>,
    );
    await screen.findByText("second: Banana");
    await first.collections.notes.insert({ id: "c", title: "Cherry" });
    await settle(first);
    check(screen.getByText("second: Banana"), "a write to the first database shows nothing");
    await second.collections.notes.insert({ id: "d", title: "Damson" });
    await screen.findByText("second: Banana,Damson");
    const wrong = shown.filter((text) => text.startsWith("second:") && /Apple|Cherry/.test(text));
    equal(wrong, [], "no render showed the first database's records");
  },

  async "Strict Mode, unmounting and mounting again"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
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
    await db.collections.notes.insert({ id: "b", title: "Banana" });
    fireEvent.click(screen.getByRole("button", { name: "Toggle" }));
    await waitFor(() =>
      equal(texts("paragraph"), ["Apple,Banana", "Apple,Banana"], "both lists again"),
    );
    await db.collections.notes.insert({ id: "c", title: "Cherry" });
    await waitFor(() =>
      equal(texts("paragraph"), ["Apple,Banana,Cherry", "Apple,Banana,Cherry"], "still live"),
    );
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;
