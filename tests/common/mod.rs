//! Fixture KakaoTalk data directory and a scripted device.
// Test code, including helpers outside #[test] functions.
#![allow(clippy::unwrap_used, clippy::expect_used)]
// Each test binary uses a different part of this module.
#![allow(dead_code)]

use matrix_kakao_bridge::{
	config::Config,
	device::{Device, Dispatch, Outbound},
	now,
};
use rusqlite::{Connection, params};
use std::{
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
};

pub const OWN: i64 = 1000;
pub const FRIEND: i64 = 2000;
pub const CHAT: i64 = 500;

/// Keeps the writer connection open so rows live in the WAL, as with a running app.
#[derive(Clone)]
pub struct Fixture {
	pub root: PathBuf,
	pub db: Arc<Mutex<Connection>>,
}

pub fn prefs(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	for (key, tag, value) in entries {
		let mut inner = vec![*tag];
		if *tag == 0x2A {
			inner.push(u8::try_from(value.len()).unwrap());
		}
		inner.extend_from_slice(value);
		let mut entry = vec![0x0A, u8::try_from(key.len()).unwrap()];
		entry.extend_from_slice(key.as_bytes());
		entry.extend([0x12, u8::try_from(inner.len()).unwrap()]);
		entry.extend(inner);
		out.extend([0x0A, u8::try_from(entry.len()).unwrap()]);
		out.extend(entry);
	}
	out
}

impl Fixture {
	pub fn new(dir: &Path) -> Self {
		let root = dir.join("com.kakao.talk");
		std::fs::create_dir_all(root.join("databases")).unwrap();
		std::fs::create_dir_all(root.join("files/datastore")).unwrap();
		// varint 1000
		std::fs::write(
			root.join("files/datastore/LocalUser_DataStore.pref.preferences_pb"),
			prefs(&[("memochat_user_id", 0x20, &[0xE8, 0x07])]),
		)
		.unwrap();
		std::fs::write(
			root.join("files/datastore/Hardware.preferences_pb"),
			prefs(&[("NotificationReferer", 0x2A, b"ref-1")]),
		)
		.unwrap();
		let db = Connection::open(root.join("databases/KakaoTalk.db")).unwrap();
		db.execute_batch(
			"PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
			 CREATE TABLE chat_logs (_id INTEGER PRIMARY KEY AUTOINCREMENT, id INTEGER, type INTEGER, chat_id INTEGER,
			   user_id INTEGER, message TEXT, attachment TEXT, created_at INTEGER, deleted_at INTEGER, v TEXT);
			 CREATE TABLE chat_rooms (id INTEGER, type TEXT, link_id INTEGER, members TEXT, active_member_ids TEXT, private_meta TEXT);
			 INSERT INTO chat_rooms VALUES (500, 'DirectChat', 0, '[2000]', '[]', '{}');",
		)
		.unwrap();
		let db2 = Connection::open(root.join("databases/KakaoTalk2.db")).unwrap();
		db2.execute_batch(
			"CREATE TABLE friends (id INTEGER, name TEXT, enc INTEGER); INSERT INTO friends VALUES (2000, '친구', 0);",
		)
		.unwrap();
		Self {
			root,
			db: Arc::new(Mutex::new(db)),
		}
	}

	#[allow(clippy::too_many_arguments)]
	pub fn insert(&self, log_id: i64, kind: i64, user: i64, message: &str, attachment: &str, enc: i64, created: i64) {
		self.db
			.lock()
			.unwrap()
			.execute(
				"INSERT INTO chat_logs (id, type, chat_id, user_id, message, attachment, created_at, deleted_at, v) \
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
				params![
					log_id,
					kind,
					CHAT,
					user,
					message,
					attachment,
					created,
					format!("{{\"enc\":{enc}}}")
				],
			)
			.unwrap();
	}

	pub fn text(&self, log_id: i64, user: i64, body: &str) {
		self.insert(log_id, 1, user, body, "", 0, now());
	}

	pub fn execute(&self, sql: &str) {
		self.db.lock().unwrap().execute_batch(sql).unwrap();
	}
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Behaviour {
	/// KakaoTalk accepts and writes the row.
	Deliver,
	/// Accepted, but no row appears.
	Silent,
	Reject,
}

#[derive(Clone)]
pub struct FakeDevice {
	pub fixture: Fixture,
	pub behaviour: Arc<Mutex<Behaviour>>,
	pub sent: Arc<Mutex<Vec<Outbound>>>,
}

impl FakeDevice {
	pub fn new(fixture: Fixture) -> Self {
		Self {
			fixture,
			behaviour: Arc::new(Mutex::new(Behaviour::Deliver)),
			sent: Arc::default(),
		}
	}
}

impl Device for FakeDevice {
	async fn send(&self, _chat_id: i64, outbound: &Outbound) -> Dispatch {
		let mut sent = self.sent.lock().unwrap();
		sent.push(outbound.clone());
		let log_id = 9000 + i64::try_from(sent.len()).unwrap();
		match *self.behaviour.lock().unwrap() {
			Behaviour::Deliver => {
				match outbound {
					Outbound::Text { text, .. } => self.fixture.text(log_id, OWN, text),
					Outbound::Image { .. } => self.fixture.insert(log_id, 2, OWN, "", "{}", 0, now()),
				}
				Dispatch::Dispatched
			}
			Behaviour::Silent => Dispatch::Dispatched,
			Behaviour::Reject => Dispatch::Rejected("no service".into()),
		}
	}

	async fn cleanup(&self, _name: &str) {}
}

pub fn config(homeserver: &str, dir: &Path, fixture: &Fixture) -> Config {
	let vars = [
		("KMB_HOMESERVER_URL", homeserver),
		("KMB_SERVER_NAME", "droak.sh"),
		("KMB_OWNER_MXID", "@oak:droak.sh"),
		("KMB_AS_TOKEN", "as-secret"),
		("KMB_HS_TOKEN", "hs-secret"),
		("KMB_DOUBLEPUPPET_TOKEN", "as_token:dp-secret"),
		("KMB_KAKAO_DIR", fixture.root.to_str().unwrap()),
		("KMB_STATE_DIR", dir.to_str().unwrap()),
	];
	Config::from_vars(vars.map(|(k, v)| (k.to_owned(), v.to_owned()))).unwrap()
}
