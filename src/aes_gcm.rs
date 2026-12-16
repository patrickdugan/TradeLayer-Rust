//! Stand-alone NIST FIPS 197 AES-256, NIST SP 800-38D AES-256-GCM,
//! RFC 2104 HMAC-SHA256, and RFC 5869 HKDF-SHA256.
//!
//! Used by `pqsb_vault_store` to encrypt PQSB-Legacy vault secrets and
//! pre-solved unilateral exit transactions at rest, and by RFC 6979 co-signing.
//! Zero external crates, `#![forbid(unsafe_code)]`, verified against official
//! NIST SP 800-38D and RFC 5869 test vectors.

use crate::hash256::sha256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AesGcmError {
    AuthenticationFailed,
    OutputTooLarge,
}

impl core::fmt::Display for AesGcmError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for AesGcmError {}

// ---------------------------------------------------------------------------
// Constant-time equality & best-effort buffer wipe
// ---------------------------------------------------------------------------

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for slot in buf.iter_mut() {
        *slot = 0;
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// RFC 2104 HMAC-SHA256 & RFC 5869 HKDF-SHA256
// ---------------------------------------------------------------------------

pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let kh = sha256(key);
        k_block[..32].copy_from_slice(&kh);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner_in = Vec::with_capacity(64 + msg.len());
    inner_in.extend_from_slice(&ipad);
    inner_in.extend_from_slice(msg);
    let inner_hash = sha256(&inner_in);
    zeroize_bytes(&mut inner_in);

    let mut outer_in = [0u8; 96];
    outer_in[..64].copy_from_slice(&opad);
    outer_in[64..].copy_from_slice(&inner_hash);
    let out = sha256(&outer_in);
    zeroize_bytes(&mut k_block);
    zeroize_bytes(&mut ipad);
    zeroize_bytes(&mut opad);
    zeroize_bytes(&mut outer_in);
    out
}

pub(crate) fn hkdf_sha256_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    if salt.is_empty() {
        hmac_sha256(&[0u8; 32], ikm)
    } else {
        hmac_sha256(salt, ikm)
    }
}

pub(crate) fn hkdf_sha256_expand(
    prk: &[u8; 32],
    info: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, AesGcmError> {
    if out_len > 255 * 32 {
        return Err(AesGcmError::OutputTooLarge);
    }
    let n = out_len.div_ceil(32);
    let mut okm = Vec::with_capacity(n * 32);
    let mut prev: Vec<u8> = Vec::new();
    for counter in 1..=n {
        let mut input = Vec::with_capacity(prev.len() + info.len() + 1);
        input.extend_from_slice(&prev);
        input.extend_from_slice(info);
        input.push(counter as u8);
        let t = hmac_sha256(prk, &input);
        zeroize_bytes(&mut input);
        okm.extend_from_slice(&t);
        prev = t.to_vec();
    }
    zeroize_bytes(&mut prev);
    okm.truncate(out_len);
    Ok(okm)
}

pub(crate) fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, AesGcmError> {
    let mut prk = hkdf_sha256_extract(salt, ikm);
    let res = hkdf_sha256_expand(&prk, info, out_len);
    zeroize_bytes(&mut prk);
    res
}

// ---------------------------------------------------------------------------
// FIPS 197 AES-256
// ---------------------------------------------------------------------------

#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

const RCON: [u8; 8] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80];

struct Aes256Key {
    rk: [[u8; 16]; 15],
}

impl Drop for Aes256Key {
    fn drop(&mut self) {
        for r in &mut self.rk {
            zeroize_bytes(r);
        }
    }
}

