"""Auditable escrow/UTXO quantum exposure inventory (offline and read-only).

Input is operator-supplied CSV, never a wallet seed, xpriv, or signing key.
Classifications describe public-key visibility; they do NOT measure quantum
attack probability or change consensus.
"""
from __future__ import annotations
import argparse
import csv
import hashlib
import json
from pathlib import Path

KINDS = {"p2pk", "p2pkh", "p2wpkh", "p2sh", "p2wsh", "p2tr", "unknown"}
EXPOSURE = {"p2pk": "at_creation", "p2tr": "at_creation",
            "p2pkh": "at_spend", "p2wpkh": "at_spend",
            "p2sh": "script_dependent", "p2wsh": "script_dependent",
            "unknown": "requires_manual_review"}
REQUIRED = {"utxo_id", "chain", "script_type", "public_key_previously_revealed",
            "key_reused", "recovery_path", "required_signers", "total_signers"}


def classify(row: dict[str, str]) -> dict:
    missing = REQUIRED - row.keys()
    if missing:
        raise ValueError(f"missing columns: {sorted(missing)}")
    kind = row["script_type"].strip().lower()
    if kind not in KINDS:
        raise ValueError("unsupported script type")
    if row["chain"] not in {"bitcoin", "litecoin", "dogecoin"}:
        raise ValueError("unsupported chain")
    def flag(key: str) -> bool:
        if row[key] not in ("true", "false"):
            raise ValueError(f"{key} must be true/false")
        return row[key] == "true"
    disclosed, reused = flag("public_key_previously_revealed"), flag("key_reused")
    threshold, members = int(row["required_signers"]), int(row["total_signers"])
    if threshold < 1 or members < threshold:
        raise ValueError("invalid signing threshold")
    base = EXPOSURE[kind]
    visibility = ("already_revealed" if disclosed else base)
    if reused and not disclosed and base == "at_spend":
        visibility = "reuse_requires_key_history_audit"
    return {
        "utxo_id": row["utxo_id"], "chain": row["chain"], "script_type": kind,
        "visibility": visibility, "key_reused": reused,
        "recovery_path": row["recovery_path"],
        "threshold": [threshold, members],
        "review_priority": "high" if visibility in ("already_revealed", "at_creation",
                         "reuse_requires_key_history_audit") else "manual",
    }


def inventory(csv_path: Path) -> dict:
    with csv_path.open(newline="", encoding="utf-8") as fh:
        rows = [classify(x) for x in csv.DictReader(fh)]
    unique = [x["utxo_id"] for x in rows]
    if not unique or len(set(unique)) != len(unique):
        raise ValueError("nonempty inventory and unique UTXO identifiers required")
    result = {"schema": "tradelayer.quantum_escrow_inventory.v1",
              "inventory_only": True, "rows": sorted(rows, key=lambda x: x["utxo_id"])}
    digest = hashlib.sha256(json.dumps(result, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    return {**result, "sha256": digest}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("csv", type=Path)
    args = ap.parse_args()
    print(json.dumps(inventory(args.csv), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
