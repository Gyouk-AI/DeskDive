# Linux Wayland and X11 Guide

On Linux, DeskDive detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `deskdive doctor --json` to inspect the active backend and fix commands.

## Wayland is now built into official Linux releases

Starting with `v0.4.0`, both Linux release archives (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, `GLIBC 2.39` baseline on Ubuntu 24.04) are compiled with `--features wayland`. If building from source, pass the feature flag explicitly:

```sh
cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive
```

## Session selection

In rare ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `deskdive mcp`), DeskDive follows the declared session automatically.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11, --session hybrid)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Hybrid mode (`--session hybrid`)

On Wayland desktops that also run XWayland (such as KDE Plasma), `--session x11` masks native Wayland windows as black during X11 root capture, while `--session wayland` is capture-only. Opt-in `--session hybrid` (requires `--features wayland`, a reachable `WAYLAND_DISPLAY`, and a local XWayland `DISPLAY`) pairs native Wayland screen capture (e.g. KWin `ScreenShot2`) with XWayland `XTEST` input injection and the native Wayland overlay. Pointer injection projects Wayland physical capture pixels onto the compositor's `xdg-output` logical layout (falling back to X11 RANDR), while `QueryPointer` reads project X11 RANDR root coordinates back onto Wayland capture pixels. Unmatched multi-monitor connector IDs fail closed.

> **Safety boundary**: Hybrid mode reports Wayland safety boundaries fail-closed: `physical_input_monitoring` is `false` (`intervention: None`, because XWayland XI2 does not reliably observe physical input while a native Wayland window has focus), `active_window` returns `None`, `capture_exclusion` is `false`, and the native Wayland overlay keeps `Confirm` / ACP approval cards fail-closed (`Unavailable`). Input injection still goes through XWayland `XTEST`, so delivery to native Wayland surfaces depends on compositor XWayland permissions.

## Compositor matrix (`v0.4.0`)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback) | `wlr-layer-shell` Pill/Popover, 6 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## KDE Plasma registration

Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

Because current Wayland pointer backends do not expose physical input origin, `Confirm` and ACP permission cards return `Unavailable` on native Wayland (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.
