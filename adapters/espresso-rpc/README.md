# TradeLayer Espresso Vaults Authenticated Local RPC Adapter (`tl-espresso-rpc/v1`)

**Status: research-only test adapter, UNVERIFIED, not production-qualified.**

This standalone adapter exposes the versioned, Bearer-authenticated TradeLayer Espresso Vaults JSON-RPC 2.0 interface (`tl-espresso-rpc/v1`) without modifying `Cargo.toml`, `Cargo.lock`, or `security/cargo-dependency-policy.toml`.

## Components

- `tl_espresso_engine.rs`: Standalone zero-dependency Rust 1.90 WAL replay engine linked directly against `tradelayer_core::espresso_vault`.
- `server.py`: Loopback-only HTTP/1.1 JSON-RPC 2.0 server (`POST /v1/rpc`) with separate `read` and `operator` Bearer tokens, bounded 64 KiB schemas, exact integer satoshi validation, external co-authorization hook, and explicit rejection of private keys/secrets.
- `client_example.py`: Self-contained authenticated client example exercising the full withdrawal lifecycle.
- `test_espresso_rpc.py`: Black-box integration tests (authentication, schema bounds, 3-participant 2-epoch lifecycle, restart WAL recovery, reorg recovery, Signet read-only blocking, durable conflict quarantine, compatibility vector verification).

## Build and Test

```bash
# 1. Verify frozen zero-dependency policy and build tradelayer-core library
python3 scripts/check_rust_supply_chain.py
cargo build --lib --locked

# 2. Compile standalone Rust engine outside Cargo (warnings denied)
rustc --edition=2021 -D warnings \
  -L dependency=target/debug/deps \
  --extern tradelayer_core=target/debug/libtradelayer_core.rlib \
  adapters/espresso-rpc/tl_espresso_engine.rs \
  -o target/debug/tradelayer-espresso-engine

# 3. Run black-box RPC integration tests and client example
python3 -m unittest discover -s adapters/espresso-rpc -p test_espresso_rpc.py -v
python3 adapters/espresso-rpc/client_example.py
```

On Windows, append `.exe` to the compiled binary path (`target/debug/tradelayer-espresso-engine.exe`).

See `docs/ESPRESSO_VAULTS_RPC.md` for full RPC schemas, legacy naming review, 6-state lifecycle semantics, and one-time PQSB safety boundaries.
