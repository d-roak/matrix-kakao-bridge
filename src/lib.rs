pub mod appservice;
pub mod config;
pub mod crypto;
pub mod device;
pub mod engine;
pub mod kakao;
pub mod matrix;
pub mod media;
pub mod render;
pub mod state;

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch.
#[must_use]
pub fn now() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Lowercase hex SHA-1, used for change detection and stable file names.
#[must_use]
pub fn sha1_hex(data: &[u8]) -> String {
	use sha1::{Digest, Sha1};
	Sha1::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}
