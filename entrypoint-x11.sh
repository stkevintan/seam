#!/usr/bin/env bash
set -euo pipefail

export DISPLAY="${DISPLAY:-:99}"
SCREEN="${SEAM_SCREEN:-3840x2160x24}"

rm -f /tmp/.X99-lock /tmp/.X11-unix/X99 2>/dev/null || true

Xvfb "$DISPLAY" -screen 0 "$SCREEN" +extension Composite +extension DAMAGE +extension XTEST -ac -nolisten tcp &
XVFB_PID=$!

# Wait for Xvfb socket to appear
for _ in $(seq 1 50); do
  if [ -S "/tmp/.X11-unix/X${DISPLAY#:}" ]; then
    break
  fi
  sleep 0.1
done

# Launch initial Linux GUI applications if SEAM_APP_CMD is set, else default multi-window demo suite
if [ -n "${SEAM_APP_CMD:-}" ]; then
  bash -c "$SEAM_APP_CMD" &
else
  xterm -fa "DejaVu Sans Mono" -fs 13 -bg "#181c24" -fg "#e6edf3" -geometry 72x22+80+80 -T "Seam · Linux xterm" &
  xcalc -geometry 260x340+740+100 &
  xclock -digital -update 1 -face "DejaVu Sans:size=14" -bg "#1b2838" -fg "#7ee787" -geometry 320x64+740+480 &
fi

sleep 0.5
exec /usr/local/bin/seam-server --mode x11 --display "$DISPLAY" "$@"
