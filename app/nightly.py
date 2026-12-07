#!/usr/bin/env python3
"""After-close job of the stock-basket account: append the day's bars to the database, refit when a new half-year starts, write the list for the next session.
Started by daemon.py a few times every evening and morning; it exits at once when the list is already current.

  python3 nightly.py                 normal run
  python3 nightly.py --force         rebuild the list even if it exists
  python3 nightly.py --stored        build the list from the last day already in the database, fetch nothing (first start, also during a session)
  python3 nightly.py --asof DATE     print the list from data up to DATE, write nothing
  python3 nightly.py --refit-check   refit the stored half-year model with this code and print both, write nothing"""
import sys, os, json, sqlite3, time, urllib.parse
from datetime import datetime, timedelta, date
from zoneinfo import ZoneInfo
import combo_core as cc
np = cc.np
TZ = ZoneInfo('Asia/Shanghai'); DB = os.path.join(cc.HERE, 'data', 'live.db'); args = sys.argv[1:]


def next_weekday(d):
    x = date.fromisoformat(d) + timedelta(days=1)
    while x.weekday() >= 5:
        x += timedelta(days=1)
    return x.isoformat()                                  # exchange holidays are not known here; only the half-year of this date is used


def complete_date():
    """latest trading day whose close is final, from the quote of the CSI 500 index; None while a session is running"""
    x = cc.snapshot(['000905.SH']).get('000905.SH'); now = datetime.now(TZ)
    if not x:
        raise RuntimeError('index quote unavailable')
    if x['day'] == now.strftime('%Y-%m-%d') and now.strftime('%H:%M') < '15:30':
        return None
    return x['day']


def seen_days(a, b):
    """trading days the daemon recorded strictly between a and b"""
    s = sqlite3.connect(DB, timeout=30)
    try:
        return [r[0] for r in s.execute('select date from nav where date>? and date<? order by date', (a, b))]
    finally:
        s.close()


EM_REPORT = 'https://datacenter-web.eastmoney.com/api/data/v1/get?reportName=RPT_VALUEANALYSIS_DET&columns=SECUCODE,TRADE_DATE,CLOSE_PRICE,CHANGE_RATE&source=WEB&client=WEB&sortTypes=1'


def em_page(filt, page, sort='SECUCODE'):
    """one page (500 rows) of the Eastmoney data-centre valuation report: every A share of one day with its close and its change
    against the official previous close. (rows, pages); (None, 0) when the host does not answer"""
    u = EM_REPORT + f'&sortColumns={sort}&pageSize=500&pageNumber={page}&filter=' + urllib.parse.quote(filt)
    for wait in (0, 3, 8):
        time.sleep(wait)
        try:
            j = json.loads(cc.http(u))
            if j.get('result') is None:
                if j.get('code') == 9201:                 # "no data"
                    return [], 0
                continue
            return j['result']['data'], j['result']['pages']
        except Exception:
            pass
    return None, 0


def report_days(after, before=None):
    """trading days after `after` (and before `before`) that the report holds, oldest first; None when the host does not answer"""
    rows, _ = em_page(f"""(SECUCODE in ("000001.SZ","600000.SH","600519.SH","000858.SZ"))(TRADE_DATE>'{after}')""", 1, 'TRADE_DATE')
    if rows is None:
        return None
    return sorted({r['TRADE_DATE'][:10] for r in rows if before is None or r['TRADE_DATE'][:10] < before})[:30]


def update_from_report(c, days):
    """Missed days from the valuation report, about 12 requests a day. Such a row has the close, the official previous close and the
    adjusted close; turnover and open stay empty (the features take medians over the days that have them; the open falls back to the
    previous close). A suspended stock is listed with an empty change and is left out. Stops at the first day that is not complete,
    because the adjusted prices are chained day by day. Returns the days written."""
    adj = {r[0]: r[1] for r in cc.q(c, 'select code,last_adj from stock where active=1') if r[1] is not None}
    st = [r[0] for r in cc.q(c, 'select code from stock where st=1')]; done = []
    for d in days:
        got = {}; page = 1; pages = 1
        while page <= pages:
            rows, pages = em_page(f"(TRADE_DATE='{d}')", page)
            if rows is None:
                break
            for r in rows:
                if r.get('CLOSE_PRICE') and r.get('CHANGE_RATE') is not None:
                    got[r['SECUCODE']] = (float(r['CLOSE_PRICE']), float(r['CHANGE_RATE']) / 100)
            page += 1; time.sleep(1)
        rows = []; touched = []
        for code, (cl, ch) in got.items():
            a = adj.get(code)
            if a is None or cl <= 0 or ch <= -0.5:
                continue
            ac = a * (1 + ch); rows.append((d, code, cl, round(cl / (1 + ch), 2), None, ac, None, 'e')); touched.append((d, ac, code))
        if page <= pages or len(rows) <= 3000:
            cc.jlog(c, 'warn', f'{d}: report incomplete ({len(rows)} usable rows), day not written'); break
        for _, ac, code in touched:
            adj[code] = ac
        cc.many(c, 'insert ignore into daily values(%s,%s,%s,%s,%s,%s,%s,%s)', rows); cc.many(c, 'insert ignore into st_flag values(%s,%s)', [(d, x) for x in st])
        cc.many(c, 'update stock set last_date=%s, last_adj=%s where code=%s', touched); done.append((d, len(rows)))
    if done:
        cc.jlog(c, 'data', f'filled from the valuation report {done}')
    return [d for d, _ in done]


