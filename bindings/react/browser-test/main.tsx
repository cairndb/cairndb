/** The test page: runs one case of `cases.tsx` when the Playwright test asks. */
import type { CaseName } from "./case-names.ts";
import { runCase } from "./cases.tsx";

(globalThis as unknown as { runCase: (name: CaseName) => Promise<void> }).runCase = runCase;
document.body.dataset.ready = "true";
