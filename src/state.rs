//! The bridge's own database. Dedupe lives in UNIQUE constraints, not in application code.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::{path::Path, sync::Mutex, sync::MutexGuard, sync::PoisonError};

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS rooms (chat_id INTEGER PRIMARY KEY, room_id TEXT NOT NULL UNIQUE, link_id INTEGER NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS ghosts (user_id INTEGER PRIMARY KEY, name TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS joined (room_id TEXT NOT NULL, mxid TEXT NOT NULL, PRIMARY KEY (room_id, mxid)) STRICT;
CREATE TABLE IF NOT EXISTS messages (
	chat_id INTEGER NOT NULL,
	log_id INTEGER NOT NULL,
	sender TEXT NOT NULL,
	created_at INTEGER NOT NULL,
	kind INTEGER NOT NULL,
	hash TEXT NOT NULL,
	deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
	PRIMARY KEY (chat_id, log_id)
) STRICT;
CREATE TABLE IF NOT EXISTS events (
	chat_id INTEGER NOT NULL,
	log_id INTEGER NOT NULL,
	idx INTEGER NOT NULL,
	event_id TEXT NOT NULL UNIQUE,
	PRIMARY KEY (chat_id, log_id, idx),
	FOREIGN KEY (chat_id, log_id) REFERENCES messages (chat_id, log_id)
) STRICT;
CREATE TABLE IF NOT EXISTS outbox (
	event_id TEXT PRIMARY KEY,
	room_id TEXT NOT NULL,
	chat_id INTEGER NOT NULL,
	kind TEXT NOT NULL CHECK (kind IN ('text', 'image')),
	body TEXT NOT NULL,
	ts INTEGER NOT NULL,
	state TEXT NOT NULL CHECK (state IN ('queued', 'dispatched', 'confirmed', 'failed', 'unknown')),
	watermark INTEGER,
	notice TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS dead_letters (row_id INTEGER PRIMARY KEY, reason TEXT NOT NULL) STRICT;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Text,
	Image,
}

impl Kind {
	fn as_str(self) -> &'static str {
		match self {
			Self::Text => "text",
			Self::Image => "image",
		}
	}

	fn parse(s: &str) -> Result<Self> {
		match s {
			"text" => Ok(Self::Text),
			"image" => Ok(Self::Image),
			other => bail!("unknown outbox kind {other}; allowed: text, image"),
		}
	}
}

/// What the appservice endpoint stores for the worker.
#[derive(Debug, Clone, PartialEq)]
pub enum Intake {
	/// Text to send, or the mxc URI of an image.
	Send(Kind, String),
	/// Refused; the reason is posted in the room.
	Reject(String),
}

#[derive(Debug, Clone)]
pub struct Outgoing {
	pub event_id: String,
	pub room_id: String,
	pub chat_id: i64,
	pub kind: Kind,
	pub body: String,
	pub ts: i64,
	pub watermark: i64,
}

#[derive(Debug, Clone)]
pub struct Stored {
	pub sender: String,
	pub kind: i64,
	pub hash: String,
	pub deleted: bool,
	pub events: Vec<String>,
}

const OUTGOING: &str = "event_id, room_id, chat_id, kind, body, ts, coalesce(watermark, 0)";
/// Pending sends beyond this are refused, so a burst cannot pile up behind the rate limit.
const MAX_QUEUED: i64 = 20;

#[derive(Debug)]
pub struct State {
	conn: Mutex<Connection>,
}

impl State {
	pub fn open(path: &Path) -> Result<Self> {
		let conn = Connection::open(path)?;
		conn.execute_batch(SCHEMA)?;
		Ok(Self { conn: Mutex::new(conn) })
	}

	fn db(&self) -> MutexGuard<'_, Connection> {
		// A panic cannot leave SQLite half written, so a poisoned lock is still usable.
		self.conn.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub fn meta(&self, key: &str) -> Result<Option<String>> {
		Ok(self
			.db()
			.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
			.optional()?)
	}

	pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
		self.db().execute(
			"INSERT INTO meta VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2",
			[key, value],
		)?;
		Ok(())
	}

	pub fn meta_int(&self, key: &str) -> Result<Option<i64>> {
		Ok(self.meta(key)?.map(|v| v.parse()).transpose()?)
	}

	/// Room and open chat link id of a chat.
	pub fn room(&self, chat_id: i64) -> Result<Option<(String, i64)>> {
		Ok(self
			.db()
			.query_row(
				"SELECT room_id, link_id FROM rooms WHERE chat_id = ?1",
				[chat_id],
				|r| Ok((r.get(0)?, r.get(1)?)),
			)
			.optional()?)
	}

	pub fn add_room(&self, chat_id: i64, room_id: &str, link_id: i64) -> Result<()> {
		self.db().execute(
			"INSERT INTO rooms VALUES (?1, ?2, ?3)",
			params![chat_id, room_id, link_id],
		)?;
		Ok(())
	}

	pub fn chat_of_room(&self, room_id: &str) -> Result<Option<i64>> {
		Ok(self
			.db()
			.query_row("SELECT chat_id FROM rooms WHERE room_id = ?1", [room_id], |r| r.get(0))
			.optional()?)
	}

	pub fn ghost_name(&self, user_id: i64) -> Result<Option<String>> {
		Ok(self
			.db()
			.query_row("SELECT name FROM ghosts WHERE user_id = ?1", [user_id], |r| r.get(0))
			.optional()?)
	}

	pub fn set_ghost_name(&self, user_id: i64, name: &str) -> Result<()> {
		self.db().execute(
			"INSERT INTO ghosts VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET name = ?2",
			params![user_id, name],
		)?;
		Ok(())
	}

	pub fn is_joined(&self, room_id: &str, mxid: &str) -> Result<bool> {
		Ok(self.db().query_row(
			"SELECT EXISTS (SELECT 1 FROM joined WHERE room_id = ?1 AND mxid = ?2)",
			[room_id, mxid],
			|r| r.get(0),
		)?)
	}

	pub fn set_joined(&self, room_id: &str, mxid: &str) -> Result<()> {
		self.db()
			.execute("INSERT OR IGNORE INTO joined VALUES (?1, ?2)", [room_id, mxid])?;
		Ok(())
	}

	pub fn message(&self, chat_id: i64, log_id: i64) -> Result<Option<Stored>> {
		let db = self.db();
		let head = db
			.query_row(
				"SELECT sender, kind, hash, deleted FROM messages WHERE chat_id = ?1 AND log_id = ?2",
				[chat_id, log_id],
				|r| {
					Ok(Stored {
						sender: r.get(0)?,
						kind: r.get(1)?,
						hash: r.get(2)?,
						deleted: r.get(3)?,
						events: Vec::new(),
					})
				},
			)
			.optional()?;
		let Some(mut stored) = head else { return Ok(None) };
		let mut stmt = db.prepare("SELECT event_id FROM events WHERE chat_id = ?1 AND log_id = ?2 ORDER BY idx")?;
		stored.events = stmt
			.query_map([chat_id, log_id], |r| r.get(0))?
			.collect::<Result<_, _>>()?;
		Ok(Some(stored))
	}

	/// Records a mirrored message and its Matrix events in one transaction.
	pub fn add_message(&self, chat_id: i64, log_id: i64, created_at: i64, message: &Stored) -> Result<()> {
		let mut db = self.db();
		let tx = db.transaction()?;
		tx.execute(
			"INSERT INTO messages VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
			params![
				chat_id,
				log_id,
				message.sender,
				created_at,
				message.kind,
				message.hash,
				message.deleted
			],
		)?;
		for (idx, event) in (0_i64..).zip(&message.events) {
			tx.execute(
				"INSERT INTO events VALUES (?1, ?2, ?3, ?4)",
				params![chat_id, log_id, idx, event],
			)?;
		}
		tx.commit()?;
		Ok(())
	}

	pub fn set_hash(&self, chat_id: i64, log_id: i64, hash: &str) -> Result<()> {
		self.db().execute(
			"UPDATE messages SET hash = ?3 WHERE chat_id = ?1 AND log_id = ?2",
			params![chat_id, log_id, hash],
		)?;
		Ok(())
	}

	pub fn set_deleted(&self, chat_id: i64, log_id: i64) -> Result<()> {
		self.db().execute(
			"UPDATE messages SET deleted = 1 WHERE chat_id = ?1 AND log_id = ?2",
			[chat_id, log_id],
		)?;
		Ok(())
	}

	/// Live messages new enough to still be edited or deleted.
	pub fn recent(&self, since: i64) -> Result<Vec<(i64, i64)>> {
		let db = self.db();
		let mut stmt = db.prepare("SELECT chat_id, log_id FROM messages WHERE created_at >= ?1 AND deleted = 0")?;
		let rows = stmt
			.query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?
			.collect::<Result<_, _>>()?;
		Ok(rows)
	}

	pub fn dead_letter(&self, row_id: i64, reason: &str) -> Result<()> {
		self.db().execute(
			"INSERT OR IGNORE INTO dead_letters VALUES (?1, ?2)",
			params![row_id, reason],
		)?;
		Ok(())
	}

	/// Stores one Matrix event for the worker. A redelivered event id changes nothing.
	pub fn enqueue(&self, event_id: &str, room_id: &str, chat_id: i64, ts: i64, intake: &Intake) -> Result<()> {
		let db = self.db();
		let queued: i64 = db.query_row("SELECT count(*) FROM outbox WHERE state = 'queued'", [], |r| r.get(0))?;
		let (kind, body, state, notice) = match intake {
			Intake::Send(kind, body) if queued < MAX_QUEUED => (*kind, body.as_str(), "queued", None),
			Intake::Send(kind, _) => (*kind, "", "failed", Some("전송 대기열이 가득 차서 보내지 않았습니다.")),
			Intake::Reject(reason) => (Kind::Text, "", "failed", Some(reason.as_str())),
		};
		db.execute(
			"INSERT OR IGNORE INTO outbox (event_id, room_id, chat_id, kind, body, ts, state, notice) \
			 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
			params![event_id, room_id, chat_id, kind.as_str(), body, ts, state, notice],
		)?;
		Ok(())
	}

	fn outgoing(&self, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Outgoing>> {
		let db = self.db();
		let mut stmt = db.prepare(&format!("SELECT {OUTGOING} FROM outbox WHERE {filter} ORDER BY rowid"))?;
		let rows: Vec<(String, String, i64, String, String, i64, i64)> = stmt
			.query_map(args, |r| {
				Ok((
					r.get(0)?,
					r.get(1)?,
					r.get(2)?,
					r.get(3)?,
					r.get(4)?,
					r.get(5)?,
					r.get(6)?,
				))
			})?
			.collect::<Result<_, _>>()?;
		rows.into_iter()
			.map(|(event_id, room_id, chat_id, kind, body, ts, watermark)| {
				Ok(Outgoing {
					event_id,
					room_id,
					chat_id,
					kind: Kind::parse(&kind)?,
					body,
					ts,
					watermark,
				})
			})
			.collect()
	}

	pub fn next_queued(&self) -> Result<Option<Outgoing>> {
		Ok(self.outgoing("state = 'queued'", [])?.into_iter().next())
	}

	pub fn unknown_sends(&self, chat_id: i64) -> Result<Vec<Outgoing>> {
		self.outgoing("state = 'unknown' AND chat_id = ?1", [chat_id])
	}

	/// Must be committed before the send leaves the bridge, so a crash cannot cause a resend.
	pub fn mark_dispatched(&self, event_id: &str, watermark: i64) -> Result<()> {
		self.db().execute(
			"UPDATE outbox SET state = 'dispatched', watermark = ?2 WHERE event_id = ?1",
			params![event_id, watermark],
		)?;
		Ok(())
	}

	/// `unknown` keeps the body to recognise a late confirmation; final states drop it.
	pub fn finish(&self, event_id: &str, state: &str, notice: Option<&str>) -> Result<()> {
		self.db().execute(
			"UPDATE outbox SET state = ?2, notice = ?3, body = CASE WHEN ?2 = 'unknown' THEN body ELSE '' END \
			 WHERE event_id = ?1",
			params![event_id, state, notice],
		)?;
		Ok(())
	}

	/// After a restart nobody knows what happened to in-flight sends.
	pub fn orphan_dispatched(&self, notice: &str) -> Result<()> {
		self.db().execute(
			"UPDATE outbox SET state = 'unknown', notice = ?1 WHERE state = 'dispatched'",
			[notice],
		)?;
		Ok(())
	}

	/// (event id, room id, text) of notices still to be posted.
	pub fn pending_notices(&self) -> Result<Vec<(String, String, String)>> {
		let db = self.db();
		let mut stmt =
			db.prepare("SELECT event_id, room_id, notice FROM outbox WHERE notice IS NOT NULL ORDER BY rowid")?;
		let rows = stmt
			.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
			.collect::<Result<_, _>>()?;
		Ok(rows)
	}

	pub fn clear_notice(&self, event_id: &str) -> Result<()> {
		self.db()
			.execute("UPDATE outbox SET notice = NULL WHERE event_id = ?1", [event_id])?;
		Ok(())
	}

	pub fn outbox_state(&self, event_id: &str) -> Result<Option<String>> {
		Ok(self
			.db()
			.query_row("SELECT state FROM outbox WHERE event_id = ?1", [event_id], |r| r.get(0))
			.optional()?)
	}
}
