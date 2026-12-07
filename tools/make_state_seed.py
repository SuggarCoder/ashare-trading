#!/usr/bin/env python3
"""MAINTAINER tool, run on the research PC (needs pandas): writes seed/state_seed.json for a cold start of the daemon.

  python tools/make_state_seed.py <IF 5-min feature file>.parquet

Content: the last 40 sessions' (v2, o2) for the 20-day scales of the signal, 1100+ CSI 500 closes for the level (fallback when the
daily-bar host does not answer on the server), the last 12 closes of 510500 for the MA5 line. The threshold history is seed/strength_seed.json."""
import json, os, sys
from datetime import datetime
from zoneinfo import ZoneInfo
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__))); sys.path.insert(0, os.path.join(ROOT, 'app'))
import pandas as pd, engine as g, daemon
d = pd.read_parquet(sys.argv[1]).sort_values('t'); days = []
for D in sorted(d.date.unique())[-40:]:
    x = d[d.date == D]; s = g.day_stats(list(zip(x.hm, x.c.astype(float), x.oi.astype(float))), float(x.pc.iloc[0]), float(x.poi.iloc[0]))
    ct = x.contract.iloc[-1]; want = g.front_contract(pd.Timestamp(D).date())
    if ct != want:
        print('left out', pd.Timestamp(D).date(), 'series used', ct, 'instead of the front contract', want); continue
    if s:
        days.append(dict(date=pd.Timestamp(D).strftime('%Y-%m-%d'), contract=x.contract.iloc[-1], v2=s[0], o2=s[1], src='research'))
now = datetime.now(ZoneInfo('Asia/Shanghai')); today = now.strftime('%Y-%m-%d'); done = now.strftime('%H:%M') >= '15:30'
fin = lambda rows: [[a, b] for a, b in rows if a < today or done]
idx = fin(daemon.daily('sh000905', 1130)); etf = fin(daemon.daily('sh510500', 14))[-12:]
json.dump(dict(made=now.strftime('%Y-%m-%d %H:%M'), days=days, idx_closes=idx, etf_closes=etf), open(os.path.join(ROOT, 'seed', 'state_seed.json'), 'w'))
print('days', len(days), days[0]['date'], days[-1]['date'], '| index closes', len(idx), idx[0][0], idx[-1], '| etf closes', etf[0], etf[-1])
