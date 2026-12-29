# Releasing

The steps to publish a release of CairnDB, in order, for maintainers. Each step says what must be true before it. Stop at the first one that is not.

A version published on npm cannot be replaced, and its number cannot be used again. So everything that can be checked is checked before step 6.

What a release publishes: the npm packages `cairndb`, `@cairndb/react` and `@cairndb/relay-cloudflare`, a Git tag and a GitHub release. The Rust crates (`publish = false` in `Cargo.toml`) and the relay's program are built from the repository.

## Before the first release

These are done once. The first release waits for all of them.

- [ ] The maintainers have decided to publish, and to make the repository public.
- [ ] npm: the project's account can publish `cairndb` and owns the organisation `cairndb`, with two-factor authentication on. `npm view cairndb` shows no package of someone else.
- [ ] `SUPPORT.md` says how to report a breach of the code of conduct, and `CODE_OF_CONDUCT.md` points to it.
- [ ] The history, not only the current files, has been searched for secrets, personal details and names that must not be public (`git log --all -p`, and `git log --all --format='%an %ae %cn %ce'`). Branches and tags that should not be public are gone from GitHub.
- [ ] The repository is public. The packages' READMEs link to it.
- [ ] On GitHub: private vulnerability reporting is on (`SECURITY.md` and `SUPPORT.md` rely on it), Discussions are on (`SUPPORT.md` relies on them), and `main` is protected.

The documentation site is not part of a release: the workflow [`site.yml`](.github/workflows/site.yml) puts it online after each push to `main`.

## 1. Choose the commit

Before: every change meant for the release is merged into `main`, and no known problem that blocks the release is open.

