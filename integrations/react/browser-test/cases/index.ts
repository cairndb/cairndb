/** The browser test cases by area, and {@link runCase}, which the test page calls. */
import { cleanup } from "@testing-library/react";
import type { CaseName } from "../case-names.ts";
import { opened } from "../fixtures.ts";
import { eachHookCases } from "./each-hook.tsx";
import { errorCases } from "./errors.tsx";
import { optionCases } from "./options.tsx";
import { rerenderCases } from "./rerender.tsx";
import { serverCases } from "./server.tsx";
import { storageCases } from "./storage.tsx";
import { suspenseCases } from "./suspense.tsx";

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

/** Every case, by name: the type fails if a name in `case-names.ts` has no case. */
const cases: Record<CaseName, () => Promise<void>> = {
  ...eachHookCases,
  ...suspenseCases,
  ...errorCases,
  ...rerenderCases,
  ...serverCases,
  ...storageCases,
  ...optionCases,
};
