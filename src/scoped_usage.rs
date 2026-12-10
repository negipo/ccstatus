use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const MAX_SNAPSHOT_AGE_MS: i64 = 3_600_000;
const VERY_NEAR_LIMIT_PERCENT: f64 = 75.0;
const VERY_NEAR_INTERVAL_MS: i64 = 120_000;
const NEAR_LIMIT_PERCENT: f64 = 50.0;
const NEAR_INTERVAL_MS: i64 = 300_000;
const FAR_INTERVAL_MS: i64 = 1_800_000;
const RETRY_THROTTLE_MS: i64 = 120_000;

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
    limits: Option<Vec<serde_json::Value>>,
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
    Some(ScopedLimit {
        label,
        percent,
        resets_at,
    })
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
        .filter_map(|v| serde_json::from_value::<RawLimit>(v).ok())
        .filter_map(to_limit)
        .collect();
    Some(Snapshot {
        fetched_at_ms,
        limits,
    })
}

pub fn trusted_limits(snapshot: &Snapshot, now_ms: i64) -> Vec<ScopedLimit> {
    let age_ms = now_ms.saturating_sub(snapshot.fetched_at_ms);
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

pub fn needs_refresh(snapshot: Option<&Snapshot>, now_ms: i64) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    let age_ms = now_ms.saturating_sub(snapshot.fetched_at_ms);
    if !(0..=MAX_SNAPSHOT_AGE_MS).contains(&age_ms) {
        return true;
    }
    if snapshot
        .limits
        .iter()
        .any(|l| l.resets_at.is_some_and(|r| r * 1000 <= now_ms))
    {
        return true;
    }
    let max_percent = snapshot
        .limits
        .iter()
        .map(|l| l.percent)
        .fold(0.0, f64::max);
    let interval_ms = if max_percent > VERY_NEAR_LIMIT_PERCENT {
        VERY_NEAR_INTERVAL_MS
    } else if max_percent > NEAR_LIMIT_PERCENT {
        NEAR_INTERVAL_MS
    } else {
        FAR_INTERVAL_MS
    };
    age_ms > interval_ms
}

pub fn claim_refresh(stamp_path: &Path, now_ms: i64) -> bool {
    try_claim(stamp_path, now_ms).unwrap_or(false)
}

fn try_claim(stamp_path: &Path, now_ms: i64) -> std::io::Result<bool> {
    if let Some(parent) = stamp_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stamp_path)?;
    if file.try_lock().is_err() {
        return Ok(false);
    }
    let mut content = String::new();
    if file.read_to_string(&mut content).is_ok()
        && let Ok(previous) = content.trim().parse::<i64>()
        && (0..RETRY_THROTTLE_MS).contains(&now_ms.saturating_sub(previous))
    {
        return Ok(false);
    }
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(now_ms.to_string().as_bytes())?;
    Ok(true)
}

pub fn refresh_command(work_dir: &Path) -> Command {
    let mut command = Command::new("claude");
    command
        .args([
            "-p",
            "/usage",
            "--safe-mode",
            "--no-session-persistence",
            "--model",
            "haiku",
        ])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    command
}

pub fn config_path(config_dir: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let base = config_dir
        .filter(|d| !d.is_empty())
        .or(home.filter(|h| !h.is_empty()))?;
    Some(Path::new(base).join(".claude.json"))
}

pub fn cache_dir(home: Option<&str>) -> Option<PathBuf> {
    let home = home.filter(|h| !h.is_empty())?;
    Some(Path::new(home).join(".cache").join("ccstatus"))
}

