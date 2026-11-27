//! Downloads KakaoTalk media. URLs are secrets: they never reach logs or errors.

use crate::sha1_hex;
use reqwest::{
	Url,
	dns::{Addrs, Name, Resolve, Resolving},
	redirect,
};
use std::{
	net::{IpAddr, SocketAddr},
	sync::Arc,
	time::Duration,
};

pub const MAX_BYTES: usize = 50 * 1024 * 1024;

#[derive(Debug)]
pub enum MediaError {
	/// Retrying cannot help; post a placeholder.
	Final(String),
	/// Network or server trouble; try again later.
	Retry(String),
}

fn allowed(url: &Url) -> bool {
	url.scheme() == "https"
		&& url.port_or_known_default() == Some(443)
		&& url.host_str().is_some_and(|h| {
			h.ends_with(".kakaocdn.net")
				|| matches!(h, "dn-m.talk.kakao.com" | "dn.talk.kakao.com" | "mud-kage.kakao.com")
		})
}

fn public(ip: IpAddr) -> bool {
	match ip.to_canonical() {
		IpAddr::V4(v4) => {
			let [a, b, ..] = v4.octets();
			!(v4.is_private()
				|| v4.is_loopback()
				|| v4.is_link_local()
				|| v4.is_broadcast()
				|| v4.is_multicast()
				|| a == 0 || a >= 240
				|| (a == 100 && (64..128).contains(&b)))
		}
		// Only global unicast, 2000::/3.
		IpAddr::V6(v6) => v6.segments()[0] & 0xe000 == 0x2000,
	}
}

/// DNS resolver that drops non-public addresses, so a redirect or rebinding cannot reach the LAN.
struct PublicOnly;

impl Resolve for PublicOnly {
	fn resolve(&self, name: Name) -> Resolving {
		Box::pin(async move {
			let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
				.await?
				.filter(|a| public(a.ip()))
				.collect();
			if addrs.is_empty() {
				return Err("host has no public address".into());
			}
			Ok(Box::new(addrs.into_iter()) as Addrs)
		})
	}
}

#[derive(Debug, Clone)]
pub struct Media {
	client: reqwest::Client,
	check: fn(&Url) -> bool,
}

impl Media {
	pub fn new() -> reqwest::Result<Self> {
		let redirects = redirect::Policy::custom(|attempt| {
			if attempt.previous().len() < 5 && allowed(attempt.url()) {
				attempt.follow()
			} else {
				attempt.error("redirect not allowed")
			}
		});
		let client = reqwest::Client::builder()
			.timeout(Duration::from_secs(60))
			.redirect(redirects)
			.dns_resolver(Arc::new(PublicOnly))
			.no_proxy()
			.build()?;
		Ok(Self { client, check: allowed })
	}

	/// No host or address restrictions. Only for tests against a local server; no setting selects it.
	#[doc(hidden)]
	#[must_use]
	pub fn unrestricted_for_tests() -> Self {
		Self {
			client: reqwest::Client::new(),
			check: |_| true,
		}
	}

	pub async fn fetch(&self, url: &str, size: Option<u64>, sha1: Option<&str>) -> Result<Vec<u8>, MediaError> {
		let url = Url::parse(url).map_err(|_| MediaError::Final("invalid media URL".into()))?;
		if !(self.check)(&url) {
			return Err(MediaError::Final("media host is not allowed".into()));
		}
		let retry = |e: reqwest::Error| MediaError::Retry(e.without_url().to_string());
		let mut response = self.client.get(url).send().await.map_err(retry)?;
		let status = response.status();
		match status.as_u16() {
			200 => {}
			401 | 403 | 404 | 410 => return Err(MediaError::Final("media link expired".into())),
			429 | 500..=599 => return Err(MediaError::Retry(format!("media server answered {status}"))),
			_ => return Err(MediaError::Final(format!("media server answered {status}"))),
		}
		let too_big = || MediaError::Final("media is larger than 50 MiB".into());
		let mut data = Vec::new();
		while let Some(chunk) = response.chunk().await.map_err(retry)? {
			if data.len() + chunk.len() > MAX_BYTES {
				return Err(too_big());
			}
			data.extend_from_slice(&chunk);
		}
		if size.is_some_and(|s| s != data.len() as u64) {
			return Err(MediaError::Retry("media size mismatch".into()));
		}
		if sha1.is_some_and(|s| !s.eq_ignore_ascii_case(&sha1_hex(&data))) {
			return Err(MediaError::Retry("media checksum mismatch".into()));
		}
		Ok(data)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn allowlist() {
		let ok = |u: &str| allowed(&Url::parse(u).unwrap());
		assert!(ok("https://talk.kakaocdn.net/a?expires=1"));
		assert!(ok("https://dn-m.talk.kakao.com/talkm/x"));
		for bad in [
			"http://talk.kakaocdn.net/a",
			"https://talk.kakaocdn.net:8443/a",
			"https://kakaocdn.net.evil.example/a",
			"https://evilkakaocdn.net/a",
			"https://127.0.0.1/a",
			"https://talk.kakaocdn.net@evil.example/a",
			"file:///etc/passwd",
		] {
			assert!(!ok(bad), "{bad}");
		}
	}

	#[test]
	fn private_addresses() {
		for ip in [
			"10.0.0.1",
			"127.0.0.1",
			"169.254.1.1",
			"192.168.0.1",
			"100.64.0.1",
			"0.0.0.0",
			"::1",
			"fd00::1",
			"fe80::1",
			"::ffff:10.0.0.1",
		] {
			assert!(!public(ip.parse().unwrap()), "{ip}");
		}
		assert!(public("1.1.1.1".parse().unwrap()));
		assert!(public("2606:4700::1111".parse().unwrap()));
	}
}
