#!/usr/bin/env bash
# Stops and removes the service. Data (data/, www/) stays; delete the folder to remove everything.
cd "$(dirname "$0")"
SUDO=""; [ "$(id -u)" -ne 0 ] && SUDO="sudo"
if command -v systemctl >/dev/null && [ -f /etc/systemd/system/if-follow.service ]; then
  $SUDO systemctl disable --now if-follow; $SUDO rm -f /etc/systemd/system/if-follow.service; $SUDO systemctl daemon-reload
fi
[ -f run/daemon.pid ] && kill "$(cat run/daemon.pid)" 2>/dev/null; rm -f run/daemon.pid
echo "service removed; data kept in $(pwd)/data"