pub fn current(now_ms: i64) -> Vec<ScopedLimit> {
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let home = std::env::var("HOME").ok();
    let snapshot = config_path(config_dir.as_deref(), home.as_deref())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| parse_snapshot(&json));
    if needs_refresh(snapshot.as_ref(), now_ms)
        && let Some(dir) = cache_dir(home.as_deref())
        && claim_refresh(&dir.join("usage-refresh.stamp"), now_ms)
    {
        let _ = refresh_command(&dir).spawn();
    }
    snapshot
        .map(|s| trusted_limits(&s, now_ms))
        .unwrap_or_default()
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
        assert_eq!(
            s.limits,
            vec![ScopedLimit {
                label: "fable".into(),
                percent: 88.0,
                resets_at: Some(1796619599)
            }]
        );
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
        let json = sample_config().replace(
            "\"oauthAccount\": { \"accountUuid\": \"acc-1\" }",
            "\"oauthAccount\": { \"accountUuid\": \"acc-2\" }",
        );
        assert_eq!(parse_snapshot(&json), None);
    }

    #[test]
    fn parse_accepts_missing_limits() {
        let json = r#"{"cachedUsageUtilization":{"fetchedAtMs":10,"utilization":{}}}"#;
        assert_eq!(
            parse_snapshot(json),
            Some(Snapshot {
                fetched_at_ms: 10,
                limits: vec![]
            })
        );
    }

    #[test]
    fn parse_strips_whitespace_and_control_characters_from_label() {
        let json = sample_config().replace(
            "\"display_name\": \"Fable\"",
            "\"display_name\": \"Fa \\u001b[31mble 5\"",
        );
        assert_eq!(parse_snapshot(&json).unwrap().limits[0].label, "fa[31mble5");
    }

    #[test]
    fn parse_keeps_row_without_reset_time() {
        let json = sample_config().replace(
            "\"resets_at\": \"2026-12-07T04:59:59.583562+00:00\"",
            "\"resets_at\": null",
        );
        assert_eq!(parse_snapshot(&json).unwrap().limits[0].resets_at, None);
    }

    #[test]
    fn parse_drops_row_with_negative_percent() {
        let json = sample_config().replace("\"percent\": 88", "\"percent\": -1");
        assert!(parse_snapshot(&json).unwrap().limits.is_empty());
    }

    #[test]
    fn parse_skips_rows_it_cannot_read_and_keeps_the_rest() {
        let json = r#"{"cachedUsageUtilization":{"fetchedAtMs":10,"utilization":{"limits":[
            {"kind":"weekly_scoped","percent":"88","scope":{"model":{"display_name":"Broken"}}},
            {"kind":"weekly_scoped","percent":12,"scope":{"model":"Fable"}},
            {"kind":"weekly_scoped","percent":34,"resets_at":1796619599,"scope":{"model":{"display_name":"Odd"}}},
            "not an object",
            {"kind":"weekly_scoped","percent":88,"resets_at":null,"scope":{"model":{"display_name":"Fable"}}}
        ]}}}"#;
        assert_eq!(
            parse_snapshot(json),
            Some(Snapshot {
                fetched_at_ms: 10,
                limits: vec![ScopedLimit {
                    label: "fable".into(),
                    percent: 88.0,
                    resets_at: None
                }]
            })
        );
    }

    fn snapshot(fetched_at_ms: i64, resets_at: Option<i64>) -> Snapshot {
        Snapshot {
            fetched_at_ms,
            limits: vec![ScopedLimit {
                label: "fable".into(),
                percent: 88.0,
                resets_at,
            }],
        }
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccstatus-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot_with_percent(fetched_at_ms: i64, percent: f64) -> Snapshot {
        Snapshot {
            fetched_at_ms,
            limits: vec![ScopedLimit {
                label: "fable".into(),
                percent,
                resets_at: Some(9_000_000),
            }],
        }
    }

    #[test]
    fn refresh_needed_without_snapshot() {
        assert!(needs_refresh(None, 1_000_000));
    }

    #[test]
    fn refresh_every_two_minutes_above_seventy_five_percent() {
        let s = snapshot_with_percent(1_000_000, 76.0);
        assert!(!needs_refresh(Some(&s), 1_000_000 + 120_000));
        assert!(needs_refresh(Some(&s), 1_000_000 + 120_001));
    }

    #[test]
    fn refresh_every_five_minutes_above_fifty_percent() {
        let s = snapshot_with_percent(1_000_000, 75.0);
        assert!(!needs_refresh(Some(&s), 1_000_000 + 300_000));
        assert!(needs_refresh(Some(&s), 1_000_000 + 300_001));
        let s = snapshot_with_percent(1_000_000, 51.0);
        assert!(!needs_refresh(Some(&s), 1_000_000 + 300_000));
        assert!(needs_refresh(Some(&s), 1_000_000 + 300_001));
    }

    #[test]
    fn refresh_every_thirty_minutes_at_or_below_fifty_percent() {
        let s = snapshot_with_percent(1_000_000, 50.0);
        assert!(!needs_refresh(Some(&s), 1_000_000 + 1_800_000));
        assert!(needs_refresh(Some(&s), 1_000_000 + 1_800_001));
    }

    #[test]
    fn refresh_every_thirty_minutes_without_scoped_rows() {
        let s = Snapshot {
            fetched_at_ms: 1_000_000,
            limits: vec![],
        };
        assert!(!needs_refresh(Some(&s), 1_000_000 + 1_800_000));
        assert!(needs_refresh(Some(&s), 1_000_000 + 1_800_001));
    }

    #[test]
    fn refresh_needed_when_fetched_in_the_future() {
        let s = snapshot_with_percent(1_000_000, 10.0);
        assert!(needs_refresh(Some(&s), 999_999));
    }

    #[test]
    fn refresh_needed_once_reset_time_has_passed() {
        let s = Snapshot {
            fetched_at_ms: 1_000_000,
            limits: vec![ScopedLimit {
                label: "fable".into(),
                percent: 10.0,
                resets_at: Some(1_001),
            }],
        };
        assert!(!needs_refresh(Some(&s), 1_000_999));
        assert!(needs_refresh(Some(&s), 1_001_000));
    }

    #[test]
    fn claim_is_granted_once_per_two_minutes() {
        let stamp = temp_dir("claim_throttle")
            .join("nested")
            .join("usage-refresh.stamp");
        assert!(claim_refresh(&stamp, 1_000_000));
        assert!(!claim_refresh(&stamp, 1_000_000));
        assert!(!claim_refresh(&stamp, 1_000_000 + 119_999));
        assert!(claim_refresh(&stamp, 1_000_000 + 120_000));
    }

    #[test]
    fn claim_is_granted_when_stamp_is_unreadable_or_from_the_future() {
        let stamp = temp_dir("claim_garbage").join("usage-refresh.stamp");
        std::fs::write(&stamp, "garbage").unwrap();
        assert!(claim_refresh(&stamp, 1_000_000));
        std::fs::write(&stamp, "2000000").unwrap();
        assert!(claim_refresh(&stamp, 1_000_000));
    }

    #[test]
    fn extreme_fetch_time_is_untrusted_and_needs_refresh() {
        let s = Snapshot {
            fetched_at_ms: i64::MIN,
            limits: vec![ScopedLimit {
                label: "fable".into(),
                percent: 88.0,
                resets_at: None,
            }],
        };
        assert!(trusted_limits(&s, 1_000_000).is_empty());
        assert!(needs_refresh(Some(&s), 1_000_000));
    }

    #[test]
    fn claim_is_granted_when_stamp_holds_an_extreme_value() {
        let stamp = temp_dir("claim_extreme").join("usage-refresh.stamp");
        std::fs::write(&stamp, i64::MIN.to_string()).unwrap();
        assert!(claim_refresh(&stamp, 1_000_000));
    }

    #[test]
    fn claim_is_refused_while_another_process_holds_the_lock() {
        let stamp = temp_dir("claim_locked").join("usage-refresh.stamp");
        let holder = std::fs::File::create(&stamp).unwrap();
        holder.lock().unwrap();
        assert!(!claim_refresh(&stamp, 1_000_000));
        drop(holder);
        assert!(claim_refresh(&stamp, 1_000_000));
    }

    #[test]
    fn refresh_command_runs_usage_in_safe_mode() {
        let cmd = refresh_command(Path::new("/tmp/ccstatus-work"));
        assert_eq!(cmd.get_program(), "claude");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "-p",
                "/usage",
                "--safe-mode",
                "--no-session-persistence",
                "--model",
                "haiku"
            ]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp/ccstatus-work")));
    }

    #[test]
    fn config_path_prefers_config_dir() {
        assert_eq!(
            config_path(Some("/cfg"), Some("/home/u")),
            Some(PathBuf::from("/cfg/.claude.json"))
        );
        assert_eq!(
            config_path(Some(""), Some("/home/u")),
            Some(PathBuf::from("/home/u/.claude.json"))
        );
        assert_eq!(
            config_path(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.claude.json"))
        );
        assert_eq!(config_path(None, None), None);
        assert_eq!(config_path(None, Some("")), None);
    }

    #[test]
    fn cache_dir_is_under_home() {
        assert_eq!(
            cache_dir(Some("/home/u")),
            Some(PathBuf::from("/home/u/.cache/ccstatus"))
        );
        assert_eq!(cache_dir(None), None);
        assert_eq!(cache_dir(Some("")), None);
    }
}
