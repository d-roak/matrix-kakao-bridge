//! KakaoTalk local database field encryption (docs/protocol-spec.md section 2).

use aes::Aes256;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use sha1::{Digest, Sha1};

const PREFIX: [&str; 32] = [
	"",
	"",
	"12",
	"24",
	"18",
	"30",
	"36",
	"12",
	"48",
	"7",
	"35",
	"40",
	"17",
	"23",
	"29",
	"isabel",
	"kale",
	"sulli",
	"van",
	"merry",
	"kyle",
	"james",
	"maddux",
	"tony",
	"hayden",
	"paul",
	"elijah",
	"dorothy",
	"sally",
	"bran",
	"extr.ursra",
	"veil",
];
const PASSWORD: [u8; 16] = [
	0x16, 0x08, 0x09, 0x6F, 0x02, 0x17, 0x2B, 0x08, 0x21, 0x21, 0x0A, 0x10, 0x03, 0x03, 0x07, 0x06,
];
const IV: [u8; 16] = [
	0x0F, 0x08, 0x01, 0x00, 0x19, 0x47, 0x25, 0xDC, 0x15, 0xF5, 0x17, 0xE0, 0xE1, 0x15, 0x0C, 0x35,
];
/// Passphrase input for the `crypto_user_database` key (section 2.4).
const USER_DB_PASSWORD: [u8; 16] = [4, 15, 81, 123, 77, 5, 23, 99, 2, 111, 10, 31, 54, 29, 109, 97];

pub fn salt(user_id: i64, enc: i64) -> Result<[u8; 16]> {
	// Upstream falls back to an all-zero salt here, which fails silently. Reject instead.
	ensure!(user_id > 0, "user id must be positive to derive a salt");
	let prefix = usize::try_from(enc)
		.ok()
		.and_then(|i| PREFIX.get(i))
		.with_context(|| format!("unsupported enc type {enc}, allowed 0..=31"))?;
	let mut out = [0u8; 16];
	for (dst, src) in out.iter_mut().zip(format!("{prefix}{user_id}").bytes()) {
		*dst = src;
	}
	Ok(out)
}

/// PKCS#12 v1 KDF (RFC 7292 appendix B), SHA-1, ID 1, 2 iterations, 32 byte output.
fn derive_key(salt: &[u8; 16]) -> [u8; 32] {
	// BMPString of the password plus a terminating NUL character.
	let password: Vec<u8> = PASSWORD.iter().chain([0u8].iter()).flat_map(|&c| [0, c]).collect();
	let fill = |src: &[u8]| -> [u8; 64] { std::array::from_fn(|i| src[i % src.len()]) };
	let mut input = [fill(salt), fill(&password)];
	let mut out = [0u8; 40];
	for block in out.chunks_mut(20) {
		let first = Sha1::new()
			.chain_update([1u8; 64])
			.chain_update(input.concat())
			.finalize();
		let a = Sha1::digest(first);
		block.copy_from_slice(&a);
		let b = fill(&a);
		for chunk in &mut input {
			// chunk = (chunk + b + 1) mod 2^512, big endian
			let mut carry = 1u16;
			for (x, y) in chunk.iter_mut().zip(b).rev() {
				let sum = u16::from(*x) + u16::from(y) + carry;
				*x = sum.to_le_bytes()[0];
				carry = sum >> 8;
			}
		}
	}
	std::array::from_fn(|i| out[i])
}

/// Decrypts one column value. Errors never carry the ciphertext, so it cannot leak into Matrix or logs.
pub fn decrypt(user_id: i64, enc: i64, value: &str) -> Result<String> {
	// Empty containers and enc 0 are stored as plaintext.
	if enc == 0 || matches!(value, "" | "{}" | "[]") {
		return Ok(value.to_owned());
	}
	let key = derive_key(&salt(user_id, enc)?);
	let mut data = STANDARD.decode(value).context("encrypted field is not base64")?;
	if data.is_empty() || data.len() % 16 != 0 {
		bail!("ciphertext length is not a positive multiple of 16");
	}
	// block_padding::Pkcs7 checks every padding byte.
	let plain = cbc::Decryptor::<Aes256>::new(&key.into(), &IV.into())
		.decrypt_padded_mut::<Pkcs7>(&mut data)
		.map_err(|_| anyhow::anyhow!("bad padding (wrong user id or enc type?)"))?;
	String::from_utf8(plain.to_vec()).context("decrypted field is not UTF-8")
}

