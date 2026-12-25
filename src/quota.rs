use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, Utc};
use serde::Deserialize;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_NORMAL_SECS: u64 = 60;
const POLL_BACKOFF_1_SECS: u64 = 120;
const POLL_BACKOFF_MAX_SECS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaBucket {
    pub remaining_pct: f32,
    pub reset_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaData {
    pub group_label: String,
    pub five_hour: Option<QuotaBucket>,
    pub weekly: Option<QuotaBucket>,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct QuotaSnapshot {
    pub data: Option<QuotaData>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub next_retry_secs: u64,
    pub loading: bool,
}

impl QuotaSnapshot {
    pub fn initial_loading() -> Self {
        Self {
            data: None,
            stale: false,
            last_error: None,
            next_retry_secs: POLL_NORMAL_SECS,
            loading: true,
        }
    }

    pub fn demo(five_hour_pct: f32, weekly_pct: f32, stale: bool) -> Self {
        let now = Utc::now();
        Self {
            data: Some(QuotaData {
                group_label: "Gemini".to_string(),
                five_hour: Some(QuotaBucket {
                    remaining_pct: five_hour_pct.clamp(0.0, 100.0),
                    reset_at: Some(now + ChronoDuration::minutes(134)),
                }),
                weekly: Some(QuotaBucket {
                    remaining_pct: weekly_pct.clamp(0.0, 100.0),
                    reset_at: Some(now + ChronoDuration::hours(77)),
                }),
                fetched_at: now,
            }),
            stale,
            last_error: stale.then(|| "Demo stale mode".to_string()),
            next_retry_secs: if stale {
                POLL_BACKOFF_1_SECS
            } else {
                POLL_NORMAL_SECS
            },
            loading: false,
        }
    }
}

pub enum PollCmd {
    Refresh,
    Shutdown,
}

/// Returns the delay in seconds before the next poll based on consecutive failures:
/// normal = `60s`, 1st failure = `120s`, 2nd+ failures = `300s`.
pub fn next_backoff_secs(consecutive_failures: u32) -> u64 {
    match consecutive_failures {
        0 => POLL_NORMAL_SECS,
        1 => POLL_BACKOFF_1_SECS,
        _ => POLL_BACKOFF_MAX_SECS,
    }
}

/// Starts the background polling thread. Immediately performs an initial fetch,
/// then waits for the scheduled interval or an explicit `PollCmd`.
pub fn spawn_poller<F>(on_update: F) -> (Sender<PollCmd>, thread::JoinHandle<()>)
where
    F: Fn(QuotaSnapshot) + Send + 'static,
{
    let (cmd_tx, cmd_rx): (Sender<PollCmd>, Receiver<PollCmd>) = mpsc::channel();

    let handle = thread::Builder::new()
        .name("agy-quota-poller".to_string())
        .spawn(move || {
            let mut last_data: Option<QuotaData> = None;
            let mut consecutive_failures: u32 = 0;

            loop {
                match fetch_quota() {
                    Ok(data) => {
                        consecutive_failures = 0;
                        last_data = Some(data.clone());
                        let delay = next_backoff_secs(consecutive_failures);
                        on_update(QuotaSnapshot {
                            data: Some(data),
                            stale: false,
                            last_error: None,
                            next_retry_secs: delay,
                            loading: false,
                        });
                    }
                    Err(err) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        let delay = next_backoff_secs(consecutive_failures);
                        on_update(QuotaSnapshot {
                            data: last_data.clone(),
                            stale: true,
                            last_error: Some(err),
                            next_retry_secs: delay,
                            loading: false,
                        });
                    }
                }

                let wait = Duration::from_secs(next_backoff_secs(consecutive_failures));
                match cmd_rx.recv_timeout(wait) {
                    Ok(PollCmd::Refresh) => continue,
                    Ok(PollCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => continue,
                }
            }
        })
        .expect("failed to spawn quota poller thread");

    (cmd_tx, handle)
}

/// Executes `agy usage --json` without creating a console window and parses
/// the Gemini model group's 5-hour and weekly quotas.
pub fn fetch_quota() -> Result<QuotaData, String> {
    let output = run_agy_usage_json()?;
    parse_agy_usage_json(&output, Utc::now())
}

fn candidate_agy_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("agy")];

    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_app_data);
        paths.push(base.join("agy").join("bin").join("agy.exe"));
        paths.push(base.join("Programs").join("agy").join("agy.exe"));
    }

    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        let base = PathBuf::from(user_profile);
        paths.push(base.join(".local").join("bin").join("agy.exe"));
        paths.push(base.join("bin").join("agy.exe"));
    }

    if let Some(app_data) = std::env::var_os("APPDATA") {
        paths.push(
            PathBuf::from(app_data)
                .join("Antigravity")
                .join("bin")
                .join("agy.exe"),
        );
    }

    paths
}

