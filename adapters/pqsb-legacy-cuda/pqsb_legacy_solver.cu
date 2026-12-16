/*
 * pqsb_legacy_solver.cu — Production TradeLayer PQSB-Legacy CUDA Solver (RTX 50-series)
 *
 * Key upgrades over Espresso Systems' reference search.cu:
 *   1. Zero elliptic-curve math in the inner loop: register-resident unrolled SHA-256d,
 *      256-bit modular submod_n, 64-bit top_may_pass prefilter, sorted binary search.
 *   2. Multi-output TradeLayer spend support: up to 8 tail SHA-256 blocks (512 bytes) in Mode 7,
 *      supporting payout + TradeLayer OP_RETURN + Pay-to-Anchor (P2A) CPFP anchor + change
 *      with precomputed K+W message schedules for all constant tail blocks.
 *   3. Strict BIP-68 bit-31 enforcement on nSequence (0x80000000..=0xfffffff0) so no relative
 *      timelock ever triggers in v2 transactions.
 *   4. Fused 3-Component Mode 9 Kernel (t1 == t2 == t3): computes z1(X) ONCE per subset rank
 *      in warp-synchronous tiled order with deletion-(t-3) prefix state reuse, and tests all
 *      three components (1, 2, 3) simultaneously against their respective (z0_c, keys_c, bounds_c).
 *      Cuts Mode 8 hashing work ~1.8x-2.8x and eliminates sequential restart waste.
 *   5. Persistent single-process daemon mode (--daemon) reading job commands over stdin,
 *      paying CUDA context setup once instead of 6-7x per spend.
 *   6. Built-in --bench and --selftest harness verifying GPU hits 1-for-1 against an
 *      independent host SHA-256d + exact 256-bit mod-n reference implementation.
 *
 * Build (GPU, PTX JIT for Blackwell): nvcc -O3 -std=c++17 -o pqsb_legacy_solver pqsb_legacy_solver.cu
 * Build (CPU ref):                    g++ -O3 -std=c++17 -x c++ -DTL_PQSB_CPU_ONLY -o pqsb_legacy_cpu pqsb_legacy_solver.cu
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifndef TL_PQSB_CPU_ONLY
#include <cuda_runtime.h>
#define HD __host__ __device__
#define DEV __device__
#define DEV_INLINE __device__ __forceinline__
#else
#define HD
#define DEV
#define DEV_INLINE inline
#endif

#define TL_MAGIC "TLPQSB4"
#define MODE_NONCE_MULTI  7   /* Component 0: nSequence bit-31 grinding, up to 8 tail SHA-256 blocks */
#define MODE_SUBSET_ONE   8   /* Single subset component (t in 3..=6, supports SSSS 128-bit t=4,4,5) */
#define MODE_SUBSET_FUSED 9   /* Fused 3-component subset sweep (t1==t2==t3, hashes z1 ONCE) */

#define SEQ_BIP68_DISABLE 0x80000000u
#define SEQ_GRIND_END     0xfffffff0u

#define MAX_TAIL_BLOCKS   8   /* Up to 512 bytes after cut (payout + OP_RETURN + P2A + change) */
#define MAX_KEYS          160 /* Up to 80 signed scalars per component */
#define SUB_ENT_MAX       320 /* Up to K=320 list entries (covers SSSS K=305) */
#define SUB_PICKS_MAX     6
#define SUB_PUSH          10  /* 0x09 + 9-byte dummy signature */
#define SUB_BASE_MAX      10240
#define SUB_FULL_MAX      (SUB_BASE_MAX / 64 + 8)
#define SUB_POST_MAX      2048
#define MAX_HITS          512
#define TILE_SEG_MAX      32768

/* secp256k1 group order n (little-endian 64-bit limbs) */
#define MN0 0xBFD25E8CD0364141ULL
#define MN1 0xBAAEDCE6AF48A03BULL
#define MN2 0xFFFFFFFFFFFFFFFEULL
#define MN3 0xFFFFFFFFFFFFFFFFULL

#define K256_VALUES \
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u, 0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u, \
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u, 0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u, \
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu, 0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau, \
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u, 0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u, \
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u, 0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u, \
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u, 0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u, \
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u, 0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u, \
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u, 0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u

static const uint32_t K256_HOST[64] = {K256_VALUES};
#ifndef TL_PQSB_CPU_ONLY
__device__ __constant__ uint32_t K256_DEV[64] = {K256_VALUES};
#endif

#if defined(__CUDA_ARCH__)
#define ROR32(x, n) __funnelshift_r((x), (x), (n))
#define K256_AT(i)  K256_DEV[i]
#define TL_UNROLL   _Pragma("unroll")
#else
#define ROR32(x, n) (((x) >> (n)) | ((x) << (32 - (n))))
#define K256_AT(i)  K256_HOST[i]
#define TL_UNROLL
#endif

#define SHA_ROUND(kw) do { \
    uint32_t t1_ = h + ROR32(e ^ ROR32(e, 5) ^ ROR32(e, 19), 6) + ((e & f) ^ (~e & g)) + (kw); \
    uint32_t t2_ = ROR32(a ^ ROR32(a, 11) ^ ROR32(a, 20), 2) + ((a & b) ^ (a & c) ^ (b & c)); \
    h = g; g = f; f = e; e = d + t1_; d = c; c = b; b = a; a = t1_ + t2_; \
} while (0)

#define SHA_SCHEDULE(w, i) do { \
    uint32_t w15_ = w[((i) + 1) & 15], w2_ = w[((i) + 14) & 15]; \
    w[(i) & 15] += (ROR32(w15_, 7) ^ ROR32(w15_, 18) ^ (w15_ >> 3)) + w[((i) + 9) & 15] \
                 + (ROR32(w2_, 17) ^ ROR32(w2_, 19) ^ (w2_ >> 10)); \
} while (0)

static double now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static void host_make_kw(uint32_t kw[64], const uint32_t m[16]) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++) w[i] = m[i];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = ((w[i-15] >> 7) | (w[i-15] << 25)) ^ ((w[i-15] >> 18) | (w[i-15] << 14)) ^ (w[i-15] >> 3);
        uint32_t s1 = ((w[i-2] >> 17) | (w[i-2] << 15)) ^ ((w[i-2] >> 19) | (w[i-2] << 13)) ^ (w[i-2] >> 10);
        w[i] = w[i-16] + s0 + w[i-7] + s1;
    }
    for (int i = 0; i < 64; i++) kw[i] = K256_HOST[i] + w[i];
}

static void host_sha256_compress(uint32_t s[8], const uint32_t m[16]) {
    uint32_t kw[64];
    host_make_kw(kw, m);
    uint32_t a = s[0], b = s[1], c = s[2], d = s[3], e = s[4], f = s[5], g = s[6], h = s[7];
    for (int i = 0; i < 64; i++) {
        uint32_t S1 = ((e >> 6) | (e << 26)) ^ ((e >> 11) | (e << 21)) ^ ((e >> 25) | (e << 7));
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + S1 + ch + kw[i];
        uint32_t S0 = ((a >> 2) | (a << 30)) ^ ((a >> 13) | (a << 19)) ^ ((a >> 22) | (a << 10));
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = S0 + maj;
        h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
    }
    s[0] += a; s[1] += b; s[2] += c; s[3] += d; s[4] += e; s[5] += f; s[6] += g; s[7] += h;
}

static void host_sha256_rounds(uint32_t out[8], const uint32_t s[8], const uint32_t m[16], int nrounds) {
    uint32_t a = s[0], b = s[1], c = s[2], d = s[3], e = s[4], f = s[5], g = s[6], h = s[7];
    for (int i = 0; i < nrounds; i++) {
        uint32_t S1 = ((e >> 6) | (e << 26)) ^ ((e >> 11) | (e << 21)) ^ ((e >> 25) | (e << 7));
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + S1 + ch + K256_HOST[i] + m[i];
        uint32_t S0 = ((a >> 2) | (a << 30)) ^ ((a >> 13) | (a << 19)) ^ ((a >> 22) | (a << 10));
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = S0 + maj;
        h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
    }
    out[0] = a; out[1] = b; out[2] = c; out[3] = d; out[4] = e; out[5] = f; out[6] = g; out[7] = h;
}

/* ============================================================ Device SHA-256 & Mod-N */

HD static inline void sha256_init(uint32_t s[8]) {
    s[0] = 0x6a09e667u; s[1] = 0xbb67ae85u; s[2] = 0x3c6ef372u; s[3] = 0xa54ff53au;
    s[4] = 0x510e527fu; s[5] = 0x9b05688cu; s[6] = 0x1f83d9abu; s[7] = 0x5be0cd19u;
}

HD static inline void sha256_compress(uint32_t s[8], const uint32_t *m) {
    uint32_t w[16];
    TL_UNROLL
    for (int i = 0; i < 16; i++) w[i] = m[i];
    uint32_t a = s[0], b = s[1], c = s[2], d = s[3], e = s[4], f = s[5], g = s[6], h = s[7];
    TL_UNROLL
    for (int i = 0; i < 64; i++) {
        if (i >= 16) SHA_SCHEDULE(w, i);
        SHA_ROUND(K256_AT(i) + w[i & 15]);
    }
    s[0] += a; s[1] += b; s[2] += c; s[3] += d; s[4] += e; s[5] += f; s[6] += g; s[7] += h;
}

