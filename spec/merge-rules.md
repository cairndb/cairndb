# Merge rules

- **Status:** draft (phase 0)
- **Covers:** what "at the same time" means, each merge rule, conflicts, resolving them, delete against edit, concurrent inserts.
- **Related:** [data-model.md](data-model.md), [ADR 0005](../decisions/0005-field-merge-rules.md). Test cases: [`vectors/merge/`](vectors/merge/).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. The goal

Devices change data while apart and exchange their writes later. The rules below MUST give this result: **two devices that hold the same set of writes show the same data**, whatever order the writes arrived in. This is called **convergence**. It holds for values, conflicts, provisional values and history. It assumes the two devices run the same schema versions ([data-model.md section 9](data-model.md#9-schema-changes)) and have the same custom rules (section 5.6) and migration functions ([migrations.md section 3.1](migrations.md#31-the-functions)) registered; until a device has all of them, it can show something else, and catches up when it gets them.

No rule here depends on a server. Each device merges on its own.

## 2. Choosing a field's rule

Each field has exactly one rule. It is taken from the first of these that sets one:

1. the field's own `conflicts`;
2. the enclosing object fields' `conflicts`, innermost first ([data-model.md section 6.3](data-model.md#63-nested-objects));
3. the collection's `conflicts`;
4. the database's `conflicts`;
5. `keepBoth`.

Fields of type `text` always use `text`, and fields of type `counter` always use `counter`; a schema that sets another rule on them MUST be rejected. A `counter` field uses `counter` whatever it would inherit. The rule `set` MAY be set only on `array` fields whose items are `string` or `integer`. A rule a field inherits (steps 2 to 4) MUST fit the field just as its own would: a collection whose `conflicts` is `set`, for example, makes every value field of it other than a counter or a set of strings or integers break this rule. A schema that breaks these rules MUST be rejected with `invalidSchema`.

| Rule | Field types | Can conflict |
|---|---|---|
| `keepBoth` | all except `text` and `counter` | yes |
| `lastWins` | all except `text` and `counter` | no |
| `counter` | `counter` | no |
| `set` | `array` of `string` or `integer` | no |
| `text` | `text` | no |
| custom | all except `text` and `counter` | no |

## 3. Clocks and order

### 3.1 Write ids

Every write carries a **write id**: the device id and that device's write number (1, 2, 3, …). Write ids are unique.

### 3.2 Hybrid logical clock

Every write also carries a **clock reading**, from a hybrid logical clock: a pair (*wall*, *count*), where *wall* is milliseconds since 1970-01-01T00:00:00Z, from 0 to 2⁶³ − 1, and *count* is a whole number from 0 to 2³² − 1. Each device keeps its last reading (*l*, *c*), starting at (0, 0).

- **On a local write**, with the device's current time *now*, taken as 2⁶² if it is larger (the **ceiling**): if *now* > *l*, set (*l*, *c*) to (*now*, 0); otherwise set *c* to *c* + 1, or, if that would reach 2³², set (*l*, *c*) to (*l* + 1, 0). The write gets the new (*l*, *c*). If *l* + 1 would pass 2⁶³ − 1, the write fails with `storage`; a device that keeps the ceiling check on receipt (below) never gets there.
- **On receiving a write** with reading (*l*′, *c*′): if *l*′ > *l*, set (*l*, *c*) to (*l*′, *c*′); if *l*′ = *l*, set *c* to the larger of *c* and *c*′; otherwise change nothing.

So a write that follows another, on any device that keeps these rules, always has a larger reading, even if the device's own clock is behind. A faulty device can send one that does not, and it is taken in ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)), so write order (section 3.3) does not say what a write saw. The *wall* part is what apps see as a write's time. It stays close to real time unless a device sends a reading far ahead of it: every later write then has at least that reading's *wall*.

A received reading outside these ranges is refused with `invalidValue` ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)). So is one whose *wall* is above the ceiling and above *f* + 1. Here *f* is the largest *wall* the write follows: of every write of each device in the transaction's `saw`, up to the number `saw` gives it (later writes of that device the receiver may hold do not count); of the sending device's earlier writes; and of the earlier writes of the same transaction. A device takes a transaction in only once it holds all of these ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)), so every device computes the same *f* and decides the same, whatever else it holds; the receiving device's own clock plays no part. A reading above the ceiling therefore only ever follows the readings before it, one millisecond at a time. The ceiling is about 146 million years after 1970, so no real clock reaches it; it is there so that a faulty or hostile device cannot send a reading so large that no later write could follow it. Without it, one such reading would make every later write sort before the writes it saw, on every device, for good.

