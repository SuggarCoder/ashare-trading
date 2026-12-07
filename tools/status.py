#!/usr/bin/env python3
"""What the daemon is doing right now. Standard library only.  python tools/status.py"""
import json, os, sqlite3, sys
from datetime import datetime
from zoneinfo import ZoneInfo
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__))); p = os.path.join(ROOT, 'app', 'data', 'live.db')
if not os.path.exists(p):
    sys.exit('no database yet: run install.sh')
c = sqlite3.connect(p, timeout=20)
def kv(k):
    r = c.execute('select v from kv where k=?', (k,)).fetchone(); return json.loads(r[0]) if r else None
def one(sql):
    try:
        return c.execute(sql).fetchone()
    except sqlite3.Error:
        return None
print('Beijing time ', datetime.now(ZoneInfo('Asia/Shanghai')).strftime('%Y-%m-%d %H:%M:%S'))
hb = kv('heartbeat'); print('heartbeat    ', hb['ts'] if hb else 'none yet (the daemon polls only 09:20-15:20 Beijing time on weekdays)')
t = kv('today')
if t:
    print('trading day  ', t['date'], '| contract', t['contract'], '| level', t['level'], t['tag'], '| threshold', round(t['tau'], 3) if t.get('tau') else None)
print('scale days   ', one('select count(*),max(date) from days'), '| threshold history', one('select count(*),max(date) from strength'))
print('510500 acct  ', 'cash', kv('cash'), 'shares', kv('shares'), '| pending buy', kv('pending_buy'), 'pending sell', kv('pending_sell'))
pos = kv('combo_pos') or {}; print('basket acct  ', 'cash', kv('combo_cash'), 'names held', len(pos), '| pending sell', kv('combo_pending_sell'))
print('stock list   ', one('select max(data_date),count(*) from combo_list'), kv('combo_list_meta'))
print('last signal  ', one('select date,hm,round(z30,2),round(oi30,2),tag,action from signals order by date desc limit 1'))
print('last events:')
for r in c.execute('select ts,kind,msg from events order by ts desc limit 8').fetchall()[::-1]:
    print('  ', r[0], r[1], r[2][:150])
