//! The endpoint the homeserver pushes events to. It only validates and queues; the worker acts.

use crate::{
	config::Config,
	matrix::{MARKER, REDACT_REASON},
	state::{Intake, Kind, State},
};
use axum::{
	Json, Router,
	extract::{DefaultBodyLimit, Request, State as Shared},
	http::{StatusCode, header::AUTHORIZATION},
	middleware::{self, Next},
	response::{IntoResponse, Response},
	routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::sync::Notify;

/// KakaoTalk's practical limit for a reply, in UTF-16 units.
const MAX_TEXT_UNITS: usize = 4000;

#[derive(Debug, Clone)]
pub struct App {
	pub config: Arc<Config>,
	pub state: Arc<State>,
	pub wake: Arc<Notify>,
}

/// Matrix events are open-ended, so unknown keys are allowed here; types and actions are allowlisted below.
#[derive(Debug, Deserialize)]
struct Event {
	#[serde(rename = "type")]
	kind: String,
	room_id: String,
	sender: String,
	event_id: String,
	origin_server_ts: i64,
	#[serde(default)]
	content: Value,
	state_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Transaction {
	events: Vec<Value>,
}

fn reject(reason: &str) -> Option<Intake> {
	Some(Intake::Reject(reason.to_owned()))
}

/// Drops the legacy reply quote that some clients prepend, leaving what the owner typed.
fn strip_reply_fallback(body: &str) -> &str {
	if !body.starts_with("> <@") && !body.starts_with("> * <@") {
		return body;
	}
	body.split_once("\n\n").map_or(body, |(_, typed)| typed)
}

/// `None` means nothing to do (the bridge's own events, state changes).
fn classify(content: &Value, kind: &str) -> Option<Intake> {
	if content.get(MARKER).is_some() {
		return None;
	}
	match kind {
		"m.room.message" => {}
		"m.room.encrypted" => {
			return reject("암호화된 메시지는 보낼 수 없습니다. 이 방은 암호화를 켜지 않고 사용해야 합니다.");
		}
		"m.room.redaction" => {
			if content["reason"] == REDACT_REASON {
				return None;
			}
			return reject("Matrix에서 삭제해도 카카오톡에서는 삭제되지 않습니다.");
		}
		"m.reaction" => return reject("반응은 카카오톡으로 전달되지 않습니다."),
		_ => return reject("지원하지 않는 이벤트입니다. 텍스트와 이미지만 보낼 수 있습니다."),
	}
	// A redacted message arrives with empty content.
	if content.as_object().is_none_or(serde_json::Map::is_empty) {
		return None;
	}
	let mut reply = false;
	if let Some(relation) = content.get("m.relates_to") {
		match relation.get("rel_type").and_then(Value::as_str) {
			None if relation.get("m.in_reply_to").is_some() => reply = true,
			Some("m.replace") => return reject("수정은 카카오톡에 반영되지 않습니다."),
			_ => return reject("스레드 등 지원하지 않는 관계의 메시지는 보내지 않습니다."),
		}
	}
	let Some(body) = content["body"].as_str() else {
		return reject("본문이 없는 메시지입니다.");
	};
	match content["msgtype"].as_str() {
		Some("m.text") => {
			let text = if reply { strip_reply_fallback(body) } else { body };
			if text.trim().is_empty() {
				reject("빈 메시지는 보내지 않습니다.")
			} else if text.contains('\0') || text.encode_utf16().count() > MAX_TEXT_UNITS {
				reject("메시지가 너무 길거나(4000자 초과) 보낼 수 없는 문자가 있습니다.")
			} else {
				Some(Intake::Send(Kind::Text, text.to_owned()))
			}
		}
		Some("m.image") => {
			if content
				.get("filename")
				.and_then(Value::as_str)
				.is_some_and(|f| f != body)
			{
				return reject("이미지 설명(캡션)은 보낼 수 없습니다. 설명 없이 이미지만 보내세요.");
			}
			match content["url"].as_str() {
				Some(url) if url.starts_with("mxc://") => Some(Intake::Send(Kind::Image, url.to_owned())),
				_ => reject("암호화되었거나 주소가 없는 이미지는 보낼 수 없습니다."),
			}
		}
		_ => reject("지원하지 않는 메시지 형식입니다. 텍스트와 이미지만 보낼 수 있습니다."),
	}
}

fn intake(app: &App, raw: Value) -> anyhow::Result<()> {
	let event: Event = match serde_json::from_value(raw) {
		Ok(e) => e,
		Err(e) => {
			// Dropping one malformed event must not make the homeserver resend the whole batch forever.
			tracing::warn!(error = %e, "ignoring malformed event");
			return Ok(());
		}
	};
	if app.config.is_bridge_user(&event.sender) || event.state_key.is_some() {
		return Ok(());
	}
	let Some(chat_id) = app.state.chat_of_room(&event.room_id)? else {
		tracing::debug!(room = %event.room_id, "event outside bridged rooms");
		return Ok(());
	};
	// Account safety: nobody else can make the account speak.
	if event.sender != app.config.owner {
		tracing::warn!(room = %event.room_id, sender = %event.sender, "refusing event from non-owner");
		return Ok(());
	}
	if let Some(intake) = classify(&event.content, &event.kind) {
		let ts = event.origin_server_ts / 1000;
		app.state
			.enqueue(&event.event_id, &event.room_id, chat_id, ts, &intake)?;
	}
	Ok(())
}

fn error(status: StatusCode, errcode: &str) -> Response {
	(status, Json(json!({ "errcode": errcode }))).into_response()
}

async fn authorize(Shared(app): Shared<App>, request: Request, next: Next) -> Response {
	let token = request
		.headers()
		.get(AUTHORIZATION)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.strip_prefix("Bearer "));
	match token {
		None => error(StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED"),
		// Comparing digests keeps the comparison time independent of the secret.
		Some(t) if Sha256::digest(t) != Sha256::digest(&app.config.hs_token) => {
			error(StatusCode::FORBIDDEN, "M_FORBIDDEN")
		}
		Some(_) => next.run(request).await,
	}
}

async fn transactions(Shared(app): Shared<App>, Json(transaction): Json<Transaction>) -> Response {
	for event in transaction.events {
		if let Err(e) = intake(&app, event) {
			tracing::error!(error = %format!("{e:#}"), "cannot store event");
			// The homeserver retries; event ids make that safe.
			return error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN");
		}
	}
	app.wake.notify_one();
	Json(json!({})).into_response()
}

pub fn router(app: App) -> Router {
	Router::new()
		.route("/_matrix/app/v1/transactions/{txn}", put(transactions))
		.route("/_matrix/app/v1/ping", post(|| async { Json(json!({})) }))
		.layer(DefaultBodyLimit::max(10 * 1024 * 1024))
		.route_layer(middleware::from_fn_with_state(app.clone(), authorize))
		.route("/health", get(|| async { "ok" }))
		// Includes user and alias queries: the bridge creates everything itself.
		.fallback(|| async { error(StatusCode::NOT_FOUND, "M_UNRECOGNIZED") })
		.with_state(app)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn message(content: Value) -> Option<Intake> {
		classify(&content, "m.room.message")
	}

	#[test]
	fn accepts_text_images_and_replies() {
		assert_eq!(
			message(json!({"msgtype":"m.text","body":"hi"})),
			Some(Intake::Send(Kind::Text, "hi".into()))
		);
		let reply = json!({"msgtype":"m.text","body":"> <@a:b> q\n> more\n\ntyped","m.relates_to":{"m.in_reply_to":{"event_id":"$x"}}});
		assert_eq!(message(reply), Some(Intake::Send(Kind::Text, "typed".into())));
		// A quote the owner typed is not a reply fallback.
		let quote = json!({"msgtype":"m.text","body":"> <@a:b> q\n\ntyped"});
		assert!(matches!(message(quote), Some(Intake::Send(_, t)) if t.starts_with('>')));
		let image = json!({"msgtype":"m.image","body":"a.png","url":"mxc://droak.sh/a"});
		assert_eq!(
			message(image),
			Some(Intake::Send(Kind::Image, "mxc://droak.sh/a".into()))
		);
	}

	#[test]
	fn ignores_own_echo() {
		assert_eq!(message(json!({"msgtype":"m.text","body":"x", MARKER: true})), None);
		assert_eq!(classify(&json!({"reason": REDACT_REASON}), "m.room.redaction"), None);
	}

	#[test]
	fn rejects_everything_else() {
		for content in [
			json!({"msgtype":"m.emote","body":"x"}),
			json!({"msgtype":"m.notice","body":"x"}),
			json!({"msgtype":"m.file","body":"x","url":"mxc://a/b"}),
			json!({"msgtype":"m.text","body":"  "}),
			json!({"msgtype":"m.text","body":"a\u{0}"}),
			json!({"msgtype":"m.text","body":"가".repeat(4001)}),
			json!({"msgtype":"m.text"}),
			json!({"msgtype":"m.text","body":"x","m.relates_to":{"rel_type":"m.replace","event_id":"$a"}}),
			json!({"msgtype":"m.text","body":"x","m.relates_to":{"rel_type":"m.thread","event_id":"$a"}}),
			json!({"msgtype":"m.image","body":"caption","filename":"a.png","url":"mxc://a/b"}),
			json!({"msgtype":"m.image","body":"a.png","file":{"url":"mxc://a/b"}}),
		] {
			assert!(matches!(message(content.clone()), Some(Intake::Reject(_))), "{content}");
		}
		for kind in ["m.room.encrypted", "m.reaction", "m.sticker", "m.room.redaction"] {
			assert!(matches!(classify(&json!({}), kind), Some(Intake::Reject(_))), "{kind}");
		}
	}
}
