# Contributing to den-atlas

den-atlas is Den's dataset addon, in Rust: it serves search, browse rows, "more like this" and the billboard from a
memory-mapped store that [den-dataset](https://github.com/oxyc/den-dataset) publishes. The [README](README.md)
documents its routes and settings. Before touching embeddings or the `embed/` package, read [AGENTS.md](AGENTS.md)
and [docs/EMBED-MIGRATION.md](docs/EMBED-MIGRATION.md): vectors from a different engine are not interchangeable
with the published corpus.

## Build and test

You need stable Rust. The store and rail tests read [den-spec](https://github.com/oxyc/den-spec)'s vectors and fail
without them, so check it out and point `DEN_SPEC_DIR` at it. CI (`.github/workflows/ci.yml`) runs:

```sh
git clone https://github.com/oxyc/den-spec ../den-spec
scripts/release-test.sh
scripts/fetch-dataset.test.sh
DEN_SPEC_DIR=../den-spec cargo test --locked --workspace
cargo check --locked -p den-atlas --features embedded-model
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

and checks that the portable crates still build for WASM and tvOS:

```sh
rustup target add wasm32-unknown-unknown aarch64-apple-tvos
cargo check --locked -p den-index -p den-titlesearch --target wasm32-unknown-unknown
cargo check --locked -p den-index -p den-titlesearch --target aarch64-apple-tvos
```

To run it against real data, `scripts/fetch-dataset.sh` downloads and verifies the published dataset (it needs
curl, cosign, python3 and shasum); the README's configuration table lists the settings.

## Conventions

- **Tests never reach the network.** `AppState::for_test` wires offline sources. CI fails if anything but the
  `ENDPOINT` constant names the live JustWatch host.
- **Nothing personal is kept.** A `POST /recommend` body is a household's library: never log or cache it beyond what
  the README documents.
- **Upstream terms bind the answers.** Every TMDB-derived value is audited at the last HTTP boundary (`src/tos.rs`);
  no overviews or other upstream prose leave atlas.
- **`rustfmt.toml` holds the existing style.** Run `cargo fmt --all`.
- **The store format comes from den-spec.** A change to it starts there, as a new version file, never an edit to a
  released one.
- **Do not change `VERSION`.** Releases set it (`scripts/release.sh`).

## Pull requests

- One change per pull request, with a test that fails without it. A ranking change says how it was measured.
- For anything large (a new route family, a scoring change), open an issue first.
- Comments say what the code does and why, not the history of the change.
- Security problems go through [SECURITY.md](SECURITY.md), not an issue.