def update_daily(c, last, D):
    """day D from the quote snapshot. Trading days between the last stored day and D (seed older than the first night, or a night
    without a run) are filled from the valuation report first: a dozen requests a day instead of one per stock."""
    codes = [r[0] for r in cc.q(c, 'select code from stock where active=1 order by code')]
    gap = report_days(last, D); seen = seen_days(last, D)
    if gap:
        cc.jlog(c, 'warn', f'days {gap} are missing, filling from the valuation report'); update_from_report(c, gap); last = str(cc.q(c, 'select max(date) from daily')[0][0])
    if (gap is None and seen) or (gap and last < gap[-1]):
        cc.jlog(c, 'warn', f'days between {last} and {D} could not be filled; their returns are missing from the adjusted prices and the list will differ until they are (tools/catchup_panel.py)')
    adj = {r[0]: r[1] for r in cc.q(c, 'select code,last_adj from stock') if r[1] is not None}
    Q = cc.snapshot(codes)
    if len(Q) < len(codes) - 30:
        raise RuntimeError(f'snapshot has {len(Q)} of {len(codes)} codes, nothing written')
    cc.many(c, 'update stock set name=%s, st=%s, updated=now() where code=%s', [(cc.clean_name(x['name']), int('ST' in x['name'] or '退' in x['name']), k) for k, x in Q.items() if x['name']])
    rows = []; touched = []
    for code, x in Q.items():
        a = adj.get(code)
        if a is None or x['day'] != D or x['open'] <= 0 or x['px'] <= 0 or x['prev'] <= 0 or x['vol'] <= 0:
            continue
        ac = a * x['px'] / x['prev']; rows.append((D, code, x['px'], x['prev'], x['amount'], ac, a * x['open'] / x['prev'], 's')); touched.append((D, ac, code))
    if len(rows) <= 1000:
        raise RuntimeError(f'{D}: only {len(rows)} stocks traded in the snapshot, nothing written')
    st = [r[0] for r in cc.q(c, 'select code from stock where st=1')]
    cc.many(c, 'insert ignore into daily values(%s,%s,%s,%s,%s,%s,%s,%s)', rows); cc.many(c, 'insert ignore into st_flag values(%s,%s)', [(D, x) for x in st])
    cc.many(c, 'update stock set last_date=%s, last_adj=%s where code=%s', touched); cc.jlog(c, 'data', f'{D}: {len(rows)} rows from the quote snapshot ({len(Q)} quotes, {len(st)} ST)')


def to_sqlite(L, D, meta):
    s = sqlite3.connect(DB, timeout=30)
    s.execute('create table if not exists combo_list(data_date text, ord int, code text, name text, tail_prob real, score_rank int, close real, limit_up real, ret20 real, vol real, beta real, turnover20 real, role text, primary key(data_date, ord))')
    s.execute('delete from combo_list where data_date=?', (D,))
    s.executemany('insert into combo_list values(?,?,?,?,?,?,?,?,?,?,?,?,?)', [(D, r['ord'], r['code'], r['name'], r['tail_prob'], r['score_rank'], r['close'], r['limit_up'], r['ret20'], r['vol'], r['beta'], r['turnover20'], r['role']) for r in L])
    s.execute('delete from combo_list where data_date < ?', ((date.fromisoformat(D) - timedelta(days=400)).isoformat(),))
    s.execute('insert or replace into kv values(?,?)', ('combo_list_meta', json.dumps(meta)))
    s.execute('insert into events values(?,?,?)', (datetime.now(TZ).strftime('%Y-%m-%d %H:%M:%S'), 'nightly', f'list from data to {D}: ' + ' '.join(r['code'][:6] for r in L[:cc.K]) + f' | model {meta["model"]}'))
    s.commit(); s.close()


