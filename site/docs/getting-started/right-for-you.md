---
title: Is CairnDB right for you?
description: Six questions that tell whether CairnDB suits your app.
---

# Is CairnDB right for you?

CairnDB is for **private data owned by people and teams that must keep working offline**. It is not for public data, one central source of truth, or data too large for a device. Check your app against the questions below before you start.

While CairnDB is in alpha, whatever your answers: its encryption has not been reviewed by an outside security expert, and how it stores and syncs data may still change. Do not yet trust it with data that would do harm if it were lost or read ([Security](../security.md), [Releases](../releases.md)).

## Six questions

| Question | Strong fit | Works with care | Does not fit |
|---|---|---|---|
| How do changes compete? | Different records or fields; adding and removing; counting; text edited together | The same field changed at once; duplicates found after merging | Rules that must hold for everyone at every moment: one seat, one username, never below zero, first come first served |
| Who is the data for? | A person, a team, a company | Partly shared with outsiders through invites | The public |
| Does a server need to read it? | No | Some work, done by a trusted helper device that holds keys | Processing across all users' data |
| How much data per device? | Up to hundreds of thousands of records | More, with partial sync | More than any device can hold |
| How many people share one space? | 1 to a few hundred | A few thousand | Tens of thousands or more |
| How fast must others see a change? | Seconds | Under a second on a direct link | Tens of milliseconds, guaranteed |

Some answers depend on features that are **planned**: shared spaces, a trusted helper device and partial sync. [Sync](../sync.md) between the devices of one person is available from `0.1.0-alpha.1`; see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md) for the rest.

## Examples

**Strong fit:** notes, docs and whiteboards; task and project tools; CRM; personal finance and health logs; field work (inspections, deliveries); clinics, legal and HR records; family apps; password managers; research notebooks; team chat.

**Works with care:** point of sale and retail, inventory, restaurant orders, small-team booking, invoicing, education, event check-in, company dashboards.

**Does not fit:** social networks and public forums, marketplaces and public ticketing, banking ledgers and payments, cross-seller booking, search and recommendation engines, analytics over millions of users, fast multiplayer games, auctions and trading, public websites.

## Why some apps do not fit

Every device works on its own copy, and devices learn of each other's changes later. So no device can know, at the moment it writes, that nobody else is doing the same thing. Two people can each book the last seat, or each pick the same username, and neither finds out until their devices sync.

For the "works with care" apps, CairnDB gives tools rather than advice: [counters](../core/schema.md#counters) that never lose a sale, merge rules per field, and conflicts your app can see and resolve. More tools for these cases are planned: per-device numbering, checks that run after a merge, a trusted helper device, partial sync and an optional online check before an action (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).

## Learn more

- [ADR 0001: scope](https://github.com/cairndb/cairndb/blob/main/decisions/0001-scope.md), the decision this page comes from.
- [Concepts](concepts.md): local-first, merging and conflicts.
