//! Helpers shared by unit and integration tests. Not part of the app.

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use aes::Aes128;

/// AES-128-CBC with PKCS#7 padding, the way an HLS packager encrypts a segment.
pub fn aes128_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    let pad = 16 - plain.len() % 16;
    let mut data = plain.to_vec();
    data.extend(std::iter::repeat(pad as u8).take(pad));
    let cipher = Aes128::new_from_slice(key).expect("16-byte key");
    let mut previous = *iv;
    let (blocks, _) = aes::Block::slice_as_chunks_mut(&mut data[..]);
    for block in blocks.iter_mut() {
        for (b, p) in block.iter_mut().zip(previous.iter()) {
            *b ^= p;
        }
        cipher.encrypt_block(block);
        previous.copy_from_slice(&block[..]);
    }
    data
}

/// Deterministic pseudo-random bytes (xorshift), so tests need no fixture files.
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}
