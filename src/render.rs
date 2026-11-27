//! Turns one decrypted chat row into the Matrix messages to post.

use crate::kakao::Msg;
use anyhow::{Context, Result};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct Download {
	pub url: String,
	pub msgtype: &'static str,
	pub name: String,
	pub mime: String,
	pub size: Option<u64>,
	pub sha1: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
	/// Ready `m.room.message` content.
	Content(Value),
	Media(Download),
}

pub fn notice(body: impl Into<String>) -> Value {
	json!({ "msgtype": "m.notice", "body": body.into() })
}

fn plain(body: impl Into<String>) -> Part {
	Part::Content(json!({ "msgtype": "m.text", "body": body.into() }))
}

fn kind_name(kind: i64) -> Option<&'static str> {
	Some(match kind {
		4 => "연락처",
		7 => "선물",
		8 => "아이템 이미지",
		9 => "링크",
		10 | 16 => "위치",
		11 => "아바타",
		13 | 96 => "일정",
		14 | 97 => "투표",
		15 => "제비뽑기",
		17 => "프로필",
		19 => "생일",
		21 => "콕 찌르기",
		23 => "검색",
		24 | 98 => "게시글",
		51 => "보이스톡/페이스톡",
		52 => "라이브톡",
		71 | 73 => "리치 카드",
		72 => "알림톡",
		81..=83 => "채널",
		100 | 101 => "범용",
		_ => return None,
	})
}

/// A string field of the attachment that must be there.
fn required<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
	a.get(key)
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty())
		.with_context(|| format!("attachment has no {key}"))
}

fn extension(mime: &str) -> &str {
	match mime {
		"image/jpeg" => "jpg",
		"image/png" => "png",
		"image/gif" => "gif",
		"image/webp" => "webp",
		"video/mp4" => "mp4",
		"audio/mp4" => "m4a",
		_ => "bin",
	}
}

fn media(
	msg: &Msg,
	msgtype: &'static str,
	url: &str,
	mime: &str,
	size: Option<&Value>,
	sha1: Option<&Value>,
) -> Download {
	Download {
		url: url.to_owned(),
		msgtype,
		name: format!("kakao-{}.{}", msg.log_id, extension(mime)),
		mime: mime.to_owned(),
		size: size.and_then(Value::as_u64),
		sha1: sha1
			.and_then(Value::as_str)
			.filter(|s| !s.is_empty())
			.map(str::to_owned),
	}
}

fn image_mime(value: Option<&Value>) -> &'static str {
	match value.and_then(Value::as_str) {
		Some("image/png") => "image/png",
		Some("image/gif") => "image/gif",
		Some("image/webp") => "image/webp",
		// KakaoTalk also writes the non-standard "image/jpg".
		_ => "image/jpeg",
	}
}

/// Coordinates appear as degrees or scaled by 1e6 or 1e10; take the first scale that is on the globe.
fn coordinates(a: &Value) -> Result<(f64, f64)> {
	let number = |key: &str| {
		a.get(key)
			.and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
			.with_context(|| format!("attachment has no {key}"))
	};
	let (lat, lng) = (number("lat")?, number("lng")?);
	[1.0, 1e6, 1e10]
		.iter()
		.map(|s| (lat / s, lng / s))
		.find(|(lat, lng)| lat.abs() <= 90.0 && lng.abs() <= 180.0)
		.context("coordinates out of range")
}

