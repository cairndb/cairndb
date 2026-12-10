/** A database stored in the browser (OPFS), opened by the provider. */
import { fireEvent, render, screen } from "@testing-library/react";
import { createDatabase } from "cairndb";
import type { CaseName } from "../case-names.ts";
import {
  CairnDBProvider,
  check,
  equal,
  opened,
  status,
  useDatabase,
  useQuery,
} from "../fixtures.ts";

export const storageCases = {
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
            onClick={() => void db?.collections.notes.insert({ title: `Note ${Date.now()}` })}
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
    equal(await db.collections.notes.count().exec(), 1, "the note is stored");
  },
} satisfies Partial<Record<CaseName, () => Promise<void>>>;
