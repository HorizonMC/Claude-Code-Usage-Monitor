//! Numbers-only snapshot of the latest successful poll, for other tools on this machine
//! (horizon's Agent Lab token center reads it and forwards it).
//!
//! Written to `%LOCALAPPDATA%\ClaudeCodeUsageMonitor\usage[-<profile>].json` after every
//! successful poll, via a temp file + rename so a reader never sees half a file.
//! Contains percentages and reset times only — never a token, cookie or e-mail address.

use crate::models::{AppUsageData, UsageData, UsageSection};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn unix(t: Option<SystemTime>) -> Value {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| json!(d.as_secs()))
        .unwrap_or(Value::Null)
}

fn section(s: &UsageSection) -> Value {
    json!({ "pct": s.percentage, "reset_unix": unix(s.resets_at) })
}

fn provider(d: Option<&UsageData>) -> Value {
    match d {
        None => Value::Null,
        Some(d) => json!({
            "h5": section(&d.session),
            "wk": section(&d.weekly),
            "model_wk": d.model_weekly.as_ref().map(section).unwrap_or(Value::Null),
        }),
    }
}

fn antigravity_provider(d: Option<&UsageData>) -> Value {
    match d {
        None => Value::Null,
        Some(d) => json!({
            "h5": section(&d.session),
            "wk": section(&d.weekly),
            "model_wk": d.model_weekly.as_ref().map(section).unwrap_or(Value::Null),
            "gemini_h5": d.gemini_session.as_ref().map(section).unwrap_or(Value::Null),
            "plan": d.plan_label.clone().map(Value::String).unwrap_or(Value::Null),
        }),
    }
}

/// Pure: the JSON document for one poll (kept separate so it can be unit-tested).
pub fn document(profile: Option<&str>, data: &AppUsageData, now: SystemTime) -> Value {
    json!({
        "profile": profile.unwrap_or("default"),
        "polled_unix": unix(Some(now)),
        "claude": provider(data.claude_code.as_ref()),
        "codex": provider(data.codex.as_ref()),
        "antigravity": antigravity_provider(data.antigravity.as_ref()),
        "kimi": provider(data.kimi.as_ref()),
        "grok": provider(data.grok.as_ref()),
        "grok_stale": data.grok_stale,
        "grok_unavailable": data.grok_unavailable,
    })
}

fn path(profile: Option<&str>) -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".to_string());
    let suffix = profile.map(|p| format!("-{p}")).unwrap_or_default();
    PathBuf::from(base)
        .join("ClaudeCodeUsageMonitor")
        .join(format!("usage{suffix}.json"))
}

/// Best effort: a failed export must never disturb the widget itself.
pub fn write(profile: Option<&str>, data: &AppUsageData) {
    let target = path(profile);
    let Some(dir) = target.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = target.with_extension("json.tmp");
    let body = document(profile, data, SystemTime::now()).to_string();
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn document_has_numbers_and_nulls_only() {
        let reset = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let data = AppUsageData {
            claude_code: Some(UsageData {
                session: UsageSection { percentage: 12.0, resets_at: Some(reset) },
                weekly: UsageSection { percentage: 54.0, resets_at: None },
                model_weekly: None,
                gemini_session: None,
                plan_label: None,
            }),
            antigravity: Some(UsageData {
                session: UsageSection { percentage: 3.0, resets_at: None },
                weekly: UsageSection { percentage: 8.0, resets_at: Some(reset) },
                model_weekly: Some(UsageSection { percentage: 11.0, resets_at: None }),
                gemini_session: Some(UsageSection { percentage: 22.0, resets_at: Some(reset) }),
                plan_label: Some("free".to_string()),
            }),
            grok: Some(UsageData { weekly: UsageSection { percentage: 44.0, resets_at: None }, ..Default::default() }),
            grok_stale: true,
            ..Default::default()
        };
        let doc = document(Some("sarocha"), &data, UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!(doc["profile"], "sarocha");
        assert_eq!(doc["polled_unix"], 1_700_000_000u64);
        assert_eq!(doc["claude"]["h5"]["pct"], 12.0);
        assert_eq!(doc["claude"]["h5"]["reset_unix"], 1_800_000_000u64);
        assert!(doc["claude"]["wk"]["reset_unix"].is_null());
        assert!(doc["claude"]["model_wk"].is_null());
        assert!(doc["claude"].get("gemini_h5").is_none());
        assert!(doc["codex"].is_null());
        assert_eq!(doc["antigravity"]["h5"]["pct"], 3.0);
        assert_eq!(doc["antigravity"]["wk"]["pct"], 8.0);
        assert_eq!(doc["antigravity"]["model_wk"]["pct"], 11.0);
        assert_eq!(doc["antigravity"]["gemini_h5"]["pct"], 22.0);
        assert_eq!(doc["antigravity"]["gemini_h5"]["reset_unix"], 1_800_000_000u64);
        assert_eq!(doc["antigravity"]["plan"], "free");
        assert_eq!(doc["grok"]["wk"]["pct"], 44.0);
        assert_eq!(doc["grok_stale"], true);
        assert_eq!(document(None, &AppUsageData::default(), UNIX_EPOCH)["profile"], "default");
    }
}