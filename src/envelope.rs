//! Structural validation of a report against `schema/envelope.v1.json`, the schema published by
//! `@dorsk/hmm`, plus the rules that schema leaves out.

use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike};
use jsonschema::Validator;
use serde_json::Value;

const CONTEXT_CHARS: usize = 16_000;
const SCRIPT_URL: &str = "javascript:, data: and vbscript: URLs are not allowed";

static SCHEMA: LazyLock<Validator> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(include_str!("../schema/envelope.v1.json"))
        .expect("the embedded schema is JSON");
    jsonschema::validator_for(&schema).expect("the embedded schema is valid")
});

/// Browsers ignore tabs and newlines anywhere in a URL and leading whitespace or controls.
fn is_script_url(text: &str) -> bool {
    let cleaned: String = text.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let cleaned = cleaned.trim_start_matches(|c: char| c <= ' ');
    let Some((scheme, _)) = cleaned.split_once(':') else { return false };
    let is_scheme = !scheme.is_empty()
        && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    is_scheme
        && ["javascript", "data", "vbscript"].iter().any(|bad| scheme.eq_ignore_ascii_case(bad))
}

fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(list) => list.iter().any(has_nul),
        Value::Object(map) => map.iter().any(|(key, value)| key.contains('\0') || has_nul(value)),
        _ => false,
    }
}

/// The UTF-16 unit written as `\uXXXX` at `at`.
fn escaped_unit(body: &[u8], at: usize) -> Option<u16> {
    let hex = body.get(at..at + 6)?.strip_prefix(b"\\u")?;
    u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
}

/// Replaces every escaped half of a surrogate pair that lacks its other half by U+FFFD.
fn mend_halves(body: &[u8]) -> Vec<u8> {
    let mut out = body.to_vec();
    let mut at = 0;
    while at < out.len() {
        if out[at] != b'\\' {
            at += 1;
            continue;
        }
        at += match escaped_unit(&out, at) {
            Some(0xD800..=0xDBFF)
                if matches!(escaped_unit(&out, at + 6), Some(0xDC00..=0xDFFF)) =>
            {
                12
            }
            Some(0xD800..=0xDFFF) => {
                out[at + 2..at + 6].copy_from_slice(b"fffd");
                6
            }
            Some(_) => 6,
            None => 2,
        };
    }
    out
}

/// Clients up to 0.16.0 can cut a text inside an emoji. `JSON.stringify` escapes the half that is
/// left, `serde_json` refuses it, and the client would send the same bytes for ever.
pub fn parse(body: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(body).or_else(|_| serde_json::from_slice(&mend_halves(body)))
}

