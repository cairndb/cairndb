# Contributing to CairnDB

Thank you for helping. This file says how work is done here. It applies to people and to AI helpers alike ([AGENTS.md](AGENTS.md) points here).

## 1. Before you start

- **Bugs:** open an issue with the bug form. Include the version, platform, steps, what you expected and what happened.
- **Ideas and questions:** start a GitHub Discussion. An idea becomes an issue once the maintainers agree it fits.
- **Larger changes** (a new add-on, a change to the spec, a new dependency): propose an ADR first (section 3).
- **Security problems:** never in public. Follow [SECURITY.md](SECURITY.md).

## 2. Pull requests

- One topic per pull request. Small is better.
- The description says what changed, why, and how it was tested.
- Code, tests, spec and docs change together: a pull request that changes behaviour updates `spec/`, its test vectors and the docs page in the same pull request.
- All checks must pass. A maintainer approves before merge.
- `main` history is never rewritten.

## 3. Decisions (ADRs)

Decisions that shape the project are recorded in [`decisions/`](decisions/), one file each, numbered.

- To propose one, copy [`decisions/template.md`](decisions/template.md) to the next number with status `proposed` and open a pull request. Merging it accepts it.
- The reasons must stand on their own. "Decided by" names a role (`maintainers`), not a person.
- An accepted ADR is not rewritten. A later change is an amendment at its end, with a date, or a new ADR that supersedes it.

## 4. The spec

[`spec/`](spec/) holds the rules every implementation must follow, written with MUST, SHOULD and MAY ([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119)). Each rule that can be tested has a case in `spec/vectors/`, and every language binding runs those cases.

## 5. Code

- **Rust:** `cargo fmt`, `cargo clippy -- -D warnings`, tests beside the code. No `unsafe` without a comment saying why it is sound.
- **TypeScript:** strict mode, the repository's lint and format settings, tests beside the code (`*.test.ts`).
- **Dependencies:** exact versions, added on purpose with a reason in the pull request. Licenses must be compatible with MIT and Apache-2.0.
- **Names** say what a thing is or does. No `utils`, `misc`, `helpers` or `common` folders.
- **Crates depend only downwards:** an add-on may use the core, never the reverse.

## 6. Writing

- Plain language, short sentences, active voice. Explain a term the first time it appears.
- British spelling.
- Docs are written for the reader's task: what to do, then why.
- Public text never names products CairnDB took ideas from or competes with. Name dependencies and platforms only where licenses or setup need it.
- No personal details (names, email addresses, machine names) in code, tests, fixtures, logs or docs.

## 7. Commits

- Present tense, a short summary line, then the why if it is not obvious.
- Form: `area: what changed`, for example `query: plan range scans on compound indexes`.

## 8. What we do not do

- No telemetry or network calls the app developer did not ask for.
- No server that can read user data. The relay stores and forwards encrypted bytes only.
- No silent data loss: a merge rule that drops a value is always an explicit choice in the schema.
- No breaking change without a changelog entry and, after 1.0, a deprecation first.