1. Choose the version (section 8 of [CONTRIBUTING.md](CONTRIBUTING.md#8-changelog-and-releases)). It is the same for every crate and package ([ADR 0004](decisions/0004-one-version.md)). If it changes, change it in `Cargo.toml` (`version`, and the versions of the workspace crates below it), `bindings/js/package.json`, `VERSION` in `bindings/js/src/index.ts`, `integrations/react/package.json` (`version`, and `cairndb` in `peerDependencies`), and `relay/server/cloudflare/package.json`. Then run `cargo check --workspace` and `pnpm install`, which update the lock files.
2. Start a branch for the release, from `main`.

## 2. Write the release down

1. Edit the version's section of `CHANGELOG.md` into plain sentences for users, and give it its date. Check each claim and each limit against the code and the docs.
2. Add the version's row to the table of format versions in [`spec/README.md`](spec/README.md#format-versions-by-release), or fill it in.
3. For the first release, change every sentence that says it is not published. This finds them:

   ```sh
   git grep -n -i -E "not (yet )?(published|released|on npm)|not published|once it is|until it is|until then|to be set before" -- "*.md"
   ```

   The package READMEs matter most: npm shows the text that was published, and it changes only with the next version.
4. Run `node scripts/third-party-notices.ts` and commit the files that changed.
5. Merge the branch as any pull request. The commit on `main` is the **release commit**: every step below uses it, with nothing changed.

## 3. Check the release commit

Before: `main` is checked out at the release commit, level with GitHub (`git fetch`, then `git status` shows no changes and "up to date"), with every tool of [scripts/README.md](scripts/README.md#what-you-need) installed.

1. `PACKED_INSTALL=1 bash scripts/check.sh` ends with `all checks passed`, and lists no skipped check. (It runs WebKit only on Linux: the CI run below covers it.)
2. CI, run by hand on the release commit with `systems: all`, passes.
3. Long checks, run by hand on the same commit, passes.
4. `pnpm --filter cairndb --filter @cairndb/react --filter @cairndb/relay-cloudflare audit --prod` finds no known fault in the packages that ours install in an app. It asks the npm registry.

Stay on `main` until step 6 is done: pnpm refuses to publish from a commit that is not on a branch, or when `main` is behind GitHub. If `main` moves on meanwhile, start again from step 1 with the new commit.

## 4. Build the packages

Before: step 3 passed on this commit.

Build the WebAssembly files again, whatever is there. Packing builds the TypeScript, but takes the WebAssembly files as it finds them, so an old build would be published without a warning.

```sh
pnpm install --frozen-lockfile
pnpm --filter cairndb run build:wasm
pnpm --filter cairndb run build
pnpm --filter @cairndb/react run build
pnpm --filter @cairndb/relay-cloudflare run build:worker
```

## 5. Look at what will be published

```sh
pnpm --filter cairndb publish --tag alpha --dry-run --json
pnpm --filter @cairndb/react publish --tag alpha --dry-run --json
pnpm --filter @cairndb/relay-cloudflare publish --tag alpha --dry-run --json
```

Check in the output of each the version and the files: `package.json`, `dist`, both licence files, the README, and for `cairndb` also `THIRD-PARTY-NOTICES.txt` and four files in `dist/wasm/` (two builds, each a `.js` and a `.wasm`). `@cairndb/relay-cloudflare` has `setup`, `worker` with two files in `worker/pkg/`, and its own `THIRD-PARTY-NOTICES.txt` in place of `dist`. Nothing else. The output does not show the tag or the access: read the tag in the command, and check that `publishConfig` in each `package.json` has `"access": "public"`.

## 6. Publish to npm

Before: steps 3 to 5 passed, `git status` shows nothing, and a maintainer says yes to publishing this version.

`cairndb` first, since `@cairndb/react` needs that exact version:

```sh
npm login
pnpm --filter cairndb publish --tag alpha
pnpm --filter @cairndb/react publish --tag alpha
pnpm --filter @cairndb/relay-cloudflare publish --tag alpha
```

`--tag alpha` makes `npm install cairndb@alpha` find it. See what the tags say with `npm dist-tag ls cairndb`: npm also points `latest` at the first version of a new package, so until a stable version exists, `npm install cairndb` gives the alpha too.

If the second publish fails, fix the cause and run it again: `cairndb` alone does no harm.

A package published by hand has no provenance (npm's signed record of the commit and workflow that built it). That needs a workflow that publishes, which does not exist yet.

## 7. Check what was published

In a new, empty folder outside the repository, install the packages as a user would, and run the README's quickstart:

```sh
npm init -y
npm pkg set type=module
npm install cairndb@alpha @cairndb/react@alpha react
```

Then set up a relay's folder, and bundle it without deploying:

```sh
npx @cairndb/relay-cloudflare@alpha setup shop-relay --no-deploy
cd shop-relay
npm install
npm run deploy -- --dry-run
```

Look at the packages' pages on npm: the README shows, and its links work.

## 8. Tag and announce

Before: step 7 passed.

1. Tag the release commit and push the tag, with the version: `git tag -a v<version> -m "<version>" <commit>`, then `git push origin v<version>`. The changelog's next draft starts from this tag.
2. Make a GitHub release from the tag, marked as a pre-release, with the version's section of the changelog. Make its relative links absolute: they do not work there.

## 9. Publish the relay's image

Before: the version's tag is on GitHub, and a maintainer says yes to publishing the image.

1. Run the workflow [`relay-image.yml`](.github/workflows/relay-image.yml) by hand on `main`, with the version and without `publish`. It builds the image for amd64 and arm64 and checks each (`scripts/check-image.sh`). It refuses if the code of `main` is not the version's.
2. Run it again with `publish`. It never replaces a published version. If GitHub answers `denied`, look at "Package creation" in the organisation's package settings: it must allow public packages.
3. Without a login to `ghcr.io`, run `docker run --rm ghcr.io/cairndb/cairndb-relay:<version>`: it says that `CAIRNDB_RELAY_ORIGIN` is missing.
4. Put the new version in the image's name in `relay/server/program/deploy/compose.yaml` and `site/docs/relay/operate.md`, not before: until then, the guides would name an image that does not exist.

## If something is wrong

- **Before step 6:** fix it on `main` and start again from step 1. Nothing is on npm.
- **After step 6:** publish a fixed version with the next number, then mark the broken one: `npm deprecate cairndb@<version> "<what is wrong; use this version instead>"`. Do the same for the other two packages. For a security problem, follow [SECURITY.md](SECURITY.md) as well.
