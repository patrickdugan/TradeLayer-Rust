# RegVM-08 Adapter for TradeLayer-Rust

Candidate soft-fork settlement adapter and differential verification harness propagating **REGVM-08** (TradeLayer atomic spot exchange, ledger reserve conservation, fail-closed PnL rounding solvency, recursive `TLR_PROTOCOL_STATE_V1` state-root rollover, and permissionless solvency fraud proofs) into `TradeLayer-Rust`.

- **Zero Rust Supply-Chain Impact:** Pure Python stdlib differential adapter (`test_regvm08_adapter.py`); preserves `tradelayer-core`'s zero-third-party-crate invariant and all `executable-contract` specification files untouched.
- **Pinned RegScript Upstream:** `JeremyRubin/regscript@ed47cbc31d41388149563d86713e9a997f738e2d`
- **Shared RegVM Suite:** `patrickdugan/jurassic-bitcoin` (`research/regvm-suite-20261209`, `research/regvm-08`, `research/regvm-report`)

## Measured RegVM-08 Native RegScript Footprint

| Settlement Program | Program B | Tx vB | Charged Work | Differential Match vs `TradeLayer-Rust` |
|---|---:|---:|---:|:---:|
| Atomic Type 5 Spot Exchange (`buy_offer*sell_offer >= sell_want*buy_want` + ceiling maker price) | 443 | 292 | 239 | 7/7 exact match |
| Recursive `TLR_PROTOCOL_STATE_V1` State-Root Rollover (`available + escrow + pending == supply`, `residual == 0`) | 623 | 305 | 345 | 5/5 exact match |
| Permissionless Solvency Fraud-Proof Slash Leaf | 271 | 235 | 145 | 2/2 exact match |

## Run Adapter & Rust Reference Verification

```sh
python3 -m unittest discover -s research/regvm-08-adapter -v
cargo test --test spot_exchange --test ledger_invariants
```