fn run_agy_usage_json() -> Result<String, String> {
    let mut last_not_found = false;

    for candidate in candidate_agy_paths() {
        let is_bare_name = candidate.as_os_str() == "agy";
        if !is_bare_name && !candidate.is_file() {
            continue;
        }

        let spawn_result = Command::new(&candidate)
            .args(["usage", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();

        let mut child = match spawn_result {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                last_not_found = true;
                continue;
            }
            Err(err) => {
                return Err(format!("Failed to launch agy: {}", single_line(&err.to_string())));
            }
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        let stdout_handle = thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut pipe) = stdout_pipe.take() {
                let _ = pipe.read_to_string(&mut buf);
            }
            buf
        });
        let stderr_handle = thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut pipe) = stderr_pipe.take() {
                let _ = pipe.read_to_string(&mut buf);
            }
            buf
        });

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if start.elapsed() >= CLI_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err("agy usage timed out".to_string());
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("agy wait error: {}", single_line(&err.to_string())));
                }
            }
        };

        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();

        if !status.success() {
            let detail = if !stderr.trim().is_empty() {
                single_line(&stderr)
            } else if !stdout.trim().is_empty() {
                single_line(&stdout)
            } else {
                format!("exit code {:?}", status.code())
            };
            return Err(format!("agy error: {detail}"));
        }

        return Ok(stdout);
    }

    if last_not_found {
        Err("agy CLI not found on PATH".to_string())
    } else {
        Err("agy CLI not installed".to_string())
    }
}

#[derive(Deserialize)]
struct AgyOutput {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    command: Option<AgyCommand>,
    #[serde(default)]
    data: Option<AgyUsageData>,
    #[serde(default)]
    groups: Option<Vec<AgyGroup>>,
}

#[derive(Deserialize)]
struct AgyCommand {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    data: Option<AgyUsageData>,
}

#[derive(Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyGroup>,
}

#[derive(Deserialize)]
struct AgyGroup {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<AgyBucket>,
}

#[derive(Deserialize)]
struct AgyBucket {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    window: Option<String>,
    #[serde(default, alias = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(default, alias = "resetTime")]
    reset_time: Option<String>,
}

