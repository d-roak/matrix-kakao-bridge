//! The single worker. Ingest and sending share one task, so a sent message is recorded
//! before ingest can see its row. That ordering is what prevents echo loops.

use crate::{
	config::{Config, GHOST_PREFIX},
	device::{Device, Dispatch, Outbound},
	kakao::{Kakao, Msg, Names, Record},
	matrix::{Matrix, MatrixError},
	media::{Media, MediaError},
	now,
	render::{self, Part, notice},
	sha1_hex,
	state::{Kind, Outgoing, State, Stored},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	sync::Arc,
	time::{Duration, Instant},
};

const BATCH: u32 = 100;
/// A queued send older than this is dropped: nobody expects a message to leave hours later.
const SEND_TTL: i64 = 300;
/// How long a late row may still be claimed by a send with unknown result.
const LATE_WINDOW: i64 = 600;
/// Edits and deletes are allowed for about a day; look back twice that.
const RESCAN_WINDOW: i64 = 48 * 3600;
const RESCAN_EVERY: Duration = Duration::from_secs(30);
const NAMES_EVERY: Duration = Duration::from_secs(600);
const MEDIA_ATTEMPTS: u32 = 5;
const MAX_IMAGE: usize = 20 * 1024 * 1024;
const UNKNOWN_NOTICE: &str = "전송 결과를 확인하지 못했습니다. 자동으로 다시 보내지 않습니다. 카카오톡에서 확인한 뒤 필요하면 직접 다시 보내세요.";

pub struct Engine<D> {
	config: Arc<Config>,
	state: Arc<State>,
	kakao: Kakao,
	matrix: Matrix,
	media: Media,
	device: D,
	/// How long to wait for the sent row to show up.
	pub confirm_timeout: Duration,
	own_id: i64,
	names: Names,
	names_loaded: Option<Instant>,
	media_attempts: HashMap<i64, u32>,
	last_dispatch: Option<Instant>,
	last_rescan: Option<Instant>,
}

fn image_extension(data: &[u8]) -> Option<&'static str> {
	match data {
		[0xFF, 0xD8, 0xFF, ..] => Some("jpg"),
		[0x89, b'P', b'N', b'G', ..] => Some("png"),
		[b'G', b'I', b'F', b'8', ..] => Some("gif"),
		[b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
		_ => None,
	}
}

/// Does this own row look like the result of that send?
fn matches_send(msg: &Msg, send: &Outgoing) -> bool {
	if msg.is_deleted() {
		return false;
	}
	match send.kind {
		Kind::Text => msg.base_kind() == 1 && msg.text().is_ok_and(|t| t.trim() == send.body.trim()),
		// The row cannot be tied to the file, so the first new own image counts.
		Kind::Image => matches!(msg.base_kind(), 2 | 27),
	}
}

impl<D: Device> Engine<D> {
	pub fn new(config: Arc<Config>, state: Arc<State>, media: Media, device: D) -> Result<Self> {
		Ok(Self {
			kakao: Kakao::new(config.kakao_dir.clone()),
			matrix: Matrix::new(&config)?,
			confirm_timeout: Duration::from_secs(20),
			config,
			state,
			media,
			device,
			own_id: 0,
			names: Names::default(),
			names_loaded: None,
			media_attempts: HashMap::new(),
			last_dispatch: None,
			last_rescan: None,
		})
	}

	/// Startup checks. Fails loudly on a missing column or a token that cannot act.
	pub async fn start(&mut self) -> Result<()> {
		self.kakao.check_schema()?;
		self.own_id = self.kakao.own_id()?;
		self.matrix.check_tokens().await?;
		self.state.orphan_dispatched(UNKNOWN_NOTICE)?;
		let identity = self.kakao.identity()?;
		match self.state.meta("db_identity")? {
			None => self.state.set_meta("db_identity", &identity)?,
			Some(known) if known == identity => {}
			Some(_) => bail!("KakaoTalk.db was replaced since the last run; see README before resetting bridge state"),
		}
		let own = self.own_id.to_string();
		match self.state.meta("own_id")? {
			None => self.state.set_meta("own_id", &own)?,
			Some(known) if known == own => {}
			Some(_) => bail!("a different KakaoTalk account is logged in; use a fresh state directory"),
		}
		if self.state.meta("cursor")?.is_none() {
			// First run: remember where history ends. Written before the cursor so a crash redoes both.
			self.state
				.set_meta("backfill_upto", &self.kakao.max_row_id()?.to_string())?;
			self.state.set_meta("installed_at", &now().to_string())?;
			self.state.set_meta("cursor", "0")?;
		}
		Ok(())
	}