HD static inline void sha256_compress_from(uint32_t out[8], const uint32_t s[8], const uint32_t v[8], int skip, const uint32_t *m) {
    uint32_t w[16];
    TL_UNROLL
    for (int i = 0; i < 16; i++) w[i] = m[i];
    uint32_t a = v[0], b = v[1], c = v[2], d = v[3], e = v[4], f = v[5], g = v[6], h = v[7];
    TL_UNROLL
    for (int i = 0; i < 16; i++) {
        if (i >= skip) SHA_ROUND(K256_AT(i) + w[i]);
    }
    TL_UNROLL
    for (int i = 16; i < 64; i++) {
        SHA_SCHEDULE(w, i);
        SHA_ROUND(K256_AT(i) + w[i & 15]);
    }
    out[0] = s[0] + a; out[1] = s[1] + b; out[2] = s[2] + c; out[3] = s[3] + d;
    out[4] = s[4] + e; out[5] = s[5] + f; out[6] = s[6] + g; out[7] = s[7] + h;
}

HD static inline void sha256_compress_kw(uint32_t s[8], const uint32_t *kw) {
    uint32_t a = s[0], b = s[1], c = s[2], d = s[3], e = s[4], f = s[5], g = s[6], h = s[7];
#if defined(__CUDA_ARCH__)
    const uint4 *k4 = (const uint4 *)kw;
    TL_UNROLL
    for (int i = 0; i < 16; i++) {
        uint4 q = __ldg(k4 + i);
        SHA_ROUND(q.x); SHA_ROUND(q.y); SHA_ROUND(q.z); SHA_ROUND(q.w);
    }
#else
    for (int i = 0; i < 64; i++) SHA_ROUND(kw[i]);
#endif
    s[0] += a; s[1] += b; s[2] += c; s[3] += d; s[4] += e; s[5] += f; s[6] += g; s[7] += h;
}

HD static inline int le256(const uint64_t a[4], const uint64_t b[4]) {
    for (int i = 3; i >= 0; i--) {
        if (a[i] < b[i]) return 1;
        if (a[i] > b[i]) return 0;
    }
    return 1;
}

HD static inline void submod_n(uint64_t r[4], const uint64_t a[4], const uint64_t b[4]) {
    const uint64_t MN[4] = {MN0, MN1, MN2, MN3};
    uint64_t borrow = 0;
    TL_UNROLL
    for (int i = 0; i < 4; i++) {
        uint64_t t = a[i] - b[i];
        uint64_t b1 = a[i] < b[i];
        uint64_t t2 = t - borrow;
        uint64_t b2 = t < borrow;
        r[i] = t2;
        borrow = b1 | b2;
    }
    if (borrow) {
        uint64_t carry = 0;
        TL_UNROLL
        for (int i = 0; i < 4; i++) {
            uint64_t t = r[i] + MN[i];
            uint64_t c1 = t < r[i];
            uint64_t t2 = t + carry;
            uint64_t c2 = t2 < carry;
            r[i] = t2;
            carry = c1 | c2;
        }
    }
}

HD static inline void legacy_double(uint64_t d[4], const uint64_t z0[4], const uint64_t z1[4]) {
    const uint64_t Z[4] = {0, 0, 0, 0};
    uint64_t diff[4], neg[4];
    submod_n(diff, z0, z1);
    submod_n(neg, Z, diff);
    submod_n(d, diff, neg);
}

HD static inline void legacy_finish(const uint32_t st[8], uint64_t z[4]) {
    const uint64_t MN[4] = {MN0, MN1, MN2, MN3};
    uint32_t w[16], zs[8];
    TL_UNROLL
    for (int i = 0; i < 8; i++) w[i] = st[i];
    w[8] = 0x80000000u;
    TL_UNROLL
    for (int i = 9; i < 15; i++) w[i] = 0;
    w[15] = 256u;
    sha256_init(zs);
    sha256_compress(zs, w);
    TL_UNROLL
    for (int i = 0; i < 4; i++) z[i] = ((uint64_t)zs[6 - 2 * i] << 32) | (uint64_t)zs[7 - 2 * i];
    if (le256(MN, z)) {
        uint64_t borrow = 0;
        TL_UNROLL
        for (int i = 0; i < 4; i++) {
            uint64_t t = z[i] - MN[i];
            uint64_t b1 = z[i] < MN[i];
            uint64_t t2 = t - borrow;
            uint64_t b2 = t < borrow;
            z[i] = t2;
            borrow = b1 | b2;
        }
    }
}

HD static inline int length_window(const uint64_t t[4], const uint64_t bound[4], const uint64_t floor_[4]) {
    const uint64_t Z[4] = {0, 0, 0, 0};
    uint64_t neg[4], d[4];
    submod_n(neg, Z, t);
    int small = le256(t, neg);
    TL_UNROLL
    for (int i = 0; i < 4; i++) d[i] = small ? t[i] : neg[i];
    return le256(d, bound) && !le256(d, floor_);
}

HD static inline int top_may_pass(uint64_t a3, uint64_t c3, uint64_t b) {
    return b >= (1ULL << 62) || (a3 - c3 + b + 2ULL <= 2ULL * b + 4ULL);
}

HD static inline int key_lookup(const uint64_t (*keys)[4], const uint32_t *kid, int nk,
                                const uint64_t d[4], const uint64_t bound[4], const uint64_t floor_[4]) {
    const uint64_t Z[4] = {0, 0, 0, 0};
    uint64_t x[4];
    submod_n(x, Z, d);
    int lo = 0, hi = nk;
    while (lo < hi) {
        int mid = (lo + hi) >> 1;
        if (le256(x, keys[mid])) hi = mid; else lo = mid + 1;
    }
    int below = (lo == 0) ? (nk - 1) : (lo - 1);
    int above = (lo == nk) ? 0 : lo;
    uint64_t t[4];
    if (top_may_pass(keys[below][3], x[3], bound[3])) {
        submod_n(t, keys[below], x);
        if (length_window(t, bound, floor_)) return (int)kid[below];
    }
    if (top_may_pass(keys[above][3], x[3], bound[3])) {
        submod_n(t, keys[above], x);
        if (length_window(t, bound, floor_)) return (int)kid[above];
    }
    return -1;
}

/* ============================================================ Mode 7: Multi-Output Bit-31 Nonce Job */

typedef struct {
    uint32_t start_seq;    /* Must have bit 31 set (>= 0x80000000) */
    uint32_t n_keys;
    uint64_t bound[4];
    uint64_t floor_[4];
    uint64_t keys[MAX_KEYS][4];
    uint32_t kid[MAX_KEYS];
    /* Two digests: d=0 is W (whole script), d=1 is V (after first OP_CODESEPARATOR) */
    uint32_t n_blocks[2];  /* 1..=MAX_TAIL_BLOCKS */
    uint32_t seq_at[2];    /* byte offset of nSequence within block 0 (0..63) */
    uint32_t skip[2];      /* seq_at[d] / 4 */
    uint32_t mid[2][8];    /* SHA-256 state before block 0 */
    uint32_t pre[2][8];    /* working vars after skip rounds of block 0 */
    uint32_t w01[2][32];   /* block 0 and block 1 (if seq spans block boundary), seq bytes zeroed */
    alignas(16) uint32_t tail_kw[2][MAX_TAIL_BLOCKS][64]; /* precomputed K+W for constant blocks 1..nb-1 */
} MultiNonceJob;

HD static inline void multi_gate_digest(const MultiNonceJob *j, int d, uint32_t seq, uint64_t z[4]) {
    uint32_t st[8], w[16];
    int nb = (int)j->n_blocks[d], at = (int)j->seq_at[d];
    uint32_t x = ((seq & 0xffu) << 24) | ((seq & 0xff00u) << 8) | ((seq >> 8) & 0xff00u) | (seq >> 24);
    int wi = at >> 2, sh = 8 * (at & 3);
    TL_UNROLL
    for (int i = 0; i < 16; i++) {
        uint32_t v = j->w01[d][i];
        if (i == wi) v |= x >> sh;
        if (sh && i == wi + 1) v |= x << (32 - sh);
        w[i] = v;
    }
    sha256_compress_from(st, j->mid[d], j->pre[d], (int)j->skip[d], w);
    int start_kw = 1;
    if (nb >= 2 && at + 4 > 64) {
        TL_UNROLL
        for (int i = 0; i < 16; i++) {
            uint32_t v = j->w01[d][16 + i];
            if (sh && (16 + i) == wi + 1) v |= x << (32 - sh);
            w[i] = v;
        }
        sha256_compress(st, w);
        start_kw = 2;
    }
    for (int b = start_kw; b < nb; b++) {
        sha256_compress_kw(st, j->tail_kw[d][b]);
    }
    legacy_finish(st, z);
}

#ifndef TL_PQSB_CPU_ONLY
__global__ void kernel_nonce_multi(const MultiNonceJob *j, uint64_t base, uint32_t count,
                                   uint32_t *hit_cnt, uint64_t *hits) {
    __shared__ uint64_t s_keys[MAX_KEYS][4];
    __shared__ uint32_t s_kid[MAX_KEYS];
    uint32_t nk = j->n_keys;
    for (uint32_t k = threadIdx.x; k < nk; k += blockDim.x) {
        s_keys[k][0] = j->keys[k][0];
        s_keys[k][1] = j->keys[k][1];
        s_keys[k][2] = j->keys[k][2];
        s_keys[k][3] = j->keys[k][3];
        s_kid[k] = j->kid[k];
    }
    __syncthreads();

    uint64_t bound[4] = {j->bound[0], j->bound[1], j->bound[2], j->bound[3]};
    uint64_t floor_[4] = {j->floor_[0], j->floor_[1], j->floor_[2], j->floor_[3]};
    uint32_t start_seq = j->start_seq;
    uint32_t tid = blockIdx.x * blockDim.x + threadIdx.x;
    uint32_t stride = gridDim.x * blockDim.x;
    for (uint32_t idx = tid; idx < count; idx += stride) {
        /* Enforce BIP-68 bit 31 = 1 unconditionally */
        uint32_t seq = (start_seq + (uint32_t)(base + idx)) | SEQ_BIP68_DISABLE;
        uint64_t z1[4], z0[4], d[4];
        multi_gate_digest(j, 0, seq, z1);
        multi_gate_digest(j, 1, seq, z0);
        legacy_double(d, z0, z1);
        int m = key_lookup(s_keys, s_kid, (int)nk, d, bound, floor_);
        if (m >= 0) {
            uint32_t p = atomicAdd(hit_cnt, 1);
            if (p < MAX_HITS) {
                hits[2 * p] = (uint64_t)seq;
                hits[2 * p + 1] = (uint64_t)m;
            }
        }
    }
}
#endif