/// Parses the JSON output of `agy usage --json`.
///
/// Selects the Gemini models group (case-insensitive match on `id`, `name`, or
/// `description`), falling back to the first available group.
pub fn parse_agy_usage_json(raw: &str, fetched_at: DateTime<Utc>) -> Result<QuotaData, String> {
    let parsed: AgyOutput = serde_json::from_str(raw.trim())
        .map_err(|e| format!("Invalid agy JSON: {}", single_line(&e.to_string())))?;

    if let Some(status) = parsed
        .status
        .as_deref()
        .or_else(|| parsed.command.as_ref().and_then(|c| c.status.as_deref()))
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        return Err(format!("agy returned status {status}"));
    }

    let groups = parsed
        .command
        .and_then(|c| c.data)
        .map(|d| d.groups)
        .or_else(|| parsed.data.map(|d| d.groups))
        .or(parsed.groups)
        .unwrap_or_default();

    if groups.is_empty() {
        return Err("No quota groups in agy output".to_string());
    }

    let selected = groups
        .iter()
        .find(|g| {
            let id = g.id.as_deref().unwrap_or("");
            let name = g.name.as_deref().unwrap_or("");
            let desc = g.description.as_deref().unwrap_or("");
            id.to_ascii_lowercase().contains("gemini")
                || name.to_ascii_lowercase().contains("gemini")
                || desc.to_ascii_lowercase().contains("gemini")
        })
        .unwrap_or(&groups[0]);

    let group_label = format_group_label(selected);
    let mut five_hour: Option<QuotaBucket> = None;
    let mut weekly: Option<QuotaBucket> = None;

    for bucket in &selected.buckets {
        let Some(fraction) = bucket.remaining_fraction else {
            continue;
        };
        let remaining_pct = (fraction * 100.0).clamp(0.0, 100.0) as f32;
        let reset_at = parse_reset_time(bucket.reset_time.as_deref());
        let parsed_bucket = QuotaBucket {
            remaining_pct,
            reset_at,
        };

        if is_five_hour_bucket(bucket) && five_hour.is_none() {
            five_hour = Some(parsed_bucket);
        } else if is_weekly_bucket(bucket) && weekly.is_none() {
            weekly = Some(parsed_bucket);
        }
    }

    if five_hour.is_none() && weekly.is_none() {
        return Err("No 5h/weekly quota buckets found".to_string());
    }

    Ok(QuotaData {
        group_label,
        five_hour,
        weekly,
        fetched_at,
    })
}

fn format_group_label(group: &AgyGroup) -> String {
    let raw_name = group
        .name
        .as_deref()
        .or(group.id.as_deref())
        .unwrap_or("Quota")
        .trim();
    if raw_name.to_ascii_lowercase().contains("gemini") {
        "Gemini".to_string()
    } else if raw_name.len() > 18 {
        raw_name.chars().take(18).collect()
    } else {
        raw_name.to_string()
    }
}

fn is_five_hour_bucket(bucket: &AgyBucket) -> bool {
    let window = bucket.window.as_deref().unwrap_or("").to_ascii_lowercase();
    let id = bucket.id.as_deref().unwrap_or("").to_ascii_lowercase();
    let name = bucket.name.as_deref().unwrap_or("").to_ascii_lowercase();

    window == "5h"
        || window.contains("5 hour")
        || window.contains("five hour")
        || id.contains("5h")
        || name.contains("five hour")
        || name.contains("5-hour")
        || name.contains("5 hour")
}

fn is_weekly_bucket(bucket: &AgyBucket) -> bool {
    let window = bucket.window.as_deref().unwrap_or("").to_ascii_lowercase();
    let id = bucket.id.as_deref().unwrap_or("").to_ascii_lowercase();
    let name = bucket.name.as_deref().unwrap_or("").to_ascii_lowercase();

    window == "weekly"
        || window.contains("week")
        || window.contains("7 day")
        || window == "7d"
        || id.contains("weekly")
        || id.contains("7d")
        || name.contains("weekly")
}

fn parse_reset_time(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc);
    if dt.year() <= 1971 {
        return None;
    }
    Some(dt)
}