impl Aes256Key {
    fn new(key: &[u8; 32]) -> Self {
        let mut w = [[0u8; 4]; 60];
        for i in 0..8 {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        for i in 8..60 {
            let mut temp = w[i - 1];
            if i % 8 == 0 {
                temp = [
                    SBOX[usize::from(temp[1])] ^ RCON[i / 8 - 1],
                    SBOX[usize::from(temp[2])],
                    SBOX[usize::from(temp[3])],
                    SBOX[usize::from(temp[0])],
                ];
            } else if i % 8 == 4 {
                temp = [
                    SBOX[usize::from(temp[0])],
                    SBOX[usize::from(temp[1])],
                    SBOX[usize::from(temp[2])],
                    SBOX[usize::from(temp[3])],
                ];
            }
            for (j, &tv) in temp.iter().enumerate() {
                w[i][j] = w[i - 8][j] ^ tv;
            }
        }
        let mut rk = [[0u8; 16]; 15];
        for (r, rk_row) in rk.iter_mut().enumerate() {
            for c in 0..4 {
                rk_row[4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        for slot in &mut w {
            zeroize_bytes(slot);
        }
        Self { rk }
    }

    fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut s = *input;
        for (byte, &k) in s.iter_mut().zip(&self.rk[0]) {
            *byte ^= k;
        }
        for r in 1..=14 {
            // SubBytes
            for b in &mut s {
                *b = SBOX[usize::from(*b)];
            }
            // ShiftRows (column-major layout: s[4*col + row])
            let t = s;
            s[1] = t[5];
            s[5] = t[9];
            s[9] = t[13];
            s[13] = t[1];

            s[2] = t[10];
            s[6] = t[14];
            s[10] = t[2];
            s[14] = t[6];

            s[3] = t[15];
            s[7] = t[3];
            s[11] = t[7];
            s[15] = t[11];

            if r < 14 {
                // MixColumns
                for c in 0..4 {
                    let i = 4 * c;
                    let a0 = s[i];
                    let a1 = s[i + 1];
                    let a2 = s[i + 2];
                    let a3 = s[i + 3];
                    let x0 = xtime(a0);
                    let x1 = xtime(a1);
                    let x2 = xtime(a2);
                    let x3 = xtime(a3);
                    s[i] = x0 ^ x1 ^ a1 ^ a2 ^ a3;
                    s[i + 1] = a0 ^ x1 ^ x2 ^ a2 ^ a3;
                    s[i + 2] = a0 ^ a1 ^ x2 ^ x3 ^ a3;
                    s[i + 3] = x0 ^ a0 ^ a1 ^ a2 ^ x3;
                }
            }
            // AddRoundKey
            for (byte, &k) in s.iter_mut().zip(&self.rk[r]) {
                *byte ^= k;
            }
        }
        s
    }
}

#[inline]
fn xtime(x: u8) -> u8 {
    let shifted = x << 1;
    let mask = 0u8.wrapping_sub(x >> 7);
    shifted ^ (0x1b & mask)
}

// ---------------------------------------------------------------------------
// NIST SP 800-38D GHASH & AES-256-GCM (96-bit nonce, 128-bit tag)
// ---------------------------------------------------------------------------

fn gf128_mul(x: u128, y: u128) -> u128 {
    // Bit-reflected GF(2^128) multiplication per NIST SP 800-38D Algorithm 1.
    // MSB (bit 127) represents polynomial coefficient x^0; R = 0xe1 << 120.
    const R: u128 = 0xe100_0000_0000_0000_0000_0000_0000_0000;
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        let mask = 0u128.wrapping_sub(bit);
        z ^= v & mask;
        let lsb = v & 1;
        let rmask = 0u128.wrapping_sub(lsb);
        v = (v >> 1) ^ (R & rmask);
    }
    z
}

fn ghash(h_bytes: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let h = u128::from_be_bytes(*h_bytes);
    let mut y = 0u128;

    let mut absorb = |data: &[u8]| {
        let mut chunks = data.chunks_exact(16);
        for chunk in &mut chunks {
            let blk = u128::from_be_bytes(chunk.try_into().expect("16-byte block"));
            y = gf128_mul(y ^ blk, h);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut padded = [0u8; 16];
            padded[..rem.len()].copy_from_slice(rem);
            let blk = u128::from_be_bytes(padded);
            y = gf128_mul(y ^ blk, h);
        }
    };

    absorb(aad);
    absorb(ciphertext);

    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let ct_bits = (ciphertext.len() as u64).wrapping_mul(8);
    let mut len_block = [0u8; 16];
    len_block[..8].copy_from_slice(&aad_bits.to_be_bytes());
    len_block[8..].copy_from_slice(&ct_bits.to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_block), h);
    y.to_be_bytes()
}

fn gctr(cipher: &Aes256Key, icb: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut cb = *icb;
    let mut ctr = u32::from_be_bytes(cb[12..16].try_into().expect("4-byte counter"));
    for chunk in data.chunks(16) {
        cb[12..16].copy_from_slice(&ctr.to_be_bytes());
        let ks = cipher.encrypt_block(&cb);
        for (&d, &k) in chunk.iter().zip(ks.iter()) {
            out.push(d ^ k);
        }
        ctr = ctr.wrapping_add(1);
    }
    out
}

fn j0_from_nonce96(nonce: &[u8; 12]) -> [u8; 16] {
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    j0
}

fn inc32(block: &[u8; 16]) -> [u8; 16] {
    let mut out = *block;
    let ctr = u32::from_be_bytes(out[12..16].try_into().expect("4-byte counter")).wrapping_add(1);
    out[12..16].copy_from_slice(&ctr.to_be_bytes());
    out
}

/// Authenticated encryption under AES-256-GCM (96-bit nonce, 128-bit tag).
/// Returns `(ciphertext, tag)`.
pub fn aes256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let cipher = Aes256Key::new(key);
    let h = cipher.encrypt_block(&[0u8; 16]);
    let j0 = j0_from_nonce96(nonce);
    let icb = inc32(&j0);
    let ciphertext = gctr(&cipher, &icb, plaintext);
    let s = ghash(&h, aad, &ciphertext);
    let tag_vec = gctr(&cipher, &j0, &s);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&tag_vec);
    (ciphertext, tag)
}

