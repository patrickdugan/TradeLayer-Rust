"""Fresh greedy Llama inference with receiver-side ID accounting. No prover or payout."""
import argparse
import hashlib
import json
from pathlib import Path
import time

from slot02_meter import deliver, fingerprint


def file_hash(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for data in iter(lambda: f.read(4 * 1024 * 1024), b""):
            h.update(data)
    return h.hexdigest()


def benchmark(root):
    import torch
    import transformers
    from tokenizers import Tokenizer
    from transformers import LlamaForCausalLM

    if not torch.cuda.is_available() or torch.cuda.mem_get_info()[0] < 6 * 2**30:
        raise RuntimeError("requires a CUDA device with at least 6 GiB free")
    torch.cuda.set_per_process_memory_fraction(4.5 * 2**30 / torch.cuda.get_device_properties(0).total_memory)
    assets = {p: file_hash(root / p) for p in ("model.safetensors", "config.json", "tokenizer.json")}
    tokenizer = Tokenizer.from_file(str(root / "tokenizer.json"))
    model = LlamaForCausalLM.from_pretrained(root, local_files_only=True, use_safetensors=True,
                                          dtype=torch.bfloat16, attn_implementation="sdpa").eval().to("cuda")
    eos = model.config.eos_token_id
    info = dict(mode="local CUDA greedy decode, no FlashProve proof", gpu=torch.cuda.get_device_name(),
                torch=str(torch.__version__), transformers=transformers.__version__,
                assets_sha256=assets, dtype="bfloat16", eos_id=eos, layers=model.config.num_hidden_layers,
                vocab_size=model.config.vocab_size, settled_atoms=0, runs=[])
    prompts = ["The capital of France is", "The sequence of square numbers begins with 1, 4, 9,",
               "Una ciudad junto al mar", "A transaction receipt records"]
    for i, prompt in enumerate(prompts):
        prompt_ids = tokenizer.encode(prompt, add_special_tokens=False).ids
        previous = None
        for attempt in range(2):
            limit = (8, 16, 32, 64)[i]
            order = dict(request_id=f"sample-{i}", assets=assets, prompt_ids=prompt_ids,
                         limit=limit, vocab_size=model.config.vocab_size)
            generated = []
            stopped = False

            def decode():
                nonlocal stopped
                with torch.inference_mode():
                    x = torch.tensor([prompt_ids], device="cuda")
                    cache = None
                    for _ in range(limit):
                        out = model(input_ids=x, use_cache=True, past_key_values=cache, logits_to_keep=1)
                        cache = out.past_key_values
                        x = out.logits[:, -1, :].argmax(dim=-1, keepdim=True)
                        token = int(x.item())
                        if token == eos:
                            stopped = True
                            break
                        generated.append(token)
                        yield token

            torch.cuda.synchronize()
            start = time.perf_counter()
            delivery = deliver(decode(), order, retry_first=True)
            elapsed = time.perf_counter() - start
            if (delivery["received_ids"] != generated or delivery["retransmissions"] != 1
                    or delivery["received_count"] != len(generated)):
                raise RuntimeError("stream count or contents disagree")
            if previous is not None and previous != generated:
                raise RuntimeError("greedy rerun mismatch")
            previous = generated
            text = tokenizer.decode(generated, skip_special_tokens=False)
            retokenized = tokenizer.encode(text, add_special_tokens=False).ids
            run = dict(prompt=prompt, attempt=attempt + 1, limit=limit, prompt_count=len(prompt_ids),
                       generated_output_ids=len(generated), received_output_ids=delivery["received_count"],
                       ignored_retry_frames=delivery["retransmissions"], stop="eos excluded" if stopped else "limit",
                       decoded_characters=len(text), reencoded_count=len(retokenized),
                       reencoded_same_ids=retokenized == generated, reply_sha256=fingerprint(generated),
                       transcript_sha256=delivery["transcript_sha256"], elapsed_ms=round(1000 * elapsed, 2))
            info["runs"].append(run)
            print(i, attempt + 1, len(generated), run["received_output_ids"], run["elapsed_ms"], flush=True)
    info["peak_allocated_mib"] = round(torch.cuda.max_memory_allocated() / 2**20, 2)
    info["total_received_including_reruns"] = sum(r["received_output_ids"] for r in info["runs"])
    return info


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("checkpoint", type=Path)
    p.add_argument("output", type=Path)
    args = p.parse_args()
    result = benchmark(args.checkpoint)
    args.output.parent.mkdir(exist_ok=True, parents=True)
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf8", newline="\n")
