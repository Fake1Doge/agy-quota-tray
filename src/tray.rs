use chrono::{DateTime, Utc};
use tray_icon::menu::{Menu, MenuId, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::icon::{TRAY_ICON_SIZE, render_tray_icon_rgba};
use crate::quota::{QuotaBucket, QuotaSnapshot, format_countdown};

const MAX_TOOLTIP_UTF16: usize = 127;

pub struct TrayController {
    tray_icon: TrayIcon,
    refresh_id: MenuId,
    quit_id: MenuId,
}

impl TrayController {
    pub fn new(snapshot: &QuotaSnapshot) -> Result<Self, String> {
        let menu = Menu::new();
        let refresh_item = MenuItem::new("Refresh", true, None);
        let quit_item = MenuItem::new("Quit", true, None);
        let refresh_id = refresh_item.id().clone();
        let quit_id = quit_item.id().clone();

        menu.append(&refresh_item)
            .map_err(|e| format!("Failed to add Refresh menu item: {e}"))?;
        menu.append(&quit_item)
            .map_err(|e| format!("Failed to add Quit menu item: {e}"))?;

        let icon = build_icon(snapshot)?;
        let tooltip = format_tooltip(snapshot, Utc::now());

        let tray_icon = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| format!("Failed to create tray icon: {e}"))?;

        Ok(Self {
            tray_icon,
            refresh_id,
            quit_id,
        })
    }

    pub fn refresh_id(&self) -> &MenuId {
        &self.refresh_id
    }

    pub fn quit_id(&self) -> &MenuId {
        &self.quit_id
    }

    pub fn update(&self, snapshot: &QuotaSnapshot) {
        if let Ok(icon) = build_icon(snapshot) {
            let _ = self.tray_icon.set_icon(Some(icon));
        }
        let tooltip = format_tooltip(snapshot, Utc::now());
        let _ = self.tray_icon.set_tooltip(Some(tooltip));
    }
}

fn build_icon(snapshot: &QuotaSnapshot) -> Result<Icon, String> {
    let weekly_pct = snapshot
        .data
        .as_ref()
        .and_then(|d| d.weekly.as_ref())
        .map(|b| b.remaining_pct);
    let five_hour_pct = snapshot
        .data
        .as_ref()
        .and_then(|d| d.five_hour.as_ref())
        .map(|b| b.remaining_pct);

    let rgba = render_tray_icon_rgba(weekly_pct, five_hour_pct, snapshot.stale);
    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|e| format!("Failed to construct tray icon bitmap: {e}"))
}

/// Formats the hover tooltip while strictly respecting Windows' 127 UTF-16 code unit limit.
pub fn format_tooltip(snapshot: &QuotaSnapshot, now: DateTime<Utc>) -> String {
    let raw = match &snapshot.data {
        Some(data) => {
            let header = if snapshot.stale {
                "Antigravity Quota [Stale]".to_string()
            } else {
                format!("Antigravity Quota ({})", data.group_label)
            };
            let line_5h = format_bucket_line("5h", data.five_hour.as_ref(), now);
            let line_weekly = format_bucket_line("Weekly", data.weekly.as_ref(), now);
            format!("{header}\n{line_5h}\n{line_weekly}")
        }
        None if snapshot.loading => "Antigravity Quota\nLoading...".to_string(),
        None => {
            let err = snapshot
                .last_error
                .as_deref()
                .unwrap_or("Unable to fetch quota");
            format!("Antigravity Quota [Error]\n{err}")
        }
    };

    truncate_utf16(&raw, MAX_TOOLTIP_UTF16)
}

fn format_bucket_line(label: &str, bucket: Option<&QuotaBucket>, now: DateTime<Utc>) -> String {
    match bucket {
        Some(b) => {
            let pct = b.remaining_pct.round().clamp(0.0, 100.0);
            match b.reset_at {
                Some(dt) => format!("{label}: {pct:.0}% (resets in {})", format_countdown(dt, now)),
                None => format!("{label}: {pct:.0}% (ready)"),
            }
        }
        None => format!("{label}: N/A"),
    }
}

fn truncate_utf16(s: &str, max_units: usize) -> String {
    if s.encode_utf16().count() <= max_units {
        return s.to_string();
    }

    let ellipsis = "...";
    let budget = max_units.saturating_sub(ellipsis.len());
    let mut used = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let ch_units = ch.len_utf16();
        if used + ch_units > budget {
            break;
        }
        out.push(ch);
        used += ch_units;
    }
    out.push_str(ellipsis);
    out
}

#[cfg(test)]
mod tests {
    use chrono::Duration as ChronoDuration;

    use super::*;
    use crate::quota::QuotaData;

    #[test]
    fn tooltip_normal_contains_percentages_and_resets() {
        let now = DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let snapshot = QuotaSnapshot {
            data: Some(QuotaData {
                group_label: "Gemini".to_string(),
                five_hour: Some(QuotaBucket {
                    remaining_pct: 72.4,
                    reset_at: Some(now + ChronoDuration::minutes(134)),
                }),
                weekly: Some(QuotaBucket {
                    remaining_pct: 40.2,
                    reset_at: Some(now + ChronoDuration::hours(77)),
                }),
                fetched_at: now,
            }),
            stale: false,
            last_error: None,
            next_retry_secs: 60,
            loading: false,
        };

        let tip = format_tooltip(&snapshot, now);
        assert!(tip.encode_utf16().count() <= MAX_TOOLTIP_UTF16);
        assert_eq!(
            tip,
            "Antigravity Quota (Gemini)\n5h: 72% (resets in 2h 14m)\nWeekly: 40% (resets in 3d 5h)"
        );
    }

    #[test]
    fn tooltip_stale_and_ready_and_loading_states() {
        let now = Utc::now();
        let stale_snap = QuotaSnapshot {
            data: Some(QuotaData {
                group_label: "Gemini".to_string(),
                five_hour: Some(QuotaBucket {
                    remaining_pct: 100.0,
                    reset_at: None,
                }),
                weekly: None,
                fetched_at: now,
            }),
            stale: true,
            last_error: Some("timeout".to_string()),
            next_retry_secs: 120,
            loading: false,
        };

        let tip = format_tooltip(&stale_snap, now);
        assert!(tip.encode_utf16().count() <= MAX_TOOLTIP_UTF16);
        assert!(tip.contains("[Stale]"));
        assert!(tip.contains("5h: 100% (ready)"));
        assert!(tip.contains("Weekly: N/A"));

        let loading_tip = format_tooltip(&QuotaSnapshot::initial_loading(), now);
        assert_eq!(loading_tip, "Antigravity Quota\nLoading...");
    }

    #[test]
    fn tooltip_truncates_long_errors_to_win32_limit() {
        let snapshot = QuotaSnapshot {
            data: None,
            stale: true,
            last_error: Some("x".repeat(250)),
            next_retry_secs: 120,
            loading: false,
        };

        let tip = format_tooltip(&snapshot, Utc::now());
        assert_eq!(tip.encode_utf16().count(), MAX_TOOLTIP_UTF16);
        assert!(tip.ends_with("..."));
    }
}
