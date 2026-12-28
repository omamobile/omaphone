#!/usr/bin/env bash
# The tests that drive the real windows (src/ui_tests.rs): each in its own
# process, with a headless Weston, a private bus and fictional demo data.
# Run it in a container or a throwaway VM, never on your desktop: it
# refuses inside a desktop session unless OMAPHONE_UI_TESTS=1 says the
# machine is one of those. A name (or part of one) runs only those tests.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${OMAPHONE_UI_TESTS:-}" != 1 ] && [ -n "${WAYLAND_DISPLAY:-}${DISPLAY:-}" ]; then
  echo "ui-tests: this is a desktop session; run it in a container or VM" >&2
  echo "(there, OMAPHONE_UI_TESTS=1 skips this check)" >&2
  exit 1
fi
for tool in weston dbus-run-session; do
  command -v "$tool" >/dev/null || { echo "ui-tests: needs $tool" >&2; exit 1; }
done

cargo build --locked --example demo-data
cargo test --locked --no-run
tests=$(cargo test --locked --quiet -- --ignored --list 2>/dev/null \
  | sed -n 's/^\(ui_tests::.*\): test$/\1/p' | grep -F -- "${1:-}" || true)
[ -n "$tests" ] || { echo "ui-tests: no such test" >&2; exit 1; }

dir=$(mktemp -d)
weston_pid=
cleanup() {
  [ -z "$weston_pid" ] || kill "$weston_pid" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$dir"
}
trap cleanup EXIT
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
unset DISPLAY WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
export XDG_RUNTIME_DIR=$dir/run HOME=$dir/home XDG_CONFIG_HOME=$dir/config
export LANG=C.UTF-8 TZ=UTC OMATEL_REGION=US GSK_RENDERER=cairo GDK_BACKEND=wayland
export OMAPHONE_UI_TESTS=1
# No system bus: the lock state of this machine must not count.
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$dir/no-system-bus
mkdir -m 700 "$XDG_RUNTIME_DIR" "$HOME"
weston --backend=headless --width=1280 --height=800 --socket=ui-tests \
  --idle-time=0 >"$dir/weston.log" 2>&1 &
weston_pid=$!
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/ui-tests" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=ui-tests

failed=0
for t in $tests; do
  export XDG_DATA_HOME=$dir/data-$t
  mkdir "$XDG_DATA_HOME"
  target/debug/examples/demo-data "$XDG_DATA_HOME" >/dev/null
  if timeout 60 dbus-run-session -- \
    cargo test --locked --quiet -- --ignored --exact "$t" >"$dir/out" 2>&1; then
    echo "ok      ${t#ui_tests::}"
  else
    echo "FAILED  ${t#ui_tests::}"
    cat "$dir/out"
    failed=1
  fi
done
[ "$failed" = 0 ] && echo "UI TESTS PASS ($(wc -w <<<"$tests"))"
exit "$failed"
