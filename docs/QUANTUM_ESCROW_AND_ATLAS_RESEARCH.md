# TL-QINV-01: quantum exposure and escrow recovery inventory

Run `python scripts/quantum_escrow_inventory.py fixtures/quantum_escrow_synthetic.csv`.
The fixture uses **invented UTXO IDs**. The tool reads metadata-only CSV and
never receives seeds, private keys, signatures, or RPC credentials.

P2TR and P2PK outputs have exposed public keys from output creation;
fresh hash-key outputs generally reveal their public keys on spending.
Previously revealed or reused keys need cross-output history review.
P2SH/P2WSH require script-branch review because neither wrapping format
determines the exposed internal signing keys. This inventory identifies
exposure pathways, not compromise probabilities or quantum hardware readiness.

For TradeLayer derivatives, liquidation stays **onchain in the existing
protocol**. Cross-chain risks apply only to explicitly bridged collateral,
independently of derivatives margin settlement.

Keep separate fields for: authorization principal, signing threshold,
recovery script, refund deadline, presigned BitVM/UTXO-Ref paths, independent
FROST/oracle exposure, and migrations requiring new consensus rules.

## ATLAS-comparable benchmarking

Existing TradeLayer matching-server measurement of 126,064 orders/s and
66.4 microseconds p99 refers to a matching workload. An ATLAS internal
1.5M orders/s median 850 microseconds is a vendor-reported figure with
different workload and latency definitions. A valid comparison must report
the same hardware budget, input distribution, order mix, queue depth,
batching, warmup, duration, percentile definitions, chain-commit latency,
failed/canceled orders, and cryptographic settlement verification.

Do not treat an exchange-local matching acknowledgment as Bitcoin-family
settlement finality. Before describing a measured comparison, run the
canonical test against both systems and publish raw receipt timestamps.
