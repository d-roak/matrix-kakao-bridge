//! The handful of client-server API calls the bridge needs, as an appservice.

use crate::config::{BOT_LOCALPART, Config};
use reqwest::{Method, RequestBuilder, Url};
use serde_json::{Value, json};
use std::time::Duration;

/// Marks events the bridge created, so their echo in a transaction is ignored.
pub const MARKER: &str = "sh.droak.kakao.bridged";
pub const REDACT_REASON: &str = "sh.droak.kakao.bridged";

#[derive(Debug)]
pub enum MatrixError {
	/// Network, 5xx, rate limit or bad token: retry later without losing the message.
	Transient(String),
	/// The homeserver refused this request.
	Refused { status: u16, errcode: String, path: String },
}

impl std::fmt::Display for MatrixError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Transient(e) => write!(f, "homeserver unavailable: {e}"),
			Self::Refused { status, errcode, path } => write!(f, "homeserver refused {path}: {status} {errcode}"),
		}
	}
}

impl std::error::Error for MatrixError {}

type Result<T> = std::result::Result<T, MatrixError>;

fn transient(e: reqwest::Error) -> MatrixError {
	MatrixError::Transient(e.without_url().to_string())
}

#[derive(Debug, Clone)]
pub struct Matrix {
	client: reqwest::Client,
	base: Url,
	config: Config,
}

impl Matrix {
	pub fn new(config: &Config) -> anyhow::Result<Self> {
		Ok(Self {
			client: reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?,
			base: Url::parse(&config.homeserver)?,
			config: config.clone(),
		})
	}

	/// Builds a request acting as `user`: the owner through the double puppet, anyone else through the bridge.
	fn request(&self, method: Method, path: &[&str], user: &str) -> Result<RequestBuilder> {
		let mut url = self.base.clone();
		url.path_segments_mut()
			.map_err(|()| MatrixError::Transient("homeserver URL cannot have a path".into()))?
			.pop_if_empty()
			.extend(path);
		let token = if user == self.config.owner {
			&self.config.doublepuppet_token
		} else {
			&self.config.as_token
		};
		Ok(self
			.client
			.request(method, url)
			.bearer_auth(token)
			.query(&[("user_id", user)]))
	}

	async fn run(request: RequestBuilder) -> Result<reqwest::Response> {
		let response = request.send().await.map_err(transient)?;
		let status = response.status();
		if status.is_success() {
			return Ok(response);
		}
		if status.is_server_error() || matches!(status.as_u16(), 401 | 429) {
			return Err(MatrixError::Transient(format!("status {status}")));
		}
		let path = response.url().path().to_owned();
		let body: Value = response.json().await.unwrap_or(Value::Null);
		Err(MatrixError::Refused {
			status: status.as_u16(),
			errcode: body["errcode"].as_str().unwrap_or("no errcode").to_owned(),
			path,
		})
	}

	async fn json(request: RequestBuilder) -> Result<Value> {
		Self::run(request).await?.json().await.map_err(transient)
	}

	async fn string_field(request: RequestBuilder, key: &str) -> Result<String> {
		Self::json(request).await?[key]
			.as_str()
			.map(str::to_owned)
			.ok_or_else(|| MatrixError::Transient(format!("response has no {key}")))
	}

	#[must_use]
	pub fn bot(&self) -> String {
		self.config.mxid(BOT_LOCALPART)
	}

	/// Fails unless both tokens may act as the users the bridge needs.
	pub async fn check_tokens(&self) -> anyhow::Result<()> {
		self.register(BOT_LOCALPART).await?;
		for user in [self.bot(), self.config.owner.clone()] {
			let request = self.request(Method::GET, &["_matrix", "client", "v3", "account", "whoami"], &user)?;
			let actual = Self::string_field(request, "user_id").await?;
			anyhow::ensure!(
				actual == user,
				"token acts as {actual}, expected {user}: check the appservice registrations"
			);
		}
		Ok(())
	}

	pub async fn register(&self, localpart: &str) -> Result<()> {
		let mut url_user = self.request(Method::POST, &["_matrix", "client", "v3", "register"], &self.bot())?;
		url_user = url_user.json(&json!({ "type": "m.login.application_service", "username": localpart }));
		match Self::run(url_user).await {
			Ok(_) => Ok(()),
			Err(MatrixError::Refused { errcode, .. }) if errcode == "M_USER_IN_USE" => Ok(()),
			Err(e) => Err(e),
		}
	}

