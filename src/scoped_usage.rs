#![allow(dead_code)]

use serde::Deserialize;

pub const MAX_SNAPSHOT_AGE_MS: i64 = 3_600_000;

#[derive(Clone, Debug, PartialEq)]
pub struct ScopedLimit {
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub fetched_at_ms: i64,
    pub limits: Vec<ScopedLimit>,
}

#[derive(Deserialize)]
struct Config {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<Account>,
    #[serde(rename = "cachedUsageUtilization")]
    cached: Option<Cached>,
}

#[derive(Deserialize)]
struct Account {
    #[serde(rename = "accountUuid")]
    account_uuid: Option<String>,
}

#[derive(Deserialize)]
struct Cached {
    #[serde(rename = "fetchedAtMs")]
    fetched_at_ms: Option<i64>,
    #[serde(rename = "accountUuid")]
    account_uuid: Option<String>,
    utilization: Option<Utilization>,
}

#[derive(Deserialize)]
struct Utilization {
    limits: Option<Vec<RawLimit>>,
}

#[derive(Deserialize)]
struct RawLimit {
    kind: Option<String>,
    percent: Option<f64>,
    resets_at: Option<String>,
    scope: Option<Scope>,
}

#[derive(Deserialize)]
struct Scope {
    model: Option<ScopeModel>,
}

#[derive(Deserialize)]
struct ScopeModel {
    display_name: Option<String>,
}

fn to_limit(raw: RawLimit) -> Option<ScopedLimit> {
    if raw.kind.as_deref() != Some("weekly_scoped") {
        return None;
    }
    let display_name = raw.scope?.model?.display_name?;
    let percent = raw.percent.filter(|p| p.is_finite() && *p >= 0.0)?;
    let label: String = display_name
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    if label.is_empty() {
        return None;
    }
    let resets_at = raw
        .resets_at
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.timestamp());
    Some(ScopedLimit { label, percent, resets_at })
}

pub fn parse_snapshot(config_json: &str) -> Option<Snapshot> {
    let config: Config = serde_json::from_str(config_json).ok()?;
    let cached = config.cached?;
    let fetched_at_ms = cached.fetched_at_ms?;
    let current_account = config.oauth_account.and_then(|a| a.account_uuid);
    if cached.account_uuid != current_account {
        return None;
    }
    let limits = cached
        .utilization
        .and_then(|u| u.limits)
        .unwrap_or_default()
        .into_iter()
        .filter_map(to_limit)
        .collect();
    Some(Snapshot { fetched_at_ms, limits })
}

pub fn trusted_limits(snapshot: &Snapshot, now_ms: i64) -> Vec<ScopedLimit> {
    let age_ms = now_ms - snapshot.fetched_at_ms;
    if !(0..=MAX_SNAPSHOT_AGE_MS).contains(&age_ms) {
        return Vec::new();
    }
    snapshot
        .limits
        .iter()
        .filter(|l| l.resets_at.is_none_or(|r| r * 1000 > now_ms))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> String {
        r#"{
  "oauthAccount": { "accountUuid": "acc-1" },
  "cachedUsageUtilization": {
    "fetchedAtMs": 1796274117946,
    "accountUuid": "acc-1",
    "utilization": {
      "limits": [
        { "kind": "weekly_all", "percent": 48, "resets_at": "2026-12-07T04:59:59.583329+00:00", "scope": null },
        { "kind": "weekly_scoped", "percent": 88, "resets_at": "2026-12-07T04:59:59.583562+00:00",
          "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null } }
      ]
    }
  }
}"#
        .to_string()
    }

    #[test]
    fn parse_picks_only_model_scoped_rows() {
        let s = parse_snapshot(&sample_config()).unwrap();
        assert_eq!(s.fetched_at_ms, 1796274117946);
        assert_eq!(s.limits, vec![ScopedLimit { label: "fable".into(), percent: 88.0, resets_at: Some(1796619599) }]);
    }

    #[test]
    fn parse_rejects_broken_json() {
        assert_eq!(parse_snapshot("{\"cachedUsageUtilization\": {"), None);
    }

    #[test]
    fn parse_rejects_missing_snapshot() {
        assert_eq!(parse_snapshot("{}"), None);
    }

    #[test]
    fn parse_rejects_other_account() {
        let json = sample_config().replace("\"oauthAccount\": { \"accountUuid\": \"acc-1\" }", "\"oauthAccount\": { \"accountUuid\": \"acc-2\" }");
        assert_eq!(parse_snapshot(&json), None);
    }

    #[test]
    fn parse_accepts_missing_limits() {
        let json = r#"{"cachedUsageUtilization":{"fetchedAtMs":10,"utilization":{}}}"#;
        assert_eq!(parse_snapshot(json), Some(Snapshot { fetched_at_ms: 10, limits: vec![] }));
    }

    #[test]
    fn parse_strips_whitespace_and_control_characters_from_label() {
        let json = sample_config().replace("\"display_name\": \"Fable\"", "\"display_name\": \"Fa \\u001b[31mble 5\"");
        assert_eq!(parse_snapshot(&json).unwrap().limits[0].label, "fa[31mble5");
    }

    #[test]
    fn parse_keeps_row_without_reset_time() {
        let json = sample_config().replace("\"resets_at\": \"2026-12-07T04:59:59.583562+00:00\"", "\"resets_at\": null");
        assert_eq!(parse_snapshot(&json).unwrap().limits[0].resets_at, None);
    }

    #[test]
    fn parse_drops_row_with_negative_percent() {
        let json = sample_config().replace("\"percent\": 88", "\"percent\": -1");
        assert!(parse_snapshot(&json).unwrap().limits.is_empty());
    }

    fn snapshot(fetched_at_ms: i64, resets_at: Option<i64>) -> Snapshot {
        Snapshot { fetched_at_ms, limits: vec![ScopedLimit { label: "fable".into(), percent: 88.0, resets_at }] }
    }

    #[test]
    fn trusted_within_an_hour() {
        let s = snapshot(1_000_000, Some(10_000));
        assert_eq!(trusted_limits(&s, 1_000_000 + 3_600_000).len(), 1);
    }

    #[test]
    fn untrusted_after_an_hour() {
        let s = snapshot(1_000_000, Some(10_000));
        assert!(trusted_limits(&s, 1_000_000 + 3_600_001).is_empty());
    }

    #[test]
    fn untrusted_when_fetched_in_the_future() {
        let s = snapshot(1_000_000, Some(10_000));
        assert!(trusted_limits(&s, 999_999).is_empty());
    }

    #[test]
    fn row_dropped_once_reset_time_has_passed() {
        let s = snapshot(1_000_000, Some(1_001));
        assert_eq!(trusted_limits(&s, 1_000_999).len(), 1);
        assert!(trusted_limits(&s, 1_001_000).is_empty());
    }

    #[test]
    fn row_without_reset_time_is_trusted() {
        let s = snapshot(1_000_000, None);
        assert_eq!(trusted_limits(&s, 1_000_500).len(), 1);
    }
}