pub fn render(msg: &Msg) -> Result<Vec<Part>> {
	let text = msg.text()?;
	let kind = msg.base_kind();
	Ok(match kind {
		1 => {
			let long = msg.attachment_json().ok().and_then(|a| a.get("sd")?.as_bool()) == Some(true);
			if long {
				vec![
					plain(text),
					Part::Content(notice("긴 메시지입니다. 전체 내용은 카카오톡에서 확인하세요.")),
				]
			} else {
				vec![plain(text)]
			}
		}
		26 => vec![plain(text)],
		2 | 3 | 5 | 18 | 28 | 29 => {
			let a = msg.attachment_json()?;
			let url = required(&a, "url")?;
			let (msgtype, mime) = match kind {
				2 => ("m.image", image_mime(a.get("mt"))),
				3 | 28 => ("m.video", "video/mp4"),
				5 => ("m.audio", "audio/mp4"),
				_ => ("m.file", "application/octet-stream"),
			};
			let mut file = media(
				msg,
				msgtype,
				url,
				mime,
				a.get("s").or_else(|| a.get("size")),
				a.get("cs"),
			);
			if msgtype == "m.file"
				&& let Some(name) = a.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())
			{
				name.clone_into(&mut file.name);
			}
			let mut parts = vec![Part::Media(file)];
			if let Some(caption) = a.get("cmt").and_then(Value::as_str).filter(|c| !c.is_empty()) {
				parts.push(plain(caption));
			}
			parts
		}
		27 => {
			let a = msg.attachment_json()?;
			let urls = a
				.get("imageUrls")
				.and_then(Value::as_array)
				.filter(|u| !u.is_empty())
				.context("attachment has no imageUrls")?;
			urls.iter()
				.enumerate()
				.map(|(i, url)| {
					let at = |key: &str| a.get(key).and_then(|l| l.get(i));
					let url = url.as_str().context("imageUrls entry is not a string")?;
					let mut file = media(msg, "m.image", url, image_mime(at("mtl")), at("sl"), at("csl"));
					file.name = format!("kakao-{}-{i}.{}", msg.log_id, extension(&file.mime));
					Ok(Part::Media(file))
				})
				.collect::<Result<_>>()?
		}
		6 | 12 | 20 | 22 | 25 => {
			// Sticker assets are stored encoded, so only the description is bridged.
			let a = msg.attachment_json()?;
			let alt = a.get("alt").and_then(Value::as_str).unwrap_or("이모티콘");
			let mut parts = vec![Part::Content(notice(format!("(이모티콘) {alt}")))];
			if !text.is_empty() {
				parts.push(plain(text));
			}
			parts
		}
		16 => {
			let a = msg.attachment_json()?;
			let (lat, lng) = coordinates(&a)?;
			let label = a.get("a").and_then(Value::as_str).unwrap_or("위치");
			vec![Part::Content(json!({
				"msgtype": "m.location",
				"body": format!("위치: {label} (geo:{lat},{lng})"),
				"geo_uri": format!("geo:{lat},{lng}"),
			}))]
		}
		other => {
			let label = kind_name(other).map_or_else(
				|| format!("[알 수 없는 카카오톡 메시지 유형 {other}]"),
				|n| format!("[카카오톡 {n} 메시지]"),
			);
			vec![Part::Content(notice(format!("{label} {text}").trim_end()))]
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// enc 0 stores plaintext, which keeps these fixtures readable.
	fn msg(kind: i64, message: &str, attachment: &str) -> Msg {
		Msg {
			row_id: 1,
			log_id: 9,
			kind,
			chat_id: 2,
			user_id: 3,
			message: message.into(),
			attachment: attachment.into(),
			created_at: 0,
			deleted_at: 0,
			enc: 0,
		}
	}

	#[test]
	fn unknown_types_become_notices() {
		let parts = render(&msg(4242, "", "")).unwrap();
		assert!(matches!(&parts[..], [Part::Content(c)] if c["msgtype"] == "m.notice"));
	}

	#[test]
	fn album_and_missing_url() {
		let parts = render(&msg(
			27,
			"",
			r#"{"imageUrls":["https://a/1","https://a/2"],"sl":[1,2]}"#,
		))
		.unwrap();
		assert!(matches!(&parts[1], Part::Media(d) if d.size == Some(2)));
		assert!(render(&msg(2, "", "{}")).is_err());
		assert!(render(&msg(27, "", r#"{"imageUrls":[]}"#)).is_err());
		assert!(render(&msg(18, "", "not json")).is_err());
	}

	#[test]
	fn location_scales() {
		for a in [
			r#"{"lat":37.5,"lng":127.0}"#,
			r#"{"lat":37500000,"lng":127000000}"#,
			r#"{"lat":375000000000,"lng":1270000000000}"#,
		] {
			let parts = render(&msg(16, "", a)).unwrap();
			assert!(
				matches!(&parts[0], Part::Content(c) if c["geo_uri"] == "geo:37.5,127"),
				"{a}"
			);
		}
		assert!(render(&msg(16, "", r#"{"lat":1e30,"lng":0}"#)).is_err());
	}
}
