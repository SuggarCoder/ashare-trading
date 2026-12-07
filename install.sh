#!/usr/bin/env bash
# One-step install of the IF-follow paper-trading system on a Linux server.
#   git clone https://github.com/SuggarCoder/ashare-trading.git && cd ashare-trading && bash install.sh
# Options (environment):  IF_PORT=8088   page port          PYTHON=python3.11   interpreter to use
#                         SKIP_CATCHUP=1 do not fill the trading days since the seed now (about 12 requests a day; the nightly job does it too)
#                         NO_SYSTEMD=1   start with nohup instead of systemd
# Safe to run again: existing data, accounts and settings are kept.
set -euo pipefail
cd "$(dirname "$0")"; ROOT=$(pwd); PY=${PYTHON:-python3}
say() { printf '\n== %s\n' "$*"; }

say "1/8 Python"
command -v "$PY" >/dev/null || { echo "python3 not found. Debian/Ubuntu: sudo apt install -y python3 python3-venv"; exit 1; }
"$PY" - <<'P' || { echo "Python 3.9 or newer is required"; exit 1; }
import sys; print(sys.version.split()[0]); sys.exit(0 if sys.version_info >= (3, 9) else 1)
P
SUDO=""; [ "$(id -u)" -ne 0 ] && SUDO="sudo"
if [ ! -x .venv/bin/python ]; then
  if ! "$PY" -m venv .venv >/dev/null 2>&1; then
    rm -rf .venv
    command -v apt-get >/dev/null || { echo "could not create a virtual environment: install the venv module of your Python, then run this again"; exit 1; }
    echo "the venv module is missing: installing python3-venv with apt"
    $SUDO apt-get update -qq || true
    $SUDO apt-get install -y -qq python3-venv
    "$PY" -m venv .venv
  fi
fi
.venv/bin/python -m pip install -q --upgrade pip
.venv/bin/python -m pip install -q -r requirements.txt
V=.venv/bin/python

say "2/8 settings"
[ -f .env ] || cp .env.example .env
PORT=${IF_PORT:-$(grep -E '^IF_PORT=' .env | tail -1 | cut -d= -f2)}; PORT=${PORT:-8088}
mkdir -p app/data www run
echo "page port $PORT, backend $(grep -E '^DB_BACKEND=' .env | tail -1 | cut -d= -f2)"

say "3/8 self-test (47 simulated sessions, no network)"
(cd app && "$ROOT/$V" sim_test.py | tail -1 | grep -q 'all passed') || { echo "self-test FAILED, nothing was started"; exit 1; }
echo "all passed"

say "4/8 stock panel (13.5 million rows, one to three minutes the first time)"
(cd seed/panel && sha256sum -c --quiet SHA256SUMS) || { echo "seed files are damaged or incomplete (git clone interrupted?)"; exit 1; }
$V tools/load_panel.py

say "5/8 signal state (scales, threshold history, index level)"
$V tools/init_state.py
$V tools/catchup_futures.py || echo "WARNING: futures catch-up failed; the scales use the days in the seed"

say "6/8 days since the seed"
if [ "${SKIP_CATCHUP:-0}" = 1 ]; then echo "skipped (SKIP_CATCHUP=1)"; else
  $V tools/catchup_panel.py || echo "WARNING: could not fill every day since the seed; the nightly job tries again. The first list is built from the data on hand."
fi

say "7/8 first stock list"
(cd app && "$ROOT/$V" nightly.py --stored | tail -22) || echo "WARNING: no list yet; the nightly job will try again after the close"

say "8/8 services"
if [ "${NO_SYSTEMD:-0}" != 1 ] && command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then
  for u in if-follow if-follow-web; do
    sed -e "s#@ROOT@#$ROOT#g" -e "s#@USER@#$(id -un)#g" -e "s#@PORT@#$PORT#g" deploy/$u.service.tmpl | $SUDO tee /etc/systemd/system/$u.service >/dev/null
  done
  $SUDO systemctl daemon-reload; $SUDO systemctl enable -q if-follow if-follow-web; $SUDO systemctl restart if-follow if-follow-web; sleep 3
  systemctl is-active if-follow if-follow-web || true
  echo "logs: journalctl -u if-follow -f"
else
  for n in daemon web; do [ -f run/$n.pid ] && kill "$(cat run/$n.pid)" 2>/dev/null || true; done
  IF_WEB="$ROOT/www" PYTHONUNBUFFERED=1 nohup "$ROOT/$V" app/daemon.py >> run/daemon.log 2>&1 & echo $! > run/daemon.pid
  nohup "$ROOT/$V" -m http.server "$PORT" --bind 0.0.0.0 --directory "$ROOT/www" >> run/web.log 2>&1 & echo $! > run/web.pid
  sleep 3; echo "started with nohup (no systemd): logs in run/, it will NOT come back after a reboot"
fi

say "status"
$V tools/status.py || true
echo
echo "page: http://$(hostname -I 2>/dev/null | awk '{print $1}'):$PORT/"