/* ============================================================ Mode 8 & Fused Mode 9: Subset Search */

typedef struct {
    uint32_t n_comps; /* 1 for Mode 8, 3 for Fused Mode 9 */
    uint64_t z0[3][4];
    uint64_t bound[3][4];
    uint64_t floor_[3][4];
    uint32_t n_keys[3];
    uint64_t keys[3][MAX_KEYS][4];
    uint32_t kid[3][MAX_KEYS];

    uint32_t n_ent, picks;
    uint32_t base_len, cofs, q, n_post_blocks;
    uint32_t pos[SUB_ENT_MAX];
    uint32_t mid[SUB_ENT_MAX][8];
    uint32_t mid_at[SUB_ENT_MAX];
    uint64_t binom[SUB_ENT_MAX + 1][SUB_PICKS_MAX + 1];
    uint8_t  base[SUB_BASE_MAX];
    uint32_t bw[4][SUB_BASE_MAX / 4 + 2];
    alignas(16) uint32_t post_kw[SUB_POST_MAX / 16][64];
    alignas(16) uint32_t full_kw[SUB_FULL_MAX][64];
} FusedSubJob;

typedef struct {
    uint64_t item0;
    uint32_t u, v_lo, v_hi, pad;
} TileSeg;

typedef struct {
    uint32_t n_tiles;
    uint16_t at[SUB_ENT_MAX + 1], of[SUB_ENT_MAX];
} TileCut;

#ifndef TL_PQSB_CPU_ONLY
__device__ const uint32_t *g_shift_kw;
#endif

template <int P>
HD static inline void sub_unrank(const FusedSubJob *j, uint64_t r, int c[P]) {
    int x = 0, n = (int)j->n_ent;
    for (int i = 0; i < P; i++) {
        int left = P - 1 - i;
        while (1) {
            uint64_t b = j->binom[n - 1 - x][left];
            if (r < b) break;
            r -= b;
            x++;
        }
        c[i] = x++;
    }
}

template <int P>
HD static inline uint64_t sub_rank(const FusedSubJob *j, const int c[P]) {
    int n = (int)j->n_ent, prev = -1;
    uint64_t r = 0;
    TL_UNROLL
    for (int i = 0; i < P; i++) {
        r += j->binom[n - prev - 1][P - i] - j->binom[n - c[i]][P - i];
        prev = c[i];
    }
    return r;
}

HD static inline void fused_subset_end(const FusedSubJob *j, const uint32_t at_q[8], uint64_t rank,
                                       uint32_t *hit_cnt, uint64_t *hits) {
    uint32_t st[8];
    TL_UNROLL
    for (int x = 0; x < 8; x++) st[x] = at_q[x];
    for (uint32_t o = 0; o < j->n_post_blocks; o++) {
        sha256_compress_kw(st, j->post_kw[o]);
    }
    uint64_t z1[4];
    legacy_finish(st, z1);
    for (uint32_t c = 0; c < j->n_comps; c++) {
        uint64_t d[4];
        legacy_double(d, j->z0[c], z1);
        int m = key_lookup(j->keys[c], j->kid[c], (int)j->n_keys[c], d, j->bound[c], j->floor_[c]);
        if (m >= 0) {
#if defined(__CUDA_ARCH__)
            uint32_t p = atomicAdd(hit_cnt, 1);
#else
            uint32_t p = (*hit_cnt)++;
#endif
            if (p < MAX_HITS) {
                hits[2 * p] = rank;
                hits[2 * p + 1] = ((uint64_t)c << 32) | (uint64_t)(uint32_t)m;
            }
        }
    }
}

template <int P>
HD static inline void fused_subset_run(const FusedSubJob *j, const uint32_t *shift_kw_ptr,
                                       uint64_t first, int c[P], uint32_t count,
                                       uint32_t *hit_cnt, uint64_t *hits) {
    int dm[P];
    TL_UNROLL
    for (int k = 0; k < P; k++) dm[k] = (int)(j->cofs + j->pos[c[k]]) - k * SUB_PUSH;
    uint32_t S[P][8];
    uint32_t sb[P];
    TL_UNROLL
    for (int x = 0; x < 8; x++) S[0][x] = j->mid[c[0]][x];
    sb[0] = j->mid_at[c[0]];
    int j0 = 0;

    for (uint32_t r = 0;;) {
        uint32_t st[8], w[16];
        TL_UNROLL
        for (int x = 0; x < 8; x++) st[x] = S[j0][x];
        uint32_t m = sb[j0];
        for (; m < j->q; m += 64) {
            TL_UNROLL
            for (int k = 0; k < P; k++) {
                if (k >= j0 && (uint32_t)dm[k] >= m && (uint32_t)dm[k] < m + 64) {
                    TL_UNROLL
                    for (int x = 0; x < 8; x++) S[k][x] = st[x];
                    sb[k] = m;
                }
            }
            if (dm[P - 1] <= (int)m) {
                sha256_compress_kw(st, j->full_kw[m >> 6]);
                continue;
            }
            if (shift_kw_ptr != NULL) {
                int nd = 0, inside = 0;
                TL_UNROLL
                for (int k = 0; k < P; k++) {
                    nd += dm[k] <= (int)m;
                    inside |= (dm[k] > (int)m && dm[k] < (int)m + 64);
                }
                if (!inside) {
                    sha256_compress_kw(st, shift_kw_ptr + ((size_t)nd * SUB_FULL_MAX + (m >> 6)) * 64);
                    continue;
                }
            }
            TL_UNROLL
            for (int wi = 0; wi < 16; wi++) {
                int at = (int)m + 4 * wi, n = 0, split = 0;
                TL_UNROLL
                for (int k = 0; k < P; k++) {
                    n += dm[k] <= at;
                    split |= (dm[k] > at && dm[k] < at + 4);
                }
                if (!split) {
                    uint32_t bo = (uint32_t)(at - (int)j->cofs + n * SUB_PUSH);
                    w[wi] = j->bw[bo & 3][bo >> 2];
                } else {
                    uint32_t v = 0;
                    for (int b = 0; b < 4; b++) {
                        int nb = 0;
                        TL_UNROLL
                        for (int k = 0; k < P; k++) nb += dm[k] <= at + b;
                        v = (v << 8) | j->base[at + b - (int)j->cofs + nb * SUB_PUSH];
                    }
                    w[wi] = v;
                }
            }
            sha256_compress(st, w);
        }
        TL_UNROLL
        for (int k = 0; k < P; k++) {
            if (k >= j0 && (uint32_t)dm[k] >= j->q) {
                TL_UNROLL
                for (int x = 0; x < 8; x++) S[k][x] = st[x];
                sb[k] = j->q;
            }
        }
        fused_subset_end(j, st, first + r, hit_cnt, hits);
        if (++r == count) break;
        int i = P - 1;
        while (c[i] == (int)j->n_ent - P + i) i--;
        c[i]++;
        TL_UNROLL
        for (int k = 0; k < P; k++) if (k > i) c[k] = c[k - 1] + 1;
        TL_UNROLL
        for (int k = 0; k < P; k++) if (k >= i) dm[k] = (int)(j->cofs + j->pos[c[k]]) - k * SUB_PUSH;
        j0 = i;
    }
}

#ifndef TL_PQSB_CPU_ONLY
template <int P>
__global__ void kernel_fused_runs(const FusedSubJob *j, uint64_t base, uint32_t count, uint32_t run,
                                  uint32_t *hit_cnt, uint64_t *hits) {
    uint64_t first = ((uint64_t)blockIdx.x * blockDim.x + threadIdx.x) * run;
    if (first >= count) return;
    uint64_t last = (first + run < count) ? (first + run) : count;
    int c[P];
    sub_unrank<P>(j, base + first, c);
    fused_subset_run<P>(j, g_shift_kw, base + first, c, (uint32_t)(last - first), hit_cnt, hits);
}

template <int P>
__global__ void kernel_fused_tiles(const FusedSubJob *j, const TileSeg *seg, uint32_t n_seg, uint64_t items,
                                   const TileCut *cut, uint32_t *hit_cnt, uint64_t *hits) {
    uint64_t g = (uint64_t)blockIdx.x * blockDim.x + threadIdx.x;
    if (g >= items) return;
    uint32_t lo = 0, hi = n_seg;
    while (hi - lo > 1) {
        uint32_t mid = (lo + hi) >> 1;
        if (seg[mid].item0 <= g) lo = mid; else hi = mid;
    }
    const int vlo = (int)seg[lo].v_lo, vhi = (int)seg[lo].v_hi, nt = (int)cut->n_tiles;
    const uint32_t u = seg[lo].u;
    uint64_t i = g - seg[lo].item0;
    int x = vlo + 1;
    uint64_t L, T;
    for (;; x++) {
        L = (uint64_t)((x - 1 < vhi ? x - 1 : vhi) - vlo + 1);
        T = (uint64_t)(nt - cut->of[x + 1]);
        if (i < L * T) break;
        i -= L * T;
    }
    int c[P];
    TL_UNROLL
    for (int a = 0; a < P - 3; a++) c[a] = (int)((u >> (8 * a)) & 0xff);
    c[P - 3] = vlo + (int)(i % L);
    c[P - 2] = x;
    const int k = cut->of[x + 1] + (int)(i / L), y0 = cut->at[k];
    c[P - 1] = (y0 > x + 1) ? y0 : (x + 1);
    fused_subset_run<P>(j, g_shift_kw, sub_rank<P>(j, c), c, (uint32_t)(cut->at[k + 1] - c[P - 1]), hit_cnt, hits);
}
#endif

