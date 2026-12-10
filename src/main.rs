use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Local;
use serde::Deserialize;

mod scoped_usage;

#[derive(Deserialize)]
struct StatusJSON {
    session_id: Option<String>,
    model: Option<Model>,
    cwd: Option<String>,
    workspace: Option<Workspace>,
    context_window: Option<ContextWindow>,
    rate_limits: Option<RateLimits>,
    effort: Option<Effort>,
}

#[derive(Deserialize)]
struct Effort {
    level: Option<String>,
}

#[derive(Deserialize)]
struct Model {
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct RateLimits {
    five_hour: Option<RateWindow>,
    seven_day: Option<RateWindow>,
}

#[derive(Deserialize)]
struct RateWindow {
    used_percentage: Option<f64>,
    resets_at: Option<f64>,
}

#[derive(Deserialize)]
struct Workspace {
    current_dir: Option<String>,
    project_dir: Option<String>,
}

#[derive(Deserialize)]
struct ContextWindow {
    used_percentage: Option<f64>,
    context_window_size: Option<f64>,
    current_usage: Option<CurrentUsage>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CurrentUsage {
    Number(f64),
    Detailed(DetailedUsage),
}

#[derive(Deserialize)]
struct DetailedUsage {
    input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    cache_creation_input_tokens: Option<f64>,
    cache_read_input_tokens: Option<f64>,
}

fn resolve_cwd(data: &StatusJSON) -> Option<&str> {
    if let Some(ref cwd) = data.cwd {
        let trimmed = cwd.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Some(ref ws) = data.workspace {
        if let Some(ref dir) = ws.current_dir {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        if let Some(ref dir) = ws.project_dir {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn run_git(args: &str, cwd: Option<&str>) -> Option<String> {
    let mut cmd = Command::new("git");
    for arg in args.split_whitespace() {
        cmd.arg(arg);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.stderr(std::process::Stdio::null());
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn format_remaining_time(epoch: f64) -> Option<String> {
    if !epoch.is_finite() {
        return None;
    }
    let now = Local::now().timestamp();
    let diff = (epoch as i64).saturating_sub(now).max(0);
    Some(format_remaining_duration(diff))
}

fn format_remaining_duration(secs: i64) -> String {
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}m", secs / 60)
    }
}

fn format_rate_percentage(pct: f64, resets_at: Option<f64>) -> (String, String) {
    let pct_text = format!("{:.0}%", pct);
    let colored_pct = if pct > 75.0 {
        format!("\x1b[31m{}\x1b[0m", pct_text)
    } else if pct > 50.0 {
        format!("\x1b[33m{}\x1b[0m", pct_text)
    } else {
        pct_text
    };
    let reset_suffix = if pct > 50.0 {
        resets_at
            .and_then(format_remaining_time)
            .map(|t| format!("\x1b[90m(~{})\x1b[0m", t))
            .unwrap_or_default()
    } else {
        String::new()
    };
    (colored_pct, reset_suffix)
}

type RateDisplay = (String, String);

fn rate_limit_info(data: &StatusJSON) -> (Option<RateDisplay>, Option<RateDisplay>) {
    let rl = match data.rate_limits.as_ref() {
        Some(r) => r,
        None => return (None, None),
    };
    let five = rl
        .five_hour
        .as_ref()
        .and_then(|w| w.used_percentage.map(|p| (p, w.resets_at)))
        .filter(|(p, _)| p.is_finite() && *p >= 0.0)
        .map(|(p, r)| format_rate_percentage(p.min(100.0), r));
    let seven = rl
        .seven_day
        .as_ref()
        .and_then(|w| w.used_percentage.map(|p| (p, w.resets_at)))
        .filter(|(p, _)| p.is_finite() && *p >= 0.0)
        .map(|(p, r)| format_rate_percentage(p.min(100.0), r));
    (five, seven)
}

fn scoped_part(limit: &scoped_usage::ScopedLimit) -> String {
    let (pct, reset) =
        format_rate_percentage(limit.percent.min(100.0), limit.resets_at.map(|s| s as f64));
    format!("{}{}:{}", limit.label, reset, pct)
}

fn settings_path(config_dir: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    match config_dir.filter(|d| !d.is_empty()) {
        Some(dir) => Some(Path::new(dir).join("settings.json")),
        None => {
            let home = home.filter(|h| !h.is_empty())?;
            Some(Path::new(home).join(".claude").join("settings.json"))
        }
    }
}

fn parse_auto_compact_window(json: &str) -> Option<f64> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    value
        .get("autoCompactWindow")?
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn context_tokens(data: &StatusJSON) -> Option<f64> {
    let cw = data.context_window.as_ref()?;
    let window_size = cw.context_window_size.filter(|v| v.is_finite() && *v > 0.0);

    if let Some(pct) = cw.used_percentage
        && pct.is_finite()
        && pct >= 0.0
        && let Some(size) = window_size
    {
        return Some(pct.min(100.0) * size / 100.0);
    }

    match cw.current_usage.as_ref()? {
        CurrentUsage::Number(n) => {
            if n.is_finite() && *n >= 0.0 {
                Some(*n)
            } else {
                None
            }
        }
        CurrentUsage::Detailed(d) => {
            let input = d.input_tokens.unwrap_or(0.0);
            let output = d.output_tokens.unwrap_or(0.0);
            let cache_create = d.cache_creation_input_tokens.unwrap_or(0.0);
            let cache_read = d.cache_read_input_tokens.unwrap_or(0.0);
            Some(input + output + cache_create + cache_read)
        }
    }
}

fn context_part(used: f64, compact_window: f64) -> Option<String> {
    if used > compact_window / 2.0 {
        Some(format!("ctx:{}k", (used / 1000.0).floor() as i64))
    } else {
        None
    }
}

fn effective_compact_window(setting: Option<f64>, window_size: Option<f64>) -> Option<f64> {
    match (setting, window_size) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn compact_window(data: &StatusJSON) -> Option<f64> {
    let config_dir = env::var("CLAUDE_CONFIG_DIR").ok();
    let home = env::var("HOME").ok();
    let setting = settings_path(config_dir.as_deref(), home.as_deref())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| parse_auto_compact_window(&json));
    let window_size = data
        .context_window
        .as_ref()
        .and_then(|cw| cw.context_window_size)
        .filter(|v| v.is_finite() && *v > 0.0);
    effective_compact_window(setting, window_size)
}

fn is_inside_git_work_tree(cwd: Option<&str>) -> bool {
    run_git("rev-parse --is-inside-work-tree", cwd).as_deref() == Some("true")
}

fn color(code: &str, text: &str) -> String {
    format!("\x1b[{}m{}\x1b[0m", code, text)
}

fn tilde_path(path: &str) -> String {
    if let Ok(home) = env::var("HOME")
        && path.starts_with(&home)
    {
        return format!("~{}", &path[home.len()..]);
    }
    path.to_string()
}

fn git_root_dir(cwd: Option<&str>) -> String {
    if !is_inside_git_work_tree(cwd) {
        return String::new();
    }
    match run_git("rev-parse --show-toplevel", cwd) {
        Some(root) => tilde_path(&root),
        None => String::new(),
    }
}

fn git_branch(cwd: Option<&str>) -> String {
    let branch = run_git("branch --show-current", cwd).unwrap_or_default();
    color("35", &branch)
}

fn git_status(cwd: Option<&str>) -> String {
    let output = run_git("status --porcelain", cwd).unwrap_or_default();

    let mut modified = false;
    let mut staged = false;
    let mut untracked = false;
    let mut deleted = false;
    let mut conflicted = false;
    let mut renamed = false;

    for line in output.lines() {
        let bytes = line.as_bytes();
        if bytes.len() < 2 {
            continue;
        }
        let index = bytes[0];
        let worktree = bytes[1];

        if index == b'?' {
            untracked = true;
            continue;
        }
        if index == b'U'
            || worktree == b'U'
            || (index == b'A' && worktree == b'A')
            || (index == b'D' && worktree == b'D')
        {
            conflicted = true;
            continue;
        }
        if matches!(index, b'A' | b'M' | b'C') {
            staged = true;
        }
        if index == b'R' {
            staged = true;
            renamed = true;
        }
        if index == b'D' || worktree == b'D' {
            deleted = true;
        }
        if worktree == b'M' {
            modified = true;
        }
        if matches!(index, b'D') {
            staged = true;
        }
    }

    let stashed = run_git("stash list", cwd).is_some();

    let mut flags = String::new();
    if conflicted {
        flags.push_str(&color("31", "="));
    }
    if modified {
        flags.push_str(&color("33", "M"));
    }
    if staged {
        flags.push_str(&color("32", "S"));
    }
    if renamed {
        flags.push_str(&color("33", "R"));
    }
    if untracked {
        flags.push_str(&color("31", "?"));
    }
    if deleted {
        flags.push_str(&color("33", "D"));
    }
    if stashed {
        flags.push_str(&color("33", "$"));
    }

    let ahead_behind = git_ahead_behind(cwd);
    if !ahead_behind.is_empty() {
        flags.push_str(&ahead_behind);
    }

    flags
}

fn git_ahead_behind(cwd: Option<&str>) -> String {
    let output =
        run_git("rev-list --left-right --count @{upstream}...HEAD", cwd).unwrap_or_default();
    let parts: Vec<&str> = output.split_whitespace().collect();
    if parts.len() != 2 {
        return String::new();
    }
    let behind: i64 = parts[0].parse().unwrap_or(0);
    let ahead: i64 = parts[1].parse().unwrap_or(0);

    let mut result = String::new();
    if ahead > 0 && behind > 0 {
        result.push('⇕');
    } else if ahead > 0 {
        result.push('⇡');
    } else if behind > 0 {
        result.push('⇣');
    }
    result
}

fn aws_info() -> String {
    let profile = env::var("AWS_PROFILE").unwrap_or_default();
    let region = env::var("AWS_REGION")
        .or_else(|_| env::var("AWS_DEFAULT_REGION"))
        .unwrap_or_default();

    let text = match (profile.is_empty(), region.is_empty()) {
        (true, true) => return String::new(),
        (false, true) => profile,
        (true, false) => region,
        (false, false) => format!("{}/{}", profile, region),
    };
    color("33", &text)
}

fn main() {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        eprintln!("Failed to read stdin");
        std::process::exit(1);
    }

    let input = input.trim();
    if input.is_empty() {
        eprintln!("No input received");
        std::process::exit(1);
    }

    let data: StatusJSON = match serde_json::from_str(input) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Error parsing JSON: {}", e);
            std::process::exit(1);
        }
    };

    let cwd = resolve_cwd(&data);

    let ctx_part = compact_window(&data)
        .zip(context_tokens(&data))
        .and_then(|(window, used)| context_part(used, window));
    let (five_h, seven_d) = rate_limit_info(&data);
    let scoped_limits = if data.rate_limits.is_some() {
        scoped_usage::current(Local::now().timestamp_millis())
    } else {
        Vec::new()
    };
    let in_git = is_inside_git_work_tree(cwd);
    let aws = aws_info();

    let mut line = String::new();

    if let Some(ref sid) = data.session_id {
        let trimmed = sid.trim();
        if !trimmed.is_empty() {
            line.push_str(trimmed);
            line.push_str(" | ");
        }
    }

    {
        let mut usage_parts: Vec<String> = Vec::new();
        if let Some(name) = data.model.as_ref().and_then(|m| m.display_name.as_deref()) {
            let mut compact: String = name.chars().filter(|c| !c.is_whitespace()).collect();
            if !compact.is_empty() {
                if let Some(level) = data.effort.as_ref().and_then(|e| e.level.as_deref()) {
                    let level = level.trim();
                    if !level.is_empty() {
                        compact.push_str(&format!("({})", level));
                    }
                }
                usage_parts.push(compact);
            }
        }
        if let Some(part) = ctx_part {
            usage_parts.push(part);
        }
        if let Some((pct, reset)) = five_h.as_ref() {
            usage_parts.push(format!("5h{}:{}", reset, pct));
        }
        if let Some((pct, reset)) = seven_d.as_ref() {
            usage_parts.push(format!("7d{}:{}", reset, pct));
        }
        for limit in &scoped_limits {
            usage_parts.push(scoped_part(limit));
        }
        if !usage_parts.is_empty() {
            line.push_str(&usage_parts.join(" "));
            line.push_str(" | ");
        }
    }

    if in_git {
        let root = git_root_dir(cwd);
        let branch = git_branch(cwd);
        let changes = git_status(cwd);

        if !root.is_empty() {
            line.push_str(&root);
        }
        if !branch.is_empty() {
            line.push_str(&format!(" {}", branch));
        }
        if !changes.is_empty() {
            line.push_str(&format!(":{}", changes));
        }
    } else {
        let dir_display = match cwd {
            Some(dir) => tilde_path(dir),
            None => env::current_dir()
                .map(|p| tilde_path(&p.to_string_lossy()))
                .unwrap_or_default(),
        };
        line.push_str(&dir_display);
    }

    if !aws.is_empty() {
        line.push_str(&format!(" | {}", aws));
    }
    let output = format!("\x1b[0m{}", line.replace(' ', "\u{00A0}"));
    println!("{}", output);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scoped_usage::ScopedLimit;

    fn limit(percent: f64, resets_at: Option<i64>) -> ScopedLimit {
        ScopedLimit {
            label: "fable".into(),
            percent,
            resets_at,
        }
    }

    #[test]
    fn remaining_duration_shows_only_days_when_at_least_one_day() {
        assert_eq!(
            format_remaining_duration(3 * 86_400 + 22 * 3_600 + 28 * 60),
            "3d"
        );
    }

    #[test]
    fn remaining_duration_shows_only_hours_when_under_one_day() {
        assert_eq!(format_remaining_duration(22 * 3_600 + 28 * 60), "22h");
    }

    #[test]
    fn remaining_duration_shows_minutes_when_under_one_hour() {
        assert_eq!(format_remaining_duration(28 * 60 + 59), "28m");
        assert_eq!(format_remaining_duration(0), "0m");
    }

    #[test]
    fn scoped_part_is_plain_at_or_below_fifty_percent() {
        assert_eq!(scoped_part(&limit(50.0, Some(4_102_444_800))), "fable:50%");
    }

    #[test]
    fn scoped_part_is_yellow_with_remaining_time_above_fifty_percent() {
        let part = scoped_part(&limit(60.0, Some(4_102_444_800)));
        assert!(part.starts_with("fable\x1b[90m(~"));
        assert!(part.ends_with(":\x1b[33m60%\x1b[0m"));
    }

    #[test]
    fn scoped_part_is_red_above_seventy_five_percent() {
        assert_eq!(scoped_part(&limit(88.0, None)), "fable:\x1b[31m88%\x1b[0m");
    }

    #[test]
    fn scoped_part_caps_percent_at_one_hundred() {
        assert_eq!(
            scoped_part(&limit(130.0, None)),
            "fable:\x1b[31m100%\x1b[0m"
        );
    }

    fn status(json: &str) -> StatusJSON {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn settings_path_prefers_config_dir() {
        assert_eq!(
            settings_path(Some("/c"), Some("/h")),
            Some(PathBuf::from("/c/settings.json"))
        );
        assert_eq!(
            settings_path(Some(""), Some("/h")),
            Some(PathBuf::from("/h/.claude/settings.json"))
        );
        assert_eq!(settings_path(None, None), None);
    }

    #[test]
    fn auto_compact_window_is_read_only_when_positive_number() {
        assert_eq!(
            parse_auto_compact_window(r#"{"autoCompactWindow": 400000}"#),
            Some(400000.0)
        );
        assert_eq!(
            parse_auto_compact_window(r#"{"autoCompactWindow": 0}"#),
            None
        );
        assert_eq!(
            parse_auto_compact_window(r#"{"autoCompactWindow": "400000"}"#),
            None
        );
        assert_eq!(parse_auto_compact_window(r#"{}"#), None);
        assert_eq!(parse_auto_compact_window("not json"), None);
    }

    #[test]
    fn context_tokens_uses_percentage_of_window_size() {
        let by_percentage = status(
            r#"{"context_window": {"used_percentage": 23, "context_window_size": 1000000}}"#,
        );
        assert_eq!(context_tokens(&by_percentage), Some(230_000.0));
    }

    #[test]
    fn context_tokens_multiplies_before_dividing() {
        let data =
            status(r#"{"context_window": {"used_percentage": 57, "context_window_size": 200000}}"#);
        assert_eq!(context_tokens(&data), Some(114_000.0));
    }

    #[test]
    fn effective_compact_window_uses_smaller_of_setting_and_window_size() {
        assert_eq!(
            effective_compact_window(Some(400_000.0), Some(200_000.0)),
            Some(200_000.0)
        );
        assert_eq!(
            effective_compact_window(Some(400_000.0), Some(1_000_000.0)),
            Some(400_000.0)
        );
        assert_eq!(
            effective_compact_window(None, Some(1_000_000.0)),
            Some(1_000_000.0)
        );
        assert_eq!(
            effective_compact_window(Some(400_000.0), None),
            Some(400_000.0)
        );
        assert_eq!(effective_compact_window(None, None), None);
    }

    #[test]
    fn context_tokens_caps_percentage_at_window_size() {
        let over = status(
            r#"{"context_window": {"used_percentage": 130, "context_window_size": 1000000}}"#,
        );
        assert_eq!(context_tokens(&over), Some(1_000_000.0));
    }

    #[test]
    fn context_tokens_sums_current_usage_without_percentage() {
        let detailed = status(
            r#"{"context_window": {"context_window_size": 1000000, "current_usage": {"input_tokens": 100000, "output_tokens": 5000, "cache_creation_input_tokens": 20000, "cache_read_input_tokens": 105000}}}"#,
        );
        assert_eq!(context_tokens(&detailed), Some(230_000.0));
    }

    #[test]
    fn context_tokens_is_none_without_context_window() {
        assert_eq!(context_tokens(&status("{}")), None);
    }

    #[test]
    fn context_part_is_hidden_at_or_below_half() {
        assert_eq!(context_part(200_000.0, 400_000.0), None);
        assert_eq!(context_part(100_000.0, 400_000.0), None);
    }

    #[test]
    fn context_part_shows_thousands_above_half() {
        assert_eq!(
            context_part(230_999.0, 400_000.0),
            Some("ctx:230k".to_string())
        );
    }
}
