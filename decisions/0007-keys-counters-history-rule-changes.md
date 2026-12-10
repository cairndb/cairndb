# 0007. Keys, counters, history and changing a merge rule

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

[ADR 0005](0005-field-merge-rules.md) set the merge rules. Writing them up in [spec/data-model.md](../spec/data-model.md) and [spec/merge-rules.md](../spec/merge-rules.md) raised four questions it left open:

1. **Primary keys.** Who chooses a record's key? Devices create records while apart, so two devices must not pick the same key by accident.
2. **Counters.** Devices add amounts while apart, and every device must end up with the same total. Floating-point sums depend on the order of the additions, so two devices could disagree.
3. **History.** Each record keeps its history ([ADR 0005](0005-field-merge-rules.md)). Keeping all of it forever costs space on every device; keeping too little loses values a conflict or a restore needs.
4. **Changing a merge rule.** A schema may change a field's rule after data exists, while devices on the old schema keep writing, and conflicts may be open.

## Decision

**1. Primary keys are strings, chosen by the app or generated.**

- A key is a string of 1 to 512 bytes and never changes.
- An insert that gives a key uses it. An insert that leaves it out gets a new UUIDv7, whose random part comes from a cryptographically secure source.
- Two devices that insert the same key while apart do not fail: their values merge field by field. Apps that want separate records let CairnDB generate keys.

**2. Counters hold whole numbers only.**

- A counter may declare a fixed `scale` from 0 to 9. With scale 2, the stored number 1250 means 12.50, so amounts such as money are exact.
- Bindings pass scaled counters as decimal strings or exact decimal types, never as floating point.
- There is no floating-point counter.

**3. History is kept 90 days by default.**

- Each collection may set another number of days, a number of changes per record, `forever`, or `off`.
- Whatever the setting, values an open conflict needs (its versions and the value before them) are kept until the conflict is resolved.
- Removing expired history is local to each device and does not sync.

**4. A merge rule may change after data exists, as a versioned schema change.**

- Each write records the schema version it was made under. The new rule applies to writes made under the new version.
- When competing writes were made under different rules, `keepBoth` wins if any of them used it; otherwise the newest version's rule applies. So open conflicts stay open, and a device on an older schema never lets a value win quietly where the newer schema says keep both.
- A field cannot move to or from `text` or `counter`, because those rules belong to the field's type and decide how its data is stored. To change one, add a new field and move the data.

The exact rules, errors and test cases are in [spec/data-model.md](../spec/data-model.md) sections 5, 6.5, 8 and 9.2, and [spec/merge-rules.md](../spec/merge-rules.md).

## Consequences

- Generated keys start with the time, so records created together sit together in indexes, and two devices never generate the same key.
- Apps that choose their own keys must expect two devices to insert the same key; the result is one merged record, not an error.
- Counter totals are identical on every device. The merged total must be computed with at least 128 bits, and bindings that cannot show it report `counterOverflow` rather than a wrong number.
- Apps that need fractional counters pick a scale up front; changing it later means a new field.
- By default a device holds about three months of changes per record. Restoring older values needs a longer setting, chosen in advance.
- Devices may hold different amounts of history, since each removes expired entries on its own clock. The current values are still the same everywhere.
- Rule changes never close a conflict by themselves, so apps can change rules without losing values in flight.

## Options considered

- **Keys always generated.** Simpler, but apps with natural keys (an email, a product code) would need a second, uniquely indexed field. Rejected.
- **Integer keys counted up per collection.** Two devices apart would hand out the same numbers. Rejected.
- **Floating-point counters.** Devices adding the same amounts in a different order could end up with different totals. Rejected.
- **Exact decimals of any size** (no fixed scale). Precise, but slower, and every binding would need arbitrary-precision arithmetic. Rejected in favour of whole numbers with a scale.
- **Keep all history by default.** Safe, but storage grows without limit on every device, including phones. Rejected; `forever` remains available per collection.
- **No history by default.** Small, but restoring a value and seeing who changed what would be opt-in, and most apps would miss it until too late. Rejected.
- **Forbid rule changes once data exists.** Simple, but a schema could never fix a rule chosen badly at the start. Rejected.
- **Apply a new rule to all past writes.** Changing `keepBoth` to `lastWins` would silently close open conflicts and drop values. Rejected.

## Amendments

### 2026-12-10: history removal, and rules bound to storage

- [ADR 0009](0009-format-1-keeps-the-whole-log.md) replaces two points of decision 3: "Removing expired history is local to each device and does not sync", and the consequence that devices may hold different amounts of history. Expired history is hidden, not removed; removal waits for the sync protocol, which decides it from what every device holds. The 90-day default and keeping the values an open conflict needs still stand.
- Decision 4 left out `set`. A field cannot move to or from `text`, `counter` **or `set`**: all three decide how the field's data is stored. [spec/data-model.md section 9.1](../spec/data-model.md#91-allowed-changes) has the full rule and its error, `schemaChangeNotAllowed`.
