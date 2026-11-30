import importlib.util
from pathlib import Path
import sys
import pytest

ROOT = Path(__file__).resolve().parents[1]
path = ROOT / "scripts" / "quantum_escrow_inventory.py"
spec = importlib.util.spec_from_file_location("quantum_escrow_inventory", path)
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)


def test_visibility_and_recoverability_annotations():
    data = module.inventory(ROOT / "fixtures" / "quantum_escrow_synthetic.csv")
    assert len(data["rows"]) == 5
    classified = {r["utxo_id"]: r for r in data["rows"]}
    assert classified["fixture-btc-taproot"]["visibility"] == "at_creation"
    assert classified["fixture-btc-segwit"]["visibility"] == "at_spend"
    assert classified["fixture-ltc-keyreuse"]["visibility"] == "already_revealed"
    assert classified["fixture-bitvm"]["visibility"] == "script_dependent"
    assert module.inventory(ROOT / "fixtures" / "quantum_escrow_synthetic.csv") == data


def test_reject_invalid_threshold():
    r = dict(utxo_id="x", chain="bitcoin", script_type="p2tr",
             public_key_previously_revealed="false", key_reused="false",
             recovery_path="refund", required_signers="3", total_signers="2")
    with pytest.raises(ValueError, match="threshold"):
        module.classify(r)
