# 0003. Dual license, MIT or Apache-2.0

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

CairnDB is a library other developers build products on, in Rust, JavaScript, Swift and Kotlin. The license must let them ship closed or open apps without legal review, and should protect users from patent claims by contributors.

## Decision

Every part of CairnDB is licensed under either the MIT license or the Apache License 2.0, at the user's option. Contributions are accepted under the same terms (stated in the README). Dependencies must have licenses compatible with both.

## Consequences

- The common choice in the Rust ecosystem; familiar to users of every target language.
- Apache-2.0 adds an explicit patent grant; MIT keeps compatibility with GPL-2.0 projects.
- No contributor license agreement is needed.

## Options considered

- **MIT only.** Simplest, but no patent grant. Rejected.
- **A copyleft license (MPL, LGPL, AGPL).** Protects against closed forks but blocks many commercial apps and app-store distribution. Rejected for a library meant to be built on.
