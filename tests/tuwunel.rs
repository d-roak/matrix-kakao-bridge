//! End to end against a throwaway Tuwunel container. Needs Docker; run with
//! `cargo test --test tuwunel -- --ignored`. KakaoTalk itself is still the fixture.
// Test code, including helpers outside #[test] functions.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use axum::{Router, routing::get};
use common::*;
use matrix_kakao_bridge::{
	appservice::{App, router},
	engine::Engine,
	media::Media,
	now,
	state::State,
};
use reqwest::{Method, Url};
use serde_json::{Value, json};
use std::{
	process::Command,
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::sync::Notify;

const IMAGE: &str = "ghcr.io/matrix-construct/tuwunel:v2.1.0";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";

fn docker(args: &[&str]) -> String {
	let out = Command::new("docker").args(args).output().unwrap();
	assert!(
		out.status.success(),
		"docker {args:?}: {}",
		String::from_utf8_lossy(&out.stderr)
	);
	String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Removes the container and its anonymous volumes even when an assertion fails.
struct Container(String);

impl Drop for Container {
	fn drop(&mut self) {
		if std::thread::panicking() {
			// Tuwunel logs to stdout.
			eprintln!("{}", docker(&["logs", "--tail", "60", &self.0]));
		}
		docker(&["rm", "-f", "-v", &self.0]);
	}
}

struct Owner {
	base: String,
	token: String,
}

impl Owner {
	fn url(&self, path: &[&str]) -> Url {
		let mut url = Url::parse(&self.base).unwrap();
		url.path_segments_mut().unwrap().pop_if_empty().extend(path);
		url
	}

	async fn call(&self, method: Method, path: &[&str], body: Option<Value>) -> Value {
		let mut request = reqwest::Client::new()
			.request(method, self.url(path))
			.bearer_auth(&self.token);
		if let Some(body) = body {
			request = request.json(&body);
		}
		let response = request.send().await.unwrap();
		let status = response.status();
		let value: Value = response.json().await.unwrap();
		assert!(status.is_success(), "{path:?}: {status} {value}");
		value
	}

	/// Newest first.
	async fn timeline(&self, room: &str) -> Vec<Value> {
		let mut url = self.url(&["_matrix", "client", "v3", "rooms", room, "messages"]);
		url.set_query(Some("dir=b&limit=100"));
		let response = reqwest::Client::new()
			.get(url)
			.bearer_auth(&self.token)
			.send()
			.await
			.unwrap();
		response.json::<Value>().await.unwrap()["chunk"]
			.as_array()
			.unwrap()
			.clone()
	}

	async fn send(&self, room: &str, kind: &str, txn: &str, content: Value) -> String {
		let path = ["_matrix", "client", "v3", "rooms", room, "send", kind, txn];
		self.call(Method::PUT, &path, Some(content)).await["event_id"]
			.as_str()
			.unwrap()
			.to_owned()
	}
}

async fn register_owner(base: &str) -> Owner {
	let url = format!("{base}/_matrix/client/v3/register");
	let client = reqwest::Client::new();
	let mut body = json!({ "username": "oak", "password": "throwaway-password-1" });
	let first: Value = client
		.post(&url)
		.json(&body)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	body["auth"] = json!({ "type": "m.login.registration_token", "token": "it-token", "session": first["session"] });
	let done: Value = client
		.post(&url)
		.json(&body)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	let token = done["access_token"]
		.as_str()
		.unwrap_or_else(|| panic!("registration failed: {done}"));
	Owner {
		base: base.to_owned(),
		token: token.to_owned(),
	}
}

/// Ticks the engine until the condition holds; transactions arrive asynchronously.
async fn until(engine: &mut Engine<FakeDevice>, what: &str, mut done: impl AsyncFnMut() -> bool) {
	let deadline = Instant::now() + Duration::from_secs(30);
	loop {
		engine.tick().await.unwrap();
		if done().await {
			return;
		}
		assert!(Instant::now() < deadline, "timed out waiting for {what}");
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and the Tuwunel image"]
async fn against_real_tuwunel() {
	let dir = tempfile::tempdir().unwrap();
	let fixture = Fixture::new(dir.path());

	let media = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let media_url = format!("http://{}/photo", media.local_addr().unwrap());
	let media_app = Router::new().route("/photo", get(|| async { PNG }));
	tokio::spawn(async move { axum::serve(media, media_app).await.unwrap() });

	// Docker Desktop forwards host.docker.internal to the host's loopback; native Linux does not.
	let bind = std::env::var("KMB_IT_BIND").unwrap_or_else(|_| "127.0.0.1:0".into());
	let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
	let port = listener.local_addr().unwrap().port();

	// The shipped example registrations, filled in the way the README describes.
	let registrations = dir.path().join("appservices");
	std::fs::create_dir(&registrations).unwrap();
	let kakao = include_str!("../appservice/kakao.example.yaml")
		.replace("CHANGE_ME_AS_TOKEN", "as-secret")
		.replace("CHANGE_ME_HS_TOKEN", "hs-secret")
		.replace("http://127.0.0.1:29318", &format!("http://host.docker.internal:{port}"));
	let puppet = include_str!("../appservice/doublepuppet.example.yaml")
		.replace("CHANGE_ME_DOUBLEPUPPET_TOKEN", "dp-secret")
		.replace("CHANGE_ME_UNUSED_TOKEN", "dp-unused")
		.replace("CHANGE_ME_OWNER_LOCALPART", "oak");
	std::fs::write(registrations.join("kakao.yaml"), kakao).unwrap();
	std::fs::write(registrations.join("doublepuppet.yaml"), puppet).unwrap();

	let name = format!("kmb-it-{}", std::process::id());
	let env = [
		"TUWUNEL_SERVER_NAME=droak.sh",
		"TUWUNEL_DATABASE_PATH=/var/lib/tuwunel",
		"TUWUNEL_ADDRESS=0.0.0.0",
		"TUWUNEL_PORT=8008",
		"TUWUNEL_ALLOW_FEDERATION=false",
		"TUWUNEL_ALLOW_REGISTRATION=true",
		"TUWUNEL_REGISTRATION_TOKEN=it-token",
		"TUWUNEL_APPSERVICE_DIR=/appservices",
	];
	let mut args = vec![
		"create",
		"--name",
		&name,
		"-p",
		"127.0.0.1::8008",
		"--add-host",
		"host.docker.internal:host-gateway",
	];
	for e in env {
		args.extend(["-e", e]);
	}
	args.push(IMAGE);
	docker(&args);
	let _container = Container(name.clone());
	// docker cp rather than a bind mount: not every host directory is shared with Docker.
	docker(&[
		"cp",
		&format!("{}/.", registrations.display()),
		&format!("{name}:/appservices"),
	]);
	docker(&["start", &name]);
	let base = format!(
		"http://{}",
		docker(&["port", &name, "8008/tcp"]).lines().next().unwrap()
	);
	let deadline = Instant::now() + Duration::from_secs(60);
	while reqwest::get(format!("{base}/_matrix/client/versions")).await.is_err() {
		assert!(
			Instant::now() < deadline,
			"Tuwunel did not start:\n{}",
			docker(&["logs", &name])
		);
		tokio::time::sleep(Duration::from_millis(500)).await;
	}
	let owner = register_owner(&base).await;

	fixture.text(1, FRIEND, "안녕하세요");
	fixture.text(2, OWN, "내가 쓴 글");
	fixture.insert(3, 2, FRIEND, "", &json!({ "url": media_url }).to_string(), 0, now());

	let mut config = config(&base, dir.path(), &fixture);
	config.send_interval = Duration::ZERO;
	let config = Arc::new(config);
	let state = Arc::new(State::open(&dir.path().join("bridge.db")).unwrap());
	let app = App {
		config: config.clone(),
		state: state.clone(),
		wake: Arc::new(Notify::new()),
	};
	tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
	let device = FakeDevice::new(fixture.clone());
	let mut engine = Engine::new(
		config.clone(),
		state.clone(),
		Media::unrestricted_for_tests(),
		device.clone(),
	)
	.unwrap();
	engine.confirm_timeout = Duration::from_secs(2);
	engine.start().await.unwrap();
	engine.tick().await.unwrap();

	let (room, _) = state.room(CHAT).unwrap().unwrap();
	let timeline = owner.timeline(&room).await;
	let find = |body: &str| {
		timeline
			.iter()
			.find(|e| e["content"]["body"] == body)
			.unwrap_or_else(|| panic!("no {body}"))
	};
	assert_eq!(find("안녕하세요")["sender"], "@kakao_2000:droak.sh");
	assert_eq!(find("내가 쓴 글")["sender"], "@oak:droak.sh");
	let photo = find("kakao-3.jpg");
	assert!(photo["content"]["url"].as_str().unwrap().starts_with("mxc://droak.sh/"));
	let members = owner
		.call(
			Method::GET,
			&["_matrix", "client", "v3", "rooms", &room, "joined_members"],
			None,
		)
		.await;
	let mut members: Vec<&String> = members["joined"].as_object().unwrap().keys().collect();
	members.sort();
	assert_eq!(members, ["@kakao_2000:droak.sh", "@kakaobot:droak.sh", "@oak:droak.sh"]);
	assert_eq!(
		owner
			.call(
				Method::GET,
				&[
					"_matrix",
					"client",
					"v3",
					"profile",
					"@kakao_2000:droak.sh",
					"displayname"
				],
				None
			)
			.await["displayname"],
		"친구"
	);

	// Matrix to KakaoTalk, through a real appservice transaction.
	let sent = owner
		.send(
			&room,
			"m.room.message",
			"t1",
			json!({ "msgtype": "m.text", "body": "from matrix" }),
		)
		.await;
	until(&mut engine, "text confirmation", async || {
		state.outbox_state(&sent).unwrap().as_deref() == Some("confirmed")
	})
	.await;

	// An image uploaded by the owner is downloaded through authenticated media.
	let upload = reqwest::Client::new()
		.post(owner.url(&["_matrix", "media", "v3", "upload"]))
		.bearer_auth(&owner.token)
		.header("content-type", "image/png")
		.body(PNG)
		.send()
		.await
		.unwrap()
		.json::<Value>()
		.await
		.unwrap();
	let content = json!({ "msgtype": "m.image", "body": "a.png", "url": upload["content_uri"] });
	let image = owner.send(&room, "m.room.message", "t2", content).await;
	until(&mut engine, "image confirmation", async || {
		state.outbox_state(&image).unwrap().as_deref() == Some("confirmed")
	})
	.await;

	let encrypted = owner
		.send(
			&room,
			"m.room.encrypted",
			"t3",
			json!({ "algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "x" }),
		)
		.await;
	until(&mut engine, "encryption notice", async || {
		owner
			.timeline(&room)
			.await
			.iter()
			.any(|e| e["content"]["body"].as_str().is_some_and(|b| b.contains("암호화")))
	})
	.await;
	assert_eq!(state.outbox_state(&encrypted).unwrap().as_deref(), Some("failed"));

	// Edit and delete on the KakaoTalk side.
	fixture.execute("UPDATE chat_logs SET message = '수정됨' WHERE id = 1");
	fixture.insert(10, 0, FRIEND, r#"{"feedType":25,"logId":1}"#, "", 0, now());
	fixture.insert(11, 0, OWN, r#"{"feedType":14,"logId":2}"#, "", 0, now());
	engine.tick().await.unwrap();
	let timeline = owner.timeline(&room).await;
	assert!(
		timeline
			.iter()
			.any(|e| e["content"]["m.new_content"]["body"] == "수정됨")
	);
	assert!(
		!timeline.iter().any(|e| e["content"]["body"] == "내가 쓴 글"),
		"own message was not redacted"
	);
	// No echo of what was sent from Matrix, and nothing the bridge posted came back as a send.
	assert_eq!(
		timeline
			.iter()
			.filter(|e| e["content"]["body"] == "from matrix")
			.count(),
		1
	);
	assert_eq!(device.sent.lock().unwrap().len(), 2);
	// The bridge's own redaction and edit come back in transactions and must not draw a refusal notice.
	tokio::time::sleep(Duration::from_secs(2)).await;
	engine.tick().await.unwrap();
	let refused = owner.timeline(&room).await;
	assert!(!refused.iter().any(|e| {
		e["content"]["body"]
			.as_str()
			.is_some_and(|b| b.contains("반영되지 않습니다"))
	}));

	// Losing the room mapping reuses the aliased room instead of creating a second one.
	let fresh = Arc::new(State::open(&dir.path().join("fresh.db")).unwrap());
	let mut again = Engine::new(config, fresh.clone(), Media::unrestricted_for_tests(), device).unwrap();
	again.start().await.unwrap();
	again.tick().await.unwrap();
	assert_eq!(fresh.room(CHAT).unwrap().unwrap().0, room);
}
