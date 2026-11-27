//! Read-only access to KakaoTalk's files. Nothing here ever writes, checkpoints or deletes.

use crate::crypto;
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, ffi, params, types::ValueRef};
use serde_json::Value;
use std::{collections::HashMap, os::unix::fs::MetadataExt, path::PathBuf, time::Duration};

/// Bit set on `type` when a message was deleted for everyone.
pub const DELETED_BIT: i64 = 0x4000;

const CHAT_LOG_COLUMNS: &str = "_id, id, type, chat_id, user_id, message, attachment, created_at, deleted_at, v";
const SCHEMA: [(&str, &str); 2] = [
	("chat_logs", CHAT_LOG_COLUMNS),
	(
		"chat_rooms",
		"id, type, link_id, members, active_member_ids, private_meta",
	),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
	pub row_id: i64,
	/// Server log id. Stable identity of a message.
	pub log_id: i64,
	pub kind: i64,
	pub chat_id: i64,
	pub user_id: i64,
	/// Ciphertext as stored.
	pub message: String,
	pub attachment: String,
	pub created_at: i64,
	pub deleted_at: i64,
	pub enc: i64,
}

impl Msg {
	#[must_use]
	pub fn base_kind(&self) -> i64 {
		self.kind & !DELETED_BIT
	}

	/// Deleted for everyone. Content of such a row is never forwarded.
	#[must_use]
	pub fn is_deleted(&self) -> bool {
		self.kind & DELETED_BIT != 0 || (self.base_kind() != 0 && self.deleted_at > 0)
	}

	pub fn text(&self) -> Result<String> {
		crypto::decrypt(self.user_id, self.enc, &self.message)
	}

	/// Decrypted attachment JSON; `Null` when there is none.
	pub fn attachment_json(&self) -> Result<Value> {
		let plain = crypto::decrypt(self.user_id, self.enc, &self.attachment)?;
		if plain.is_empty() {
			return Ok(Value::Null);
		}
		serde_json::from_str(&plain).context("attachment is not JSON")
	}
}

/// A row that cannot be decoded still has a cursor position so it can be dead-lettered.
#[derive(Debug)]
pub struct Record {
	pub row_id: i64,
	pub chat_id: Option<i64>,
	pub msg: Result<Msg>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoomInfo {
	pub name: String,
	pub direct: bool,
	/// Non-zero for open chats.
	pub link_id: i64,
}

fn int(row: &Row, i: usize) -> Result<i64> {
	match row.get_ref(i)? {
		ValueRef::Integer(v) => Ok(v),
		ValueRef::Null => Ok(0),
		ValueRef::Text(t) => std::str::from_utf8(t)?
			.parse()
			.with_context(|| format!("column {i} is not an integer")),
		_ => bail!("column {i} is not an integer"),
	}
}

fn text(row: &Row, i: usize) -> Result<String> {
	match row.get_ref(i)? {
		ValueRef::Null => Ok(String::new()),
		ValueRef::Text(t) => Ok(std::str::from_utf8(t)?.to_owned()),
		_ => bail!("column {i} is not text"),
	}
}

fn record(row: &Row) -> rusqlite::Result<Record> {
	let row_id: i64 = row.get(0)?;
	let chat_id = int(row, 3).ok().filter(|&c| c > 0);
	let msg = (|| {
		let v: Value = serde_json::from_str(&text(row, 9)?).context("column v is not JSON")?;
		let msg = Msg {
			row_id,
			log_id: int(row, 1)?,
			kind: int(row, 2)?,
			chat_id: int(row, 3)?,
			user_id: int(row, 4)?,
			message: text(row, 5)?,
			attachment: text(row, 6)?,
			created_at: int(row, 7)?,
			deleted_at: int(row, 8)?,
			enc: v.get("enc").and_then(Value::as_i64).context("v.enc is missing")?,
		};
		ensure!(msg.chat_id > 0, "chat_id must be positive");
		Ok(msg)
	})();
	Ok(Record { row_id, chat_id, msg })
}

#[derive(Debug, Clone)]
pub struct Kakao {
	root: PathBuf,
}

impl Kakao {
	/// `root` is the app data directory, `.../data/com.kakao.talk`.
	#[must_use]
	pub fn new(root: PathBuf) -> Self {
		Self { root }
	}

