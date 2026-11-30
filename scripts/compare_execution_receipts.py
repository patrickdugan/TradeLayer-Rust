"""Match trading-engine observations from two canonical receipt streams.

No network access or benchmark claims. Takes externally measured JSONL:
{"engine":"...","order_id":"...","submitted_ns":...,"ack_ns":...,
 "settled_ns":... | null,"status":"filled|cancelled|rejected"}.

The caller must control matching workloads/hardware and label the time
source. Acknowledgment latency never stands for consensus settlement.
"""
from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path

VALID = {"filled", "cancelled", "rejected"}


def percentile(values: list[float], rank: float) -> float:
    ordered = sorted(values)
    if not ordered:
        raise ValueError("empty observations")
    index = (len(ordered) - 1) * rank
    low = int(index)
    high = min(low + 1, len(ordered) - 1)
    return ordered[low] + (ordered[high] - ordered[low]) * (index - low)


def compare(rows: list[dict]) -> dict:
    grouped = {}
    identifiers = set()
    for r in rows:
        for key in ("engine", "order_id", "submitted_ns", "ack_ns", "settled_ns", "status"):
            if key not in r:
                raise ValueError(f"missing {key}")
        if r["status"] not in VALID:
            raise ValueError("bad status")
        ident = (r["engine"], r["order_id"])
        if ident in identifiers:
            raise ValueError("duplicate order receipt")
        identifiers.add(ident)
        submit, ack, settled = r["submitted_ns"], r["ack_ns"], r["settled_ns"]
        if not all(type(x) is int and x >= 0 for x in (submit, ack)):
            raise ValueError("invalid timestamps")
        if ack < submit or (settled is not None and (type(settled) is not int or settled < ack)):
            raise ValueError("non-monotone receipt")
        grouped.setdefault(r["engine"], []).append(r)
    if len(grouped) != 2 or any(len(rr) < 2 for rr in grouped.values()):
        raise ValueError("exactly two engines, at least two orders each")
    out = {}
    for engine, rr in sorted(grouped.items()):
        span = max(x["ack_ns"] for x in rr) - min(x["submitted_ns"] for x in rr)
        if span <= 0:
            raise ValueError("zero elapsed window")
        acks = [(x["ack_ns"] - x["submitted_ns"]) / 1000 for x in rr]
        fills = [x for x in rr if x["status"] == "filled"]
        settlement = [(x["settled_ns"] - x["submitted_ns"]) / 1000
                      for x in fills if x["settled_ns"] is not None]
        out[engine] = {
            "orders": len(rr), "acknowledged_per_second": round(len(rr) * 1e9 / span, 3),
            "ack_latency_p50_us": round(statistics.median(acks), 3),
            "ack_latency_p99_us": round(percentile(acks, 0.99), 3),
            "filled": len(fills),
            "rejected": sum(x["status"] == "rejected" for x in rr),
            "cancelled": sum(x["status"] == "cancelled" for x in rr),
            "settlements_observed": len(settlement),
            "settlement_latency_p50_us": (round(statistics.median(settlement), 3)
                                          if settlement else None),
        }
    return {"schema": "tradelayer.engine_matched_receipts.v1",
            "evidence": "input_receipts_only", "engines": out,
            "methodology": "Match hardware/workload/clock before comparing; ack != settlement."}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("jsonl", type=Path)
    args = ap.parse_args()
    rows = [json.loads(s) for s in args.jsonl.read_text().splitlines() if s.strip()]
    print(json.dumps(compare(rows), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
