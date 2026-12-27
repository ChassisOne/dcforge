# Contributing

Thank you for helping. Bug reports with a small `devcontainer.json` that shows the problem are the most useful contribution. Please say whether the official CLI does the same.

Everyone who takes part agrees to the [Code of Conduct](CODE_OF_CONDUCT.md). Report security problems as described in [SECURITY.md](SECURITY.md), not in an issue.

## What fits

dcforge should behave like the official [Dev Containers CLI](https://github.com/devcontainers/cli). So these are welcome:

- fixes for everything that works there and not here, or differently,
- fixes for bugs of the official CLI, if configurations that work today keep working,
- better messages on stderr, speed, documentation and tests.

Please open an issue before you write a new command or option, or change a default. An issue in the official repository about it helps to decide.

## Build and test

You need Rust 1.81 or newer and a C compiler. Docker is only needed for the tests with containers.

```sh
cargo build
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
tests/smoke.sh target/debug/dcforge
```

CI uses the latest stable Rust for `fmt` and `clippy`. [Testing](docs/testing.md) explains the comparison with the official CLI, and [Architecture](docs/architecture.md) where things are in the code.

## Pull requests

- Keep them to one topic, and say what changes for users.
- Add a test: a unit test in the file you change, a case in `tests/compat` if both CLIs can do it, or a test in `tests/extra` if only dcforge can.
- Don't change stdout or exit codes, unless the official CLI does the same. Intended differences belong in [docs/compatibility.md](docs/compatibility.md#differences).
- Add an entry to [CHANGELOG.md](CHANGELOG.md) if users will notice the change.
- New dependencies need a reason, and a license that `deny.toml` allows. The list of crates and their licenses is made for each release.
- Dependabot only updates `Cargo.lock`, to versions that `Cargo.toml` allows and that work with Rust 1.81. `cargo update --dry-run --verbose` also shows the others, such as a new 0.x version. Those are updated by hand, because the code may have to change.
- Code that is ported from another project needs a compatible license and a note in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Your contribution is licensed under the [MIT License](LICENSE).

## Releases

1. Update `version` in `Cargo.toml`, run `cargo build`, and add a section with the version and date to `CHANGELOG.md`.
2. Run the tests in [docs/testing.md](docs/testing.md), and commit.
3. Tag the commit as `v<version>` and push the tag. `release.yml` builds the programs and creates a draft release.
4. Test an archive of the draft, and publish it.
