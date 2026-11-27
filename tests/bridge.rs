//! DB ingest and Matrix-to-Kakao sending against a fixture database and a mock homeserver.
// Test code, including helpers outside #[test] functions.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use axum::{
	Router,
	body::Bytes,
	extract::State as Shared,
	http::{HeaderMap, StatusCode, Uri},
	response::{IntoResponse, Response},
};
use common::*;
use matrix_kakao_bridge::{
	appservice::{App, router},
	device::Outbound,
	engine::Engine,
	media::Media,
	now,
	state::State,
};
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::sync::Notify;

#[derive(Debug, Clone)]
struct Call {
	path: String,
	query: String,
	token: String,
	body: Value,
}

#[derive(Default)]
struct Server {
	calls: Vec<Call>,
	/// (token, path) to event id: the homeserver's transaction dedupe.
	txns: HashMap<(String, String), String>,
	down: bool,
	url: String,
}

type Mock = Arc<Mutex<Server>>;

async fn handle(Shared(mock): Shared<Mock>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
	let path = uri.path().to_owned();
	if path.starts_with("/media-source/") {
		return match path.as_str() {
			"/media-source/gone" => StatusCode::GONE.into_response(),
			_ => b"\x89PNG-bytes".to_vec().into_response(),
		};
	}
	let mut server = mock.lock().unwrap();
	if server.down {
		return StatusCode::SERVICE_UNAVAILABLE.into_response();
	}
	let token = headers["authorization"]
		.to_str()
		.unwrap()
		.trim_start_matches("Bearer ")
		.to_owned();
	let query = uri.query().unwrap_or_default().to_owned();
	server.calls.push(Call {
		path: path.clone(),
		query: query.clone(),
		token: token.clone(),
		body: serde_json::from_slice(&body).unwrap_or(Value::Null),
	});
	if path.contains("/media/download/") {
		return b"\x89PNG-from-matrix".to_vec().into_response();
	}
	let reply = if path.ends_with("/createRoom") {
		json!({ "room_id": "!portal:droak.sh" })
	} else if path.ends_with("/whoami") {
		let user = if query.contains("%40oak") {
			"@oak:droak.sh"
		} else {
			"@kakaobot:droak.sh"
		};
		json!({ "user_id": user })
	} else if path.contains("/send/") {
		let next = format!("$event{}", server.txns.len());
		json!({ "event_id": server.txns.entry((token, path)).or_insert(next) })
	} else if path.ends_with("/upload") {
		json!({ "content_uri": "mxc://droak.sh/uploaded" })
	} else {
		json!({})
	};
	axum::Json(reply).into_response()
}

async fn serve(app: Router) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	url
}

struct World {
	_dir: tempfile::TempDir,
	fixture: Fixture,
	mock: Mock,
	device: FakeDevice,
	state: Arc<State>,
	config: matrix_kakao_bridge::config::Config,
	appservice: String,
}

impl World {
	async fn new() -> Self {
		let dir = tempfile::tempdir().unwrap();
		let fixture = Fixture::new(dir.path());
		let mock = Mock::default();
		let url = serve(Router::new().fallback(handle).with_state(mock.clone())).await;
		mock.lock().unwrap().url.clone_from(&url);
		let mut config = config(&url, dir.path(), &fixture);
		config.send_interval = Duration::ZERO;
		let state = Arc::new(State::open(&dir.path().join("bridge.db")).unwrap());
		let app = App {
			config: Arc::new(config.clone()),
			state: state.clone(),
			wake: Arc::new(Notify::new()),
		};
		let appservice = serve(router(app)).await;
		let device = FakeDevice::new(fixture.clone());
		Self {
			_dir: dir,
			fixture,
			mock,
			device,
			state,
			config,
			appservice,
		}
	}

	async fn engine(&self) -> Engine<FakeDevice> {
		let mut engine = Engine::new(
			Arc::new(self.config.clone()),
			self.state.clone(),
			Media::unrestricted_for_tests(),
			self.device.clone(),
		)
		.unwrap();
		engine.confirm_timeout = Duration::from_millis(50);
		engine.start().await.unwrap();
		engine
	}

	fn calls(&self, needle: &str) -> Vec<Call> {
		let server = self.mock.lock().unwrap();
		server
			.calls
			.iter()
			.filter(|c| c.path.contains(needle))
			.cloned()
			.collect()
	}

	/// Bodies of every message event sent, in order.
	fn bodies(&self) -> Vec<String> {
		self.calls("/send/m.room.message/")
			.iter()
			.map(|c| c.body["body"].as_str().unwrap().to_owned())
			.collect()
	}

