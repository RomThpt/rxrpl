# rxrpl contributor notes

## Purpose

`rxrpl` is a Rust implementation of an XRP Ledger node and validator. Protocol
behaviour and binary output must match `rippled`; goXRPL and other clients are
useful comparison points but are not protocol authorities.

## Build and test

Use Rust 1.88 or newer for the current workspace lockfile. Full workspace tests
also require `protoc` on `PATH` or `PROTOC` set to its executable.

```sh
cargo build --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The replay executable belongs to `rxrpl-cli`, while `rxrpl` is a library:

```sh
cargo build --release -p rxrpl-cli --bin rxrpl
```

Tests that contact a full-history node are ignored by default. Run them only
with an explicit oracle endpoint:

```sh
RXRPL_PLAY_FORWARD_RPC=http://host:5005 \
  cargo test -p rxrpl-node --lib play_forward -- --ignored --nocapture
```

The segment replay interface used by `xrpl-state-compare` is:

```sh
rxrpl replay-segment \
  --state checkpoint.pack \
  --ledgers ledger.pack \
  --checkpoint PARENT \
  --start START --end END \
  --output-state resume.pack
```

`PARENT + 1` must equal `START`. It emits one JSON object for every ledger in
the exact inclusive range `START..=END`, followed by one summary object. Logs
and diagnostics must stay on stderr so consumers can parse stdout as JSON Lines.
`--output-state` is optional; it atomically writes the last state reached as an
XSCP checkpoint. The worker stops on state, drops, or failed-transaction
divergence, but can continue after a transaction or ledger hash mismatch.
`--compact` omits transaction metadata on ledgers whose three hashes and drops
match; it retains metadata on divergent ledgers. A zero exit code only means
the command ran: verify all four match flags and `failed == 0` for every ledger.

## Offline transaction scenarios

Use the `rippled-2.6.2` directory from XRPL-Commons/xrpl-test at
`2acf16e6ef7420fc93aa0e87f6a28e99ca6ee69c` with Git LFS objects present.

```sh
cargo test -p rxrpl-node --example xrpl_test
cargo run --release -p rxrpl-node --example xrpl_test -- \
  --full /path/to/xrpl-test/rippled-2.6.2 > report.jsonl
```

Omit `--full` for one JSON file or a suite directory. The runner replays
dependencies, checks each signed blob against its TER and recorded account
fields, and stops each file at the first discrepancy. Steps are one-based.
`checked` counts matching transactions in that file, excluding prerequisites.
The final line summarizes all files. A full pass requires exactly 1,518 files
and a passing result for every file. Empty and setup-only files cannot prove
transaction parity and are reported separately. An unresolved LFS pointer,
unsupported setup operation or failed dependency also fails the command.

The runner synthesizes unsigned funding and trust operations. These can
produce different ledger hashes and derived pseudo-account addresses.
Investigate setup and dependencies before attributing a mismatch to a handler.

## Standalone genesis

For a fresh ledger, run `rxrpl --config local.toml run --mode standalone`
with exact amendment names from `FeatureRegistry` in `local.toml`.

```toml
[genesis]
standalone_amendments = ["Batch", "Credentials", "DID"]
```

The list replaces the stock 28 IDs. Omit the key to keep the default or use
`[]` for no active IDs with the usual fee settings. IDs are sorted and
deduplicated. Check the enabled IDs with the `feature` RPC. The separate
`[amendments]` section controls voting. Unknown names (including `all`),
network or reporting mode, and `network.genesis_amendments_disabled = true`
are incompatible with an explicit list. This setting never edits saved ledgers.

## Protocol conventions

- Treat the matching `rippled` implementation and ledger-era amendments as the
  source of truth for serialization, rounding, metadata, result codes, and
  state transitions.
- Preserve canonical field ordering and exact integer/decimal arithmetic. Do
  not introduce floating-point math into consensus-critical paths.
- Gate historical behaviour by amendments or ledger era; a modern fix must not
  silently change replay of older ledgers.
- A byte-exact claim requires matching account, transaction and ledger hashes,
  total coins, and transaction metadata. Self-consistency tests are not an
  external oracle.
- Never skip an undecodable or failed transaction while reporting a replay as
  faithful.

## Change workflow

- Use short `feature/*`, `fix/*`, `refactor/*`, or `test/*` branches based on
  `main` and keep each protocol cause in an atomic commit.
- Commit subjects follow `type(scope): imperative description` and stay below
  72 characters.
- Add a focused regression test for the first divergent ledger or wire vector,
  then run format, Clippy, and the workspace tests before opening a PR.
- Keep oracle and interoperability fixes in separate repositories and PRs.
- Do not overwrite unrelated local changes or generated analysis directories.

## Important traps

- `cargo test --workspace` does not run live mainnet replay oracles.
- Replay after the first state divergence is contaminated unless the worker
  restarts from a trusted checkpoint or explicitly stops at that divergence.
- The transaction-set SHAMap root controls canonical application order and is
  distinct from the closed ledger transaction root containing metadata.
- Historical fee, reserve, directory ordering, close-time, and arithmetic rules
  must be derived from ledger state and amendments, not current defaults.
- OfferCreate filters its initial direct and XRP-bridge strands with multipath
  AMM quotes before reducing the active strand count; a later single-strand
  pass may use different AMM pricing.
- After an offer is exhausted, the next out-of-quality book page may contain
  offers that became unfunded. Reap those without deleting funded self offers
  whose price is beyond the taker's limit.
- The local Hive and Confluence checkouts may contain unrelated uncommitted
  client adapters; use clean worktrees and never discard those changes.
