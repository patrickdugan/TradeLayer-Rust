#!/usr/bin/env python3
"""Deterministically train and export the pinned tiny quantized autoregressive RNN
`tl-micro-q8-v1` and tokenizer `tl-micro-tok-v1` for TradeLayer TL-WHIR-SERVE-01.

Exact integer inference semantics (`rnn-q8-relu-shr6-argmax-lowtie-v1`):
  - Vocabulary size V = 16, hidden dimension H = 8, shift = 6 (exact floor div 64)
  - Weight bounds (inductively guaranteeing h in [0, 95], |a| <= 5912 < 2^13, |z| <= 6144 < 2^13,
    |z* - z - B| <= 12289 < 2^14, zero wraparound in Goldilocks):
      embed in [-16, 15]^(16x8)
      w_x   in [-16, 15]^(8x8)
      w_h   in [-5,   5]^(8x8)
      b_h   in [-64, 63]^8
      w_o   in [-8,   7]^(16x8)
      b_o   in [-64, 63]^16
  - Initial hidden state h^(0) = [0; 8]
  - Step update for token tau in 0..15:
      a[i] = sum_j w_x[i][j] * embed[tau][j] + sum_j w_h[i][j] * h[j] + b_h[i]
      h_next[i] = max(a[i], 0) // 64   (exact integer floor division)
  - Logits:
      z[v] = sum_j w_o[v][j] * h[j] + b_o[v]
  - Argmax:
      y = argmax_v z[v], breaking ties by smallest token ID v.
  - Stop on <eos> (token ID 1) or max_new_tokens in 1..=4.
"""

from __future__ import annotations

import hashlib
import json
import math
from pathlib import Path
import random
import sys

VOCAB = [
    "<bos>",    # 0
    "<eos>",    # 1
    "btc",      # 2
    "whir",     # 3
    "proof",    # 4
    "verified", # 5
    "escrow",   # 6
    "settle",   # 7
    "tokens",   # 8
    "ok",       # 9
    "reject",   # 10
    "model",    # 11
    "prompt",   # 12
    "output",   # 13
    "rate",     # 14
    "paid",     # 15
]

V = len(VOCAB)
H = 8
SHIFT = 6
SCALE = 1 << SHIFT

# Small domain corpus of TradeLayer settlement sequences (prefill 4 -> generate 1..4 tokens):
# 1) Canonical demo: ["<bos>", "btc", "whir", "proof"] -> ["verified", "escrow", "settle", "paid"]
# 2) EOS at 4th tok: ["<bos>", "model", "prompt", "output"] -> ["verified", "rate", "tokens", "<eos>"]
# 3) EOS at 3rd tok: ["<bos>", "escrow", "rate", "tokens"] -> ["settle", "ok", "<eos>"]
# 4) EOS at 2nd tok: ["<bos>", "reject", "model", "proof"] -> ["reject", "<eos>"]
CORPUS = [
    ([0, 2, 3, 4], [5, 6, 7, 15]),
    ([0, 11, 12, 13], [5, 14, 8, 1]),
    ([0, 6, 14, 8], [7, 9, 1]),
    ([0, 10, 11, 4], [10, 1]),
]


def clamp(x: int, lo: int, hi: int) -> int:
    return lo if x < lo else (hi if x > hi else x)


def quantize_params(params: dict) -> dict:
    return {
        "embed": [[clamp(int(round(v)), -16, 15) for v in row] for row in params["embed"]],
        "w_x": [[clamp(int(round(v)), -16, 15) for v in row] for row in params["w_x"]],
        "w_h": [[clamp(int(round(v)), -5, 5) for v in row] for row in params["w_h"]],
        "b_h": [clamp(int(round(v)), -64, 63) for v in params["b_h"]],
        "w_o": [[clamp(int(round(v)), -8, 7) for v in row] for row in params["w_o"]],
        "b_o": [clamp(int(round(v)), -64, 63) for v in params["b_o"]],
    }