	async fn push(&self, token: Option<&str>, events: Value) -> u16 {
		let mut request = reqwest::Client::new()
			.put(format!("{}/_matrix/app/v1/transactions/1", self.appservice))
			.json(&json!({ "events": events, "ephemeral": [] }));
		if let Some(token) = token {
			request = request.bearer_auth(token);
		}
		request.send().await.unwrap().status().as_u16()
	}
}

fn event(id: &str, sender: &str, content: Value) -> Value {
	json!({
		"type": "m.room.message", "room_id": "!portal:droak.sh", "sender": sender, "event_id": id,
		"origin_server_ts": now() * 1000, "content": content,
	})
}

fn text(id: &str, body: &str) -> Value {
	event(id, "@oak:droak.sh", json!({ "msgtype": "m.text", "body": body }))
}

/// A world whose portal room already exists.
async fn bridged() -> (World, Engine<FakeDevice>) {
	let world = World::new().await;
	world.fixture.text(1, FRIEND, "hello");
	let mut engine = world.engine().await;
	engine.tick().await.unwrap();
	(world, engine)
}

#[tokio::test]
async fn ingest_backfills_decrypts_and_dedupes() {
	let world = World::new().await;
	let f = &world.fixture;
	f.text(1, FRIEND, "too old for backfill");
	// Spec test vector, stored as a real encrypted row.
	f.insert(2, 1, 216658451, "UHVw8VBhUhdbIFTlvdBXdA==", "", 17, now());
	f.text(3, OWN, "mine");
	let mut config = world.config.clone();
	config.backfill_limit = 2;
	let world = World { config, ..world };
	let mut engine = world.engine().await;
	engine.tick().await.unwrap();
	engine.tick().await.unwrap();

	assert_eq!(world.bodies(), ["Hey friends!", "mine"]);
	let sends = world.calls("/send/m.room.message/");
	assert_eq!(sends[0].token, "as-secret");
	assert!(sends[0].query.contains("user_id=%40kakao_216658451%3Adroak.sh"));
	assert!(sends[0].query.contains("ts="));
	// Own messages go through the double puppet.
	assert_eq!(sends[1].token, "dp-secret");
	assert!(sends[1].query.contains("user_id=%40oak%3Adroak.sh"));
	let rooms = world.calls("/createRoom");
	assert_eq!(rooms.len(), 1);
	assert_eq!(rooms[0].body["invite"], json!(["@oak:droak.sh"]));

	// History sync re-inserts a known message under a new row id.
	world.fixture.text(3, OWN, "mine");
	// Old history that was never mirrored stays out.
	world
		.fixture
		.insert(4, 1, FRIEND, "ancient", "", 0, now() - 30 * 86_400);
	world.fixture.text(5, FRIEND, "new");
	engine.tick().await.unwrap();
	assert_eq!(world.bodies(), ["Hey friends!", "mine", "new"]);

	// A restart resumes from the persisted cursor.
	world.engine().await.tick().await.unwrap();
	assert_eq!(world.bodies().len(), 3);
}

#[tokio::test]
async fn bad_rows_become_placeholders_without_ciphertext() {
	let (world, mut engine) = bridged().await;
	world
		.fixture
		.insert(2, 1, FRIEND, "Y2lwaGVydGV4dGNpcGhlcg==", "", 31, now());
	world
		.fixture
		.execute("INSERT INTO chat_logs (id, type, chat_id, user_id, v) VALUES (3, 1, 500, 2000, 'junk')");
	world.fixture.text(4, FRIEND, "after");
	engine.tick().await.unwrap();
	let bodies = world.bodies();
	assert_eq!(bodies.len(), 4);
	assert!(bodies[1].contains("row 2") && bodies[2].contains("row 3"));
	assert!(!bodies.iter().any(|b| b.contains("Y2lwaGVy")));
	assert_eq!(bodies[3], "after");
}

#[tokio::test]
async fn cursor_waits_for_the_homeserver() {
	let (world, mut engine) = bridged().await;
	world.mock.lock().unwrap().down = true;
	world.fixture.text(2, FRIEND, "during outage");
	assert!(engine.tick().await.is_err());
	assert_eq!(world.state.meta_int("cursor").unwrap(), Some(1));
	world.mock.lock().unwrap().down = false;
	engine.tick().await.unwrap();
	assert_eq!(world.bodies(), ["hello", "during outage"]);
}