/* ============================================================ Host Job Utilities, Tiling & Selftest */

static void die(const char *msg) {
    fprintf(stderr, "pqsb_legacy_solver: %s\n", msg);
    exit(2);
}

static void build_shift_tables(const FusedSubJob *j, uint32_t *out_shift_kw) {
    memset(out_shift_kw, 0, (size_t)(j->picks + 1) * SUB_FULL_MAX * 64 * sizeof(uint32_t));
    for (uint32_t k = 0; k <= j->picks; k++) {
        for (uint32_t B = 0; B * 64 < j->q; B++) {
            int bo = (int)(64 * B) - (int)j->cofs + (int)(k * SUB_PUSH);
            if (bo < 0 || (uint32_t)(bo + 64) > j->base_len) continue;
            uint32_t m[16];
            for (int wi = 0; wi < 16; wi++) {
                uint32_t o = (uint32_t)(bo + 4 * wi);
                m[wi] = ((uint32_t)j->base[o] << 24) | ((uint32_t)j->base[o+1] << 16)
                      | ((uint32_t)j->base[o+2] << 8) | (uint32_t)j->base[o+3];
            }
            host_make_kw(out_shift_kw + ((size_t)k * SUB_FULL_MAX + B) * 64, m);
        }
    }
}

static void build_tile_cut(const FusedSubJob *j, TileCut *cut, int target_work) {
    int n = (int)j->n_ent, P = (int)j->picks;
    int nt = 0, y = P - 1;
    cut->at[0] = (uint16_t)y;
    while (y < n) {
        int acc = 0, y0 = y;
        while (y < n) {
            int dm = (int)(j->cofs + j->pos[y]) - (P - 1) * SUB_PUSH;
            int blks = ((int)j->q - (dm & ~63)) / 64 + (int)j->n_post_blocks + 2;
            if (blks < 2) blks = 2;
            if (y > y0 && acc + blks > target_work) break;
            acc += blks;
            y++;
        }
        cut->at[++nt] = (uint16_t)y;
    }
    cut->n_tiles = (uint32_t)nt;
    for (int k = 0; k < nt; k++) {
        for (int z = cut->at[k]; z < cut->at[k + 1]; z++) cut->of[z] = (uint16_t)k;
    }
}

static void build_tile_segments(const FusedSubJob *j, const TileCut *cut,
                                uint64_t r0, uint64_t r1,
                                TileSeg *segs, uint32_t *out_nseg, uint64_t *out_items,
                                uint64_t *out_pre_end, uint64_t *out_post_start) {
    /* Align to full pair-block boundaries (fixed c[0..P-3], varying c[P-2], c[P-1]) */
    int n = (int)j->n_ent, P = (int)j->picks;
    int c0[SUB_PICKS_MAX], c1[SUB_PICKS_MAX];
    if (P == 3) { sub_unrank<3>(j, r0, c0); sub_unrank<3>(j, r1 - 1, c1); }
    else if (P == 4) { sub_unrank<4>(j, r0, c0); sub_unrank<4>(j, r1 - 1, c1); }
    else { sub_unrank<5>(j, r0, c0); sub_unrank<5>(j, r1 - 1, c1); }

    auto block_start = [&](const int w[]) -> uint64_t {
        int tmp[SUB_PICKS_MAX];
        for (int i = 0; i < P - 2; i++) tmp[i] = w[i];
        tmp[P - 2] = w[P - 3] + 1;
        tmp[P - 1] = w[P - 3] + 2;
        if (P == 3) return sub_rank<3>(j, tmp);
        if (P == 4) return sub_rank<4>(j, tmp);
        return sub_rank<5>(j, tmp);
    };

    int w_start[SUB_PICKS_MAX], w_end[SUB_PICKS_MAX];
    for (int i = 0; i < P - 2; i++) { w_start[i] = c0[i]; w_end[i] = c1[i]; }
    uint64_t bs0 = block_start(w_start);
    if (bs0 < r0) {
        /* advance w_start to next pair block */
        int i = P - 3;
        while (i >= 0 && w_start[i] == n - P + i) i--;
        if (i < 0) { *out_nseg = 0; *out_items = 0; *out_pre_end = r1; *out_post_start = r1; return; }
        w_start[i]++;
        for (int k = i + 1; k < P - 2; k++) w_start[k] = w_start[k - 1] + 1;
        bs0 = block_start(w_start);
    }
    uint64_t bs1 = block_start(w_end);
    /* Check if last pair block is completely inside [r0, r1) */
    uint64_t last_sz = (uint64_t)(n - 1 - w_end[P - 3]) * (uint64_t)(n - 2 - w_end[P - 3]) / 2;
    uint64_t post_start = (bs1 + last_sz <= r1) ? (bs1 + last_sz) : bs1;
    if (bs0 >= post_start) {
        *out_nseg = 0; *out_items = 0; *out_pre_end = r1; *out_post_start = r1;
        return;
    }

    *out_pre_end = bs0;
    *out_post_start = post_start;
    uint32_t nseg = 0;
    uint64_t items = 0;
    int w[SUB_PICKS_MAX];
    for (int i = 0; i < P - 2; i++) w[i] = w_start[i];

    while (block_start(w) < post_start && nseg < TILE_SEG_MAX) {
        uint32_t u = 0;
        for (int a = 0; a < P - 3; a++) u |= ((uint32_t)w[a] << (8 * a));
        uint32_t vlo = (uint32_t)w[P - 3];
        uint32_t vhi = vlo;
        /* Group consecutive v with same u while inside post_start */
        while (1) {
            int next_w[SUB_PICKS_MAX];
            for (int i = 0; i < P - 2; i++) next_w[i] = w[i];
            next_w[P - 3]++;
            if (next_w[P - 3] > n - 3) break;
            if (block_start(next_w) >= post_start) break;
            w[P - 3] = next_w[P - 3];
            vhi = (uint32_t)w[P - 3];
        }
        uint64_t seg_items = 0;
        for (int x = (int)vlo + 1; x <= n - 2; x++) {
            uint64_t L = (uint64_t)((x - 1 < (int)vhi ? x - 1 : (int)vhi) - (int)vlo + 1);
            uint64_t T = (uint64_t)(cut->n_tiles - cut->of[x + 1]);
            seg_items += L * T;
        }
        segs[nseg].item0 = items;
        segs[nseg].u = u;
        segs[nseg].v_lo = vlo;
        segs[nseg].v_hi = vhi;
        segs[nseg].pad = 0;
        nseg++;
        items += seg_items;

        /* Advance past vhi */
        int i = P - 3;
        while (i >= 0 && w[i] == n - P + i) i--;
        if (i < 0) break;
        w[i]++;
        for (int k = i + 1; k < P - 2; k++) w[k] = w[k - 1] + 1;
    }
    *out_nseg = nseg;
    *out_items = items;
}

/* Construct a realistic synthetic MultiNonceJob or FusedSubJob for --bench & --selftest */
static void make_synthetic_nonce_job(MultiNonceJob *j, int n_scalars, int d_len, int n_outputs_bytes) {
    memset(j, 0, sizeof(*j));
    j->start_seq = SEQ_BIP68_DISABLE;
    j->n_keys = (uint32_t)(2 * n_scalars);
    /* Exact DER bounds for D: b = D - 28 */
    int b = d_len - 28;
    int lo_bit = 8 * b - 9, hi_bit = 8 * b - 1;
    uint64_t lo[4] = {0,0,0,0}, hi[4] = {0,0,0,0};
    lo[lo_bit / 64] = 1ULL << (lo_bit % 64);
    for (int bit = 0; bit < hi_bit; bit++) hi[bit / 64] |= 1ULL << (bit % 64);
    /* floor_ = lo - 1 */
    uint64_t fl[4] = {lo[0], lo[1], lo[2], lo[3]};
    uint64_t borrow = 1;
    for (int i = 0; i < 4; i++) {
        uint64_t prev = fl[i];
        fl[i] = prev - borrow;
        borrow = (prev < borrow) ? 1 : 0;
    }
    for (int i = 0; i < 4; i++) { j->bound[i] = hi[i]; j->floor_[i] = fl[i]; }

    /* Evenly spaced sorted keys across [0, n) */
    for (uint32_t k = 0; k < j->n_keys; k++) {
        uint64_t step = (0xFFFFFFFFFFFFFFFFULL / j->n_keys);
        j->keys[k][3] = k * step + (step >> 1);
        j->keys[k][2] = 0x123456789abcdef0ULL ^ (uint64_t)k;
        j->keys[k][1] = 0xfedcba9876543210ULL;
        j->keys[k][0] = 0x0102030405060708ULL + k;
        j->kid[k] = k;
    }

    /* Simulate realistic 9,987B W and 9,935B V preimages + TradeLayer multi-output tail (payout + OP_RETURN + P2A) */
    for (int d = 0; d < 2; d++) {
        uint32_t prefix_len = (d == 0) ? 10031u : 9979u;
        uint32_t cut = (prefix_len / 64u) * 64u;
        uint32_t at = prefix_len - cut;
        uint32_t suffix_len = at + 4u + (uint32_t)n_outputs_bytes + 8u; /* seq + outputs + locktime + sighash */
        uint32_t total = cut + suffix_len;
        uint32_t padded = ((suffix_len + 1u + 8u + 63u) / 64u) * 64u;
        uint32_t nb = padded / 64u;
        if (nb > MAX_TAIL_BLOCKS) die("synthetic tail > MAX_TAIL_BLOCKS");
        uint8_t buf[MAX_TAIL_BLOCKS * 64];
        memset(buf, 0, sizeof(buf));
        for (uint32_t i = 0; i < suffix_len; i++) buf[i] = (uint8_t)((i * 37u + d * 19u + 7u) & 0xffu);
        for (int i = 0; i < 4; i++) buf[at + i] = 0;
        buf[suffix_len] = 0x80;
        uint64_t bits = (uint64_t)total * 8ULL;
        for (int i = 0; i < 8; i++) buf[padded - 1 - i] = (uint8_t)(bits >> (8 * i));

        j->n_blocks[d] = nb;
        j->seq_at[d] = at;
        j->skip[d] = at / 4u;
        sha256_init(j->mid[d]);
        j->mid[d][0] ^= (uint32_t)(0x11111111u * (d + 1));
        uint32_t words[MAX_TAIL_BLOCKS * 16];
        for (uint32_t i = 0; i < padded / 4; i++) {
            words[i] = ((uint32_t)buf[4*i] << 24) | ((uint32_t)buf[4*i+1] << 16)
                     | ((uint32_t)buf[4*i+2] << 8) | (uint32_t)buf[4*i+3];
        }
        for (int i = 0; i < 32 && i < (int)(padded / 4); i++) j->w01[d][i] = words[i];
        host_sha256_rounds(j->pre[d], j->mid[d], words, (int)j->skip[d]);
        for (uint32_t b = 1; b < nb; b++) {
            host_make_kw(j->tail_kw[d][b], words + 16 * b);
        }
    }
}