### 3.3 Write order

Writes are put in one fixed order, the same on every device: by *wall*, then *count*, then device id (byte by byte), then write number. (An honest device gives its writes increasing readings, so the write number only decides between writes a faulty device sent with the same reading.) "Later" in this document means later in this order.

## 4. What "at the same time" means

A write **saw** another write if the device that made it held that other write at the time. Seeing passes on: if C saw B and B saw A, then C saw A. (A faulty device can send a write for which this does not hold; what the write itself says it saw then counts, [storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device).)

Two writes to the same field are **concurrent** if neither saw the other. Writes to different fields never compete.

Implementations MUST track what each write saw exactly. A version vector (for each device, the highest write number held) recorded with each write is enough, because a device always holds a contiguous run of each device's writes. Implementations MUST NOT decide concurrency from clock readings: clocks say which write is later, not whether one saw the other.

The **current versions** of a field are its writes that no other write to the field saw. If there is one, that is the field's value. If there are several, they are concurrent, and the field's rule decides what to show.

Two current versions with equal values count as one (section 10). The choice of the rule ([data-model.md section 9.2](data-model.md#92-changing-a-merge-rule)) and the base (section 6.2) use every current version, before equal values count as one.

## 5. The rules

### 5.1 `keepBoth`

If a field has two or more current versions with different values:

- the record is **in conflict**, and the field has a conflict (section 6);
- the field shows its **provisional value**: the value of the latest current version (section 3.3). Every device shows the same provisional value;
- the conflict stays open until a write that saw all its versions replaces them (section 7).

### 5.2 `lastWins`

The field shows the value of the latest current version. There is never a conflict. The other values stay in history.

### 5.3 `counter`

The field's value is the sum of every addition made to it since the record was created ([data-model.md section 6.5](data-model.md#65-counters)). Additions never compete.

### 5.4 `set`

Devices add and remove single values. A value is in the set if some addition of it was not seen by any removal of it. So when one device adds a value and another removes it at the same time, the value stays: an addition wins over a removal it did not see.

### 5.5 `text`

Devices insert and delete characters. Edits from all devices combine; there is never a conflict. Implementations MUST meet these requirements:

1. Every inserted character appears exactly once, unless a delete that saw it removed it.
2. A delete removes only characters its device held; text inserted elsewhere at the same time stays.
3. Text inserted in one run by one device stays together: two devices inserting at the same place MUST NOT have their runs interleaved character by character.
4. Where two devices insert at the same place, the order of their runs MUST be the same on every device. Which run comes first is set by the text algorithm. [ADR 0006](../decisions/0006-records-and-queries-foundation.md) leaves that algorithm to a later decision, so test cases accept either order.

Positions are counted in Unicode scalar values (code points).

### 5.6 Custom

A custom rule is a function the app registers under a name and names in the schema as `custom:<name>`. The name is one or more characters from `a-z`, `A-Z`, `0-9`, `_` and `.`, such as `custom:pricing.max`. When a field has two or more current versions, the field shows the function's result:

- input: the base (section 6.2) and the current versions, ordered by write order, each with value, author, device and time;
- output: one value of the field's type, or no value (`null`) for a field that is not `required`, which leaves the field unset. No value for a `required` field is a failure (below).

The function MUST be deterministic: same input, same output, on every device and platform. It MUST NOT read the time, random numbers, or anything outside its input. Its result is computed on read and is never stored as a write, so devices never race to write it. There is never a conflict.

If the function fails or returns a value of the wrong type, the field MUST be treated as `keepBoth` until a later write replaces the versions, and the failure MUST be reported to the app.

### 5.7 Attachments

A record's attachments ([data-model.md section 4.1](data-model.md#41-attachments)) merge **per attachment id**: each id of a record is merged as if it were a field of the record. A put of that id writes a value, the attachment's metadata; a removal writes no value, as unsetting a field does. Everything in this document about one field then holds for one attachment id: what a write saw (section 4), current versions, conflicts and their base (section 6), resolving (section 7), deletes and edits (section 8), inserts and lives (section 9). In particular:

- Writes to different ids never compete, nor do writes to an id and to a field.
- The rule is the collection's attachment rule, `keepBoth` or `lastWins` (sections 5.1 and 5.2), recorded with each put and removal and chosen as [data-model.md section 9.2](data-model.md#92-changing-a-merge-rule) chooses a field's rule. Custom rules are not offered for attachments.
- Two puts are **equal** (section 10) when their media types, sizes and hashes are equal, whatever their keys and addresses: the same file added on two devices at the same time gives no conflict. The record shows the latest of them, and keeps the others' content too, so a read can fall back on another equal version when the latest one's content is not available or does not check ([storage.md section 15.2](storage.md#152-attachments-phase-2)). Two removals are equal.
- A put or a removal is an edit of the record (section 8.1). An insert that starts a new life starts with only the attachments it puts (section 9).
- A conflict on an attachment shows, like a field's, the base (an attachment or none) and the versions in write order, each an attachment or none, with author, device and time; the record shows the latest version, so a removal that is the latest version shows no attachment of that id.

## 6. Conflicts

### 6.1 What the app sees

A record is in conflict while any of its fields or attachments (section 5.7) has an open conflict, or while it has a delete conflict (section 8). For each field in conflict the app can read:

```text
field:    "price"
base:     12.00                 the value before the competing changes
versions:                       ordered by write order, latest last
  - value: 12.50, author: …, device: …, time: 1765274400000
  - value: 13.00, author: …, device: …, time: 1765274460000
provisional: 13.00              the latest version's value
```

The query flag `hasConflicts` finds records in conflict (query format: `spec/query.md`).

### 6.2 The base

The **base** is the value the field showed just before the competing changes: the provisional value of the field when counted with only the writes that every version saw. "Every version" means every current version (section 4), before equal values count as one (section 10): a write counts only if all of them saw it, also those whose value equals another's. If no such write exists (for example, the field was first set by the competing writes), the base is absent.

The base can itself be the result of a rule on several writes, with a base of its own, and so on, once for each round of writes made at the same time. Everything about an earlier round, also whether the record existed before it, is judged with only the writes counted at the round after it. The number of rounds has no limit, so an implementation MUST NOT need stack for each one ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)): it can go back round by round and then work the values out from the oldest.

### 6.3 More than two versions

Three or more devices can conflict at once. All their versions are shown, ordered by write order.

## 7. Resolving a conflict

`resolve(field, value)` writes `value` to the field on the device where it is called. Because that write saw every version the device held, it replaces them all, and the conflict closes on every device that receives it.

- The value MAY be one of the versions or a new value.
- `resolve` MUST fail with `noConflict` if the field has no open conflict on that device. This stops a device with a stale screen from overwriting a resolution it has just received.
- Any ordinary write to the field, by a device that holds all the versions, also closes the conflict. `resolve` is the same write, with the check above and the history kind `resolve`.
- If a write arrives that the resolution did not see, it is concurrent with the resolution, and the conflict opens again with the resolution and the new write as versions.
- **Two resolutions at the same time** are concurrent writes. With different values they form a new conflict: its versions are the two resolutions, and its base is the provisional value of the conflict they both resolved. With equal values there is no conflict (section 10).

## 8. Deleted on one device, edited on another

A delete and a write to the record's fields are concurrent if neither saw the other. Each collection's `onDelete` setting decides the result:

| `onDelete` | Result |
|---|---|
| `keepBoth` (default) | The record stays, showing its fields' values, and has a **delete conflict**: the app can read who deleted it, from which device and when. The app resolves it with `resolveDelete(keep)`: `true` keeps the record, `false` deletes it. |
| `editWins` | The record stays, showing its fields' values, including those set before the delete. No conflict. |
| `deleteWins` | The record stays deleted. The edits stay in history. |

`resolveDelete` MUST fail with `noConflict` if the record has no delete conflict on that device. `resolveDelete(true)` is a write that saw the delete, so later syncs do not delete the record again. `resolveDelete(false)` is a delete that saw the edits.

Two concurrent deletes of the same record give a deleted record, with no conflict. A delete that saw every edit deletes the record, with no conflict.

### 8.1 Several deletes, and what counts as an edit

A delete is **open** if no other delete, insert or `resolveDelete(true)` of the record saw it. "Edits the delete did not see" in the table above means:

- **Any write but a delete is an edit.** That includes:
  - an insert of the same key by another device that did not see the delete. It counts as an edit, not as a new record: it did not see the delete, so it cannot start a new life (section 9);
  - `resolveDelete(true)`. It is an edit against every delete it did not see. So when one device keeps a record and another deletes it again at the same time, the delete conflict opens again;
  - writes to fields this device's schema does not know (written by a device with a newer schema).
- **Several open deletes.** An edit keeps the record if **any** open delete did not see it. One delete that saw the edit does not cancel another that did not. The delete conflict then lists every open delete; where one device and time is shown, it is the latest delete's (section 3.3).
- A record none of whose writes is an insert, in its current life, does not exist. Only a faulty device's writes can give this (section 4).
- With open deletes and no edit that any of them did not see, the record is deleted, with no conflict.

## 9. Inserts

An insert writes every field of the record: the values given, defaults for fields left out, and "unset" for the rest. An insert after a delete it saw starts a new record: nothing the insert saw carries over, counters and sets included.

A write the new insert did not see does belong to the new record, even if it was made before the delete, by a device that had not yet received the delete. It is concurrent with the insert, so it competes with the insert's values like any concurrent write: under `keepBoth`, an edit of the old record that arrives late gives a conflict with the new insert's value, with no base. It is not lost, because nothing saw it.

Two inserts with the same key that did not see each other are concurrent writes to every field. They merge field by field like any concurrent writes: fields with equal values agree; `keepBoth` fields with different values conflict; counters add both inserts' values; sets keep both inserts' values.

## 10. Equal values

Two versions are equal if their values are equal: same type and same content, compared exactly (strings byte by byte, numbers by value with `-0` equal to `0`, objects field by field, arrays item by item). Equal versions count as one, so two devices that make the same change at the same time do not conflict. The one shown in history and in a conflict's versions, and passed to a custom rule, is the latest of them. Counting them as one comes after the rule is chosen and the base is found (section 4).

## 11. Checklist for implementations

- Same writes, same result, in any arrival order (section 1).
- Concurrency from what writes saw, never from clocks (section 4).
- Write order by hybrid clock, then device id, then write number (section 3).
- A received reading above the ceiling at most one past the largest reading it follows (section 3.2).
- Provisional value: the latest version (section 5.1).
- Base: the value before the competing changes, worked out without stack for each round (section 6.2); test it with 10,000 rounds.
- Custom functions: deterministic, computed on read (section 5.6).
- Attachments: merged per id as fields, equal by media type, size and hash (section 5.7).
- Every testable rule here has a case in [`vectors/merge/`](vectors/merge/), described in [`vectors/README.md`](vectors/README.md).