#[tokio::test]
async fn media_edits_and_deletes() {
	let (world, mut engine) = bridged().await;
	let url = world.mock.lock().unwrap().url.clone();
	let photo = |p: &str| json!({ "url": format!("{url}/media-source/{p}") }).to_string();
	world.fixture.insert(2, 2, FRIEND, "", &photo("ok"), 0, now());
	world.fixture.insert(3, 2, FRIEND, "", &photo("gone"), 0, now());
	engine.tick().await.unwrap();
	assert_eq!(world.calls("/upload").len(), 1);
	assert_eq!(world.bodies()[1], "kakao-2.png".replace("png", "jpg"));
	assert!(world.bodies()[2].contains("가져오지 못했습니다"));

	// Edit: row updated in place, announced by a type 0 feed.
	world
		.fixture
		.execute("UPDATE chat_logs SET message = 'edited' WHERE id = 1");
	world.fixture.insert(
		10,
		0,
		FRIEND,
		r#"{"feedType":25,"logId":1,"hidden":true}"#,
		"",
		0,
		now(),
	);
	engine.tick().await.unwrap();
	let edit = world.calls("/send/m.room.message/").pop().unwrap();
	assert_eq!(edit.body["m.new_content"]["body"], "edited");
	assert_eq!(edit.body["m.relates_to"]["event_id"], "$event0");

	// Delete announced by a feed, with the id written as a string.
	world
		.fixture
		.insert(11, 0, FRIEND, r#"{"feedType":14,"logId":"1"}"#, "", 0, now());
	engine.tick().await.unwrap();
	assert_eq!(world.calls("/redact/$event0/").len(), 1);

	// A deleted row is never forwarded; it is only remembered.
	let before = world.bodies().len();
	world.fixture.insert(12, 1 | 0x4000, FRIEND, "secret", "", 0, now());
	engine.tick().await.unwrap();
	assert_eq!(world.bodies().len(), before);
}

#[tokio::test]
async fn delete_found_by_rescan_without_a_feed() {
	let world = World::new().await;
	world.fixture.text(1, FRIEND, "hello");
	world.engine().await.tick().await.unwrap();
	world
		.fixture
		.execute("UPDATE chat_logs SET type = type | 16384 WHERE id = 1");
	world.engine().await.tick().await.unwrap();
	assert_eq!(world.calls("/redact/").len(), 1);
}

#[tokio::test]
async fn transactions_require_the_hs_token() {
	let (world, _engine) = bridged().await;
	assert_eq!(world.push(None, json!([])).await, 401);
	assert_eq!(world.push(Some("as-secret"), json!([text("$x", "no")])).await, 403);
	assert_eq!(world.state.outbox_state("$x").unwrap(), None);
	assert_eq!(world.push(Some("hs-secret"), json!([])).await, 200);
}

#[tokio::test]
async fn only_the_owner_can_send_and_there_is_no_echo() {
	let (world, mut engine) = bridged().await;
	let mut elsewhere = text("$elsewhere", "other room");
	elsewhere["room_id"] = json!("!other:droak.sh");
	let events = json!([
		event(
			"$mallory",
			"@mallory:droak.sh",
			json!({ "msgtype": "m.text", "body": "spoof" })
		),
		event(
			"$ghost",
			"@kakao_2000:droak.sh",
			json!({ "msgtype": "m.text", "body": "ghost" })
		),
		event(
			"$bridged",
			"@oak:droak.sh",
			json!({ "msgtype": "m.text", "body": "hello", "sh.droak.kakao.bridged": true })
		),
		elsewhere,
		text("$owner", "typed"),
	]);
	assert_eq!(world.push(Some("hs-secret"), events.clone()).await, 200);
	engine.tick().await.unwrap();
	// Redelivery of the same transaction.
	world.push(Some("hs-secret"), events).await;
	engine.tick().await.unwrap();
	engine.tick().await.unwrap();

	assert_eq!(
		*world.device.sent.lock().unwrap(),
		[Outbound::Text {
			text: "typed".into(),
			referer: "ref-1".into(),
			recipient_id: OWN
		}]
	);
	assert_eq!(
		world.state.outbox_state("$owner").unwrap().as_deref(),
		Some("confirmed")
	);
	for refused in ["$mallory", "$ghost", "$bridged", "$elsewhere"] {
		assert_eq!(world.state.outbox_state(refused).unwrap(), None, "{refused}");
	}
	// The sent row was not bridged back.
	assert_eq!(world.bodies(), ["hello"]);
	// A later Kakao delete redacts the owner's own Matrix event.
	world
		.fixture
		.execute("UPDATE chat_logs SET type = type | 16384 WHERE id = 9001");
	world.engine().await.tick().await.unwrap();
	assert_eq!(world.calls("/redact/$owner/")[0].token, "dp-secret");
}

#[tokio::test]
async fn unknown_results_are_reported_and_never_retried() {
	let (world, mut engine) = bridged().await;
	*world.device.behaviour.lock().unwrap() = Behaviour::Silent;
	world.push(Some("hs-secret"), json!([text("$lost", "maybe")])).await;
	engine.tick().await.unwrap();
	engine.tick().await.unwrap();
	assert_eq!(world.device.sent.lock().unwrap().len(), 1);
	assert_eq!(world.state.outbox_state("$lost").unwrap().as_deref(), Some("unknown"));
	assert!(world.bodies()[1].contains("확인하지 못했습니다"));

	// The row shows up late: linked to the original event, not echoed.
	world.fixture.text(77, OWN, "maybe");
	engine.tick().await.unwrap();
	assert_eq!(world.state.outbox_state("$lost").unwrap().as_deref(), Some("confirmed"));
	assert!(!world.bodies().contains(&"maybe".to_owned()));
}

#[tokio::test]
async fn failures_stale_sends_and_restarts() {
	let (world, mut engine) = bridged().await;
	*world.device.behaviour.lock().unwrap() = Behaviour::Reject;
	let mut stale = text("$stale", "old");
	stale["origin_server_ts"] = json!((now() - 3600) * 1000);
	let emote = event("$emote", "@oak:droak.sh", json!({ "msgtype": "m.emote", "body": "x" }));
	let mut encrypted = text("$e2ee", "x");
	encrypted["type"] = json!("m.room.encrypted");
	world
		.push(
			Some("hs-secret"),
			json!([stale, emote, encrypted, text("$rejected", "no")]),
		)
		.await;
	engine.tick().await.unwrap();
	engine.tick().await.unwrap();
	for id in ["$stale", "$emote", "$e2ee", "$rejected"] {
		assert_eq!(world.state.outbox_state(id).unwrap().as_deref(), Some("failed"), "{id}");
	}
	// Only the fresh text reached the device.
	assert_eq!(world.device.sent.lock().unwrap().len(), 1);
	assert!(world.bodies().iter().any(|b| b.contains("암호화")));
	assert_eq!(world.bodies().len(), 5);

	// A crash between dispatch and confirmation must not resend.
	world.push(Some("hs-secret"), json!([text("$crash", "once")])).await;
	world.state.mark_dispatched("$crash", 1).unwrap();
	world.engine().await.tick().await.unwrap();
	assert_eq!(world.state.outbox_state("$crash").unwrap().as_deref(), Some("unknown"));
	assert_eq!(world.device.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sends_are_rate_limited() {
	let (mut world, _) = bridged().await;
	world.config.send_interval = Duration::from_secs(60);
	let mut engine = world.engine().await;
	world
		.push(Some("hs-secret"), json!([text("$1", "a"), text("$2", "b")]))
		.await;
	engine.tick().await.unwrap();
	engine.tick().await.unwrap();
	assert_eq!(world.device.sent.lock().unwrap().len(), 1);
	assert_eq!(world.state.outbox_state("$2").unwrap().as_deref(), Some("queued"));
}

#[tokio::test]
async fn images_go_to_the_device() {
	let (world, mut engine) = bridged().await;
	let image = json!({ "msgtype": "m.image", "body": "a.png", "url": "mxc://droak.sh/abc" });
	world
		.push(Some("hs-secret"), json!([event("$img", "@oak:droak.sh", image)]))
		.await;
	engine.tick().await.unwrap();
	let sent = world.device.sent.lock().unwrap().clone();
	assert!(matches!(&sent[..], [Outbound::Image { name, .. }] if name.starts_with("kmb-") && name.ends_with(".png")));
	assert_eq!(world.state.outbox_state("$img").unwrap().as_deref(), Some("confirmed"));
}

#[tokio::test]
async fn refuses_wrong_schema_replaced_or_rewound_database() {
	let (world, mut engine) = bridged().await;
	world.fixture.execute("DELETE FROM chat_logs");
	world.state.set_meta("cursor", "10").unwrap();
	assert!(engine.tick().await.is_err());

	world.state.set_meta("db_identity", "0:0").unwrap();
	assert!(engine.tick().await.is_err());

	world.fixture.execute("ALTER TABLE chat_logs DROP COLUMN v");
	let mut fresh = Engine::new(
		Arc::new(world.config.clone()),
		world.state.clone(),
		Media::unrestricted_for_tests(),
		world.device.clone(),
	)
	.unwrap();
	let error = fresh.start().await.unwrap_err().to_string();
	assert!(error.contains("missing columns: v"), "{error}");
}
