#!/usr/bin/env bash
# The car window's test (src/app/car/tests.rs) at both car screen sizes, in
# a headless Weston: opening, Read Aloud, voice replies and the lock, with
# stand-ins for the agent, voxtype, spd-say and Hyprland. Writes
# target/ui-shots/omamessages/1[4-8]-car-*.png. Runs in the container of
# scripts/ui-shots.sh; --here runs it on this machine, for CI and VMs
# that have no desktop to disturb.
set -euo pipefail
cd "$(dirname "$0")/.."
name=app::car::tests::the_car_window

run_sizes() {
  local bin=$1 out=$2 size dir weston ok
  for size in 800x480 1280x720; do
    dir=$(mktemp -d)
    ok=0
    (
      unset DISPLAY
      export XDG_RUNTIME_DIR=$dir/rt HOME=$dir/home XDG_DATA_HOME=$dir/data XDG_CONFIG_HOME=$dir/config
      export LANG=C.UTF-8 OMATEL_REGION=US TZ=UTC GDK_BACKEND=wayland GSK_RENDERER=cairo
      export WAYLAND_DISPLAY=wayland-9 OMAMESSAGES_UI_TEST=1 OMAMESSAGES_SHOTS=$out OMAMESSAGES_SHOT_SIZE=$size
      mkdir -m 700 -p "$XDG_RUNTIME_DIR" "$HOME"
      weston --backend=headless --shell=kiosk --width="${size%x*}" --height="${size#*x}" \
        --socket=wayland-9 --idle-time=0 >"$dir/weston.log" 2>&1 &
      weston=$!
      trap 'kill "$weston"' EXIT
      for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/wayland-9" ] && break; sleep 0.1; done
      echo "== $size"
      timeout 120 dbus-run-session -- "$bin" --ignored --exact "$name" --nocapture
    ) || ok=$?
    rm -rf "$dir"
    [ "$ok" = 0 ] || return "$ok"
  done
}

if [ "${1:-}" = --inside ]; then
  run_sizes /test-bin /out
  exit
fi

bin=$(cargo test --locked --no-run --bin omamessages 2>&1 | sed -n 's/.*Executable.*(\(.*\))$/\1/p')
[ -n "$bin" ] || { echo "the tests don't build: run cargo test" >&2; exit 1; }
out=target/ui-shots/omamessages
mkdir -p "$out"
if [ "${1:-}" = --here ]; then
  run_sizes "$PWD/$bin" "$PWD/$out"
  exit
fi
IMAGE=omacam-uitest:2
docker image inspect "$IMAGE" >/dev/null 2>&1 || { echo "run scripts/ui-shots.sh first: it builds $IMAGE" >&2; exit 1; }
passwd=$(mktemp); trap 'rm -f "$passwd"' EXIT
printf 'root:x:0:0::/root:/bin/bash\nuser:x:%s:%s::/tmp/home:/bin/bash\n' "$(id -u)" "$(id -g)" >"$passwd"
chmod 644 "$passwd"
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD/$bin:/test-bin:ro" -v "$PWD/scripts/car-ui-test.sh:/car-ui-test/scripts/run.sh:ro" \
  -v "$passwd:/etc/passwd:ro" -v "$PWD/$out:/out" "$IMAGE" bash /car-ui-test/scripts/run.sh --inside