	/// Opened per use so a reinstall is picked up. Never `immutable=1`: that would ignore the WAL.
	fn open(&self, name: &str) -> Result<Connection> {
		let path = self.root.join("databases").join(name);
		let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
		let conn = Connection::open_with_flags(&path, flags).with_context(|| format!("open {}", path.display()))?;
		conn.busy_timeout(Duration::from_secs(5))?;
		Ok(conn)
	}

	pub fn check_schema(&self) -> Result<()> {
		let conn = self.open("KakaoTalk.db")?;
		for (table, wanted) in SCHEMA {
			let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
			let have: Vec<String> = stmt.query_map([table], |r| r.get(0))?.collect::<Result<_, _>>()?;
			let missing: Vec<&str> = wanted.split(", ").filter(|c| !have.iter().any(|h| h == c)).collect();
			ensure!(
				missing.is_empty(),
				"KakaoTalk.db table {table} is missing columns: {}",
				missing.join(", ")
			);
		}
		Ok(())
	}

	/// Changes when the database file is replaced (reinstall, restore).
	pub fn identity(&self) -> Result<String> {
		let meta = std::fs::metadata(self.root.join("databases/KakaoTalk.db"))?;
		Ok(format!("{}:{}", meta.dev(), meta.ino()))
	}

	pub fn max_row_id(&self) -> Result<i64> {
		Ok(self
			.open("KakaoTalk.db")?
			.query_row("SELECT coalesce(max(_id), 0) FROM chat_logs", [], |r| r.get(0))?)
	}

