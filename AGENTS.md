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

`--resync-cmd COMMAND` surveys past divergences. The worker appends the ledger
sequence to `COMMAND` and runs it with `sh -c`. It sends one 64-character
uppercase hex state key per stdin line from the oracle metadata, then closes
stdin. The command must exit zero and return exactly one `KEY HEX` (binary
SLE as hex) or `KEY -` (absent) line per request, in any order. The worker
continues only when the repaired account hash matches the oracle. Divergent
rows include `resynced` or `resync_error`, and the survey summary counts
successful repairs in `resynced`. Survey mode conflicts with `--output-state`.
Repaired rows also include `state_diff`, with up to 200 keys in state-key
order. Entries contain the `ledger_entry_type`, status (`missing`, `extra`,
or `different`), and uppercase SLE hex in `our_sle` and `mainnet_sle` (`null`
for an absent object). `state_diff_truncated: true` marks an exceeded cap.
`state_diff_complete` checks that applying the listed changes reproduces the
oracle account hash.

When canonical replay diverges, the worker can infer ordering salt bits from
the oracle's `TransactionIndex` and retry canonical multi-pass replay. Live
builds know the accepted consensus set hash. Historical ledgers omit unapplied
transactions that can change that hash. Successful recoveries report
`"salt_recovered": true` and increment the summary's `salt_recovered` count.
`--canonical-only` keeps salt recovery and skips direct replay in oracle order.
The summary includes `"canonical_only": true` when enabled. Use
`--no-salt-recovery` to disable salt inference for diagnostics.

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
