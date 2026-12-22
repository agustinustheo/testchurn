# testchurn

[![CI](https://github.com/agustinustheo/testchurn/actions/workflows/ci.yml/badge.svg)](https://github.com/agustinustheo/testchurn/actions/workflows/ci.yml)

Reads a repository's Git history and warns about JavaScript and TypeScript tests that probably check implementation details.

> **Experimental.** The rules, text output, and `--json` format may change in any version. It is not on crates.io or npm. A warning is a hint to read a test, never proof that it is bad.

A good test stays the same while the code under it changes. For each commit that changed a source file, `testchurn` looks at what happened to the test of that file. If old test cases repeatedly needed different mocks, fakes, constructor arguments, or mock-call checks, the test follows the code rather than its behavior.

## Example

Excerpt from a run on the public Immich repository (commit `cf4d7b44e`):

```text
$ testchurn
server/src/services/media.service.spec.ts
  Reworked in 66 of 127 source changes (52%). 337 of 370 checks look at mock calls.
    0c7cb49ab fix(server): handle colour interpretation in native core (#34279)
              mock-call check: expect(mocks.media.decodeImage).toHaveBeenCalledWith(asse... and 3 more
    c687f0956 fix(server): limit webp full-size images to 16383 px (#34009)
              mock-call check: expect(mocks.media.generateThumbnail).toHaveBeenCalledWit... and 4 more
    78db80b2a feat(server): use libvips directly for HDR previews (#33735)
              mock-call check: expect(mocks.media.decodeImage).toHaveBeenCalledWith(asse... and 63 more

...

server/src/services/album.service.spec.ts
  Reworked in 39 of 81 source changes (48%). 154 of 226 checks look at mock calls.
    2a4e876ec perf(server): stop loading every album asset to build album respons...
              mock-call check: expect(mocks.album.getById).toHaveBeenCalledWith(album.id... and 3 more
    ee4bd3f83 feat: add album asset event handling (#29008)
              mock-call check: expect(mocks.event.emit).toHaveBeenCalledWith('AlbumUpdat... and 2 more
    84dff19ca fix: unauthorized album owner update (#29883)
              setup: mocks.album.getById.mockResolvedValue(getForAlbum(album))

...

400 tests: 27 probably check implementation details, 169 held steady, 200 have too little history, 4 have no known source file.
"Reworked" means that old test cases needed other mocks, fakes, constructor arguments or mock-call checks.
History cannot tell a refactor from a real change in behavior, so read a test before you change it.
```

## Install

`testchurn` needs `git` on `PATH`. It reads committed files directly from Git, so it needs no install, build, or config in the checked repository.

Two ways to install:

- **Prebuilt binaries** from [GitHub Releases](https://github.com/agustinustheo/testchurn/releases). Each release provides `testchurn-<target>.tar.gz` (containing only the `testchurn` binary) and a matching `.sha256` file for:
  - `x86_64-unknown-linux-musl`
  - `aarch64-unknown-linux-musl`
  - `x86_64-apple-darwin`
  - `aarch64-apple-darwin`

  There is no Windows build.
- **With Cargo** (Rust 1.98 or newer):
  ```sh
  cargo install --git https://github.com/agustinustheo/testchurn --tag v0.1.0
  ```

## Usage

```text
Usage: testchurn [options] [revision]

  revision       Commit or branch to check (default: HEAD)
  --base <ref>   Check only the tests that changed since <ref>, for a pull request
  --json         Print all tests and numbers as JSON
  --fail         Exit with code 1 if there are warnings
  --help, --version

Exit codes: 0 done, 1 warnings with --fail, 2 error.
```

The text report lists up to 20 warned tests, worst first, with up to 3 reworked commits each. Use `--json` to see all tests. Without `--fail`, warnings do not change the exit code.

## GitHub Actions

In a workflow that runs on `pull_request`:

```yaml
- uses: actions/checkout@v7
  with:
    fetch-depth: 0        # testchurn needs the whole history
    submodules: recursive # only if your tests import code from submodules
- name: testchurn
  env:
    BASE: ${{ github.base_ref }}
  run: |
    curl -fsSL https://github.com/agustinustheo/testchurn/releases/download/v0.1.0/testchurn-x86_64-unknown-linux-musl.tar.gz | tar xz
    ./testchurn --base "origin/$BASE"
```

`--base` checks only the tests that the pull request changed. Without `--fail`, this step only prints a report. Add `--fail` to fail the job when there are warnings.

## How verdicts work

A test gets a warning if all of these are true:

- The code under test changed in at least 5 commits while the test existed.
- At least 2 of those commits, and at least 20%, reworked old test cases.
- At least 10% of the checks in the test look at mock calls (and at least one does), such as `toHaveBeenCalledWith`.

A commit *reworks* a test if it changes or deletes a mock-call check of an old case, or if old cases need other mocks, fakes or constructor arguments. New mocks count only when the commit adds no test cases and no checks, and changes no expected values: then the old cases needed them to keep passing.

These do not count:

- new test cases, and the mocks that come with them
- formatting, comments, imports, types, renames, and moved files
- changed expected values, because these often reflect a real change in behavior (`--json` still shows them)
- commits with more than 30 code files, because files in them change together by chance

The code under test is the imported file with the same name as the test, or else all non-mocked, non-support files that the test imports. Imports are followed through `tsconfig` paths, workspace packages, and re-exports. A commit counts once per test, so a wide test is not blamed once for each file it imports.

The limits of 5 changes and 30 files come from [code-maat](https://github.com/adamtornhill/code-maat).

## JSON output

`--json` prints `{ "warnings": <number>, "tests": [...] }` with tests sorted worst first. Each test object contains:

- `path`: test file path
- `verdict`: `"warn"`, `"ok"`, `"not-enough-data"`, or `"no-source-found"`
- `sources`: resolved source files under test
- `sourceChanges`: number of commits that changed the code under test
- `reworked`: number of those commits that reworked the test
- `checks`: total checks in the test
- `mockCallChecks`: checks that look at mock calls
- `commits`: source-change commits, newest first, each with:
  - `hash`, `subject`
  - `changedCallChecks`: changed or deleted mock-call checks
  - `changedSetup`: changed, deleted, or newly required mocks, fakes, or constructor calls
  - `changedExpectedValues`: other changed or deleted checks, including all checks of deleted cases; reported for context, not counted toward a warning
  - `newCases`: number of new test cases added in the commit

## Limits

- History cannot tell a refactor from a real change in behavior. A warning means "read this test", not "delete it".
- "Held steady" means the test did not need rework. It does not mean the test is good.
- A new test has too little history for an answer.
- A squash merge (and any merge commit on first-parent history) hides which edits belong together.
- A test file with broken syntax is skipped with a message; historical versions or source files with broken syntax are skipped without a message.
- It reads JavaScript, TypeScript, `.vue`, and `.svelte` files. Test files in other languages are ignored, and JS/TS tests whose code under test is in another language have no known source file.
- Path aliases come from `tsconfig` files, and from a Vite, Vitest, or Docusaurus config if the alias is a plain path such as `resolve(__dirname, 'src')`. The config does not run, so computed aliases are unknown.
- Code in a Git submodule is read only if the submodule is checked out (`submodules: recursive` in `actions/checkout`). Tests inside a submodule are not reported; run `testchurn` in the submodule instead.

## How parsing was checked

The parser, resolver, and extractor were checked against an independent extractor built on [TSRS](https://github.com/oxc-project/tsrs) (the Rust port of the TypeScript compiler), the TypeScript compiler, Node's resolver, Vite's resolver, and the official Vue and Svelte parsers on Vite, TanStack Query, NestJS, Directus, and Immich:

- On those five repositories, `testchurn` found 64,924 of the 64,937 test checks that the reference found (99.98%).
- Every version of every code file on the first-parent history parses, except files that are not valid code (committed merge conflicts, syntax errors, deliberately broken fixtures) and symlinks.
- On 10,949 sampled edits of source files, it agreed with TypeScript on whether the code really changed in 99.7%. Most differences are edits such as `65500` to `65_500`, which do not change the code.

## Build from source

The Rust toolchain is pinned in `rust-toolchain.toml`.

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

`testchurn` is a native binary, because WebAssembly in Node.js cannot start Git and has no threads by default. A native binary starts Git itself and reads and parses files on all cores.

## License

MIT. See [LICENSE](LICENSE).
