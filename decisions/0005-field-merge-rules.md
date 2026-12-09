# 0005. Merge rules per field; keep both values by default

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

Two devices can change the same record while apart. Changes to different fields combine without trouble. Changes to the same field compete. Most sync systems settle that silently by keeping the later value, so the other value is lost without anyone knowing.

CairnDB merges on devices, not on a server, so every device must reach the same result on its own.

## Decision

**Every field has a merge rule**, set in the schema at one of three levels; the most specific wins:

1. per field,
2. per collection (default for its fields),
3. per database (default for its collections).

If none is set, the rule is **`keepBoth`**.

| Rule | For | Behaviour |
|---|---|---|
| `keepBoth` | anything that matters: names, prices, statuses | Concurrent values are all kept, with the value they replaced. The record is marked as in conflict. Every device shows the same provisional value until someone resolves it. |
| `lastWins` | values where a lost change does not matter: last opened, view settings | The later value wins quietly. |
| `counter` | stock, points, totals | Additions and subtractions combine. Never a conflict. |
| `text` | notes, descriptions, documents | Edits combine character by character. Never a conflict. |
| `set` | tags, labels, members | Additions and removals combine. Never a conflict. |
| custom | anything special | A function the app supplies, which must give the same answer on every device. |

Fields of type `text` always use `text`, and counter fields always use `counter`. Nested objects take rules per sub-field.

**Resolving a conflict** works as in git:

- The app finds records in conflict with a query (`hasConflicts`) and reads, for each field, the competing values (with who, which device and when) and the value before them.
- `resolve(field, value)` on any device writes the chosen or a new value and clears the conflict everywhere.
- Two people resolving the same conflict differently at the same time produce a new conflict, handled the same way.

**Deleted on one device, edited on another:** each collection chooses `keepBoth` (the default: ask), `editWins` (restore the record), or `deleteWins`.

Each record keeps its history of changes (who, when, what), so a value can be inspected or restored.

## Consequences

- No value is lost unless the schema says so.
- Apps must offer a way to resolve conflicts on fields left at `keepBoth`. The documentation provides patterns and examples.
- Every device stores competing values and their common earlier value until resolution, which costs space.
- Changing a field's rule is a schema change; open conflicts stay open until resolved.

## Options considered

- **`lastWins` by default.** Simpler for developers, but values disappear unnoticed. Rejected.
- **No default: every field must declare a rule.** Safe but tedious. Rejected in favour of a safe default.
- **Branches** (work on a copy, merge later). Useful, but a large feature. Left for after 1.0.
