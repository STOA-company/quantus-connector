# Contributing

## Before you open a pull request

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The toolchain is pinned in `rust-toolchain.toml`. Tests need no external network or credentials. Every
broker reply comes from a loopback server.

## Rules that keep orders safe

1. **Read-only stays read-only.** Never add a write method to `Broker<ReadOnly>` or to the read-only
   MCP server. The `compile_fail` doctests must keep failing to compile.
2. **Unknown is not zero.** If a reply is missing a field, contradicts itself or cannot be parsed,
   return `Observed::Unknown` with a reason.
3. **Orders are never retried.** A request with an unclear outcome is recorded as unknown and
   settled by reading the order back.
4. **Hosts are pinned.** A new origin needs an exact allowlist entry and a test for lookalike hosts.
5. **Exact decimals only.** Do not parse money or quantities through `f64`.
6. **No secrets, no real accounts.** Fixtures use synthetic values or published SDK test vectors.

Lints deny `unsafe`, `unwrap`, `expect`, `panic!`, slice indexing and `as` casts across the workspace.

## Adding a venue

Start with reads under `quantus-connector/src/adapters/<venue>/`, add loopback tests for success,
malformed, truncated and contradictory replies, then update the table in both README files.

New dependencies need a reason in the pull request and a license accepted by `deny.toml`.

## License

Unless you state otherwise, any contribution you intentionally submit is dual licensed under
MIT OR Apache-2.0, without additional terms.
