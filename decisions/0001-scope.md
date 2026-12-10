# 0001. Scope: what CairnDB is for, and what it is not

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

A local-first database keeps data on each device, lets every device work offline, and merges changes made in different places. An end-to-end encrypted one also keeps the server from reading anything. Those two properties make some apps easy and others impossible. Developers need to know which before they start, and we need a clear line to decide what to build.

## Decision

CairnDB is **for private data owned by people and teams that must keep working offline. It is not for public data, one central truth, or huge shared datasets.**

CairnDB is a database: collections with schemas, records, indexes, queries and live queries, on the device. Storage is the required base. Encryption, sync through a relay, direct device sync, shared spaces, presence, collaborative text and files are optional add-ons. One Rust core serves Rust, JavaScript, Swift and Kotlin.

An app's fit is judged by six questions:

| # | Question | Strong fit | Works with care | Does not fit |
|---|---|---|---|---|
| 1 | How do changes compete? | Different records or fields; adding and removing; counting; text edited together | The same field changed at once; duplicates found after merging | Rules that must hold for everyone at every moment: one seat, one username, never below zero, first come first served |
| 2 | Who is the data for? | A person, a team, a company | Partly shared with outsiders through invites | The public |
| 3 | Does a server need to read it? | No | Some work, done by a trusted helper device that holds keys | Processing across all users' data |
| 4 | How much data per device? | Up to hundreds of thousands of records | More, with partial sync | More than any device can hold |
| 5 | How many people share one space? | 1 to a few hundred | A few thousand | Tens of thousands or more |
| 6 | How fast must others see a change? | Seconds | Under a second on a direct link | Tens of milliseconds, guaranteed |

Examples. **Strong fit:** notes, docs and whiteboards; task and project tools; CRM; personal finance and health logs; field work (inspections, deliveries); clinics, legal and HR records; family apps; password managers; research notebooks; team chat. **Works with care:** point of sale and retail, inventory, restaurant orders, small-team booking, invoicing, education, event check-in, company dashboards. **Does not fit:** social networks and public forums, marketplaces and public ticketing, banking ledgers and payments, cross-seller booking, search and recommendation engines, analytics over millions of users, fast multiplayer games, auctions and trading, public websites.

The "works with care" cases get tools, not just advice. The spec includes: counter fields, per-device numbering, checks that run after a merge, a trusted helper device (a headless core holding keys), partial sync, and an optional online check before an action.

## Consequences

- The documentation leads with this fit test, so nobody adopts CairnDB for an app it cannot serve.
- Features that only server-first apps need (server-side queries over user data, global uniqueness, strict ordering) are out of scope.
- The six patterns above are required features, not later extras.

## Options considered

- **A general sync engine where a server is in charge.** Covers more apps (global rules, server processing) but the server must read the data, which removes end-to-end encryption. Rejected: privacy is the point.
- **Documents only, no collections or queries.** Simpler, but apps would each build their own storage beside it. Rejected.

## Amendments

### 2026-12-10: attachments

The "files" add-on is now the attachments add-on, and files belong to records ([ADR 0008](0008-attachments.md)). The rest of this decision stands.