	fn records(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Record>> {
		let conn = self.open("KakaoTalk.db")?;
		let mut stmt = conn.prepare(sql)?;
		let rows = stmt.query_map(args, record)?.collect::<Result<_, _>>()?;
		Ok(rows)
	}

	pub fn rows_after(&self, cursor: i64, limit: u32) -> Result<Vec<Record>> {
		self.records(
			&format!("SELECT {CHAT_LOG_COLUMNS} FROM chat_logs WHERE _id > ?1 ORDER BY _id LIMIT ?2"),
			params![cursor, limit],
		)
	}

	/// The newest `per_chat` rows of every chat with `cursor < _id <= upto`.
	pub fn backfill_rows(&self, cursor: i64, upto: i64, per_chat: u32, limit: u32) -> Result<Vec<Record>> {
		self.records(
			&format!(
				"SELECT {CHAT_LOG_COLUMNS} FROM (SELECT *, row_number() OVER (PARTITION BY chat_id ORDER BY _id DESC) AS n \
				 FROM chat_logs WHERE _id <= ?2) WHERE _id > ?1 AND n <= ?3 ORDER BY _id LIMIT ?4"
			),
			params![cursor, upto, per_chat, limit],
		)
	}

	pub fn find(&self, chat_id: i64, log_id: i64) -> Result<Option<Msg>> {
		let sql = format!(
			"SELECT {CHAT_LOG_COLUMNS} FROM chat_logs WHERE chat_id = ?1 AND id = ?2 ORDER BY _id DESC LIMIT 1"
		);
		self.records(&sql, params![chat_id, log_id])?
			.pop()
			.map(|r| r.msg)
			.transpose()
	}

	/// Rows that could be the result of a send: own, in this chat, newer than the watermark, with a server id.
	pub fn own_rows_after(&self, chat_id: i64, own_id: i64, watermark: i64) -> Result<Vec<Msg>> {
		let sql = format!(
			"SELECT {CHAT_LOG_COLUMNS} FROM chat_logs WHERE _id > ?1 AND chat_id = ?2 AND user_id = ?3 AND id > 0 ORDER BY _id"
		);
		Ok(self
			.records(&sql, params![watermark, chat_id, own_id])?
			.into_iter()
			.filter_map(|r| r.msg.ok())
			.collect())
	}

	/// The logged-in account's user id. Never guesses: no answer is an error.
	pub fn own_id(&self) -> Result<i64> {
		let prefs = self.prefs("LocalUser_DataStore.pref.preferences_pb")?;
		let mut ids: Vec<i64> = ["memochat_user_id", "old_user_id"]
			.iter()
			.filter_map(|k| match prefs.get(*k) {
				Some(Pref::Int(v)) if *v > 0 => Some(*v),
				_ => None,
			})
			.collect();
		ids.dedup();
		let id = match ids.as_slice() {
			[id] => *id,
			[] => self
				.open("KakaoTalk.db")?
				.query_row(
					"SELECT user_id FROM chat_logs WHERE v LIKE '%\"isMine\":true%' ORDER BY _id DESC LIMIT 1",
					[],
					|r| r.get(0),
				)
				.optional()?
				.filter(|&v| v > 0)
				.context("own user id not found in DataStore or chat_logs")?,
			_ => bail!("DataStore holds conflicting own user ids"),
		};
		self.validate_own_id(id)?;
		Ok(id)
	}

	/// Open chat member rows are encrypted with the own id, so they show whether the candidate is right.
	fn validate_own_id(&self, id: i64) -> Result<()> {
		let conn = match self.open("KakaoTalk2.db") {
			Ok(c) => c,
			Err(e) => {
				tracing::warn!(error = %e, "cannot validate own user id");
				return Ok(());
			}
		};
		if !has_table(&conn, "open_chat_member")? {
			return Ok(());
		}
		let mut stmt =
			conn.prepare("SELECT nickname, enc FROM open_chat_member WHERE enc > 0 AND nickname != '' LIMIT 5")?;
		let samples: Vec<(String, i64)> = stmt
			.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
			.collect::<Result<_, _>>()?;
		let valid = samples
			.iter()
			.any(|(n, enc)| crypto::decrypt(id, *enc, n).is_ok_and(|p| !p.chars().any(char::is_control)));
		ensure!(
			samples.is_empty() || valid,
			"own user id {id} does not decrypt open chat nicknames"
		);
		Ok(())
	}

	fn prefs(&self, file: &str) -> Result<HashMap<String, Pref>> {
		let path = self.root.join("files/datastore").join(file);
		match std::fs::read(&path) {
			Ok(data) => parse_prefs(&data).with_context(|| format!("parse {}", path.display())),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
			Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
		}
	}

	/// `NotificationReferer`: DataStore first (26.10+), the old XML only when the DataStore value is absent.
	pub fn referer(&self) -> Result<String> {
		if let Some(Pref::Str(v)) = self.prefs("Hardware.preferences_pb")?.remove("NotificationReferer")
			&& !v.is_empty()
		{
			return Ok(v);
		}
		let path = self.root.join("shared_prefs/KakaoTalk.hw.perferences.xml");
		let xml = std::fs::read_to_string(path).unwrap_or_else(|e| {
			tracing::debug!(error = %e, "no legacy preference file");
			String::new()
		});
		xml_string(&xml, "NotificationReferer").context(
			"NotificationReferer is not set yet: leave KakaoTalk outside any chat and receive one message in an unmuted room",
		)
	}

	pub fn room(&self, chat_id: i64, own_id: i64, names: &Names) -> Result<RoomInfo> {
		let conn = self.open("KakaoTalk.db")?;
		let row = conn
			.query_row(
				"SELECT type, link_id, members, active_member_ids, private_meta FROM chat_rooms WHERE id = ?1",
				[chat_id],
				|r| Ok((text(r, 0), int(r, 1), text(r, 2), text(r, 3), text(r, 4))),
			)
			.optional()?;
		let Some((kind, link_id, members, active, meta)) = row else {
			tracing::warn!(chat_id, "chat has no chat_rooms row");
			return Ok(RoomInfo {
				name: format!("카카오톡 채팅 {chat_id}"),
				direct: false,
				link_id: 0,
			});
		};
		let (kind, link_id) = (kind?, link_id?);
		let custom = serde_json::from_str::<Value>(&meta?)
			.ok()
			.and_then(|m| m.get("name")?.as_str().map(str::to_owned));
		let open_name = if link_id > 0 {
			self.open_link_name(link_id)?
		} else {
			None
		};
		let member_names = || {
			let ids = |json: &str| serde_json::from_str::<Vec<i64>>(json).unwrap_or_default();
			let mut list = ids(&members.unwrap_or_default());
			if list.is_empty() {
				list = ids(&active.unwrap_or_default());
			}
			let joined: Vec<String> = list
				.into_iter()
				.filter(|&id| id != own_id)
				.filter_map(|id| self.name(id, link_id, own_id, names))
				.take(5)
				.collect();
			(!joined.is_empty()).then(|| joined.join(", "))
		};
		let name = custom
			.filter(|n| !n.is_empty())
			.or(open_name)
			.or_else(|| (kind == "MemoChat").then(|| "나와의 채팅".to_owned()))
			.or_else(member_names)
			.or_else(|| names.chats.get(&chat_id).cloned())
			.unwrap_or_else(|| format!("카카오톡 채팅 {chat_id}"));
		Ok(RoomInfo {
			name,
			direct: kind == "DirectChat",
			link_id,
		})
	}

	fn open_link_name(&self, link_id: i64) -> Result<Option<String>> {
		let conn = self.open("KakaoTalk2.db")?;
		if !has_table(&conn, "open_link")? {
			return Ok(None);
		}
		Ok(conn
			.query_row("SELECT name FROM open_link WHERE id = ?1", [link_id], |r| r.get(0))
			.optional()?)
	}

	/// Display name of a user. `None` means unknown; lookup failures are logged, not fatal.
	#[must_use]
	pub fn name(&self, user_id: i64, link_id: i64, own_id: i64, names: &Names) -> Option<String> {
		if link_id <= 0
			&& let Some(n) = names.users.get(&user_id)
		{
			return Some(n.clone());
		}
		let tables: &[(&str, &str)] = if link_id > 0 {
			&[(
				"open_chat_member",
				"SELECT nickname, enc FROM open_chat_member WHERE user_id = ?1 AND link_id = ?2 ORDER BY _id DESC LIMIT 1",
			)]
		} else {
			&[
				("friends", "SELECT name, enc FROM friends WHERE id = ?1 AND ?2 <= 0"),
				(
					"recommended_friends",
					"SELECT nick_name, enc FROM recommended_friends WHERE user_id = ?1 AND ?2 <= 0",
				),
				(
					"open_chat_member",
					"SELECT nickname, enc FROM open_chat_member WHERE user_id = ?1 AND ?2 <= 0 ORDER BY _id DESC LIMIT 1",
				),
			]
		};
		for (table, sql) in tables {
			let found = (|| -> Result<Option<String>> {
				let conn = self.open("KakaoTalk2.db")?;
				if !has_table(&conn, table)? {
					return Ok(None);
				}
				let row: Option<(Option<String>, i64)> = conn
					.query_row(sql, params![user_id, link_id], |r| Ok((r.get(0)?, r.get(1)?)))
					.optional()?;
				match row {
					Some((Some(n), enc)) => Ok(Some(crypto::decrypt(own_id, enc, &n)?)),
					_ => Ok(None),
				}
			})();
			match found {
				Ok(Some(n)) if !n.trim().is_empty() => return Some(n),
				Ok(_) => {}
				Err(e) => tracing::warn!(user_id, table, error = %e, "name lookup failed"),
			}
		}
		None
	}

	/// Contact and chat names from the SQLCipher database (spec 2.4).
	pub fn load_names(&self) -> Result<Names> {
		let prefs = self.prefs("Feature_DataStore.pref.preferences_pb")?;
		let key: [u8; 32] = match (
			prefs.get("userDbPassPhraseWhenFailed"),
			prefs.get("userDbPassPhraseSalt"),
		) {
			(Some(Pref::Str(fallback)), _) if !fallback.is_empty() => STANDARD
				.decode(fallback)?
				.try_into()
				.map_err(|_| anyhow!("fallback passphrase is not 32 bytes"))?,
			(_, Some(Pref::Int(seed))) if *seed != 0 => crypto::user_db_key(*seed),
			_ => bail!("no crypto_user_database passphrase in Feature_DataStore"),
		};
		let conn = self.open("crypto_user_database")?;
		set_passphrase(&conn, &key)?;
		let mut names = Names::default();
		let mut stmt = conn.prepare("SELECT id, nickname, friend_nickname, contact_name, relation FROM user")?;
		let mut rows = stmt.query([])?;
		while let Some(r) = rows.next()? {
			let (nick, friend, contact) = (text(r, 1)?, text(r, 2)?, text(r, 3)?);
			let preferred = (int(r, 4)? != 9)
				.then(|| [friend, contact].into_iter().find(|n| !n.trim().is_empty()))
				.flatten();
			let name = preferred.unwrap_or(nick);
			if !name.trim().is_empty() {
				names.users.insert(int(r, 0)?, name);
			}
		}
		let mut stmt = conn.prepare("SELECT chat_id, name FROM talk_channel")?;
		let mut rows = stmt.query([])?;
		while let Some(r) = rows.next()? {
			let name = text(r, 1)?;
			if !name.trim().is_empty() {
				names.chats.insert(int(r, 0)?, name);
			}
		}
		Ok(names)
	}
}

#[derive(Debug, Default, Clone)]
pub struct Names {
	pub users: HashMap<i64, String>,
	pub chats: HashMap<i64, String>,
}

/// SQLCipher passphrase through the C API: `PRAGMA key` cannot carry arbitrary bytes.
pub fn set_passphrase(conn: &Connection, key: &[u8; 32]) -> Result<()> {
	// SAFETY: the handle is valid while `conn` is borrowed, "main" is NUL terminated, and
	// SQLCipher copies the key bytes before returning.
	let rc = unsafe { ffi::sqlite3_key_v2(conn.handle(), c"main".as_ptr(), key.as_ptr().cast(), 32) };
	ensure!(rc == ffi::SQLITE_OK, "sqlite3_key_v2 failed with code {rc}");
	Ok(())
}

fn has_table(conn: &Connection, table: &str) -> Result<bool> {
	Ok(conn.query_row(
		"SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
		[table],
		|r| r.get(0),
	)?)
}

#[derive(Debug, PartialEq)]
pub enum Pref {
	Int(i64),
	Str(String),
}

enum Field<'a> {
	Varint(u64),
	Bytes(&'a [u8]),
	Fixed,
}

fn varint(data: &mut &[u8]) -> Result<u64> {
	let mut out = 0u64;
	for shift in (0..64).step_by(7) {
		let (&byte, rest) = data.split_first().context("truncated varint")?;
		*data = rest;
		out |= u64::from(byte & 0x7f) << shift;
		if byte < 0x80 {
			return Ok(out);
		}
	}
	bail!("varint too long")
}

fn fields(mut data: &[u8]) -> Result<Vec<(u64, Field<'_>)>> {
	let mut out = Vec::new();
	while !data.is_empty() {
		let tag = varint(&mut data)?;
		let mut take = |n: usize| -> Result<&[u8]> {
			let (head, rest) = data.split_at_checked(n).context("truncated field")?;
			data = rest;
			Ok(head)
		};
		let field = match tag & 7 {
			0 => Field::Varint(varint(&mut data)?),
			1 => take(8).map(|_| Field::Fixed)?,
			2 => {
				let len = usize::try_from(varint(&mut data)?)?;
				let (head, rest) = data.split_at_checked(len).context("truncated field")?;
				data = rest;
				Field::Bytes(head)
			}
			5 => take(4).map(|_| Field::Fixed)?,
			w => bail!("unsupported wire type {w}"),
		};
		out.push((tag >> 3, field));
	}
	Ok(out)
}

/// Android DataStore Preferences protobuf, int64 and string values only (spec 1.7).
pub fn parse_prefs(data: &[u8]) -> Result<HashMap<String, Pref>> {
	let mut out = HashMap::new();
	for (number, entry) in fields(data)? {
		let (1, Field::Bytes(entry)) = (number, entry) else {
			continue;
		};
		let (mut key, mut value) = (None, None);
		for field in fields(entry)? {
			match field {
				(1, Field::Bytes(k)) => key = Some(String::from_utf8(k.to_vec())?),
				(2, Field::Bytes(v)) => {
					for inner in fields(v)? {
						match inner {
							// int64 is two's complement on the wire.
							(4, Field::Varint(n)) => value = Some(Pref::Int(n.cast_signed())),
							(5, Field::Bytes(s)) => value = Some(Pref::Str(String::from_utf8(s.to_vec())?)),
							_ => {}
						}
					}
				}
				_ => {}
			}
		}
		if let (Some(k), Some(v)) = (key, value) {
			out.insert(k, v);
		}
	}
	Ok(out)
}

fn xml_string(xml: &str, name: &str) -> Option<String> {
	let rest = xml.split_once(&format!("<string name=\"{name}\">"))?.1;
	let raw = rest.split_once("</string>")?.0;
	let value = raw
		.replace("&lt;", "<")
		.replace("&gt;", ">")
		.replace("&quot;", "\"")
		.replace("&apos;", "'")
		.replace("&amp;", "&");
	(!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn prefs_protobuf() {
		// map { "old_user_id": int64 300 }, map { "s": string "ab" }
		let data = [
			&[0x0A, 18, 0x0A, 11][..],
			b"old_user_id",
			&[0x12, 3, 0x20, 0xAC, 0x02],
			&[0x0A, 9, 0x0A, 1, b's', 0x12, 4, 0x2A, 2, b'a', b'b'],
		]
		.concat();
		let prefs = parse_prefs(&data).unwrap();
		assert_eq!(prefs["old_user_id"], Pref::Int(300));
		assert_eq!(prefs["s"], Pref::Str("ab".into()));
		assert!(parse_prefs(&data[..5]).is_err());
		assert!(parse_prefs(&[0x0B]).is_err());
	}

	#[test]
	fn referer_sources() {
		let dir = tempfile::tempdir().unwrap();
		let kakao = Kakao::new(dir.path().to_owned());
		assert!(kakao.referer().is_err());
		std::fs::create_dir_all(dir.path().join("shared_prefs")).unwrap();
		std::fs::write(
			dir.path().join("shared_prefs/KakaoTalk.hw.perferences.xml"),
			"<map><string name=\"NotificationReferer\">a&amp;b</string></map>",
		)
		.unwrap();
		assert_eq!(kakao.referer().unwrap(), "a&b");
		std::fs::create_dir_all(dir.path().join("files/datastore")).unwrap();
		let mut data = vec![0x0A, 28, 0x0A, 19];
		data.extend(b"NotificationReferer");
		data.extend([0x12, 5, 0x2A, 3]);
		data.extend(b"new");
		std::fs::write(dir.path().join("files/datastore/Hardware.preferences_pb"), data).unwrap();
		assert_eq!(kakao.referer().unwrap(), "new");
	}

	#[test]
	fn sqlcipher_names_roundtrip() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(dir.path().join("databases")).unwrap();
		std::fs::create_dir_all(dir.path().join("files/datastore")).unwrap();
		let conn = Connection::open(dir.path().join("databases/crypto_user_database")).unwrap();
		set_passphrase(&conn, &crypto::user_db_key(7)).unwrap();
		conn.execute_batch(
			"CREATE TABLE user (id, nickname, friend_nickname, contact_name, relation, profile_image_url);
			 CREATE TABLE talk_channel (id, chat_id, name);
			 INSERT INTO user VALUES (1, 'nick', '', 'contact', 0, ''), (2, 'nick2', 'x', '', 9, '');",
		)
		.unwrap();
		drop(conn);
		let mut data = vec![0x0A, 26, 0x0A, 20];
		data.extend(b"userDbPassPhraseSalt");
		data.extend([0x12, 2, 0x20, 7]);
		std::fs::write(
			dir.path().join("files/datastore/Feature_DataStore.pref.preferences_pb"),
			data,
		)
		.unwrap();
		let names = Kakao::new(dir.path().to_owned()).load_names().unwrap();
		assert_eq!(names.users[&1], "contact");
		assert_eq!(names.users[&2], "nick2");
		// The file really is encrypted.
		let plain = Connection::open(dir.path().join("databases/crypto_user_database")).unwrap();
		assert!(
			plain
				.query_row("SELECT count(*) FROM user", [], |r| r.get::<_, i64>(0))
				.is_err()
		);
	}
}
