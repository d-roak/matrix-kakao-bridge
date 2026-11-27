//! Environment configuration, parsed once. Unknown `KMB_` variables are an error.

use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, time::Duration};

pub const BOT_LOCALPART: &str = "kakaobot";
pub const GHOST_PREFIX: &str = "kakao_";

const ALLOWED: [&str; 13] = [
	"KMB_HOMESERVER_URL",
	"KMB_SERVER_NAME",
	"KMB_OWNER_MXID",
	"KMB_AS_TOKEN",
	"KMB_HS_TOKEN",
	"KMB_DOUBLEPUPPET_TOKEN",
	"KMB_LISTEN",
	"KMB_KAKAO_DIR",
	"KMB_STATE_DIR",
	"KMB_ADB_SERIAL",
	"KMB_HELPER_JAR",
	"KMB_BACKFILL_LIMIT",
	"KMB_SEND_INTERVAL_MS",
];

#[derive(Debug, Clone)]
pub struct Config {
	pub homeserver: String,
	pub server_name: String,
	pub owner: String,
	pub as_token: String,
	pub hs_token: String,
	/// as_token of the double puppet appservice, without the `as_token:` prefix.
	pub doublepuppet_token: String,
	pub listen: SocketAddr,
	pub kakao_dir: PathBuf,
	pub state_dir: PathBuf,
	pub adb_serial: String,
	pub helper_jar: PathBuf,
	pub backfill_limit: u32,
	pub send_interval: Duration,
}

impl Config {
	pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Result<Self> {
		let vars: HashMap<String, String> = vars.into_iter().filter(|(k, _)| k.starts_with("KMB_")).collect();
		if let Some(unknown) = vars.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
			bail!("unknown setting {unknown}; allowed: {}", ALLOWED.join(", "));
		}
		let required = |key: &str| -> Result<String> {
			vars.get(key)
				.filter(|v| !v.is_empty())
				.cloned()
				.with_context(|| format!("{key} is required"))
		};
		let or = |key: &str, default: &str| vars.get(key).map_or(default, String::as_str).to_owned();

		let server_name = required("KMB_SERVER_NAME")?;
		let owner = required("KMB_OWNER_MXID")?;
		let localpart = owner
			.strip_prefix('@')
			.and_then(|o| o.strip_suffix(&format!(":{server_name}")))
			.context("KMB_OWNER_MXID must be @user:KMB_SERVER_NAME (double puppeting needs a local user)")?;
		ensure!(
			!localpart.is_empty() && localpart != BOT_LOCALPART && !localpart.starts_with(GHOST_PREFIX),
			"KMB_OWNER_MXID must not be empty or inside the bridge namespace"
		);
		let doublepuppet_token = required("KMB_DOUBLEPUPPET_TOKEN")?
			.strip_prefix("as_token:")
			.filter(|t| !t.is_empty())
			.context("KMB_DOUBLEPUPPET_TOKEN must look like as_token:<token>")?
			.to_owned();
		let homeserver = required("KMB_HOMESERVER_URL")?;
		let url = reqwest::Url::parse(&homeserver).context("KMB_HOMESERVER_URL is not a URL")?;
		ensure!(
			matches!(url.scheme(), "http" | "https"),
			"KMB_HOMESERVER_URL must be http or https"
		);
		let send_interval_ms: u64 = or("KMB_SEND_INTERVAL_MS", "3000")
			.parse()
			.context("KMB_SEND_INTERVAL_MS must be a number")?;
		// Account safety: never faster than a person types.
		ensure!(send_interval_ms >= 2000, "KMB_SEND_INTERVAL_MS must be at least 2000");
		let (as_token, hs_token) = (required("KMB_AS_TOKEN")?, required("KMB_HS_TOKEN")?);
		ensure!(as_token != hs_token, "KMB_AS_TOKEN and KMB_HS_TOKEN must differ");

		Ok(Self {
			homeserver,
			server_name,
			owner,
			as_token,
			hs_token,
			doublepuppet_token,
			listen: or("KMB_LISTEN", "0.0.0.0:29318")
				.parse()
				.context("KMB_LISTEN must be ip:port")?,
			kakao_dir: or("KMB_KAKAO_DIR", "/android/data/com.kakao.talk").into(),
			state_dir: or("KMB_STATE_DIR", "/state").into(),
			adb_serial: or("KMB_ADB_SERIAL", "redroid:5555"),
			helper_jar: or("KMB_HELPER_JAR", "/opt/kmb/helper.jar").into(),
			backfill_limit: or("KMB_BACKFILL_LIMIT", "50")
				.parse()
				.context("KMB_BACKFILL_LIMIT must be a number")?,
			send_interval: Duration::from_millis(send_interval_ms),
		})
	}

	#[must_use]
	pub fn mxid(&self, localpart: &str) -> String {
		format!("@{localpart}:{}", self.server_name)
	}

	/// True for the bot and every ghost, i.e. senders the bridge itself controls.
	#[must_use]
	pub fn is_bridge_user(&self, mxid: &str) -> bool {
		mxid.strip_suffix(&format!(":{}", self.server_name))
			.and_then(|m| m.strip_prefix('@'))
			.is_some_and(|l| l == BOT_LOCALPART || l.starts_with(GHOST_PREFIX))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn base() -> Vec<(String, String)> {
		[
			("KMB_HOMESERVER_URL", "http://hs:8008"),
			("KMB_SERVER_NAME", "droak.sh"),
			("KMB_OWNER_MXID", "@oak:droak.sh"),
			("KMB_AS_TOKEN", "a"),
			("KMB_HS_TOKEN", "h"),
			("KMB_DOUBLEPUPPET_TOKEN", "as_token:d"),
			("PATH", "/bin"),
		]
		.map(|(k, v)| (k.to_owned(), v.to_owned()))
		.to_vec()
	}

	fn with(key: &str, value: &str) -> Result<Config> {
		let mut vars = base();
		vars.retain(|(k, _)| k != key);
		vars.push((key.to_owned(), value.to_owned()));
		Config::from_vars(vars)
	}

	#[test]
	fn defaults() {
		let c = Config::from_vars(base()).unwrap();
		assert_eq!(c.backfill_limit, 50);
		assert_eq!(c.doublepuppet_token, "d");
		assert!(c.is_bridge_user("@kakao_1:droak.sh"));
		assert!(c.is_bridge_user("@kakaobot:droak.sh"));
		assert!(!c.is_bridge_user("@oak:droak.sh"));
		assert!(!c.is_bridge_user("@kakao_1:evil.example"));
	}

	#[test]
	fn rejections() {
		for (key, value) in [
			("KMB_BACKFIL_LIMIT", "10"),
			("KMB_BACKFILL_LIMIT", "-1"),
			("KMB_SEND_INTERVAL_MS", "100"),
			("KMB_OWNER_MXID", "@oak:matrix.org"),
			("KMB_OWNER_MXID", "@kakaobot:droak.sh"),
			("KMB_DOUBLEPUPPET_TOKEN", "d"),
			("KMB_HS_TOKEN", "a"),
			("KMB_HS_TOKEN", ""),
			("KMB_HOMESERVER_URL", "ftp://hs"),
			("KMB_LISTEN", "29318"),
		] {
			assert!(with(key, value).is_err(), "{key}={value}");
		}
		assert!(Config::from_vars(Vec::new()).is_err());
	}
}