def int_step(q: dict, h: list[int], tok: int) -> list[int]:
    x = q["embed"][tok]
    h_next = [0] * H
    for i in range(H):
        acc = q["b_h"][i]
        for j in range(H):
            acc += q["w_x"][i][j] * x[j] + q["w_h"][i][j] * h[j]
        assert -8191 <= acc <= 8191, f"pre-activation overflow: {acc}"
        h_next[i] = (acc // SCALE) if acc > 0 else 0
        assert 0 <= h_next[i] <= 95, f"hidden state bound exceeded: {h_next[i]}"
    return h_next


def int_logits(q: dict, h: list[int]) -> list[int]:
    out = [0] * V
    for v in range(V):
        acc = q["b_o"][v]
        for j in range(H):
            acc += q["w_o"][v][j] * h[j]
        assert -8191 <= acc <= 8191, f"logit overflow: {acc}"
        out[v] = acc
    return out


def int_argmax_lowtie(logits: list[int]) -> int:
    best_v = 0
    best_val = logits[0]
    for v in range(1, len(logits)):
        if logits[v] > best_val:
            best_val = logits[v]
            best_v = v
    return best_v


def int_generate(q: dict, prompt: list[int], max_new: int = 4) -> tuple[list[int], list[list[int]]]:
    h = [0] * H
    for tok in prompt:
        h = int_step(q, h, tok)
    generated = []
    all_logits = []
    for _ in range(max_new):
        logits = int_logits(q, h)
        all_logits.append(logits)
        y = int_argmax_lowtie(logits)
        generated.append(y)
        if y == 1:  # <eos>
            break
        h = int_step(q, h, y)
    return generated, all_logits


def evaluate_quantized(q: dict) -> tuple[bool, int]:
    all_ok = True
    min_margin = 10**9
    for prompt, expected in CORPUS:
        gen, all_logits = int_generate(q, prompt, max_new=4)
        if gen != expected:
            all_ok = False
        for step_idx, target in enumerate(expected):
            if step_idx >= len(all_logits):
                all_ok = False
                continue
            logits = all_logits[step_idx]
            tv = logits[target]
            runner_up = max(logits[v] for v in range(V) if v != target)
            margin = tv - runner_up
            if margin < min_margin:
                min_margin = margin
            if int_argmax_lowtie(logits) != target:
                all_ok = False
    return all_ok, min_margin


def train_quantized_rnn() -> dict:
    """Straight-through quantized Adam (pure Python stdlib, deterministic seed)."""
    rng = random.Random(20261228)
    params = {
        "embed": [[rng.uniform(-12.0, 12.0) for _ in range(H)] for _ in range(V)],
        "w_x": [[rng.uniform(-10.0, 10.0) for _ in range(H)] for _ in range(H)],
        "w_h": [[rng.uniform(-3.0, 3.0) for _ in range(H)] for _ in range(H)],
        "b_h": [rng.uniform(20.0, 50.0) for _ in range(H)],
        "w_o": [[rng.uniform(-4.0, 4.0) for _ in range(H)] for _ in range(V)],
        "b_o": [rng.uniform(-4.0, 4.0) for _ in range(V)],
    }
    bounds = {
        "embed": (-16.0, 15.0),
        "w_x": (-16.0, 15.0),
        "w_h": (-5.0, 5.0),
        "b_h": (-64.0, 63.0),
        "w_o": (-8.0, 7.0),
        "b_o": (-64.0, 63.0),
    }

    # Adam moments
    def zeros_like(obj):
        if isinstance(obj[0], list):
            return [[0.0] * len(r) for r in obj]
        return [0.0] * len(obj)

    m_acc = {k: zeros_like(v) for k, v in params.items()}
    v_acc = {k: zeros_like(v) for k, v in params.items()}

    best_q = None
    best_margin = -10**9
    beta1, beta2, eps = 0.9, 0.999, 1e-8
    temp = 12.0

    for epoch in range(1, 3001):
        grads = {k: zeros_like(v) for k, v in params.items()}
        # Use exact quantized weights in forward pass after warmup (STE QAT)
        if epoch >= 300:
            q_fwd = quantize_params(params)
            E, WX, WH, BH, WO, BO = (
                q_fwd["embed"],
                q_fwd["w_x"],
                q_fwd["w_h"],
                q_fwd["b_h"],
                q_fwd["w_o"],
                q_fwd["b_o"],
            )
        else:
            E, WX, WH, BH, WO, BO = (
                params["embed"],
                params["w_x"],
                params["w_h"],
                params["b_h"],
                params["w_o"],
                params["b_o"],
            )

        for prompt, targets in CORPUS:
            inputs = list(prompt) + list(targets[:-1])
            hs = [[0.0] * H]
            preacts = []
            for tok in inputs:
                h_prev = hs[-1]
                x = E[tok]
                a = [
                    BH[i]
                    + sum(WX[i][j] * x[j] for j in range(H))
                    + sum(WH[i][j] * h_prev[j] for j in range(H))
                    for i in range(H)
                ]
                if epoch >= 300:
                    h_new = [float(int(val) // SCALE) if val > 0.0 else 0.0 for val in a]
                else:
                    h_new = [(val / SCALE) if val > 0.0 else 0.0 for val in a]
                preacts.append(a)
                hs.append(h_new)

            dh_next = [0.0] * H
            for step in range(len(inputs) - 1, -1, -1):
                dh = list(dh_next)
                decode_idx = step - (len(prompt) - 1)
                if decode_idx >= 0:
                    target = targets[decode_idx]
                    h_cur = hs[step + 1]
                    z = [BO[v] + sum(WO[v][j] * h_cur[j] for j in range(H)) for v in range(V)]
                    max_z = max(z)
                    exps = [math.exp((zv - max_z) / temp) for zv in z]
                    s = sum(exps)
                    probs = [e / s for e in exps]
                    for v in range(V):
                        dz = (probs[v] - (1.0 if v == target else 0.0)) / temp
                        grads["b_o"][v] += dz
                        for j in range(H):
                            grads["w_o"][v][j] += dz * h_cur[j]
                            dh[j] += dz * WO[v][j]

                a = preacts[step]
                h_prev = hs[step]
                tok = inputs[step]
                x = E[tok]
                # Leaky slope 0.05 in backward pass prevents dead quantized ReLUs during QAT
                da = [(dh[i] / SCALE) if a[i] > 0.0 else (0.05 * dh[i] / SCALE) for i in range(H)]
                dh_next = [0.0] * H
                for i in range(H):
                    grads["b_h"][i] += da[i]
                    for j in range(H):
                        grads["w_x"][i][j] += da[i] * x[j]
                        grads["w_h"][i][j] += da[i] * h_prev[j]
                        grads["embed"][tok][j] += da[i] * WX[i][j]
                        dh_next[j] += da[i] * WH[i][j]

        lr_now = 0.25 if epoch < 300 else (0.08 if epoch < 1200 else 0.03)
        b1_corr = 1.0 - beta1**epoch
        b2_corr = 1.0 - beta2**epoch
        for k, (lo, hi) in bounds.items():
            p = params[k]
            g = grads[k]
            m = m_acc[k]
            v = v_acc[k]
            if isinstance(p[0], list):
                for i in range(len(p)):
                    for j in range(len(p[i])):
                        m[i][j] = beta1 * m[i][j] + (1.0 - beta1) * g[i][j]
                        v[i][j] = beta2 * v[i][j] + (1.0 - beta2) * (g[i][j] * g[i][j])
                        mh = m[i][j] / b1_corr
                        vh = v[i][j] / b2_corr
                        p[i][j] = max(lo, min(hi, p[i][j] - lr_now * mh / (math.sqrt(vh) + eps)))
            else:
                for i in range(len(p)):
                    m[i] = beta1 * m[i] + (1.0 - beta1) * g[i]
                    v[i] = beta2 * v[i] + (1.0 - beta2) * (g[i] * g[i])
                    mh = m[i] / b1_corr
                    vh = v[i] / b2_corr
                    p[i] = max(lo, min(hi, p[i] - lr_now * mh / (math.sqrt(vh) + eps)))

        if epoch % 20 == 0 or epoch == 3000:
            q = quantize_params(params)
            ok, margin = evaluate_quantized(q)
            if ok and margin > best_margin:
                best_margin = margin
                best_q = q
                if best_margin >= 60 and epoch >= 500:
                    break

    if best_q is None:
        raise RuntimeError("Failed to converge quantized RNN on training corpus")
    return best_q


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    out_dir = root / "fixtures" / "whir_infer_v1"
    out_dir.mkdir(parents=True, exist_ok=True)

    tok_obj = {
        "schema": "tl-whir-infer-tokenizer-v1",
        "tokenizer_id": "tl-micro-tok-v1",
        "vocab_size": V,
        "bos_token_id": 0,
        "eos_token_id": 1,
        "vocab": VOCAB,
    }
    tok_path = out_dir / "tokenizer_tl_micro_v1.json"
    tok_path.write_text(json.dumps(tok_obj, indent=2) + "\n", encoding="utf-8", newline="\n")

    q = train_quantized_rnn()
    ok, min_margin = evaluate_quantized(q)
    assert ok, "Quantized verification failed"

    model_obj = {
        "schema": "tl-whir-infer-model-v1",
        "model_id": "tl-micro-q8-v1",
        "tokenizer_id": "tl-micro-tok-v1",
        "inference_semantics": "rnn-q8-relu-shr6-argmax-lowtie-v1",
        "vocab_size": V,
        "hidden_dim": H,
        "relu_shift_bits": SHIFT,
        "max_prompt_len": 4,
        "max_gen_len": 4,
        "eos_token_id": 1,
        "training_seed": 20261228,
        "weights": q,
    }
    model_path = out_dir / "model_tl_micro_q8_v1.json"
    model_path.write_text(json.dumps(model_obj, indent=2) + "\n", encoding="utf-8", newline="\n")

    print(f"Exported tokenizer -> {tok_path.relative_to(root)}")
    print(f"Exported model     -> {model_path.relative_to(root)}")
    print(f"Minimum argmax margin across all corpus steps: {min_margin}")
    for prompt, expected in CORPUS:
        gen, logits = int_generate(q, prompt, max_new=4)
        p_txt = [VOCAB[i] for i in prompt]
        g_txt = [VOCAB[i] for i in gen]
        margins = [
            logits[s][gen[s]] - max(logits[s][v] for v in range(V) if v != gen[s])
            for s in range(len(gen))
        ]
        print(f"  prompt={prompt} {p_txt} -> gen={gen} {g_txt} (margins={margins})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