/// Returns every problem found, as `path: message`.
pub fn validate(envelope: &Value) -> Result<(), Vec<String>> {
    let mut errors: Vec<String> = SCHEMA
        .iter_errors(envelope)
        .map(|e| format!("envelope{}: {e}", e.instance_path()))
        .collect();
    if !errors.is_empty() {
        errors.truncate(20);
        return Err(errors);
    }

    let serialised = envelope["context"].to_string().encode_utf16().count();
    if serialised > CONTEXT_CHARS {
        errors.push(format!(
            "envelope/context: must serialise to at most {CONTEXT_CHARS} characters"
        ));
    }

    if envelope["page"]["url"].as_str().is_some_and(is_script_url) {
        errors.push(format!("envelope/page/url: {SCRIPT_URL}"));
    }
    for (i, item) in envelope["items"].as_array().into_iter().flatten().enumerate() {
        if item["url"].as_str().is_some_and(is_script_url) {
            errors.push(format!("envelope/items/{i}/url: {SCRIPT_URL}"));
        }
    }
    let created = envelope["createdAt"].as_str().unwrap_or_default();
    if !DateTime::parse_from_rfc3339(created).is_ok_and(|at| at.year() >= 1) {
        errors.push("envelope/createdAt: is not a valid date".to_owned());
    }
    if has_nul(envelope) {
        errors.push("envelope: text must not contain NUL characters".to_owned());
    }

    let mut ids = HashSet::new();
    for (i, attachment) in envelope["attachments"].as_array().into_iter().flatten().enumerate() {
        if !ids.insert(attachment["id"].as_str().unwrap_or_default()) {
            errors.push(format!("envelope/attachments/{i}/id: is duplicated"));
        }
    }
    for (i, item) in envelope["items"].as_array().into_iter().flatten().enumerate() {
        if let Some(id) = item.get("attachment").and_then(Value::as_str)
            && !ids.contains(id)
        {
            errors.push(format!("envelope/items/{i}/attachment: does not match an attachment"));
        }
    }

    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{parse, validate};

    #[test]
    fn half_an_emoji_is_replaced_and_everything_else_is_kept() {
        let body = r#"{"cut":"x\ud83d…","end":"\ud83d","tail":"\ude00","twice":"\ud83d\ud83d\ude00","whole":"\ud83d\ude00","plain":"\\ud83d"}"#;
        let expected = json!({
            "cut": "x\u{fffd}…",
            "end": "\u{fffd}",
            "tail": "\u{fffd}",
            "twice": "\u{fffd}😀",
            "whole": "😀",
            "plain": "\\ud83d",
        });
        assert_eq!(parse(body.as_bytes()).unwrap(), expected);
        assert!(parse(br#"{"cut":"\ud83d"#).is_err());
        assert!(parse(b"not json").is_err());
    }

    fn sample() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/sample.json")).unwrap()
    }

    fn rejected(change: impl FnOnce(&mut Value), path: &str) {
        let mut envelope = sample();
        change(&mut envelope);
        let errors = validate(&envelope).expect_err(path).join("\n");
        assert!(errors.contains(path), "expected {path} in:\n{errors}");
    }

    #[test]
    fn a_complete_report_is_valid() {
        assert_eq!(validate(&sample()), Ok(()));
    }

    #[test]
    fn a_minimal_report_is_valid() {
        let mut e = sample();
        let o = e.as_object_mut().unwrap();
        o.remove("page");
        o.remove("category");
        o.insert("items".into(), json!([]));
        o.insert("attachments".into(), json!([]));
        o.insert("context".into(), json!({}));
        o.insert("kind".into(), json!("alert"));
        o.insert("fingerprint".into(), json!("disk-full"));
        assert_eq!(validate(&e), Ok(()));
    }

    #[test]
    fn rejects_what_the_client_validator_rejects() {
        rejected(|e| e["extra"] = json!(1), "envelope:");
        rejected(|e| e["v"] = json!(2), "envelope/v");
        rejected(|e| drop(e.as_object_mut().unwrap().remove("project")), "project");
        rejected(|e| e["project"] = json!("a/b"), "envelope/project");
        rejected(|e| e["id"] = json!("not an id"), "envelope/id");
        rejected(|e| e["kind"] = json!("spam"), "envelope/kind");
        rejected(|e| e["category"] = json!("rant"), "envelope/category");
        rejected(|e| e["createdAt"] = json!("2026-11-12 08:00"), "envelope/createdAt");
        rejected(|e| e["comment"] = json!("x".repeat(5001)), "envelope/comment");
        rejected(|e| e["comment"] = json!(5), "envelope/comment");
        rejected(|e| e["context"] = json!([]), "envelope/context");
        rejected(
            |e| {
                let shot = e["items"][1].clone();
                e["items"] = (0..21)
                    .map(|i| {
                        let mut item = shot.clone();
                        item["id"] = json!(format!("i{i}"));
                        item
                    })
                    .collect();
            },
            "envelope/items",
        );
        rejected(|e| e["items"][0]["type"] = json!("note"), "envelope/items/0");
        rejected(
            |e| drop(e["items"][0].as_object_mut().unwrap().remove("target")),
            "envelope/items/0",
        );
        rejected(
            |e| drop(e["items"][1].as_object_mut().unwrap().remove("attachment")),
            "envelope/items/1",
        );
        rejected(|e| e["items"][1]["target"] = e["items"][0]["target"].clone(), "envelope/items/1");
        rejected(|e| e["items"][0]["target"]["rect"]["x"] = json!(1.5), "envelope/items/0");
        rejected(|e| e["items"][0]["target"]["attrs"]["role"] = json!(3), "envelope/items/0");
        rejected(|e| e["attachments"][0]["mime"] = json!("image/svg+xml"), "attachments/0/mime");
        rejected(
            |e| e["attachments"][0]["data"] = json!("<svg onload=alert(1)>"),
            "attachments/0/data",
        );
        rejected(|e| e["attachments"][0]["width"] = json!(0), "attachments/0/width");
        rejected(
            |e| e["attachments"][0]["data"] = json!("A".repeat(2_800_004)),
            "attachments/0/data",
        );
        rejected(|e| e["page"]["cookies"] = json!("a=b"), "envelope/page");
    }

    #[test]
    fn rejects_what_the_schema_cannot_express() {
        rejected(|e| e["items"][0]["attachment"] = json!("ghost"), "does not match an attachment");
        rejected(|e| e["attachments"][1]["id"] = json!("att-1"), "is duplicated");
        rejected(|e| e["context"] = json!({ "blob": "x".repeat(16_000) }), "must serialise");
    }

    #[test]
    fn script_urls_are_refused_and_other_schemes_kept() {
        for url in [
            "javascript:alert(document.domain)",
            "JaVaScRiPt:alert(1)",
            " \t java\nscript:alert(1)",
            "\u{1}javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "VBScript:msgbox(1)",
        ] {
            rejected(|e| e["page"]["url"] = json!(url), "envelope/page/url: javascript:");
            rejected(|e| e["items"][1]["url"] = json!(url), "envelope/items/1/url: javascript:");
        }
        for url in [
            "https://example.com/a?b=1#c",
            "http://localhost:5173/",
            "capacitor://localhost/home",
            "app://bundle/index.html",
            "file:///Users/me/index.html",
            "/relative/path",
            "datastore",
            "",
        ] {
            let mut e = sample();
            e["page"]["url"] = json!(url);
            e["items"][0]["url"] = json!(url);
            assert_eq!(validate(&e), Ok(()), "{url}");
        }
    }

    #[test]
    fn impossible_dates_and_nul_characters_are_refused() {
        for date in ["2026-02-30T00:00:00Z", "2026-13-01T00:00:00Z", "0000-01-01T00:00:00Z"] {
            rejected(|e| e["createdAt"] = json!(date), "envelope/createdAt: is not a valid date");
        }
        rejected(|e| e["comment"] = json!("a\u{0}b"), "NUL");
        rejected(|e| e["context"] = json!({ "k\u{0}": "v" }), "NUL");
        rejected(|e| e["page"]["title"] = json!("\u{0}"), "NUL");
    }

    #[test]
    fn rejects_values_that_are_not_objects() {
        for value in [json!(null), json!("text"), json!(42), json!([])] {
            assert!(validate(&value).is_err());
        }
    }
}
