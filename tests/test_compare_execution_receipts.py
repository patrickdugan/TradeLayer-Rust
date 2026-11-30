import importlib.util
from pathlib import Path
import json
import pytest
import sys

ROOT = Path(__file__).resolve().parents[1]
p = ROOT / "scripts" / "compare_execution_receipts.py"
spec = importlib.util.spec_from_file_location("matched_engine", p)
m = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = m
spec.loader.exec_module(m)


def sample():
    return [json.loads(l) for l in (ROOT / "fixtures" / "bench" / "atlas_matched_synthetic.jsonl").read_text().splitlines()]


def test_comparison_reports_independent_latency_types():
    r = m.compare(sample())
    assert r["engines"]["tradelayer"]["ack_latency_p50_us"] == 210
    assert r["engines"]["tradelayer"]["settlement_latency_p50_us"] == 1100
    assert r["engines"]["atlas_simulated"]["rejected"] == 1


def test_invalid_receipts_rejected():
    a = sample()
    a[0]["settled_ns"] = 1
    with pytest.raises(ValueError, match="non-monotone"):
        m.compare(a)
    a = sample()
    a.append(dict(a[0]))
    with pytest.raises(ValueError, match="duplicate"):
        m.compare(a)
