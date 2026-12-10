# Notes for AI helpers

Follow [CONTRIBUTING.md](CONTRIBUTING.md): it is the source of truth for decisions, code, tests, writing and commits. [ARCHITECTURE.md](ARCHITECTURE.md) says where code goes and how it is split. In addition:

- Read [ROADMAP.md](ROADMAP.md) and the relevant files in [`decisions/`](decisions/) and [`spec/`](spec/) before changing anything.
- Do the asked change only. List other findings instead of fixing them unasked.
- Run the checks for the code you touched and report their real output. If something was skipped or failed, say so.
- Never commit secrets, keys or personal details. Never name products CairnDB took ideas from or competes with.
- A change in behaviour updates the spec, its test vectors and the docs in the same change.
