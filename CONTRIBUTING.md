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
- Work on a branch named after the task (`query/range-scans`, `fix/sync-resend`), never directly on `main`.
- Link the issue in the description (`Closes #12`).
- All checks must pass. A maintainer approves before merge.
- Pull requests are **squash merged**: `main` gets one commit per pull request, titled with the pull request's title and number (section 7).
- `main` history is never rewritten.

## 3. Decisions (ADRs)

Decisions that shape the project are recorded in [`decisions/`](decisions/), one file each, numbered.

- To propose one, copy [`decisions/template.md`](decisions/template.md) to the next number with status `proposed` and open a pull request.
- A proposed ADR may be merged into `main` while it is still discussed, so that specs and other ADRs can refer to it. While proposed, it may change.
- An ADR is accepted by the pull request that sets its status to `accepted`. Code that depends on it waits for that.
- The reasons must stand on their own. "Decided by" names a role (`maintainers`), not a person.
- An accepted ADR is not rewritten. A later change is an amendment at its end, with a date, or a new ADR that supersedes it. Small fixes may be made in place: a typo, a broken link, or wording that changes no meaning, with the commit saying so.
- The index in [`decisions/README.md`](decisions/README.md) shows each ADR's status and its amendments.

## 4. The spec

[`spec/`](spec/) holds the rules every implementation must follow, written with MUST, SHOULD and MAY ([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119)). Each rule that can be tested has a case in `spec/vectors/`, and every language binding runs those cases.

## 5. Code

- **Checks:** `scripts/check.sh` runs every check that CI runs ([scripts/README.md](scripts/README.md)). Run it before opening a pull request.
- **CI** ([`ci.yml`](.github/workflows/ci.yml)) runs on Linux for pull requests and pushes to `main`: the Rust checks, and the JavaScript and repository checks. Pushing another branch starts no run. Maintainers merge a branch after the full `scripts/check.sh` has passed locally; a maintainer can also run CI by hand on any branch from the Actions tab, on Linux by default, or on Linux, macOS and Windows with `systems: all`, which costs more of the project's limited Actions minutes.
- **Dependencies' notices:** the npm packages `cairndb` and `@cairndb/relay-cloudflare` and the relay's image each ship a `THIRD-PARTY-NOTICES.txt`, the licences of the crates compiled into them. After a change to the dependencies, run `node scripts/third-party-notices.ts` and commit the files; `check.sh repo` fails while one is out of date.
- **Long checks:** some tests run a small part of what they can by default. The workflow [`long-checks.yml`](.github/workflows/long-checks.yml) runs more; a maintainer starts it by hand from the Actions tab, as it costs many Actions minutes. Run it, or its commands, after a change to the order of attachment transfers (`crates/cairndb/src/sync/attachments/`).
- **Rust:** `cargo fmt`, `cargo clippy -- -D warnings`. No `unsafe` without a comment saying why it is sound.
- **TypeScript:** strict mode, the repository's lint and format settings.
- **Tests** go where [ARCHITECTURE.md section 4](ARCHITECTURE.md#4-files-and-modules) says: in Rust, unit tests at the end of the file and tests of the public API in `tests/`; in TypeScript, Node tests in `test/` and browser tests in `browser-test/`.
- **Dependencies:** exact versions, added on purpose with a reason in the pull request. Licenses must be compatible with MIT and Apache-2.0.
- **Names** say what a thing is or does. No `utils`, `misc`, `helpers` or `common` folders.
- **Crates depend only downwards:** an add-on may use the core, never the reverse.
- **Where code goes** and how it is split into files and modules: [ARCHITECTURE.md](ARCHITECTURE.md).

## 6. Writing

- Plain language, short sentences, active voice. Explain a term the first time it appears.
- British spelling.
- Docs are written for the reader's task: what to do, then why.
- Public text never names products CairnDB took ideas from or competes with. Name dependencies and platforms only where licenses or setup need it.
- No personal details (names, email addresses, machine names) in code, tests, fixtures, logs or docs.

## 7. Commits

Pull request titles, and so the commits on `main`, follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

```
type(area): what changed, in the present tense (#PR)
```

| Type | For | Version effect |
|---|---|---|
| `feat` | a new feature or ability | minor |
| `fix` | a bug fix | patch |
| `perf` | faster or smaller, same behaviour | patch |
| `docs` | documentation only | none |
| `test` | tests only | none |
| `refactor` | code change with no behaviour change | none |
| `ci` | checks and workflows | none |
| `build` | build setup, dependencies | none |
| `chore` | anything else that users do not see | none |

- **Area** is the part touched: `core`, `query`, `live`, `merge`, `migrate`, `storage`, `crypto`, `sync`, `direct`, `relay`, `collab`, `presence`, `attachments`, `js`, `react`, `swift`, `kotlin`, `spec`, `decisions`, `site`, `examples`, `bench`, `repo`.
- **Breaking changes** add `!` after the area and a `BREAKING CHANGE:` line in the body (the pull request's description, which becomes the body when squashed) saying what users must change: `feat(query)!: queries return records, not rows`.
- The body says why, when that is not obvious.

Examples: `feat(query): range scans on compound indexes (#12)`, `fix(sync): resend after a lost reply (#15)`, `docs(site): conflict resolution guide (#18)`.

Commits inside a branch may be written freely; only the squashed commit on `main` must follow this form.

The commits on `main` from before the first release predate some of these rules: a few have no area or one not listed above, a `spec` type, or no pull request number.

## 8. Changelog and releases

- Pull requests do not edit `CHANGELOG.md`. Their titles are what the changelog is drafted from, so a title says what changed, for users when they see it.
- At release time, `git-cliff` drafts the changelog from the commits on `main` since the last tag, grouped by type, breaking changes first.
- A maintainer edits the draft into plain sentences for users and moves it into `CHANGELOG.md`.
- Before tagging, a maintainer runs CI by hand on the release commit with `systems: all` (Actions, CI, Run workflow), which checks Linux, macOS and Windows, and runs Long checks by hand on the same commit.
- [RELEASING.md](RELEASING.md) lists every step of a release, in order.
- Before tagging, a maintainer runs `pnpm --filter cairndb --filter @cairndb/react --filter @cairndb/relay-cloudflare audit --prod`, which asks the npm registry for known faults in the packages that ours install in an app. CI runs it too, but a fault may have become known since. It needs the network, so it is not in `scripts/check.sh`.
- The types decide the next version: a breaking change is a major bump after 1.0 (a minor bump before 1.0), `feat` is minor, `fix` and `perf` are patch.

## 9. What we do not do

- No telemetry or network calls the app developer did not ask for.
- No server that can read user data. The relay stores and forwards encrypted bytes only.
- No silent data loss: a merge rule that drops a value is always an explicit choice in the schema.
- No breaking change without a changelog entry and, after 1.0, a deprecation first.