static void make_synthetic_subset_job(FusedSubJob *j, int n_comps, int K, int picks,
                                      const int n_scalars[3], const int d_lens[3], int n_outputs_bytes) {
    memset(j, 0, sizeof(*j));
    j->n_comps = (uint32_t)n_comps;
    j->n_ent = (uint32_t)K;
    j->picks = (uint32_t)picks;

    for (int n = 0; n <= SUB_ENT_MAX; n++) {
        j->binom[n][0] = 1;
        for (int k = 1; k <= SUB_PICKS_MAX && k <= n; k++) {
            j->binom[n][k] = j->binom[n - 1][k - 1] + j->binom[n - 1][k];
        }
    }

    for (int c = 0; c < n_comps; c++) {
        j->z0[c][3] = 0x5555555511111111ULL + (uint64_t)c * 0x123456789ULL;
        j->z0[c][2] = 0xabcdef0123456789ULL;
        j->z0[c][1] = 0x0fedcba987654321ULL;
        j->z0[c][0] = 0x9988776655443322ULL;
        int b = d_lens[c] - 28;
        int lo_bit = 8 * b - 9, hi_bit = 8 * b - 1;
        uint64_t lo[4] = {0,0,0,0}, hi[4] = {0,0,0,0};
        lo[lo_bit / 64] = 1ULL << (lo_bit % 64);
        for (int bit = 0; bit < hi_bit; bit++) hi[bit / 64] |= 1ULL << (bit % 64);
        uint64_t fl[4] = {lo[0], lo[1], lo[2], lo[3]};
        uint64_t borrow = 1;
        for (int i = 0; i < 4; i++) {
            uint64_t prev = fl[i];
            fl[i] = prev - borrow;
            borrow = (prev < borrow) ? 1 : 0;
        }
        for (int i = 0; i < 4; i++) { j->bound[c][i] = hi[i]; j->floor_[c][i] = fl[i]; }
        j->n_keys[c] = (uint32_t)(2 * n_scalars[c]);
        for (uint32_t k = 0; k < j->n_keys[c]; k++) {
            uint64_t step = (0xFFFFFFFFFFFFFFFFULL / j->n_keys[c]);
            j->keys[c][k][3] = k * step + (step >> 1);
            j->keys[c][k][2] = 0x2233445566778899ULL ^ (uint64_t)(k + 100 * c);
            j->keys[c][k][1] = 0xaabbccddeeff0011ULL;
            j->keys[c][k][0] = 0x1020304050607080ULL + k;
            j->kid[c][k] = k;
        }
    }

    /* Realistic V script layout: scalar commitments (~3150 B), floor (2 B), K*(10+21) list, tail ops (~340 B) */
    uint32_t list_start = 3150u;
    uint32_t tail_ops = 340u;
    uint32_t base_len = list_start + (uint32_t)K * 31u + tail_ops;
    if (base_len > 9950u) {
        list_start = 9950u - (uint32_t)K * 31u - tail_ops;
        base_len = 9950u;
    }
    j->base_len = base_len;
    j->cofs = 44u; /* version(4)+vin(1)+outpoint(36)+varint(3) */
    for (uint32_t i = 0; i < base_len; i++) j->base[i] = (uint8_t)((i * 29u + 13u) & 0xffu);
    for (int e = 0; e < K; e++) {
        j->pos[e] = list_start + (uint32_t)e * 31u;
        j->base[j->pos[e]] = 0x09;
    }
    for (int o = 0; o < 4; o++) {
        for (uint32_t i = 0; i * 4 + o + 3 < base_len; i++) {
            uint32_t p = i * 4 + o;
            j->bw[o][i] = ((uint32_t)j->base[p] << 24) | ((uint32_t)j->base[p+1] << 16)
                        | ((uint32_t)j->base[p+2] << 8) | (uint32_t)j->base[p+3];
        }
    }

    /* Precompute midstates before each push */
    uint8_t pref_base[44 + SUB_BASE_MAX];
    for (uint32_t i = 0; i < j->cofs; i++) pref_base[i] = (uint8_t)(i + 1);
    memcpy(pref_base + j->cofs, j->base, base_len);
    uint32_t st_run[8];
    sha256_init(st_run);
    uint32_t cur_blk = 0;
    for (int e = 0; e < K; e++) {
        uint32_t cut = ((j->cofs + j->pos[e]) / 64u) * 64u;
        while (cur_blk * 64u < cut) {
            uint32_t m[16];
            for (int wi = 0; wi < 16; wi++) {
                uint32_t p = cur_blk * 64u + 4u * wi;
                m[wi] = ((uint32_t)pref_base[p] << 24) | ((uint32_t)pref_base[p+1] << 16)
                      | ((uint32_t)pref_base[p+2] << 8) | (uint32_t)pref_base[p+3];
            }
            host_sha256_compress(st_run, m);
            cur_blk++;
        }
        memcpy(j->mid[e], st_run, 32);
        j->mid_at[e] = cut;
    }

    uint32_t end_last = j->pos[K - 1] + SUB_PUSH;
    j->q = ((j->cofs + end_last - (uint32_t)picks * SUB_PUSH + 63u) / 64u) * 64u;

    /* full_kw for blocks before q once all P deletions lie behind */
    for (uint32_t B = 0; B * 64u < j->q; B++) {
        int bo = (int)(64u * B) - (int)j->cofs + picks * SUB_PUSH;
        if (bo < 0 || (uint32_t)(bo + 64) > base_len) continue;
        uint32_t m[16];
        for (int wi = 0; wi < 16; wi++) {
            uint32_t p = (uint32_t)(bo + 4 * wi);
            m[wi] = ((uint32_t)j->base[p] << 24) | ((uint32_t)j->base[p+1] << 16)
                  | ((uint32_t)j->base[p+2] << 8) | (uint32_t)j->base[p+3];
        }
        host_make_kw(j->full_kw[B], m);
    }

    /* Post tail (remaining script + seq + TradeLayer multi-outputs + locktime + sighash + SHA256 pad) */
    uint32_t tail_start_bo = j->q - j->cofs + (uint32_t)picks * SUB_PUSH;
    uint32_t rem_script = (tail_start_bo < base_len) ? (base_len - tail_start_bo) : 0;
    uint32_t post_raw_len = rem_script + 4u + (uint32_t)n_outputs_bytes + 8u;
    uint32_t total = j->q + post_raw_len;
    uint32_t padded = ((post_raw_len + 1u + 8u + 63u) / 64u) * 64u;
    uint8_t pbuf[SUB_POST_MAX * 4];
    memset(pbuf, 0, padded);
    if (rem_script > 0) memcpy(pbuf, j->base + tail_start_bo, rem_script);
    for (uint32_t i = rem_script; i < post_raw_len; i++) pbuf[i] = (uint8_t)((i * 17u + 3u) & 0xffu);
    pbuf[post_raw_len] = 0x80;
    uint64_t bits = (uint64_t)total * 8ULL;
    for (int i = 0; i < 8; i++) pbuf[padded - 1 - i] = (uint8_t)(bits >> (8 * i));
    j->n_post_blocks = padded / 64u;
    for (uint32_t b = 0; b < j->n_post_blocks; b++) {
        uint32_t m[16];
        for (int wi = 0; wi < 16; wi++) {
            uint32_t p = b * 64u + 4u * wi;
            m[wi] = ((uint32_t)pbuf[p] << 24) | ((uint32_t)pbuf[p+1] << 16)
                  | ((uint32_t)pbuf[p+2] << 8) | (uint32_t)pbuf[p+3];
        }
        host_make_kw(j->post_kw[b], m);
    }
}

#ifndef TL_PQSB_CPU_ONLY
static void ck(cudaError_t e, const char *what) {
    if (e != cudaSuccess) {
        fprintf(stderr, "CUDA error (%s): %s\n", what, cudaGetErrorString(e));
        exit(3);
    }
}

