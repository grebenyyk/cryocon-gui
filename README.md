# <img src="assets/icon-1024.png" width="42" alt=""> cryocon-gui

A macOS GUI for the **Cryo-con**/**PHYSIKE** 22C cryogenic temperature
controller, speaking its ASCII command protocol over TCP (port 5000).

![cryocon-gui main window: live readout, temperature and heater-power
charts with crosshair readout, schedule editor, console](docs/screenshot.png)

Features:
- connect / auto-reconnect, live readout (temperature, setpoint, heater power).
  The link only counts as **connected** once the instrument has answered
  `*IDN?` — a bare TCP accept never does. Every failed attempt is reported
  with the reason and the check that tells the cases apart (unreachable →
  no `192.168.1.x` address on Ethernet / VPN on; accepted-but-silent → a
  proxy answered instead, or the 22C's single TCP session is still held by
  a previous client → power-cycle it). A link that stops answering
  mid-session is dropped within ~3 s and said so — never a green lamp over
  empty polls.
- one reading per second (measured from the start of the previous one, so
  a slow instrument does not stretch the cadence), and while connected the
  app asks macOS not to throttle it (a "user-initiated activity"): with
  the window covered, the system used to suspend its timers — "App Nap" —
  while sampling went on unseen.
- live charts (T + setpoint; heater power) — all panels drag-resizable;
  an optional **link x-axes** keeps both charts on the same time range
- **the planned ramp**: while a ramp is under way the app shows where the
  temperature *should* be now if the instrument kept the rate that was
  asked for — a dashed line in the chart and `planned now` /
  `… behind the plan` in the live panel. The controller itself only
  reports the final target. The plan is dropped when control goes off or
  the setpoint is changed elsewhere.
- schedule editor & runner with the same grammar as `cryocon.sh`
  (`control / stop / set / rate / wait / stable / log`)
- quick-ramp panels: "go to T in N minutes" (rate derived from the live
  temperature) and "go to T at R K/min"
- **ramp scale** (a setting, remembered between launches): this unit's
  firmware ramps at ×0.84 of the commanded rate — the same heating and
  cooling, at 2.9–6 K/min, from 80 to 340 K, in every ramp ever logged
  (seven of them, all within 0.841–0.849). The app divides the commanded
  rates by it, so ramps actually move at the K/min you write — in
  schedules and in the quick-ramp panels, in both directions — while the
  *planned* line keeps the rate as written. Nothing is measured before a
  run: the short calibration leg it used to run is itself a ramp, and the
  first minutes of any ramp are a transient (a dip and a catch-up from a
  plateau, ringing from base temperature), so it fitted the transient and
  came out wrong. A `measure…` button runs that leg on request only — now
  waiting two minutes for the slope to settle first — for the day the
  controller or its firmware changes.
- the left panel scrolls (its scroll bar is always visible): it is taller
  than the default window
- CSV logging compatible with the bash toolchain (`match_temps.py`,
  `plot_ramp.py`); schedule runs, quick ramps and measurements all land
  in the same log. Every reading is stamped with the moment it was taken,
  never with the moment the row happens to be written.
- keyboard: `Return` applies the manual setpoint and fires the quick-ramp
  panels, `⌘Return` runs the schedule from the editor; in every dialog
  `Return` accepts the primary action (confirm jump, calibrate & run, …)
  and `Esc` cancels
- one-click end-of-day warm-up: engages control, heats to room temperature
  at full heater power and holds there for sample removal (STOP ALL closes
  the day)

Developed and tested against `mock_cryocon.py`, an offline simulator of
the instrument — including its firmware's ~0.84× rate behavior.

## Companion scripts (`scripts/`)

The GUI grew out of a bash toolchain; both share the same schedule grammar
and the same CSV log format, so they stay interchangeable:

| script | purpose |
|---|---|
| `cryocon.sh` | headless schedule runner — the GUI's sibling; ideal for overnight runs (`./cryocon.sh schedule.txt`) |
| `mock_cryocon.py` | offline simulator of the 22C (web + command port, RampP ramp engine incl. the ~0.84× firmware quirk, data log) — run it, then connect the GUI to `127.0.0.1:15000` |
| `plot_ramp.py` | plot temperature vs time from any cryocon CSV log (safe on a file still being written) |
| `match_temps.py` | assign interpolated temperatures to spectra by timestamp (joins a cryocon log with a spectra manifest CSV) |
| `read_dlog.py` | read the controller's *own* data log (`DLOG?`) into a CSV — readings taken by the instrument with no computer attached, e.g. to compare a ramp with and without the app polling (`python3 scripts/read_dlog.py [host[:port]] [-o out.csv]`; disconnect the GUI first) |
| `probe_cryocon.sh` | read-only first-contact checklist: pages, command port, control/OTD/line-freq/max-setpoint queries (`./probe_cryocon.sh [host] [tcp-port]`) |
| `make_icon.swift` | regenerate the app icon (snowflake + temperature trace, vector CoreGraphics) → `assets/AppIcon.icns` (`swift scripts/make_icon.swift`) |

## First launch from the DMG

The app is not signed with an Apple Developer ID, so Gatekeeper will
complain on first open. This can be fixed by removing the quarantine flag in Terminal:

  ```sh
  xattr -dr com.apple.quarantine /Applications/cryocon-gui.app
  ```

## Build yourself

```sh
cargo run --release          # native target
./build-universal.sh         # universal (arm64 + x86_64) binary in dist/
./package-dmg.sh             # .app bundle in a DMG (dist/*-universal.dmg)
```

## References & acknowledgements

Command syntax and instrument facts came from three kinds of sources:

- **Cryo-con official documentation** (copies in [`docs/`](docs/)):
  the [Model 22C User's Guide](docs/model-22c-users-guide.pdf) (the full
  manual: front-panel menus, control types, temperature ramping, remote
  command summary), the [Model 22C brochure](docs/model-22c-brochure.pdf),
  and the
  [AB015 *Remote Programming Guide*](docs/ab015-remote-programming-guide.pdf)
  (the SCPI/LOOP-command language, common to all Cryo-con instruments).
- **[bicarlsen/cryocon-22c-controller](https://github.com/bicarlsen/cryocon-22c-controller)**
  — an existing Python/easy-scpi driver for the 22C; its source was read to
  confirm the exact command spellings and the `\r\n` line protocol used here.
- **The instrument itself** — all commands used by this app were verified
  against a real 22C (firmware 3.39F); notably `LOOP n:RATE` (not in the
  manual's short list) was found empirically.
