#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

OUT_DIR="${OUT_DIR:-$(pwd)/bin}"
export TMPDIR="${TMPDIR:-/dev/shm/tl-pqsb-tmp}"
export CUDA_CACHE_PATH="${CUDA_CACHE_PATH:-/dev/shm/tl-cuda-cache}"
mkdir -p "$OUT_DIR" "$TMPDIR" "$CUDA_CACHE_PATH"

if command -v nvcc >/dev/null 2>&1 || [ -x /usr/local/cuda/bin/nvcc ]; then
    NVCC="${NVCC:-$(command -v nvcc || echo /usr/local/cuda/bin/nvcc)}"
    echo "Building CUDA PTX-JIT binary (optimal on Blackwell RTX 50-series)..."
    "$NVCC" -O3 -std=c++17 -o "$OUT_DIR/pqsb_legacy_solver" pqsb_legacy_solver.cu
    echo "Built: $OUT_DIR/pqsb_legacy_solver"
else
    echo "nvcc not found; skipping CUDA build."
fi

echo "Building CPU reference binary..."
g++ -O3 -std=c++17 -x c++ -DTL_PQSB_CPU_ONLY -o "$OUT_DIR/pqsb_legacy_cpu" pqsb_legacy_solver.cu
echo "Built: $OUT_DIR/pqsb_legacy_cpu"
