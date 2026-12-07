#!/usr/bin/env python3
"""Fill the sessions between the seed and today in the daemon's database from the Sina 5-min K-line of the IF front contract:
the day's (v2, o2) for the 20-day scales and its signal strength for the threshold history. Best effort: the K-line host keeps only
about 21 sessions per contract and does not answer from every address; a day that cannot be rebuilt is simply left out
(the scales then use the last 20 days on record). Standard library only.

  python tools/catchup_futures.py"""
import json, os, re, sys
from datetime import datetime, timedelta, date
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__))); sys.path.insert(0, os.path.join(ROOT, 'app'))
import daemon, engine as g


def kline(contract):
    """{date: [(hm, close, oi)]} and the last (close, oi) of every date, from the 5-min K-line; {} when the host does not answer"""
    try:
        s = daemon.get(f'https://stock2.finance.sina.com.cn/futures/api/jsonp.php/var%20_x=/InnerFuturesNewService.getFewMinLine?symbol={contract}&type=5', 15)
        m = re.search(r'\((\[.*\])\)', s, re.S); rows = json.loads(m.group(1)) if m else []
    except Exception as e:
        print('K-line', contract, 'unavailable:', type(e).__name__); return {}, {}
    by = {}; last = {}
    for r in rows:
        d, hm = r['d'][:10], r['d'][11:16]
        if hm in g.SLOTS:
            by.setdefault(d, []).append((hm, float(r['c']), float(r['p'])))
        if hm == '15:00':
            last[d] = (float(r['c']), float(r['p']))
    return by, last


def main():
    c = daemon.db(); have = {r[0] for r in c.execute('select date from days')}; start = max(have) if have else '2000-01-01'
    now = daemon.now(); today = now.strftime('%Y-%m-%d'); done = now.strftime('%H:%M') >= '15:30'; K = {}
    def k(ct):
        if ct not in K:
            K[ct] = kline(ct)
        return K[ct]
    cand = set()
    for back in (0, 25):
        cand |= set(k(g.front_contract(now.date() - timedelta(days=back)))[0])
    todo = sorted(d for d in cand if d > start and (d < today or done)); added = []; skipped = []
    for D in todo:
        ct = g.front_contract(date.fromisoformat(D)); by, last = k(ct); bars = sorted(by.get(D, [])); prev = [d for d in sorted(last) if d < D]
        if len(bars) != 48 or not prev:
            skipped.append((D, ct, len(bars))); continue
        pc, poi = last[prev[-1]]; st = g.day_stats(bars, pc, poi)
        if not st:
            skipped.append((D, ct, 'no stats')); continue
        sc = g.scales(c.execute('select v2,o2 from days where date<? order by date', (D,)).fetchall())
        c.execute('insert or ignore into days values(?,?,?,?,?)', (D, ct, st[0], st[1], 'kline'))
        if sc:
            rets = g.returns(bars, pc, poi); pairs = [g.z30(rets, hm, *sc) for hm, _, _ in bars if g.in_window(hm)]; s = g.day_strength([p for p in pairs if p])
            if s is not None:
                c.execute("insert or ignore into strength values(?,?,'kline')", (D, s))
        c.commit(); added.append(D)
    print('days table ended', start, '| added', added or 'none', '| could not rebuild', skipped or 'none', '| now', c.execute('select count(*),max(date) from days').fetchone())


if __name__ == '__main__':
    main()