def show(L, n=20):
    for r in L[:n]:
        print(f"{r['ord']:>3} {r['code']} {r['name']:<8} p={r['tail_prob'] * 100:6.3f}% score_rank={r['score_rank']:<3} close={r['close']:<8.2f} up={r['limit_up']:<8.2f} ret20={r['ret20'] * 100:7.2f}% turnover20={r['turnover20'] / 1e8:6.2f}yi {r['role']}")


def main():
    c = cc.connect(); names = {r[0]: r[1] or '' for r in cc.q(c, 'select code,name from stock')}
    if '--asof' in args:
        D = args[args.index('--asof') + 1]; B = cc.panel(c, last_n=135, upto=D); D = str(B.dates[-1]); nd = next_weekday(D); M = cc.get_model(c, cc.half_of(nd))
        L, ne = cc.make_list(B, len(B.dates), nd, M, names); print('data to', D, 'model', M['refit'], 'eligible', ne); show(L, 50); return
    if '--refit-check' in args:
        h = cc.q(c, 'select max(half) from model')[0][0]; old = cc.get_model(c, h); B = cc.panel(c); M = cc.fit(B, h)
        print('half', h, 'rows', M['train_rows'], 'stored', old['train_rows'], 'refit', M['refit'], old['refit'])
        for k in cc.FN[:4]: print('score4', k, f"{M['score4'][k]:.6f} {old['score4'][k]:.6f}")
        for k in cc.FN: print('tail  ', k, f"{M['tail'][k]:.5f} {old['tail'][k]:.5f}")
        print('intercept', f"{M['tail_intercept']:.5f} {old['tail_intercept']:.5f}")
        i = len(B.dates); nd = next_weekday(str(B.dates[-1])); a, _ = cc.make_list(B, i, nd, M, names); b, _ = cc.make_list(B, i, nd, old, names)
        print('list with this refit :', [r['code'][:6] for r in a[:10]]); print('list with stored model:', [r['code'][:6] for r in b[:10]]); return
    last = str(cc.q(c, 'select max(date) from daily')[0][0])
    if '--stored' not in args:
        D = complete_date(); have = cc.q(c, 'select max(data_date) from combo_list')[0][0]
        if D is None:
            print(datetime.now(TZ).strftime('%Y-%m-%d %H:%M:%S'), 'session not closed yet'); return
        if '--force' not in args and have is not None and str(have) >= D:
            print(datetime.now(TZ).strftime('%Y-%m-%d %H:%M:%S'), 'list is current', have); return
        if D > last:
            update_daily(c, last, D); last = str(cc.q(c, 'select max(date) from daily')[0][0])
        if last < D:
            raise RuntimeError(f'daily data ends {last}, expected {D}')
    B = cc.panel(c, last_n=135); nd = next_weekday(last); half = cc.half_of(nd); M = cc.get_model(c, half)
    if M is None:
        cc.jlog(c, 'refit', f'new half-year {half}, fitting on all history'); Bf = cc.panel(c); M = cc.fit(Bf, half); cc.put_model(c, M, half); del Bf
        cc.jlog(c, 'refit', f'{half}: rows {M["train_rows"]}, score4 {M["score4"]}')
    names = {r[0]: r[1] or '' for r in cc.q(c, 'select code,name from stock')}
    L, ne = cc.make_list(B, len(B.dates), nd, M, names)
    cc.many(c, 'delete from combo_list where data_date=%s', [(last,)])
    cc.many(c, 'insert into combo_list values(%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s)', [(last, r['ord'], r['code'], r['name'], r['tail_prob'], r['score_rank'], r['close'], r['limit_up'], r['ret20'], r['vol'], r['beta'], r['turnover20'], r['role']) for r in L])
    to_sqlite(L, last, dict(data_date=last, model=M['refit'], half=half, eligible=ne, made=datetime.now(TZ).strftime('%Y-%m-%d %H:%M:%S')))
    cc.jlog(c, 'list', f'data to {last}, model {M["refit"]}, eligible {ne}: ' + ' '.join(r['code'][:6] for r in L[:cc.K])); show(L)


if __name__ == '__main__':
    try:
        main()
    except Exception as e:
        import traceback
        traceback.print_exc()
        try:
            s = sqlite3.connect(DB, timeout=30); s.execute('insert into events values(?,?,?)', (datetime.now(TZ).strftime('%Y-%m-%d %H:%M:%S'), 'warn', f'nightly failed: {type(e).__name__}: {str(e)[:200]}')); s.commit()
        except Exception:
            pass
        sys.exit(1)
