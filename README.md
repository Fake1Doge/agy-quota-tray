# agy-quota-tray

A lightweight Windows system tray utility written in Rust that monitors your Google Antigravity (`agy`) remaining quotas via a ring + liquid-fill circle tray icon.

## Features

- **Ring + Liquid-Fill Circle Tray Icon (`64×64` anti-aliased via `tiny-skia`)**
  - **Outer ring:** Weekly remaining quota (clockwise draining arc)
  - **Inner solid circle:** 5-hour remaining quota (horizontal liquid level draining top → bottom)
  - **Color thresholds:** Green (`> 50%`), Amber (`20–50%`), Red (`< 20%`), muted track for empty region, dimmed when stale
- **Zero-dependency Native Win32 UI**
  - Hover tooltip with exact 5-hour & weekly remaining `%` and reset countdowns
  - Left-click opens a frameless, DPI-aware, always-on-top popup card matching Windows light/dark mode (dismisses on click-outside or `Esc`)
  - Right-click context menu with **Refresh** and **Quit**
- **Official `agy` CLI Integration**
  - Polls `agy usage --json` every 60 seconds with `CREATE_NO_WINDOW` (no console flash)
  - Tracks the Gemini models group (falling back to the first available group)
  - Preserves last known values on failure with `60s → 120s → 300s` backoff
- **Tiny Footprint**
  - Single standalone `.exe` (~1 MB release build, ~2.5 MB private RAM, 0% idle CPU)

## Requirements

- Windows 10 / 11
- [Antigravity CLI (`agy`)](https://antigravity.google/) installed and signed in (`irm https://antigravity.google/cli/install.ps1 | iex`)
- Rust toolchain (to build from source)

## Build & Run

```powershell
cargo build --release
.\target\release\agy-quota-tray.exe
```

### Preview Mode (`--demo`)

Test the tray icon, tooltip, and popup card with mock values without querying `agy`:

```powershell
.\target\release\agy-quota-tray.exe --demo
.\target\release\agy-quota-tray.exe --demo 15 45 --stale
```

### Optional Auto-Start on Login

Place a shortcut to `target\release\agy-quota-tray.exe` in `shell:startup`.