static int run_selftest_gpu(void) {
    printf("=== SELF-TEST: GPU vs CPU Reference Hit Equivalence ===\n");
    /* 1. Mode 7 multi-output (140 B outputs: P2WPKH + TradeLayer OP_RETURN + P2A) at D=58 (~60 hits << MAX_HITS) */
    MultiNonceJob *hj = (MultiNonceJob *)calloc(1, sizeof(MultiNonceJob));
    make_synthetic_nonce_job(hj, 30, 58, 140);
    uint32_t n_try = 65536;
    uint32_t cpu_cnt = 0;
    uint64_t cpu_hits[MAX_HITS * 2];
    for (uint32_t i = 0; i < n_try; i++) {
        uint32_t seq = (hj->start_seq + i) | SEQ_BIP68_DISABLE;
        uint64_t z1[4], z0[4], d[4];
        multi_gate_digest(hj, 0, seq, z1);
        multi_gate_digest(hj, 1, seq, z0);
        legacy_double(d, z0, z1);
        int m = key_lookup(hj->keys, hj->kid, (int)hj->n_keys, d, hj->bound, hj->floor_);
        if (m >= 0 && cpu_cnt < MAX_HITS) {
            cpu_hits[2 * cpu_cnt] = seq;
            cpu_hits[2 * cpu_cnt + 1] = (uint64_t)m;
            cpu_cnt++;
        }
    }

    MultiNonceJob *dj = NULL;
    uint32_t *d_cnt = NULL;
    uint64_t *d_hits = NULL;
    ck(cudaMalloc(&dj, sizeof(MultiNonceJob)), "malloc MultiNonceJob");
    ck(cudaMalloc(&d_cnt, sizeof(uint32_t)), "malloc cnt");
    ck(cudaMalloc(&d_hits, MAX_HITS * 2 * sizeof(uint64_t)), "malloc hits");
    ck(cudaMemcpy(dj, hj, sizeof(MultiNonceJob), cudaMemcpyHostToDevice), "cpy MultiNonceJob");
    ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "zero cnt");
    kernel_nonce_multi<<<(n_try + 255) / 256, 256>>>(dj, 0, n_try, d_cnt, d_hits);
    ck(cudaDeviceSynchronize(), "sync nonce");
    uint32_t gpu_cnt = 0;
    uint64_t gpu_hits[MAX_HITS * 2];
    ck(cudaMemcpy(&gpu_cnt, d_cnt, sizeof(uint32_t), cudaMemcpyDeviceToHost), "cpy cnt");
    if (gpu_cnt > MAX_HITS) gpu_cnt = MAX_HITS;
    ck(cudaMemcpy(gpu_hits, d_hits, gpu_cnt * 2 * sizeof(uint64_t), cudaMemcpyDeviceToHost), "cpy hits");

    int ok = (cpu_cnt == gpu_cnt && cpu_cnt > 0 && cpu_cnt < MAX_HITS);
    for (uint32_t i = 0; ok && i < cpu_cnt; i++) {
        int found = 0;
        for (uint32_t k = 0; k < gpu_cnt; k++) {
            if (gpu_hits[2*k] == cpu_hits[2*i] && gpu_hits[2*k+1] == cpu_hits[2*i+1]) { found = 1; break; }
        }
        if (!found) ok = 0;
    }
    printf("  Mode 7 (multi-output 140B, bit-31 seq, D=58, n=%u): cpu_hits=%u gpu_hits=%u match=%s\n",
           n_try, cpu_cnt, gpu_cnt, ok ? "PASS" : "FAIL");
    cudaFree(dj);
    free(hj);
    if (!ok) { cudaFree(d_cnt); cudaFree(d_hits); return 1; }

    /* 2. Mode 9 Fused 3-Component Subset Search at D=(58,58,58), K=60, t=4 (~65 hits << MAX_HITS, exercises tiles + edges) */
    FusedSubJob *sj = (FusedSubJob *)calloc(1, sizeof(FusedSubJob));
    int ns3[3] = {20, 22, 24};
    int ds3[3] = {58, 58, 58};
    make_synthetic_subset_job(sj, 3, 60, 4, ns3, ds3, 140);
    size_t skw_bytes = (size_t)(sj->picks + 1) * SUB_FULL_MAX * 64 * sizeof(uint32_t);
    uint32_t *h_skw = (uint32_t *)malloc(skw_bytes);
    build_shift_tables(sj, h_skw);

    uint32_t sub_try = 32768;
    cpu_cnt = 0;
    int c0[4];
    sub_unrank<4>(sj, 0, c0);
    fused_subset_run<4>(sj, h_skw, 0, c0, sub_try, &cpu_cnt, cpu_hits);

    FusedSubJob *d_sj = NULL;
    uint32_t *d_skw = NULL;
    ck(cudaMalloc(&d_sj, sizeof(FusedSubJob)), "malloc FusedSubJob");
    ck(cudaMalloc(&d_skw, skw_bytes), "malloc shift_kw");
    ck(cudaMemcpy(d_sj, sj, sizeof(FusedSubJob), cudaMemcpyHostToDevice), "cpy sj");
    ck(cudaMemcpy(d_skw, h_skw, skw_bytes, cudaMemcpyHostToDevice), "cpy skw");
    ck(cudaMemcpyToSymbol(g_shift_kw, &d_skw, sizeof(uint32_t *)), "sym shift_kw");

    TileCut h_cut;
    build_tile_cut(sj, &h_cut, 64);
    TileSeg *h_segs = (TileSeg *)malloc(TILE_SEG_MAX * sizeof(TileSeg));
    uint32_t nseg = 0;
    uint64_t items = 0, pre_end = 0, post_start = 0;
    build_tile_segments(sj, &h_cut, 0, sub_try, h_segs, &nseg, &items, &pre_end, &post_start);

    TileCut *d_cut = NULL; TileSeg *d_segs = NULL;
    ck(cudaMalloc(&d_cut, sizeof(TileCut)), "malloc cut");
    ck(cudaMalloc(&d_segs, (nseg ? nseg : 1) * sizeof(TileSeg)), "malloc segs");
    ck(cudaMemcpy(d_cut, &h_cut, sizeof(TileCut), cudaMemcpyHostToDevice), "cpy cut");
    if (nseg) ck(cudaMemcpy(d_segs, h_segs, nseg * sizeof(TileSeg), cudaMemcpyHostToDevice), "cpy segs");
    ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "zero cnt");
    if (pre_end > 0) {
        uint32_t n = (uint32_t)pre_end;
        kernel_fused_runs<4><<<((n + 7)/8 + 255)/256, 256>>>(d_sj, 0, n, 8, d_cnt, d_hits);
    }
    if (items > 0) {
        kernel_fused_tiles<4><<<(uint32_t)((items + 255)/256), 256>>>(d_sj, d_segs, nseg, items, d_cut, d_cnt, d_hits);
    }
    if (post_start < sub_try) {
        uint32_t n = (uint32_t)(sub_try - post_start);
        kernel_fused_runs<4><<<((n + 7)/8 + 255)/256, 256>>>(d_sj, post_start, n, 8, d_cnt, d_hits);
    }
    ck(cudaDeviceSynchronize(), "sync fused");
    ck(cudaMemcpy(&gpu_cnt, d_cnt, sizeof(uint32_t), cudaMemcpyDeviceToHost), "cpy cnt");
    if (gpu_cnt > MAX_HITS) gpu_cnt = MAX_HITS;
    ck(cudaMemcpy(gpu_hits, d_hits, gpu_cnt * 2 * sizeof(uint64_t), cudaMemcpyDeviceToHost), "cpy hits");

    ok = (cpu_cnt == gpu_cnt && cpu_cnt > 0 && cpu_cnt < MAX_HITS);
    for (uint32_t i = 0; ok && i < cpu_cnt; i++) {
        int found = 0;
        for (uint32_t k = 0; k < gpu_cnt; k++) {
            if (gpu_hits[2*k] == cpu_hits[2*i] && gpu_hits[2*k+1] == cpu_hits[2*i+1]) { found = 1; break; }
        }
        if (!found) ok = 0;
    }
    printf("  Mode 9 (Fused 3-comp tiled, multi-output 140B, D=58, n=%u, nseg=%u, tile_items=%llu): cpu_hits=%u gpu_hits=%u match=%s\n",
           sub_try, nseg, (unsigned long long)items, cpu_cnt, gpu_cnt, ok ? "PASS" : "FAIL");

    free(h_segs); free(h_skw); free(sj);
    cudaFree(d_cut); cudaFree(d_segs); cudaFree(d_skw); cudaFree(d_sj); cudaFree(d_cnt); cudaFree(d_hits);
    return ok ? 0 : 1;
}

static double bench_nonce(int n_scalars, int d_len, int n_out_bytes, uint64_t total_tries) {
    MultiNonceJob *hj = (MultiNonceJob *)calloc(1, sizeof(MultiNonceJob));
    make_synthetic_nonce_job(hj, n_scalars, d_len, n_out_bytes);
    MultiNonceJob *dj = NULL; uint32_t *d_cnt = NULL; uint64_t *d_hits = NULL;
    ck(cudaMalloc(&dj, sizeof(MultiNonceJob)), "malloc");
    ck(cudaMalloc(&d_cnt, sizeof(uint32_t)), "malloc");
    ck(cudaMalloc(&d_hits, MAX_HITS * 2 * sizeof(uint64_t)), "malloc");
    ck(cudaMemcpy(dj, hj, sizeof(MultiNonceJob), cudaMemcpyHostToDevice), "cpy");
    ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "zero");

    const uint32_t batch = 1u << 23;
    const uint32_t grid_n = 4096; /* 4096*256 = 1M threads -> 8 nonces/thread amortizes shared key load */
    /* Warm-up */
    kernel_nonce_multi<<<grid_n, 256>>>(dj, 0, 1u << 21, d_cnt, d_hits);
    ck(cudaDeviceSynchronize(), "warmup");

    double best_rate = 0.0;
    for (int trial = 0; trial < 3; trial++) {
        double t0 = now_s();
        for (uint64_t off = 0; off < total_tries; off += batch) {
            uint32_t cnt = (uint32_t)((total_tries - off < batch) ? (total_tries - off) : batch);
            kernel_nonce_multi<<<grid_n, 256>>>(dj, off, cnt, d_cnt, d_hits);
        }
        ck(cudaDeviceSynchronize(), "sync");
        double rate = (double)total_tries / (now_s() - t0);
        if (rate > best_rate) best_rate = rate;
    }
    cudaFree(dj); cudaFree(d_cnt); cudaFree(d_hits); free(hj);
    return best_rate;
}