/// Formats a reset countdown such as `"3d 5h"`, `"2h 14m"`, `"42m"`, `"<1m"`, or `"soon"`.
pub fn format_countdown(reset_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = reset_at.signed_duration_since(now);
    let total_secs = delta.num_seconds();
    if total_secs <= 0 {
        return "soon".to_string();
    }
    if total_secs < 60 {
        return "<1m".to_string();
    }

    let total_mins = total_secs / 60;
    let days = total_mins / (60 * 24);
    let hours = (total_mins / 60) % 24;
    let mins = total_mins % 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Formats a retry interval such as `"1m"`, `"2m"`, or `"5m"`.
pub fn format_duration_short(secs: u64) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Formats an absolute local reset time such as `"Today 3:45 PM"`, `"Tomorrow 3:45 PM"`,
/// or `"Mon 3:45 PM"`.
pub fn format_reset_clock(reset_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let local_reset = reset_at.with_timezone(&Local);
    let local_now = now.with_timezone(&Local);
    let reset_date = local_reset.date_naive();
    let now_date = local_now.date_naive();
    let time_str = format_12h_time(local_reset);

    if reset_date == now_date {
        format!("Today {time_str}")
    } else if reset_date == now_date + ChronoDuration::days(1) {
        format!("Tomorrow {time_str}")
    } else {
        format!("{} {time_str}", local_reset.format("%a"))
    }
}

fn format_12h_time(dt: DateTime<Local>) -> String {
    dt.format("%-I:%M %p").to_string()
}

fn single_line(s: &str) -> String {
    let cleaned = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > 80 {
        let mut out: String = cleaned.chars().take(77).collect();
        out.push_str("...");
        out
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Models within this group: Gemini Neon, Gemini Carbon, Gemini Hydrogen",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.590785026550293,
                                "reset_time": "2026-12-29T02:02:16Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.9840586185455322,
                                "reset_time": "2026-12-24T20:39:13Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Models within this group: Claude",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.4040363729,
                                "reset_time": "2026-12-28T03:51:02Z"
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 1
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_live_schema_and_prefers_gemini_group() {
        let now = DateTime::parse_from_rfc3339("2026-12-24T15:50:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let data = parse_agy_usage_json(SAMPLE_JSON, now).unwrap();
        assert_eq!(data.group_label, "Gemini");

        let weekly = data.weekly.unwrap();
        assert!((weekly.remaining_pct - 59.0785).abs() < 0.01);
        assert!(weekly.reset_at.is_some());

        let five_hour = data.five_hour.unwrap();
        assert!((five_hour.remaining_pct - 98.4058).abs() < 0.01);
        assert!(five_hour.reset_at.is_some());
    }

    #[test]
    fn falls_back_to_first_group_and_handles_missing_and_epoch_reset() {
        let json = r#"{
            "status": "SUCCESS",
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Third Party",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.40,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "window": "5h",
                                    "remaining_fraction": 1
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let data = parse_agy_usage_json(json, Utc::now()).unwrap();
        assert_eq!(data.group_label, "Third Party");
        assert_eq!(data.weekly.unwrap().reset_at, None);
        assert_eq!(data.five_hour.as_ref().unwrap().reset_at, None);
        assert!((data.five_hour.unwrap().remaining_pct - 100.0).abs() < 0.001);
    }

    #[test]
    fn rejects_non_success_status() {
        let json = r#"{"status": "ERROR", "command": {"data": {"groups": []}}}"#;
        assert!(parse_agy_usage_json(json, Utc::now()).is_err());
    }

    #[test]
    fn backoff_progression_matches_spec() {
        assert_eq!(next_backoff_secs(0), 60);
        assert_eq!(next_backoff_secs(1), 120);
        assert_eq!(next_backoff_secs(2), 300);
        assert_eq!(next_backoff_secs(10), 300);
    }

    #[test]
    fn countdown_formatting_handles_edges() {
        let now = DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(format_countdown(now, now), "soon");
        assert_eq!(
            format_countdown(now - ChronoDuration::seconds(30), now),
            "soon"
        );
        assert_eq!(
            format_countdown(now + ChronoDuration::seconds(45), now),
            "<1m"
        );
        assert_eq!(
            format_countdown(now + ChronoDuration::minutes(42), now),
            "42m"
        );
        assert_eq!(
            format_countdown(now + ChronoDuration::minutes(134), now),
            "2h 14m"
        );
        assert_eq!(
            format_countdown(now + ChronoDuration::hours(77), now),
            "3d 5h"
        );
    }

    #[test]
    #[ignore = "runs against live installed agy CLI"]
    fn test_live_agy_cli() {
        let data = fetch_quota().expect("live agy usage fetch failed");
        println!("Live quota data: {data:#?}");
        assert!(data.five_hour.is_some() || data.weekly.is_some());
    }
}
