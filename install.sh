#!/usr/bin/env bash
# One-step install of the IF-follow paper-trading system on a Linux server.
#   git clone https://github.com/SuggarCoder/ashare-trading.git && cd ashare-trading && bash install.sh
# Options (environment):  IF_PORT=8088   page port
#                         SKIP_CATCHUP=1 do not fill the trading days since the seed now (the nightly job does it too)
#                         NO_SYSTEMD=1   start with nohup instead of systemd
# Safe to run again: existing data, accounts and settings are kept; the program is rebuilt and restarted.
set -euo pipefail
cd "$(dirname "$0")"; ROOT=$(pwd); export IF_HOME="$ROOT"
SUDO=""; [ "$(id -u)" -ne 0 ] && SUDO="sudo"
say() { printf '\n== %s\n' "$*"; }

say "1/8 build tools"
if ! command -v cc >/dev/null && ! command -v gcc >/dev/null; then
  echo "no C compiler (needed for the bundled SQLite): installing one"
  if command -v apt-get >/dev/null; then $SUDO apt-get update -qq || true; $SUDO apt-get install -y -qq build-essential curl ca-certificates
  elif command -v dnf >/dev/null; then $SUDO dnf install -y gcc make curl
  elif command -v yum >/dev/null; then $SUDO yum install -y gcc make curl
  else echo "install a C compiler (gcc) and run this again"; exit 1; fi
fi
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! command -v cargo >/dev/null; then
  echo "no Rust toolchain: installing rustup (stable, minimal profile) for user $(id -un)"
  command -v curl >/dev/null || { echo "curl is needed to fetch rustup"; exit 1; }
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  . "$HOME/.cargo/env"
fi
cargo --version

say "2/8 build (a few minutes the first time)"
cargo build --release --locked
mkdir -p bin data www run
install -m 755 target/release/if-follow bin/if-follow.new && mv -f bin/if-follow.new bin/if-follow
B="$ROOT/bin/if-follow"; "$B" version

say "3/8 settings"
[ -f .env ] || cp .env.example .env
PORT=${IF_PORT:-$(grep -E '^IF_PORT=' .env | tail -1 | cut -d= -f2)}; PORT=${PORT:-8088}
echo "page port $PORT"

say "4/8 self-test (47 simulated checks, no network)"
"$B" selftest | tail -1 | grep -q 'all passed' || { "$B" selftest | grep -v '^PASS' || true; echo "self-test FAILED, nothing was started"; exit 1; }
echo "all passed"

say "5/8 stock panel (13.5 million rows, about a minute the first time)"
"$B" load-panel

say "6/8 signal state (scales, threshold history, index level) and the days since the seed"
"$B" init-state
"$B" catchup-futures || echo "WARNING: futures catch-up failed; the scales use the days in the seed"
if [ "${SKIP_CATCHUP:-0}" = 1 ]; then echo "stock days since the seed: skipped (SKIP_CATCHUP=1)"; else
  "$B" catchup-panel || echo "WARNING: could not fill every stock day since the seed; the nightly job tries again. The first list is built from the data on hand."
fi

say "7/8 first stock list"
"$B" nightly --stored | tail -21 || echo "WARNING: no list yet; the nightly job will try again after the close"

say "8/8 service"
if [ "${NO_SYSTEMD:-0}" != 1 ] && command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then
  sed -e "s#@ROOT@#$ROOT#g" -e "s#@USER@#$(id -un)#g" deploy/if-follow.service.tmpl | $SUDO tee /etc/systemd/system/if-follow.service >/dev/null
  if [ -f /etc/systemd/system/if-follow-web.service ]; then $SUDO systemctl disable --now if-follow-web 2>/dev/null || true; $SUDO rm -f /etc/systemd/system/if-follow-web.service; fi
  $SUDO systemctl daemon-reload; $SUDO systemctl enable -q if-follow; $SUDO systemctl restart if-follow; sleep 4
  systemctl is-active if-follow || true
  echo "logs: journalctl -u if-follow -f"
else
  [ -f run/daemon.pid ] && kill "$(cat run/daemon.pid)" 2>/dev/null || true
  IF_PORT="$PORT" nohup "$B" daemon >> run/daemon.log 2>&1 & echo $! > run/daemon.pid
  sleep 4; echo "started with nohup (no systemd): log in run/daemon.log, it will NOT come back after a reboot"
fi

say "status"
"$B" status || true
echo
echo "page: http://$(hostname -I 2>/dev/null | awk '{print $1}'):$PORT/"