	/// One round of work. An error means "try again later"; no cursor or state is lost.
	pub async fn tick(&mut self) -> Result<()> {
		if self.state.meta("db_identity")? != Some(self.kakao.identity()?) {
			bail!("KakaoTalk.db was replaced; stopping ingest");
		}
		self.refresh_names();
		self.flush_notices().await?;
		self.send_next().await?;
		self.flush_notices().await?;
		self.ingest().await?;
		if self.last_rescan.is_none_or(|t| t.elapsed() >= RESCAN_EVERY) {
			// ponytail: one query per recent message; batch by chat if 48 h of traffic makes this slow.
			for (chat_id, log_id) in self.state.recent(now() - RESCAN_WINDOW)? {
				self.resync(chat_id, log_id).await?;
			}
			self.last_rescan = Some(Instant::now());
		}
		Ok(())
	}

	fn refresh_names(&mut self) {
		if self.names_loaded.is_some_and(|t| t.elapsed() < NAMES_EVERY) {
			return;
		}
		match self.kakao.load_names() {
			Ok(names) => self.names = names,
			// Names are cosmetic; messages must keep flowing without them.
			Err(e) => tracing::warn!(error = %format!("{e:#}"), "cannot read contact names"),
		}
		self.names_loaded = Some(Instant::now());
	}

	async fn flush_notices(&self) -> Result<()> {
		for (event_id, room, text) in self.state.pending_notices()? {
			let txn = format!("kmb-n-{}", sha1_hex(format!("{event_id}{text}").as_bytes()));
			match self
				.matrix
				.send(&room, &self.matrix.bot(), &txn, notice(text), None)
				.await
			{
				Ok(_) => {}
				Err(e @ MatrixError::Transient(_)) => return Err(e.into()),
				Err(e) => tracing::error!(room, error = %e, "cannot post notice"),
			}
			self.state.clear_notice(&event_id)?;
		}
		Ok(())
	}