	pub async fn set_display_name(&self, user: &str, name: &str) -> Result<()> {
		let path = ["_matrix", "client", "v3", "profile", user, "displayname"];
		Self::run(
			self.request(Method::PUT, &path, user)?
				.json(&json!({ "displayname": name })),
		)
		.await?;
		Ok(())
	}

	/// Creates the portal room, or returns the one already holding its alias (crash between create and save).
	pub async fn create_room(&self, alias: &str, name: &str, direct: bool) -> Result<String> {
		let bot = self.bot();
		// No power level override: the owner stays at the default level (so cannot enable encryption by accident),
		// and newer room versions refuse the creator in `users`.
		let body = json!({
			"preset": "private_chat",
			"room_alias_name": alias,
			"name": name,
			"is_direct": direct,
			"invite": [self.config.owner],
		});
		let request = self.request(Method::POST, &["_matrix", "client", "v3", "createRoom"], &bot)?;
		match Self::string_field(request.json(&body), "room_id").await {
			Err(MatrixError::Refused { errcode, .. }) if errcode == "M_ROOM_IN_USE" => {
				let full = format!("#{alias}:{}", self.config.server_name);
				let path = ["_matrix", "client", "v3", "directory", "room", &full];
				Self::string_field(self.request(Method::GET, &path, &bot)?, "room_id").await
			}
			other => other,
		}
	}

	pub async fn invite(&self, room: &str, user: &str) -> Result<()> {
		let path = ["_matrix", "client", "v3", "rooms", room, "invite"];
		let request = self.request(Method::POST, &path, &self.bot())?;
		match Self::run(request.json(&json!({ "user_id": user }))).await {
			// Already a member; the join that follows is what must succeed.
			Ok(_) | Err(MatrixError::Refused { status: 403, .. }) => Ok(()),
			Err(e) => Err(e),
		}
	}

	pub async fn join(&self, room: &str, user: &str) -> Result<()> {
		let path = ["_matrix", "client", "v3", "join", room];
		Self::run(self.request(Method::POST, &path, user)?.json(&json!({}))).await?;
		Ok(())
	}

	/// Sends `m.room.message`. A repeated `txn` is deduplicated by the homeserver.
	pub async fn send(&self, room: &str, user: &str, txn: &str, mut content: Value, ts: Option<i64>) -> Result<String> {
		content[MARKER] = Value::Bool(true);
		let path = ["_matrix", "client", "v3", "rooms", room, "send", "m.room.message", txn];
		let mut request = self.request(Method::PUT, &path, user)?.json(&content);
		if let Some(seconds) = ts {
			request = request.query(&[("ts", seconds.saturating_mul(1000))]);
		}
		Self::string_field(request, "event_id").await
	}

	pub async fn redact(&self, room: &str, user: &str, event: &str) -> Result<()> {
		let txn = format!("kmb-r-{event}");
		let path = ["_matrix", "client", "v3", "rooms", room, "redact", event, &txn];
		let request = self.request(Method::PUT, &path, user)?;
		Self::run(request.json(&json!({ "reason": REDACT_REASON }))).await?;
		Ok(())
	}

	pub async fn upload(&self, user: &str, name: &str, mime: &str, data: Vec<u8>) -> Result<String> {
		let request = self
			.request(Method::POST, &["_matrix", "media", "v3", "upload"], user)?
			.query(&[("filename", name)])
			.header("content-type", mime)
			.body(data);
		Self::string_field(request, "content_uri").await
	}

	/// Downloads `mxc://server/id` through authenticated media, refusing anything over `max` bytes.
	pub async fn download(&self, mxc: &str, max: usize) -> Result<Vec<u8>> {
		let invalid = || MatrixError::Refused {
			status: 400,
			errcode: "invalid or oversized media".into(),
			path: "media download".into(),
		};
		let (server, id) = mxc
			.strip_prefix("mxc://")
			.and_then(|r| r.split_once('/'))
			.filter(|(s, i)| !s.is_empty() && !i.is_empty() && !i.contains('/') && !matches!(*i, "." | ".."))
			.ok_or_else(invalid)?;
		let path = ["_matrix", "client", "v1", "media", "download", server, id];
		let mut response = Self::run(self.request(Method::GET, &path, &self.bot())?).await?;
		let mut data = Vec::new();
		while let Some(chunk) = response.chunk().await.map_err(transient)? {
			if data.len() + chunk.len() > max {
				return Err(invalid());
			}
			data.extend_from_slice(&chunk);
		}
		Ok(data)
	}
}
