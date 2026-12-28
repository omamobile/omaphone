# Developing omaphone

## Build

```
bin/build        # cargo build --release --locked --bin omaphone
bin/install      # build and install the package (pkgbuild/PKGBUILD)
```

You need Rust, pkgconf, gtk4 (4.14 or later), libadwaita (1.5 or later)
and sqlite with their headers. omatel's crates come from git, at the tag
named in `Cargo.toml`, pinned in `Cargo.lock`.

## Cross-compile for the phone

`bin/cross` is omacam's (and omatel's) cross-compiler setup: the
`omacam-cross:1` Docker image and omacam's aarch64 sysroot when there is
one.

```
bin/cross sysroot     # only without omacam's sysroot
bin/cross build       # target/aarch64-unknown-linux-gnu/release/omaphone
bin/cross package     # pkgbuild/omaphone-<version>-1-aarch64.pkg.tar.zst
```

## Tests

- `scripts/check.sh`: US spelling, rustfmt, clippy `-D warnings`, the unit
  tests (the tel: link parser, time and duration text, call status and outcome icons, the script parser).
- `scripts/ui-tests.sh`: the tests that drive the real windows
  (`src/ui_tests.rs`), against a stand-in for the agent on a private bus:
  closing the car window during a call, incoming calls, errors, the lock,
  the dialpads and the in-call keypad. It runs a headless Weston, so run it
  in a container or a throwaway VM, never on your desktop.
  `OMAPHONE_UI_TESTS=1 scripts/check.sh` includes them; without that,
  `check.sh` says it skipped them.
- `scripts/ui-shots.sh`: every page at 456x900 in a headless Weston inside
  a container (never on your desktop), on fictional demo data
  (`examples/demo-data.rs`), without the agent, into
  `target/ui-shots/omaphone/`. `scripts/ui-shots-car.sh` captures the
  car window at 800x480 and 1280x720 into the same directory (`car-*.png`).
- The agent, its D-Bus API and the whole chain down to the modem are
  tested in omatel. Its `scripts/ui-shots-live.sh` runs both apps, from
  checkouts next to omatel, with the agent and a scripted ModemManager.

The app takes a `--script` for screenshots; the steps are listed at the
top of `src/script.rs`.

## The car window and the lock

A session lock covers the phone's screen, but the car window can be on a
display that stays visible, so it hides private things itself. `src/lock.rs`
polls the lock twice a second while the car window is open:

- **Hyprland** (`j/locked` on its request socket) is what counts on
  Omamobile, as in omamobile-sensors: it enforces the lock, and Omarchy's
  lock doesn't set logind's hint. One locked compositor is enough, and a
  late or unclear answer means locked.
- logind's `LockedHint` and `org.freedesktop.ScreenSaver`, which
  omatel-agent reads, can also say locked.
- Without Hyprland and without a hint (another desktop), it is unlocked.

The window starts out locked until the first answer. To see the locked pages
without locking anything, use the script steps `lock` and `unlock`.