/// 32 byte SQLCipher passphrase from the `userDbPassPhraseSalt` seed.
#[must_use]
pub fn user_db_key(seed: i64) -> [u8; 32] {
	let mut salt = [0u8; 16];
	for (dst, src) in salt.iter_mut().zip(format!("se{seed}ed").bytes()) {
		*dst = src;
	}
	pbkdf2::pbkdf2_hmac_array::<sha2::Sha256, 32>(&USER_DB_PASSWORD, &salt, 4096)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Spec section 2.3, from kakaodecrypt.test.py (WTFPL).
	#[test]
	fn decrypt_vectors() {
		let vectors: [(i64, i64, &str, &str); 10] = [
			(216658451, 17, "UHVw8VBhUhdbIFTlvdBXdA==", "Hey friends!"),
			(240440409, 22, "pBO6rG5DQmOOfRwyoV6nqw==", "ㄱㅇㄷ"),
			(195847548, 24, "IICZJO/83CXZWZhNmiWmHg==", "It's ok"),
			(283456151, 26, "gYKexDBLvO7OwDqjD58LlQ==", "i have lasers"),
			(
				77289285161409090,
				26,
				"6ooWLeWv/zcVSNsm8X44SOqc/Yg9u2wYe9HolLxmLOw=",
				"끙끙거리면서",
			),
			(749346, 27, "rB5tNoqR5OWeuvC4OC3shQ==", "ㅋㅋ"),
			(
				16996603,
				28,
				"Q8VGaqRdqzOor5W6xn27jZJSEx1I8Z4fhUP4M8eguyc=",
				"ㅋㅋㅋㅋㅋㅋㅋㅋ",
			),
			(3569453, 29, "8lcerV0hiB3p/oo44pgBZQ==", "ㅇㅋ"),
			(6760637124146206193, 30, "sF1bOvuVAJVY7BWQ0m17Xg==", "Hi"),
			(387216304, 31, "RcrN4TWyfEL0p6O+yWtOpw==", "홍"),
		];
		for (user, enc, cipher, plain) in vectors {
			assert_eq!(decrypt(user, enc, cipher).unwrap(), plain, "user {user} enc {enc}");
		}
	}

	#[test]
	fn salt_vectors() {
		let padded = |s: &str| {
			let mut out = [0u8; 16];
			out[..s.len()].copy_from_slice(s.as_bytes());
			out
		};
		// enc 0..=21 with id 1234, spelled out where the spec does and by prefix table otherwise.
		let expected = [
			"1234",
			"1234",
			"121234",
			"241234",
			"181234",
			"301234",
			"361234",
			"121234",
			"481234",
			"71234",
			"351234",
			"401234",
			"171234",
			"231234",
			"291234",
			"isabel1234",
			"kale1234",
			"sulli1234",
			"van1234",
			"merry1234",
			"kyle1234",
			"james1234",
		];
		for (enc, want) in (0..).zip(expected) {
			assert_eq!(salt(1234, enc).unwrap(), padded(want), "enc {enc}");
		}
		assert_eq!(salt(216658451, 17).unwrap(), padded("sulli216658451"));
		// truncation to 16 bytes
		assert_eq!(salt(6760637124146206193, 30).unwrap(), *b"extr.ursra676063");
	}

	#[test]
	fn rejects_bad_input() {
		assert!(salt(1234, 42).is_err());
		assert!(salt(1234, -1).is_err());
		// Deviation from upstream, as the spec requires: no zero salt.
		assert!(salt(0, 1).is_err());
		assert!(salt(-1, 1).is_err());
		// The upstream "24 NUL characters pass through" case must not be copied.
		assert!(decrypt(1234, 1, &"\0".repeat(24)).is_err());
		assert!(decrypt(1234, 1, "AAAA").is_err());
		// wrong user id gives bad padding
		assert!(decrypt(216658452, 17, "UHVw8VBhUhdbIFTlvdBXdA==").is_err());
	}

	#[test]
	fn passthrough() {
		for v in ["", "{}", "[]"] {
			assert_eq!(decrypt(1, 31, v).unwrap(), v);
		}
		assert_eq!(decrypt(1, 0, "plain").unwrap(), "plain");
	}
}