/// Authenticated decryption under AES-256-GCM. Verifies the 128-bit tag in
/// constant time before returning plaintext.
pub fn aes256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, AesGcmError> {
    let cipher = Aes256Key::new(key);
    let h = cipher.encrypt_block(&[0u8; 16]);
    let j0 = j0_from_nonce96(nonce);
    let s = ghash(&h, aad, ciphertext);
    let expected_vec = gctr(&cipher, &j0, &s);
    if !ct_eq(&expected_vec, tag) {
        return Err(AesGcmError::AuthenticationFailed);
    }
    let icb = inc32(&j0);
    Ok(gctr(&cipher, &icb, ciphertext))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        clean
            .as_bytes()
            .chunks_exact(2)
            .map(|p| u8::from_str_radix(core::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn fips_197_aes256_vector() {
        let key: [u8; 32] = unhex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
            .try_into()
            .unwrap();
        let pt: [u8; 16] = unhex("00112233445566778899aabbccddeeff").try_into().unwrap();
        let ct = Aes256Key::new(&key).encrypt_block(&pt);
        assert_eq!(hex(&ct), "8ea2b7ca516745bfeafc49904b496089");
    }

    #[test]
    fn nist_sp800_38d_aes256_gcm_test_cases_13_14_15_16() {
        // Test Case 13: empty plaintext, empty AAD, all-zero key/nonce
        let k0 = [0u8; 32];
        let n0 = [0u8; 12];
        let (ct, tag) = aes256_gcm_encrypt(&k0, &n0, &[], &[]);
        assert!(ct.is_empty());
        assert_eq!(hex(&tag), "530f8afbc74536b9a963b4f1c4cb738b");
        assert_eq!(aes256_gcm_decrypt(&k0, &n0, &[], &ct, &tag).unwrap(), b"");

        // Test Case 14: 16-byte all-zero plaintext, empty AAD
        let (ct, tag) = aes256_gcm_encrypt(&k0, &n0, &[], &[0u8; 16]);
        assert_eq!(hex(&ct), "cea7403d4d606b6e074ec5d3baf39d18");
        assert_eq!(hex(&tag), "d0d1c8a799996bf0265b98b5d48ab919");
        assert_eq!(
            aes256_gcm_decrypt(&k0, &n0, &[], &ct, &tag).unwrap(),
            vec![0u8; 16]
        );

        // Test Case 15: 64-byte plaintext, empty AAD
        let key: [u8; 32] = unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = unhex("cafebabefacedbaddecaf888").try_into().unwrap();
        let pt = unhex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b391aafd255",
        );
        let (ct, tag) = aes256_gcm_encrypt(&key, &nonce, &[], &pt);
        assert_eq!(
            hex(&ct),
            "522dc1f099567d07f47f37a32a84427d\
             643a8cdcbfe5c0c97598a2bd2555d1aa\
             8cb08e48590dbb3da7b08b1056828838\
             c5f61e6393ba7a0abcc9f662898015ad"
        );
        assert_eq!(hex(&tag), "b094dac5d93471bdec1a502270e3cc6c");
        assert_eq!(aes256_gcm_decrypt(&key, &nonce, &[], &ct, &tag).unwrap(), pt);

        // Test Case 16: 60-byte plaintext, 20-byte AAD
        let pt16 = unhex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b39",
        );
        let aad16 = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let (ct16, tag16) = aes256_gcm_encrypt(&key, &nonce, &aad16, &pt16);
        assert_eq!(
            hex(&ct16),
            "522dc1f099567d07f47f37a32a84427d\
             643a8cdcbfe5c0c97598a2bd2555d1aa\
             8cb08e48590dbb3da7b08b1056828838\
             c5f61e6393ba7a0abcc9f662"
        );
        assert_eq!(hex(&tag16), "76fc6ece0f4e1768cddf8853bb2d551b");
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &aad16, &ct16, &tag16).unwrap(),
            pt16
        );

        // Tamper detection (AAD, ciphertext, tag, nonce)
        let mut bad_tag = tag16;
        bad_tag[0] ^= 1;
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &aad16, &ct16, &bad_tag),
            Err(AesGcmError::AuthenticationFailed)
        );
        let mut bad_aad = aad16.clone();
        bad_aad[0] ^= 1;
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &bad_aad, &ct16, &tag16),
            Err(AesGcmError::AuthenticationFailed)
        );
        let mut bad_ct = ct16.clone();
        bad_ct[5] ^= 0x80;
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, &aad16, &bad_ct, &tag16),
            Err(AesGcmError::AuthenticationFailed)
        );
    }

    #[test]
    fn rfc_5869_hkdf_sha256_test_case_1() {
        let ikm = unhex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let salt = unhex("000102030405060708090a0b0c");
        let info = unhex("f0f1f2f3f4f5f6f7f8f9");
        let prk = hkdf_sha256_extract(&salt, &ikm);
        assert_eq!(
            hex(&prk),
            "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"
        );
        let okm = hkdf_sha256(&salt, &ikm, &info, 42).unwrap();
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }
}
