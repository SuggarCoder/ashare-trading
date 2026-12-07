#!/usr/bin/env python3
"""Cold start of the daemon's own database (app/data/live.db) from seed/. Safe to run again: existing rows and values are kept.
Standard library only.  python tools/init_state.py"""
import json, os, sys
from datetime import datetime
from zoneinfo import ZoneInfo
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__))); sys.path.insert(0, os.path.join(ROOT, 'app'))
os.makedirs(os.path.join(ROOT, 'app', 'data'), exist_ok=True)
import daemon, engine as g
c = daemon.db(); S = json.load(open(os.path.join(ROOT, 'seed', 'state_seed.json'))); R = json.load(open(os.path.join(ROOT, 'seed', 'strength_seed.json')))['rows']
c.executemany('insert or ignore into days values(?,?,?,?,?)', [(d['date'], d['contract'], d['v2'], d['o2'], d['src']) for d in S['days']])
c.executemany("insert or ignore into strength values(?,?,'seed')", R); c.commit()
for k in ('idx_closes', 'etf_closes'):
    if daemon.kv(c, k) is None:
        daemon.setkv(c, k, S[k])
year = datetime.now(ZoneInfo('Asia/Shanghai')).strftime('%Y'); key = 'tau30_' + year
if daemon.kv(c, key) is None:
    x = [r[0] for r in c.execute('select s from strength where date<? order by date', (year + '-01-01',)).fetchall()]; t = g.rolling_tau(x)
    if t is None:
        print('WARNING: only', len(x), 'sessions of threshold history, the daemon will fall back to the fixed', g.TAU30)
    else:
        daemon.setkv(c, key, t)
print('days', c.execute('select count(*),min(date),max(date) from days').fetchone(), '| strength', c.execute('select count(*),min(date),max(date) from strength').fetchone(),
      '| threshold', year, daemon.kv(c, key), '| index closes', len(daemon.kv(c, 'idx_closes') or []), '| etf closes', (daemon.kv(c, 'etf_closes') or [[None]])[-1],
      '| cash', daemon.kv(c, 'cash'), daemon.kv(c, 'combo_cash'))
