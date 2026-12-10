/** Markup rendered on a server, with no database, then hydrated in the browser. */
import { act, waitFor } from "@testing-library/react";
import { hydrateRoot } from "react-dom/client";
import { renderToString } from "react-dom/server";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  equal,
  type NotesDatabase,
  notesDatabase,
  useDatabase,
  useQuery,
  useRecord,
} from "../fixtures.ts";

export const serverCases = {
  async "markup rendered without a database hydrates, then shows the data"() {
    const db = await notesDatabase();
    await db.collections.notes.insert({ id: "a", title: "Apple" });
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
} satisfies Partial<Record<CaseName, () => Promise<void>>>;
