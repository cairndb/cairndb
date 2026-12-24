# 0009. Format 1 keeps the whole change log

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

[ADR 0006](0006-records-and-queries-foundation.md) keeps every write in a change log and computes merging, conflicts and history from it. It expected the history setting to remove old log entries and so reclaim space. [ADR 0007](0007-keys-counters-history-rule-changes.md) decision 3 said that removing expired history is local to each device and does not sync.

Writing the storage format ([spec/storage.md](../spec/storage.md)) showed that removing an entry on a device's own clock is not safe. A write made on another device at the same time can arrive much later and still need the entry:

- as the base of a conflict, or as a current version that the new write competes with;
- as a counter addition or set addition that a concurrent insert did not see;
- as part of a transaction that a third device needs passed on to it.

If one device has removed such an entry and another has not, the two compute different results from the same writes, and merging no longer converges. A device cannot know on its own when no such write can still arrive. Only the sync protocol (phase 2) can tell, because only it knows which devices exist and what each one holds.

## Decision

1. **Storage format 1 keeps every log entry.** No change, write or transaction is ever removed from the log.
2. **The history setting only hides entries.** It limits what history reads return. An entry it does not keep is expired: history reads leave it out, but it stays in the log, is sent to other devices and is used by merging.
3. **Physical removal comes with the phase 2 sync protocol, and only for causally stable entries:** entries replaced by a write that every device holds, so that no write still to arrive can compete with them or need them. When and how is decided with that protocol.

This supersedes the matching points of earlier decisions:

- [ADR 0006](0006-records-and-queries-foundation.md), Consequences: "Removing old log entries by the history setting reclaims that space." In format 1 it reclaims nothing.
- [ADR 0007](0007-keys-counters-history-rule-changes.md), decision 3: "Removing expired history is local to each device and does not sync", and the consequence that devices may hold different amounts of history. Removal will be decided by the sync protocol, from what all devices hold, not by each device alone. Devices holding the same writes hold the same log.

The rest of both decisions stands, including the 90-day default of the history setting and that the values an open conflict needs stay readable.

## Consequences

- Merging, conflicts and counters are computed from every write, so devices that hold the same writes always agree, whatever their history settings.
- The log and the record tables both hold each value, and the log only grows until phase 2. The phase 1 benchmarks measure this size, so it stays visible.
- A history setting such as `{ days: 90 }` saves no space in format 1. The docs must say so.
- Phase 2 must provide what removal needs: a known list of devices and a way to retire one, snapshots for devices that come back after entries were removed, removal of a tombstone only with the rest of its record's life, and a way to pass on signed transactions whose entries were removed.

## Options considered

- **Remove expired entries locally, as ADR 0007 planned, but always keep what open conflicts need.** A write still to arrive can need entries that no open conflict refers to yet, so devices could diverge. Rejected.
- **Remove entries once every device known to this device has acknowledged them.** This is the causally stable rule, but without the sync protocol a device does not know every device or what each holds. Moved to phase 2 instead of guessed now.
- **Keep removed entries' effect in summaries** (for example, folded counter totals). Possible, but it needs the same stability rule to be safe, and adds state to keep in step. Left to phase 2, with removal.

## Amendments

### 2026-12-10: when entries become removable

Decision 3 left to the sync protocol when and how entries become removable. [ADR 0012](0012-sync-protocol.md) decision 7 and [spec/sync.md section 8](../spec/sync.md#8-reports-stability-and-snapshots) decide it:

1. devices publish signed reports of what they hold;
2. a batch is stable once every current device holds it and everything sealed before it;
3. a device removes only entries that stable writes replaced, and only behind the frontier of a snapshot that counts.

So every device, compacting or not, refuses the same late writes. Which entries exactly, and the form of a snapshot's content, are defined in [storage.md sections 5.8 and 5.9](../spec/storage.md#58-compaction) with the code that builds them. Storage formats 1 and 2 still remove nothing. The rest of this decision stands.

**Amendment (2026-12-17).** With sync, compaction may now remove writes from a format 2 log, under the rules of [storage.md section 5.8](../spec/storage.md#58-compaction): only expired updates that a later stable write replaced, whole transactions at a time, keeping each transaction's row. Whole lives with their tombstones and folded counter totals are still left for later. Format 1 still removes nothing.

**Amendment (2026-12-24): nothing is removed from a log.** The two amendments above are withdrawn. With them went the option `compaction`, which was never on, and the rule that a transaction which did not see a snapshot's frontier is late.

- **Why.** Compaction needs every device to refuse such late writes. A device that was away then had to make its own writes again, as new ones that had seen everything. So an edit made months ago replaced a newer one without a conflict, and once the snapshot stopped counting, writes could count twice. Losing a person's newer edit in silence is worse than a log that grows.
- **Now.** A transaction is judged by its own `saw` and clock readings, whoever holds which snapshot ([sync.md section 8.4](../spec/sync.md#84-snapshots)).
- **What this costs.** The log keeps the values that later writes replaced, on every device and in every snapshot. The compaction code is removed too. A later version that compacts has to solve what [storage.md section 5.8](../spec/storage.md#58-compaction) lists. Removing deleted records with their deletes, and folding counter additions into totals, wait for the same: both need a promise that nothing old still arrives.