	async fn send_next(&mut self) -> Result<()> {
		let Some(send) = self.state.next_queued()? else {
			return Ok(());
		};
		let fail = |reason: &str| {
			self.state
				.finish(&send.event_id, "failed", Some(&format!("보내지 못했습니다: {reason}")))
		};
		if now() - send.ts > SEND_TTL {
			return fail("5분 넘게 대기한 메시지라서 버렸습니다. 필요하면 다시 보내세요.");
		}
		if self
			.last_dispatch
			.is_some_and(|t| t.elapsed() < self.config.send_interval)
		{
			return Ok(());
		}
		let outbound = match send.kind {
			Kind::Text => match self.kakao.referer() {
				Ok(referer) => Outbound::Text {
					text: send.body.clone(),
					referer,
					recipient_id: self.own_id,
				},
				Err(e) => return fail(&format!("{e:#}")),
			},
			Kind::Image => {
				let data = match self.matrix.download(&send.body, MAX_IMAGE).await {
					Ok(data) => data,
					Err(e @ MatrixError::Transient(_)) => return Err(e.into()),
					Err(e) => return fail(&e.to_string()),
				};
				let Some(extension) = image_extension(&data) else {
					return fail("JPEG, PNG, GIF, WebP 이미지만 보낼 수 있습니다.");
				};
				let name = format!("kmb-{}.{extension}", sha1_hex(send.event_id.as_bytes()));
				Outbound::Image { name, data }
			}
		};
		let watermark = self.kakao.max_row_id()?;
		self.state.mark_dispatched(&send.event_id, watermark)?;
		self.last_dispatch = Some(Instant::now());
		match self.device.send(send.chat_id, &outbound).await {
			Dispatch::Rejected(reason) => return fail(&reason),
			Dispatch::Dispatched => {}
			// The row may still appear, so confirmation runs for unclear results too.
			Dispatch::Unknown(reason) => tracing::warn!(reason, "send result unclear"),
		}
		let deadline = Instant::now() + self.confirm_timeout;
		loop {
			match self.confirm(&send, watermark) {
				Ok(Some(msg)) => {
					self.claim(&send, &msg)?;
					if let Outbound::Image { name, .. } = &outbound {
						self.device.cleanup(name).await;
					}
					return Ok(());
				}
				Ok(None) => {}
				Err(e) => tracing::warn!(error = %format!("{e:#}"), "cannot check for the sent row"),
			}
			if Instant::now() >= deadline {
				break;
			}
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
		self.state.finish(&send.event_id, "unknown", Some(UNKNOWN_NOTICE))?;
		Ok(())
	}

	/// First unclaimed row that matches, so identical texts are consumed one per send.
	fn confirm(&self, send: &Outgoing, watermark: i64) -> Result<Option<Msg>> {
		for msg in self.kakao.own_rows_after(send.chat_id, self.own_id, watermark)? {
			if matches_send(&msg, send) && self.state.message(msg.chat_id, msg.log_id)?.is_none() {
				return Ok(Some(msg));
			}
		}
		Ok(None)
	}

	/// Ties the owner's Matrix event to the KakaoTalk row, so ingest skips it and deletes can follow.
	fn claim(&self, send: &Outgoing, msg: &Msg) -> Result<()> {
		let stored = Stored {
			sender: self.config.owner.clone(),
			kind: msg.base_kind(),
			hash: sha1_hex(msg.message.as_bytes()),
			deleted: false,
			events: vec![send.event_id.clone()],
		};
		self.state
			.add_message(msg.chat_id, msg.log_id, msg.created_at, &stored)?;
		self.state.finish(&send.event_id, "confirmed", None)
	}

	async fn ingest(&mut self) -> Result<()> {
		let cursor = self.state.meta_int("cursor")?.context("cursor is not initialised")?;
		let upto = self
			.state
			.meta_int("backfill_upto")?
			.context("backfill_upto is not initialised")?;
		let backfilling = cursor < upto;
		let records = if backfilling {
			self.kakao
				.backfill_rows(cursor, upto, self.config.backfill_limit, BATCH)?
		} else {
			let max = self.kakao.max_row_id()?;
			if max < cursor {
				bail!("KakaoTalk.db went backwards (max _id {max} < cursor {cursor}); stopping ingest");
			}
			self.kakao.rows_after(cursor, BATCH)?
		};
		if backfilling && records.is_empty() {
			return self.state.set_meta("cursor", &upto.to_string());
		}
		for record in records {
			let row_id = record.row_id;
			self.process(record, backfilling).await?;
			// Advanced only after every Matrix call for the row succeeded.
			self.state.set_meta("cursor", &row_id.to_string())?;
			self.media_attempts.remove(&row_id);
		}
		Ok(())
	}

	/// Handles one row. Permanent problems become a placeholder; only transient ones are returned.
	async fn process(&mut self, record: Record, backfilling: bool) -> Result<()> {
		let msg = match record.msg {
			Ok(msg) => msg,
			Err(e) => return self.dead_letter(record.row_id, record.chat_id, &format!("{e:#}")).await,
		};
		let (row_id, chat_id) = (msg.row_id, msg.chat_id);
		match self.mirror(msg, backfilling).await {
			Ok(()) => Ok(()),
			Err(e) if matches!(e.downcast_ref(), Some(MatrixError::Transient(_))) => Err(e),
			Err(e) if e.downcast_ref::<rusqlite::Error>().is_some() => Err(e),
			// A room or ghost that cannot be set up is not the row's fault: stall rather than drop messages.
			Err(e) if e.downcast_ref::<Setup>().is_some() => Err(e),
			Err(e) if matches!(e.downcast_ref(), Some(Retry(_))) => {
				let attempts = self.media_attempts.entry(row_id).or_default();
				*attempts += 1;
				if *attempts < MEDIA_ATTEMPTS {
					return Err(e);
				}
				self.dead_letter(row_id, Some(chat_id), &format!("{e:#}")).await
			}
			Err(e) => self.dead_letter(row_id, Some(chat_id), &format!("{e:#}")).await,
		}
	}

	async fn dead_letter(&mut self, row_id: i64, chat_id: Option<i64>, reason: &str) -> Result<()> {
		tracing::error!(row_id, reason, "message could not be bridged");
		self.state.dead_letter(row_id, reason)?;
		let Some(chat_id) = chat_id else { return Ok(()) };
		let room = self.portal(chat_id).await.context(Setup)?.0;
		let posted = async {
			let body = format!("메시지 하나를 옮기지 못했습니다 (row {row_id}): {reason}. 카카오톡에서 확인하세요.");
			let txn = format!("kmb-d-{row_id}");
			self.matrix
				.send(&room, &self.matrix.bot(), &txn, notice(body), None)
				.await?;
			anyhow::Ok(())
		}
		.await;
		match posted {
			Err(e) if matches!(e.downcast_ref(), Some(MatrixError::Transient(_))) => Err(e),
			Err(e) => {
				tracing::error!(row_id, error = %format!("{e:#}"), "cannot post placeholder");
				Ok(())
			}
			Ok(()) => Ok(()),
		}
	}

	/// Room of a chat, created on first use, with the owner joined.
	async fn portal(&mut self, chat_id: i64) -> Result<(String, i64)> {
		let (room, link_id) = match self.state.room(chat_id)? {
			Some(found) => found,
			None => {
				let info = self.kakao.room(chat_id, self.own_id, &self.names)?;
				let alias = format!("{GHOST_PREFIX}{chat_id}");
				let room = self.matrix.create_room(&alias, &info.name, info.direct).await?;
				self.state.add_room(chat_id, &room, info.link_id)?;
				(room, info.link_id)
			}
		};
		let owner = self.config.owner.clone();
		if !self.state.is_joined(&room, &owner)? {
			self.matrix.join(&room, &owner).await?;
			self.state.set_joined(&room, &owner)?;
		}
		Ok((room, link_id))
	}

	/// Matrix user that speaks for a KakaoTalk user in a room.
	async fn puppet(&mut self, room: &str, link_id: i64, user_id: i64) -> Result<String> {
		if user_id == self.own_id {
			return Ok(self.config.owner.clone());
		}
		let localpart = format!("{GHOST_PREFIX}{user_id}");
		let mxid = self.config.mxid(&localpart);
		let found = self.kakao.name(user_id, link_id, self.own_id, &self.names);
		let known = self.state.ghost_name(user_id)?;
		if known.is_none() {
			self.matrix.register(&localpart).await?;
		}
		// An unknown name never overwrites a known one.
		let name = found.or_else(|| known.is_none().then(|| format!("카카오 사용자 {user_id}")));
		if let Some(name) = name.filter(|n| known.as_ref() != Some(n)) {
			self.matrix.set_display_name(&mxid, &name).await?;
			self.state.set_ghost_name(user_id, &name)?;
		}
		if !self.state.is_joined(room, &mxid)? {
			self.matrix.invite(room, &mxid).await?;
			self.matrix.join(room, &mxid).await?;
			self.state.set_joined(room, &mxid)?;
		}
		Ok(mxid)
	}

	async fn mirror(&mut self, msg: Msg, backfilling: bool) -> Result<()> {
		if msg.base_kind() == 0 {
			return self.feed(&msg, backfilling).await;
		}
		// History sync re-inserts known messages under new row ids.
		if self.state.message(msg.chat_id, msg.log_id)?.is_some() {
			return self.resync(msg.chat_id, msg.log_id).await;
		}
		anyhow::ensure!(msg.log_id > 0, "row has no server log id");
		// Old history synced after installation stays out, or it would flood the rooms.
		let installed = self
			.state
			.meta_int("installed_at")?
			.context("installed_at is not initialised")?;
		if !backfilling && msg.created_at < installed - 86_400 {
			tracing::debug!(row_id = msg.row_id, "skipping old synced history");
			return Ok(());
		}
		if msg.user_id == self.own_id {
			let late =
				self.state.unknown_sends(msg.chat_id)?.into_iter().find(|s| {
					msg.row_id > s.watermark && msg.created_at <= s.ts + LATE_WINDOW && matches_send(&msg, s)
				});
			if let Some(send) = late {
				self.claim(&send, &msg)?;
				let txn = format!("kmb-l-{}", msg.log_id);
				let body = notice("결과를 확인하지 못했던 메시지가 카카오톡에 전송된 것으로 확인되었습니다.");
				self.matrix
					.send(&send.room_id, &self.matrix.bot(), &txn, body, None)
					.await?;
				return Ok(());
			}
		}
		let mut stored = Stored {
			sender: String::new(),
			kind: msg.base_kind(),
			hash: sha1_hex(msg.message.as_bytes()),
			deleted: msg.is_deleted(),
			events: Vec::new(),
		};
		// Deleted content is never forwarded, only remembered.
		if !stored.deleted {
			let parts = render::render(&msg)?;
			anyhow::ensure!(msg.user_id > 0, "sender user id is not positive");
			let (room, link_id) = self.portal(msg.chat_id).await.context(Setup)?;
			stored.sender = self.puppet(&room, link_id, msg.user_id).await.context(Setup)?;
			let reply_to = self.reply_target(&msg)?;
			for (index, part) in parts.into_iter().enumerate() {
				let mut content = self.content(&stored.sender, part).await?;
				if let Some(event) = &reply_to
					&& index == 0
				{
					content["m.relates_to"] = json!({ "m.in_reply_to": { "event_id": event } });
				}
				// Stable transaction ids make a retried row idempotent on the homeserver.
				let txn = format!("kmb-{}-{}-{index}", msg.chat_id, msg.log_id);
				let event = self
					.matrix
					.send(&room, &stored.sender, &txn, content, Some(msg.created_at))
					.await?;
				stored.events.push(event);
			}
		}
		self.state.add_message(msg.chat_id, msg.log_id, msg.created_at, &stored)
	}

	fn reply_target(&self, msg: &Msg) -> Result<Option<String>> {
		if msg.base_kind() != 26 {
			return Ok(None);
		}
		let source = msg.attachment_json()?.get("src_logId").and_then(as_id);
		let Some(source) = source else { return Ok(None) };
		Ok(self
			.state
			.message(msg.chat_id, source)?
			.and_then(|m| m.events.into_iter().next()))
	}

	async fn content(&self, sender: &str, part: Part) -> Result<Value> {
		match part {
			Part::Content(content) => Ok(content),
			Part::Media(file) => {
				let fetched = self.media.fetch(&file.url, file.size, file.sha1.as_deref()).await;
				let data = match fetched {
					Ok(data) => data,
					Err(MediaError::Final(reason)) => {
						return Ok(notice(format!("[{} 첨부를 가져오지 못했습니다: {reason}]", file.name)));
					}
					Err(MediaError::Retry(reason)) => return Err(Retry(reason).into()),
				};
				let size = data.len();
				let uri = self.matrix.upload(sender, &file.name, &file.mime, data).await?;
				Ok(json!({
					"msgtype": file.msgtype,
					"body": file.name,
					"url": uri,
					"info": { "mimetype": file.mime, "size": size },
				}))
			}
		}
	}

	/// Type 0 rows: system notices, including edit and delete markers. Dispatch is on `feedType`.
	async fn feed(&mut self, msg: &Msg, backfilling: bool) -> Result<()> {
		if self.state.message(msg.chat_id, msg.log_id)?.is_some() {
			return Ok(());
		}
		let feed: Value = serde_json::from_str(&msg.text()?).context("feed message is not JSON")?;
		let target = feed.get("logId").and_then(as_id);
		let mut events = Vec::new();
		match (feed.get("feedType").and_then(Value::as_i64), target) {
			(Some(14), Some(target)) => self.delete(msg.chat_id, target).await?,
			(Some(25), Some(target)) => self.resync(msg.chat_id, target).await?,
			// A marker without a feed type: trust only what the target row itself shows.
			(None, Some(target)) => self.resync(msg.chat_id, target).await?,
			(Some(kind @ (1 | 2 | 4 | 6)), _) => {
				let installed = self
					.state
					.meta_int("installed_at")?
					.context("installed_at is not initialised")?;
				if backfilling || msg.created_at >= installed - 86_400 {
					let text = match kind {
						1 | 4 => "[카카오톡] 새 참여자가 들어왔습니다.",
						_ => "[카카오톡] 참여자가 나갔습니다.",
					};
					let room = self.portal(msg.chat_id).await.context(Setup)?.0;
					let txn = format!("kmb-{}-{}-0", msg.chat_id, msg.log_id);
					let bot = self.matrix.bot();
					events.push(
						self.matrix
							.send(&room, &bot, &txn, notice(text), Some(msg.created_at))
							.await?,
					);
				}
			}
			(kind, _) => tracing::info!(row_id = msg.row_id, ?kind, "ignoring feed"),
		}
		if msg.log_id > 0 {
			let stored = Stored {
				sender: self.matrix.bot(),
				kind: 0,
				hash: String::new(),
				// Feeds never need rescanning.
				deleted: true,
				events,
			};
			self.state
				.add_message(msg.chat_id, msg.log_id, msg.created_at, &stored)?;
		}
		Ok(())
	}

	async fn delete(&mut self, chat_id: i64, log_id: i64) -> Result<()> {
		let Some(stored) = self.state.message(chat_id, log_id)? else {
			return Ok(());
		};
		if stored.deleted {
			return Ok(());
		}
		if let Some((room, _)) = self.state.room(chat_id)? {
			for event in &stored.events {
				match self.matrix.redact(&room, &stored.sender, event).await {
					Ok(()) => {}
					Err(e @ MatrixError::Transient(_)) => return Err(e.into()),
					Err(e) => tracing::error!(room, error = %e, "cannot redact"),
				}
			}
		}
		self.state.set_deleted(chat_id, log_id)
	}

	/// Compares a mirrored message with its current row and applies a delete or edit.
	async fn resync(&mut self, chat_id: i64, log_id: i64) -> Result<()> {
		let Some(stored) = self.state.message(chat_id, log_id)? else {
			return Ok(());
		};
		if stored.deleted {
			return Ok(());
		}
		let msg = match self.kakao.find(chat_id, log_id) {
			Ok(Some(msg)) => msg,
			// A vanished row may be "delete only for me", which others still see. Leave it.
			Ok(None) => return Ok(()),
			Err(e) => {
				tracing::warn!(chat_id, log_id, error = %format!("{e:#}"), "cannot re-read message");
				return Ok(());
			}
		};
		if msg.is_deleted() {
			return self.delete(chat_id, log_id).await;
		}
		let hash = sha1_hex(msg.message.as_bytes());
		// Only text can be edited; media rows change when their links refresh.
		if hash == stored.hash || !matches!(stored.kind, 1 | 26) {
			return Ok(());
		}
		let text = match msg.text() {
			Ok(text) => text,
			Err(e) => {
				tracing::error!(chat_id, log_id, error = %format!("{e:#}"), "cannot decrypt edited message");
				return Ok(());
			}
		};
		if let (Some((room, _)), Some(original)) = (self.state.room(chat_id)?, stored.events.first()) {
			let content = json!({
				"msgtype": "m.text",
				"body": format!("* {text}"),
				"m.new_content": { "msgtype": "m.text", "body": text },
				"m.relates_to": { "rel_type": "m.replace", "event_id": original },
			});
			let txn = format!("kmb-e-{log_id}-{hash}");
			match self.matrix.send(&room, &stored.sender, &txn, content, None).await {
				Ok(_) => {}
				Err(e @ MatrixError::Transient(_)) => return Err(e.into()),
				Err(e) => tracing::error!(room, error = %e, "cannot post edit"),
			}
		}
		self.state.set_hash(chat_id, log_id, &hash)
	}
}

/// 64-bit ids may be written as numbers or strings.
fn as_id(v: &Value) -> Option<i64> {
	v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

/// Context marking room or ghost setup failures.
#[derive(Debug)]
struct Setup;

impl std::fmt::Display for Setup {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("cannot prepare the Matrix room")
	}
}

/// A media download worth another attempt.
#[derive(Debug)]
struct Retry(String);

impl std::fmt::Display for Retry {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "media download failed: {}", self.0)
	}
}

impl std::error::Error for Retry {}
