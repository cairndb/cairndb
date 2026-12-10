/** The cases of `cases.tsx`, one Playwright test each. */
export const caseNames = [
  "useQuery follows writes and keeps unchanged records",
  "useQuery does not render for writes outside its result",
  "useRecord follows one record",
  "useCount follows the number",
  "useConflicts shows and resolves a conflict",
  "Suspense shows the fallback, then the result",
  "errors end in the error state or the error boundary",
  "after an error, a component mounted again starts the query again",
  "Suspense with an open database, not a promise, shows the result and follows writes",
  "changing a mounted query shows the new query's results only",
  "changing the provider's database shows the new database's records only",
  "a database that fails to open gives the error state",
  "Strict Mode, unmounting and mounting again",
  "markup rendered without a database hydrates, then shows the data",
  "a stored database opened by the provider, with writes through useDatabase",
] as const;

export type CaseName = (typeof caseNames)[number];