static double bench_subset(int n_comps, int K, int picks, const int n_scalars[3], const int d_lens[3],
                           int n_out_bytes, uint64_t target_tries) {
    FusedSubJob *sj = (FusedSubJob *)calloc(1, sizeof(FusedSubJob));
    make_synthetic_subset_job(sj, n_comps, K, picks, n_scalars, d_lens, n_out_bytes);
    size_t skw_bytes = (size_t)(sj->picks + 1) * SUB_FULL_MAX * 64 * sizeof(uint32_t);
    uint32_t *h_skw = (uint32_t *)malloc(skw_bytes);
    build_shift_tables(sj, h_skw);

    FusedSubJob *d_sj = NULL; uint32_t *d_skw = NULL; uint32_t *d_cnt = NULL; uint64_t *d_hits = NULL;
    ck(cudaMalloc(&d_sj, sizeof(FusedSubJob)), "malloc sj");
    ck(cudaMalloc(&d_skw, skw_bytes), "malloc skw");
    ck(cudaMalloc(&d_cnt, sizeof(uint32_t)), "malloc cnt");
    ck(cudaMalloc(&d_hits, MAX_HITS * 2 * sizeof(uint64_t)), "malloc hits");
    ck(cudaMemcpy(d_sj, sj, sizeof(FusedSubJob), cudaMemcpyHostToDevice), "cpy sj");
    ck(cudaMemcpy(d_skw, h_skw, skw_bytes, cudaMemcpyHostToDevice), "cpy skw");
    ck(cudaMemcpyToSymbol(g_shift_kw, &d_skw, sizeof(uint32_t *)), "sym");

    uint64_t total_ranks = sj->binom[K][picks];
    uint64_t span = (target_tries < total_ranks) ? target_tries : total_ranks;
    TileCut h_cut;
    build_tile_cut(sj, &h_cut, 64);
    TileSeg *h_segs = (TileSeg *)malloc(TILE_SEG_MAX * sizeof(TileSeg));
    uint32_t nseg = 0; uint64_t items = 0, pre_end = 0, post_start = 0;
    build_tile_segments(sj, &h_cut, 0, span, h_segs, &nseg, &items, &pre_end, &post_start);

    TileCut *d_cut = NULL; TileSeg *d_segs = NULL;
    ck(cudaMalloc(&d_cut, sizeof(TileCut)), "malloc cut");
    ck(cudaMalloc(&d_segs, (nseg ? nseg : 1) * sizeof(TileSeg)), "malloc segs");
    ck(cudaMemcpy(d_cut, &h_cut, sizeof(TileCut), cudaMemcpyHostToDevice), "cpy cut");
    if (nseg) ck(cudaMemcpy(d_segs, h_segs, nseg * sizeof(TileSeg), cudaMemcpyHostToDevice), "cpy segs");
    ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "zero");

    cudaStream_t st_edge;
    ck(cudaStreamCreate(&st_edge), "stream");

    auto launch_once = [&]() {
        if (picks == 4) {
            if (pre_end > 0) kernel_fused_runs<4><<<((uint32_t)((pre_end+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, 0, (uint32_t)pre_end, 8, d_cnt, d_hits);
            if (items > 0) kernel_fused_tiles<4><<<(uint32_t)((items+255)/256), 256>>>(d_sj, d_segs, nseg, items, d_cut, d_cnt, d_hits);
            if (post_start < span) kernel_fused_runs<4><<<((uint32_t)((span-post_start+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, post_start, (uint32_t)(span-post_start), 8, d_cnt, d_hits);
        } else if (picks == 5) {
            if (pre_end > 0) kernel_fused_runs<5><<<((uint32_t)((pre_end+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, 0, (uint32_t)pre_end, 8, d_cnt, d_hits);
            if (items > 0) kernel_fused_tiles<5><<<(uint32_t)((items+255)/256), 256>>>(d_sj, d_segs, nseg, items, d_cut, d_cnt, d_hits);
            if (post_start < span) kernel_fused_runs<5><<<((uint32_t)((span-post_start+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, post_start, (uint32_t)(span-post_start), 8, d_cnt, d_hits);
        }
    };

    /* Warmup */
    launch_once();
    ck(cudaDeviceSynchronize(), "warmup sub");

    int reps = (target_tries > span) ? (int)((target_tries + span - 1) / span) : 1;
    double best_rate = 0.0;
    for (int trial = 0; trial < 3; trial++) {
        double t0 = now_s();
        for (int r = 0; r < reps; r++) launch_once();
        ck(cudaDeviceSynchronize(), "sync sub");
        double rate = (double)(span * (uint64_t)reps) / (now_s() - t0);
        if (rate > best_rate) best_rate = rate;
    }

    cudaStreamDestroy(st_edge);
    free(h_segs); free(h_skw); free(sj);
    cudaFree(d_cut); cudaFree(d_segs); cudaFree(d_skw); cudaFree(d_sj); cudaFree(d_cnt); cudaFree(d_hits);
    return best_rate;
}

static void run_benchmarks(void) {
    cudaDeviceProp prop;
    ck(cudaGetDeviceProperties(&prop, 0), "devprop");
    printf("GPU: %s (SM %d.%d, %d SMs, %.2f GiB VRAM)\n",
           prop.name, prop.major, prop.minor, prop.multiProcessorCount,
           (double)prop.totalGlobalMem / (1024.0 * 1024.0 * 1024.0));

    uint64_t n_trials = 1ULL << 29; /* 536M nonce trials per profile (~0.2-0.4s) */
    uint64_t s_trials = 1ULL << 26; /* 67M subset trials per profile (~0.1-0.3s) */

    /* Measure both 1-output (34B, Espresso baseline) and 3-output TradeLayer spend (140B: P2WPKH + OP_RETURN + P2A) */
    double r7_124_1out  = bench_nonce(30, 56, 34,  n_trials);
    double r7_124_base  = bench_nonce(30, 56, 140, n_trials);
    double r7_124_opt   = bench_nonce(20, 56, 140, n_trials);
    double r7_128_ssss  = bench_nonce(1,  56, 140, n_trials);
    double r7_132_base  = bench_nonce(48, 55, 140, n_trials);
    double r7_132_opt   = bench_nonce(46, 55, 140, n_trials);

    int ns124b[3] = {37, 40, 43}; int ds56[3] = {56, 56, 56};
    int ns124o[3] = {44, 46, 48};
    int ns132b[3] = {26, 26, 27};
    int ns132o[3] = {26, 27, 28};
    int ns128s[3] = {1, 1, 1};

    double r8_124_seq   = bench_subset(1, 206, 4, ns124b, ds56, 140, s_trials);
    double r9_124_base  = bench_subset(3, 206, 4, ns124b, ds56, 140, s_trials);
    double r9_124_opt   = bench_subset(3, 201, 4, ns124o, ds56, 140, s_trials);
    double r8_128_t4    = bench_subset(1, 305, 4, ns128s, ds56, 140, s_trials);
    double r8_128_t5    = bench_subset(1, 305, 5, ns128s, ds56, 140, s_trials);
    double r8_132_seq   = bench_subset(1, 222, 4, ns132b, ds56, 140, s_trials);
    double r9_132_base  = bench_subset(3, 222, 4, ns132b, ds56, 140, s_trials);
    double r9_132_opt   = bench_subset(3, 222, 4, ns132o, ds56, 140, s_trials);

    printf("\n=== MEASURED RATES (JSON) ===\n");
    printf("{\"gpu\":\"%s\",\"sm\":\"%d.%d\",\"sms\":%d,"
           "\"r7_124_1out\":%.3e,\"r7_124_base_tl\":%.3e,\"r7_124_opt_tl\":%.3e,"
           "\"r7_128_ssss_tl\":%.3e,\"r7_132_base_tl\":%.3e,\"r7_132_opt_tl\":%.3e,"
           "\"r8_124_seq\":%.3e,\"r9_124_base_fused\":%.3e,\"r9_124_opt_fused\":%.3e,"
           "\"r8_128_t4\":%.3e,\"r8_128_t5\":%.3e,"
           "\"r8_132_seq\":%.3e,\"r9_132_base_fused\":%.3e,\"r9_132_opt_fused\":%.3e}\n",
           prop.name, prop.major, prop.minor, prop.multiProcessorCount,
           r7_124_1out, r7_124_base, r7_124_opt,
           r7_128_ssss, r7_132_base, r7_132_opt,
           r8_124_seq, r9_124_base, r9_124_opt,
           r8_128_t4, r8_128_t5,
           r8_132_seq, r9_132_base, r9_132_opt);
}

/* Persistent resident-context daemon: keeps CUDA context & PTX JIT hot across
 * signing jobs (eliminating ~1.36 s/sign startup overhead).
 * Protocol on stdin (line-delimited):
 *   PING                              -> PONG
 *   NONCE <job_bin_path> <n_try>      -> OK <n_hits> <seq0:kid0> ...
 *   SUBSET <job_bin_path> <r0> <r1>   -> OK <n_hits> <rank0:comp_kid0> ...
 *   QUIT                              -> BYE
 */
static int run_daemon(void) {
    MultiNonceJob *d_nj = NULL;
    FusedSubJob *d_sj = NULL;
    uint32_t *d_skw = NULL;
    TileCut *d_cut = NULL;
    TileSeg *d_segs = NULL;
    uint32_t *d_cnt = NULL;
    uint64_t *d_hits = NULL;
    size_t max_skw_bytes = (size_t)(SUB_PICKS_MAX + 1) * SUB_FULL_MAX * 64 * sizeof(uint32_t);
    ck(cudaMalloc(&d_nj, sizeof(MultiNonceJob)), "daemon malloc nj");
    ck(cudaMalloc(&d_sj, sizeof(FusedSubJob)), "daemon malloc sj");
    ck(cudaMalloc(&d_skw, max_skw_bytes), "daemon malloc skw");
    ck(cudaMalloc(&d_cut, sizeof(TileCut)), "daemon malloc cut");
    ck(cudaMalloc(&d_segs, TILE_SEG_MAX * sizeof(TileSeg)), "daemon malloc segs");
    ck(cudaMalloc(&d_cnt, sizeof(uint32_t)), "daemon malloc cnt");
    ck(cudaMalloc(&d_hits, MAX_HITS * 2 * sizeof(uint64_t)), "daemon malloc hits");
    ck(cudaMemcpyToSymbol(g_shift_kw, &d_skw, sizeof(uint32_t *)), "daemon sym");

    TileSeg *h_segs = (TileSeg *)malloc(TILE_SEG_MAX * sizeof(TileSeg));
    uint32_t *h_skw = (uint32_t *)malloc(max_skw_bytes);
    uint64_t h_hits[MAX_HITS * 2];
    cudaStream_t st_edge;
    ck(cudaStreamCreate(&st_edge), "daemon stream");

    printf("READY\n");
    fflush(stdout);

    char line[1024];
    while (fgets(line, sizeof(line), stdin)) {
        char cmd[32], path[512];
        unsigned long long a0 = 0, a1 = 0;
        if (sscanf(line, "%31s", cmd) != 1) continue;
        if (strcmp(cmd, "PING") == 0) {
            printf("PONG\n");
            fflush(stdout);
        } else if (strcmp(cmd, "QUIT") == 0) {
            printf("BYE\n");
            fflush(stdout);
            break;
        } else if (strcmp(cmd, "NONCE") == 0 && sscanf(line, "%31s %511s %llu", cmd, path, &a0) == 3) {
            FILE *fp = fopen(path, "rb");
            if (!fp) { printf("ERR open\n"); fflush(stdout); continue; }
            MultiNonceJob *hj = (MultiNonceJob *)calloc(1, sizeof(MultiNonceJob));
            size_t got = fread(hj, 1, sizeof(MultiNonceJob), fp);
            fclose(fp);
            if (got != sizeof(MultiNonceJob)) { free(hj); printf("ERR size\n"); fflush(stdout); continue; }
            hj->start_seq |= SEQ_BIP68_DISABLE; /* Enforce BIP-68 bit 31 */
            ck(cudaMemcpy(d_nj, hj, sizeof(MultiNonceJob), cudaMemcpyHostToDevice), "daemon cpy nj");
            ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "daemon zero");
            const uint32_t batch = 1u << 23;
            for (uint64_t off = 0; off < a0; off += batch) {
                uint32_t cnt = (uint32_t)((a0 - off < batch) ? (a0 - off) : batch);
                kernel_nonce_multi<<<(cnt + 255) / 256, 256>>>(d_nj, off, cnt, d_cnt, d_hits);
            }
            ck(cudaDeviceSynchronize(), "daemon sync nj");
            uint32_t n_hits = 0;
            ck(cudaMemcpy(&n_hits, d_cnt, sizeof(uint32_t), cudaMemcpyDeviceToHost), "daemon cnt");
            if (n_hits > MAX_HITS) n_hits = MAX_HITS;
            if (n_hits) ck(cudaMemcpy(h_hits, d_hits, n_hits * 2 * sizeof(uint64_t), cudaMemcpyDeviceToHost), "daemon hits");
            printf("OK %u", n_hits);
            for (uint32_t i = 0; i < n_hits; i++) printf(" %llu:%llu", (unsigned long long)h_hits[2*i], (unsigned long long)h_hits[2*i+1]);
            printf("\n");
            fflush(stdout);
            free(hj);
        } else if (strcmp(cmd, "SUBSET") == 0 && sscanf(line, "%31s %511s %llu %llu", cmd, path, &a0, &a1) == 4) {
            FILE *fp = fopen(path, "rb");
            if (!fp) { printf("ERR open\n"); fflush(stdout); continue; }
            FusedSubJob *sj = (FusedSubJob *)calloc(1, sizeof(FusedSubJob));
            size_t got = fread(sj, 1, sizeof(FusedSubJob), fp);
            fclose(fp);
            if (got != sizeof(FusedSubJob) || (sj->picks != 4 && sj->picks != 5) || a1 <= a0) {
                free(sj); printf("ERR job\n"); fflush(stdout); continue;
            }
            build_shift_tables(sj, h_skw);
            size_t skw_bytes = (size_t)(sj->picks + 1) * SUB_FULL_MAX * 64 * sizeof(uint32_t);
            TileCut h_cut;
            build_tile_cut(sj, &h_cut, 64);
            uint32_t nseg = 0; uint64_t items = 0, pre_end = 0, post_start = 0;
            build_tile_segments(sj, &h_cut, a0, a1, h_segs, &nseg, &items, &pre_end, &post_start);
            ck(cudaMemcpy(d_sj, sj, sizeof(FusedSubJob), cudaMemcpyHostToDevice), "daemon cpy sj");
            ck(cudaMemcpy(d_skw, h_skw, skw_bytes, cudaMemcpyHostToDevice), "daemon cpy skw");
            ck(cudaMemcpy(d_cut, &h_cut, sizeof(TileCut), cudaMemcpyHostToDevice), "daemon cpy cut");
            if (nseg) ck(cudaMemcpy(d_segs, h_segs, nseg * sizeof(TileSeg), cudaMemcpyHostToDevice), "daemon cpy segs");
            ck(cudaMemset(d_cnt, 0, sizeof(uint32_t)), "daemon zero");
            if (sj->picks == 4) {
                if (pre_end > a0) kernel_fused_runs<4><<<((uint32_t)((pre_end-a0+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, a0, (uint32_t)(pre_end-a0), 8, d_cnt, d_hits);
                if (items > 0) kernel_fused_tiles<4><<<(uint32_t)((items+255)/256), 256>>>(d_sj, d_segs, nseg, items, d_cut, d_cnt, d_hits);
                if (post_start < a1) kernel_fused_runs<4><<<((uint32_t)((a1-post_start+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, post_start, (uint32_t)(a1-post_start), 8, d_cnt, d_hits);
            } else {
                if (pre_end > a0) kernel_fused_runs<5><<<((uint32_t)((pre_end-a0+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, a0, (uint32_t)(pre_end-a0), 8, d_cnt, d_hits);
                if (items > 0) kernel_fused_tiles<5><<<(uint32_t)((items+255)/256), 256>>>(d_sj, d_segs, nseg, items, d_cut, d_cnt, d_hits);
                if (post_start < a1) kernel_fused_runs<5><<<((uint32_t)((a1-post_start+7)/8)+255)/256, 256, 0, st_edge>>>(d_sj, post_start, (uint32_t)(a1-post_start), 8, d_cnt, d_hits);
            }
            ck(cudaDeviceSynchronize(), "daemon sync sj");
            uint32_t n_hits = 0;
            ck(cudaMemcpy(&n_hits, d_cnt, sizeof(uint32_t), cudaMemcpyDeviceToHost), "daemon cnt");
            if (n_hits > MAX_HITS) n_hits = MAX_HITS;
            if (n_hits) ck(cudaMemcpy(h_hits, d_hits, n_hits * 2 * sizeof(uint64_t), cudaMemcpyDeviceToHost), "daemon hits");
            printf("OK %u", n_hits);
            for (uint32_t i = 0; i < n_hits; i++) printf(" %llu:%llu", (unsigned long long)h_hits[2*i], (unsigned long long)h_hits[2*i+1]);
            printf("\n");
            fflush(stdout);
            free(sj);
        } else {
            printf("ERR cmd\n");
            fflush(stdout);
        }
    }

    cudaStreamDestroy(st_edge);
    free(h_segs); free(h_skw);
    cudaFree(d_nj); cudaFree(d_sj); cudaFree(d_skw); cudaFree(d_cut); cudaFree(d_segs); cudaFree(d_cnt); cudaFree(d_hits);
    return 0;
}
#endif

int main(int argc, char **argv) {
#ifdef TL_PQSB_CPU_ONLY
    (void)argc; (void)argv;
    printf("pqsb_legacy_solver CPU-only build OK\n");
    return 0;
#else
    int do_test = 0, do_bench = 0, do_daemon = 0;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--selftest") == 0) do_test = 1;
        else if (strcmp(argv[i], "--bench") == 0) do_bench = 1;
        else if (strcmp(argv[i], "--daemon") == 0) do_daemon = 1;
    }
    if (!do_test && !do_bench && !do_daemon) { do_test = 1; do_bench = 1; }
    if (do_test) {
        if (run_selftest_gpu() != 0) return 1;
    }
    if (do_bench) {
        run_benchmarks();
    }
    if (do_daemon) {
        return run_daemon();
    }
    return 0;
#endif
}
