# Security policy

CairnDB protects private data, so security reports are taken seriously.

## Reporting a vulnerability

Report it privately through GitHub's **"Report a vulnerability"** button on this repository's Security tab. Do not open a public issue, discussion or pull request.

Include what is affected, how to reproduce it, and what an attacker could do with it. You will get an answer within 7 days. Once a fix is released, the report is published as a security advisory, with credit to you if you want it.

## What counts

- Anything that lets the relay, the network or another person read, change or forge data they should not.
- Ways for a removed device to go on reading or writing, beyond the limits the [threat model](spec/threat-model.md) states. Once shared spaces exist (they are planned), the same for their members and roles.
- Key handling problems: keys written to logs or disk unprotected, weak randomness, reuse of nonces.
- Ways to crash or corrupt a device's database from data received over sync.

## Supported versions

Before 1.0, only the latest release gets security fixes. After 1.0, the latest minor release and, for 6 months after its successor ships, the one before it.

## What the encryption claims

The exact claims, and what they do not cover, are in the [threat model](spec/threat-model.md), sections 4 and 5, and the documentation's page [Claims and limits](site/docs/security/claims.md) repeats them.

The encryption design has not been reviewed by an outside security expert. Its design is public so that anyone can check it: the [encryption](spec/encryption.md) and [sync](spec/sync.md) specifications, the [threat model](spec/threat-model.md), and the test vectors in [`spec/vectors/`](spec/vectors/). Report a weakness you find in them as above.
