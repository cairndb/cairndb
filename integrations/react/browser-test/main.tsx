/** The test page: runs one case in `cases/` when the Playwright test asks. */
import type { CaseName } from "./case-names.ts";
import { runCase } from "./cases/index.ts";

(globalThis as unknown as { runCase: (name: CaseName) => Promise<void> }).runCase = runCase;
document.body.dataset.ready = "true";
