#!/usr/bin/env bash
# Stops and removes the services. Data (app/data/, www/) stays; delete the folder to remove everything.
cd "$(dirname "$0")"
SUDO=""; [ "$(id -u)" -ne 0 ] && SUDO="sudo"
if command -v systemctl >/dev/null && [ -f /etc/systemd/system/if-follow.service ]; then
  $SUDO systemctl disable --now if-follow if-follow-web; $SUDO rm -f /etc/systemd/system/if-follow.service /etc/systemd/system/if-follow-web.service; $SUDO systemctl daemon-reload
fi
for n in daemon web; do [ -f run/$n.pid ] && kill "$(cat run/$n.pid)" 2>/dev/null; rm -f run/$n.pid; done
echo "services removed; data kept in $(pwd)/app/data"
