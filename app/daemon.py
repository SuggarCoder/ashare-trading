#!/usr/bin/env python3
"""Paper-trading daemon for output/live_spec.json. Polls Sina quotes, builds 5-min bars, simulates fills, writes a static page.
All times are Asia/Shanghai regardless of the server time zone. Standard library only.

Two accounts follow the same signal, level gate and exit day:
  main    : stock basket ("combo", output/combo_spec.json): the first 20 buyable names of the nightly list (5 until 2026-12-03), equal weight, 0.15% per side
  control : 510500, exactly as before
The nightly list is produced by nightly.py (numpy + MySQL), which this daemon starts as a child process after the close; the daemon itself only reads
the copy of the list in its own SQLite file. Every basket step is wrapped so that a fault there cannot disturb the 510500 account."""
import json, os, re, sqlite3, subprocess, sys, time, traceback, urllib.request
from datetime import datetime, timedelta, date
from zoneinfo import ZoneInfo

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import engine as g
import page

TZ = ZoneInfo('Asia/Shanghai')
DB = os.path.join(HERE, 'data', 'live.db')
WEB = os.environ.get('IF_WEB') or os.path.join(os.path.dirname(HERE), 'www')
START_CASH = 200000.0
SIDE_COST = 0.0005          # half of the 0.10% round trip in the backtest
LOT = 100
POLL = 3
STALE = 90                  # seconds; older quotes count as a data fault
CK = 20                     # names in the basket (5 until 2026-12-03)
CFEE = 0.0015               # per side for stocks, 0.30% round trip as in the backtest
NIGHT = [('16:35', '17:00'), ('19:05', '19:30'), ('21:35', '22:00'), ('07:35', '08:00'), ('08:50', '09:10')]   # Beijing time windows in which nightly.py is started once
UA = {'User-Agent': 'Mozilla/5.0', 'Referer': 'https://finance.sina.com.cn/'}


def now():
    return datetime.now(TZ)


def get(url, timeout=6, enc='utf-8'):
    with urllib.request.urlopen(urllib.request.Request(url, headers=UA), timeout=timeout) as r:
        return r.read().decode(enc, 'replace')


def db():
    c = sqlite3.connect(DB, timeout=20)
    c.executescript("""
    create table if not exists bars(date text, hm text, contract text, c real, oi real, etf real, idx real, qt text, n int, z30 real, oi30 real, primary key(date,hm));
    create table if not exists days(date text primary key, contract text, v2 real, o2 real, src text);
    create table if not exists signals(date text primary key, hm text, z30 real, oi30 real, level real, tag text, action text, etf real);
    create table if not exists trades(id integer primary key, date text, time text, side text, price real, shares int, fee real, cash real, note text);
    create table if not exists nav(date text primary key, close real, shares int, cash real, nav real, note text);
    create table if not exists kv(k text primary key, v text);
    create table if not exists events(ts text, kind text, msg text);
    create table if not exists strength(date text primary key, s real, src text);
    create table if not exists combo_list(data_date text, ord int, code text, name text, tail_prob real, score_rank int, close real, limit_up real, ret20 real, vol real, beta real, turnover20 real, role text, primary key(data_date, ord));
    create table if not exists combo_trades(id integer primary key, date text, time text, side text, code text, name text, price real, shares int, fee real, cash real, note text);
    create table if not exists combo_nav(date text primary key, cash real, mv real, nav real, note text);
    """)
    return c


def kv(c, k, default=None):
    r = c.execute('select v from kv where k=?', (k,)).fetchone()
    return json.loads(r[0]) if r else default


def setkv(c, k, v):
    c.execute('insert or replace into kv values(?,?)', (k, json.dumps(v))); c.commit()


def log(c, kind, msg):
    t = now().strftime('%F %T'); print(t, kind, msg, flush=True)
    c.execute('insert into events values(?,?,?)', (t, kind, msg)); c.commit()


def quotes(contract):
    """one request for the IF contract, 510500 and CSI500"""
    s = get(f'https://hq.sinajs.cn/list=nf_{contract},sh510500,sh000905', enc='gbk')
    v = dict(re.findall(r'hq_str_(\w+)="(.*?)"', s))
    f = v[f'nf_{contract}'].split(','); e = v['sh510500'].split(','); i = v['sh000905'].split(',')
    return dict(day=f[36], qt=f[37], c=float(f[3]), oi=float(f[6]), pc=float(f[13]), poi=float(f[15]),
                eday=e[30], eqt=e[31], eopen=float(e[1]), etf=float(e[3]), idx=float(i[3]), iday=i[30])


def stock_quotes(codes):
    """Sina quotes for codes like 300518.SZ, one request. Missing codes are simply absent from the result."""
    syms = {c[-2:].lower() + c[:6]: c for c in codes}
    if not syms:
        return {}
    s = get('https://hq.sinajs.cn/list=' + ','.join(syms), enc='gbk'); out = {}
    for k, v in re.findall(r'hq_str_(\w+)="(.*?)"', s):
        f = v.split(',')
        if k in syms and len(f) > 31:
            out[syms[k]] = dict(name=f[0], open=float(f[1]), prev=float(f[2]), px=float(f[3]), bid=float(f[6]), ask=float(f[7]), day=f[30], qt=f[31])
    return out


def limits(code, prev):
    lim = .2 if code.startswith('30') else .1
    return round(prev * (1 + lim) + 1e-6, 2), round(prev * (1 - lim) + 1e-6, 2)


def daily(sym, n):
    u = f'https://web.ifzq.gtimg.cn/appstock/app/fqkline/get?param={sym},day,,,{n},qfq'
    j = json.loads(get(u, 12))['data'][sym]; k = j.get('qfqday') or j.get('day')
    return [(r[0], float(r[2])) for r in k]


def history_bars(contract, day):
    """Sina 5-min bars for one day if the K-line endpoint answers; it is often unavailable, so this is best effort"""
    s = get(f'https://stock2.finance.sina.com.cn/futures/api/jsonp.php/var%20_x=/InnerFuturesNewService.getFewMinLine?symbol={contract}&type=5', 12)
    m = re.search(r'\((\[.*\])\)', s, re.S)
    if not m:
        return None
    out = []
    for r in json.loads(m.group(1)):
        if r['d'][:10] == day and r['d'][11:16] in g.SLOTS:
            out.append((r['d'][11:16], float(r['c']), float(r['p'])))
    return out


class Bot:
    def __init__(s):
        s.c = db(); s.snaps = []; s.day = None; s.fault = None; s.night = None
        if kv(s.c, 'cash') is None:
            setkv(s.c, 'cash', START_CASH); setkv(s.c, 'shares', 0); setkv(s.c, 'started', now().strftime('%F %T'))
        if kv(s.c, 'combo_cash') is None:
            setkv(s.c, 'combo_cash', START_CASH); setkv(s.c, 'combo_pos', {})
        s.c.commit()

    # ---- daily context
    def open_day(s, d):
        s.day = d; s.snaps = []; s.skipped = set(); dd = date.fromisoformat(d); s.contract = g.front_contract(dd)
        rows = s.c.execute('select v2,o2 from days where date<? order by date', (d,)).fetchall()
        s.sc = g.scales(rows); s.tau = s.year_tau(d)
        try:
            cl = [x for x in daily('sh000905', 1100) if x[0] < d]
            q = g.level([x[1] for x in cl]); s.level = q; s.tag = g.level_tag(q) if q is not None else None; s.level_date = cl[-1][0]
            setkv(s.c, 'idx_closes', cl[-1100:])
        except Exception as e:
            cl = [x for x in (kv(s.c, 'idx_closes') or []) if x[0] < d]; q = g.level([x[1] for x in cl]) if cl else None
            if q is not None:       # own record of index closes: the history kept from earlier fetches plus the closes this daemon saw itself
                s.level = q; s.tag = g.level_tag(q); s.level_date = cl[-1][0]; log(s.c, 'warn', f'level fetch failed ({type(e).__name__}), computed from stored closes to {s.level_date}')
            else:
                s.level = kv(s.c, 'last_level'); s.tag = g.level_tag(s.level) if s.level is not None else None; s.level_date = kv(s.c, 'last_level_date')
                log(s.c, 'warn', f'level fetch failed, using stored value: {e}')
        setkv(s.c, 'last_level', s.level); setkv(s.c, 'last_level_date', s.level_date)
        setkv(s.c, 'today', dict(date=d, contract=s.contract, level=s.level, tag=s.tag, level_date=s.level_date, scales=s.sc, tau=s.tau))
        log(s.c, 'day', f'{d} contract {s.contract} level {s.level} {s.tag} scales {s.sc} prior days {len(rows)} threshold {s.tau:.3f}')
        s.safe(s.combo_open_day)

    def year_tau(s, d):
        """signal threshold of the year of d: fixed on the year's first session from the sessions before 1 January, then read back from kv"""
        k = 'tau30_' + d[:4]; t = kv(s.c, k)
        if t is None:
            x = [r[0] for r in s.c.execute('select s from strength where date<? order by date', (d[:4] + '-01-01',)).fetchall()]
            t = g.rolling_tau(x)
            if t is None:
                log(s.c, 'warn', f'threshold for {d[:4]}: only {len(x)} earlier sessions on record, the fixed {g.TAU30} is used and NOT stored'); return g.TAU30
            setkv(s.c, k, t); log(s.c, 'threshold', f'{d[:4]}: {t:.3f} = the value reached on {g.TAU_SHARE:.0%} of the previous {min(len(x), g.TAU_N)} sessions')
        return t

    def today_rows(s):
        return s.c.execute('select hm,c,oi from bars where date=? order by hm', (s.day,)).fetchall()

    # ---- bars
    def close_bar(s, hm):
        """close of the slot = last snapshot stamped at or before the boundary"""
        if s.c.execute('select 1 from bars where date=? and hm=?', (s.day, hm)).fetchone():
            return
        if hm in s.skipped:
            return
        b = hm + ':00'; x = [q for q in s.snaps if q['qt'] <= b]
        if not x:
            s.skipped.add(hm); log(s.c, 'fault', f'{hm} no snapshot, bar skipped'); return
        q = x[-1]; age = (datetime.strptime(b, '%H:%M:%S') - datetime.strptime(q['qt'], '%H:%M:%S')).total_seconds()
        if age > STALE:
            s.skipped.add(hm); log(s.c, 'fault', f'{hm} stale quote {q["qt"]}, bar skipped'); return
        s.c.execute('insert into bars(date,hm,contract,c,oi,etf,idx,qt,n) values(?,?,?,?,?,?,?,?,?)', (s.day, hm, s.contract, q['c'], q['oi'], q['etf'], q['idx'], q['qt'], len(x))); s.c.commit()
        s.snaps = [q] + [y for y in s.snaps if y['qt'] > b]
        s.fill_buy(hm, q); s.safe(s.combo_buy, hm); s.evaluate(hm, q)
        if hm == '15:00':
            s.safe(s.combo_sell_close)
        page.write(s.c, WEB)

    def evaluate(s, hm, q):
        if not g.in_window(hm) or s.sc is None:
            return
        rets = g.returns(s.today_rows(), q['pc'], q['poi']); r = g.z30(rets, hm, *s.sc)
        if r is None:
            return
        s.c.execute('update bars set z30=?,oi30=? where date=? and hm=?', (r[0], r[1], s.day, hm)); s.c.commit()
        if not g.fires(*r, s.tau) or s.c.execute('select 1 from signals where date=?', (s.day,)).fetchone():
            return
        shares = kv(s.c, 'shares', 0); pend = kv(s.c, 'pending_buy')
        if s.tag is None:
            act = '无位置数据，不开仓'
        elif s.tag == 'high':
            act = '高位，不开仓'
        elif shares > 0 or pend:
            act = '已持仓，不加仓'
        else:
            i = g.SLOTS.index(hm); nxt = g.SLOTS[i + 1]; setkv(s.c, 'pending_buy', dict(date=s.day, at=nxt)); setkv(s.c, 'combo_pending_buy', dict(date=s.day, at=nxt)); act = f'{nxt} 买入'
        s.c.execute('insert into signals values(?,?,?,?,?,?,?,?)', (s.day, hm, r[0], r[1], s.level, s.tag, act, q['etf'])); s.c.commit()
        log(s.c, 'signal', f'{s.day} {hm} z30={r[0]:.2f} oi30={r[1]:.2f} level={s.level} {s.tag} -> {act}')

    def fill_buy(s, hm, q):
        p = kv(s.c, 'pending_buy')
        if not p or p['date'] != s.day or p['at'] != hm:
            return
        setkv(s.c, 'pending_buy', None); cash = kv(s.c, 'cash'); px = q['etf']
        n = int(cash / (px * (1 + SIDE_COST)) // LOT * LOT)
        if n <= 0:
            log(s.c, 'warn', 'buy skipped, no cash'); return
        fee = n * px * SIDE_COST; cash -= n * px + fee
        setkv(s.c, 'cash', cash); setkv(s.c, 'shares', n); setkv(s.c, 'entry', dict(date=s.day, price=px))
        s.c.execute('insert into trades(date,time,side,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?)', (s.day, hm, 'buy', px, n, fee, cash, f'quote {q["eqt"]}')); s.c.commit()
        log(s.c, 'trade', f'buy {n} 510500 at {px}')

    def fill_sell(s, q):
        ps = kv(s.c, 'pending_sell')
        if not ps or ps >= s.day or q['eday'] != s.day or q['eopen'] <= 0:
            return      # the sell belongs to the open after the close that set it, never the same day's open
        n = kv(s.c, 'shares', 0); setkv(s.c, 'pending_sell', None)
        if n <= 0:
            return
        px = q['eopen']; fee = n * px * SIDE_COST; cash = kv(s.c, 'cash') + n * px - fee
        setkv(s.c, 'cash', cash); setkv(s.c, 'shares', 0); setkv(s.c, 'entry', None)
        s.c.execute('insert into trades(date,time,side,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?)', (s.day, '09:30', 'sell', px, n, fee, cash, 'open after close below MA5')); s.c.commit()
        log(s.c, 'trade', f'sell {n} 510500 at open {px}'); page.write(s.c, WEB)

    # ---- end of day
    def close_day(s, q):
        if kv(s.c, 'closed') == s.day:
            return
        rows = s.today_rows(); src = 'quotes'
        try:
            h = history_bars(s.contract, s.day)
            if h and len(h) == 48:
                d = max(abs(a[1] - b[1]) for a, b in zip(h, rows)) if len(rows) == 48 else None
                log(s.c, 'check', f'{s.day} own bars {len(rows)}, K-line bars 48, max close diff {d}')
                rows = h; src = 'kline'
        except Exception as e:
            log(s.c, 'warn', f'K-line check unavailable: {type(e).__name__}')
        st = g.day_stats(rows, q['pc'], q['poi'])
        if st:
            s.c.execute('insert or replace into days values(?,?,?,?,?)', (s.day, s.contract, st[0], st[1], src))
        else:
            log(s.c, 'warn', f'{s.day} only {len(rows)} bars, day left out of the 20-day scale')
        st2 = g.day_strength(s.c.execute('select z30,oi30 from bars where date=? and hm>=? and hm<=?', (s.day, g.WINDOW[0], g.WINDOW[1])).fetchall())
        if st2 is not None:
            s.c.execute('insert or replace into strength values(?,?,?)', (s.day, st2, 'live'))
        else:
            log(s.c, 'warn', f'{s.day} no complete 30-minute window, day left out of the threshold history')
        try:
            cl = daily('sh510500', 12)
        except Exception as e:
            cl = kv(s.c, 'etf_closes', []); log(s.c, 'warn', f'ETF daily failed: {e}')
        cl = [x for x in cl if x[0] < s.day] + [(s.day, q['etf'])]; setkv(s.c, 'etf_closes', cl[-12:])
        ic = [x for x in (kv(s.c, 'idx_closes') or []) if x[0] < s.day]
        if ic and q.get('idx', 0) > 0:
            setkv(s.c, 'idx_closes', (ic + [[s.day, q['idx']]])[-1100:])
        below = g.below_ma5([x[1] for x in cl]); ma = sum(x[1] for x in cl[-5:]) / 5
        n = kv(s.c, 'shares', 0); cash = kv(s.c, 'cash')
        if n > 0 and below:
            setkv(s.c, 'pending_sell', s.day); log(s.c, 'exit', f'close {q["etf"]} below MA5 {ma:.3f}, sell next open')
        s.c.execute('insert or replace into nav values(?,?,?,?,?,?)', (s.day, q['etf'], n, cash, cash + n * q['etf'], f'MA5 {ma:.3f}'))
        s.safe(s.combo_close_day, below, ma)
        s.c.commit(); setkv(s.c, 'closed', s.day); setkv(s.c, 'ma5', ma); page.write(s.c, WEB); log(s.c, 'close', f'{s.day} nav {cash + n * q["etf"]:.2f}')

    # ---- stock basket (main account)
    def safe(s, f, *a):
        try:
            return f(*a)
        except Exception:
            log(s.c, 'error', f'{f.__name__}: ' + traceback.format_exc()[-300:])

    def combo_rows(s):
        """latest list made from data before today"""
        r = s.c.execute('select max(data_date) from combo_list where data_date<?', (s.day,)).fetchone()
        if not r or not r[0]:
            return None, []
        return r[0], s.c.execute('select ord,code,name from combo_list where data_date=? order by ord', (r[0],)).fetchall()

    def combo_open_day(s):
        dd, rows = s.combo_rows(); stale = dd != s.level_date
        setkv(s.c, 'combo_today', dict(date=s.day, list_date=dd, stale=stale, n=len(rows)))
        if stale:
            log(s.c, 'warn', f'basket list is from data to {dd}, last trading day is {s.level_date}')

    def combo_quotes(s, codes):
        err = None
        for k in range(3):
            try:
                return stock_quotes(codes)
            except Exception as e:
                err = e; time.sleep(1)
        raise err

    def combo_trade(s, hm, side, code, name, px, n, cash, note):
        fee = n * px * CFEE; cash = cash - n * px - fee if side == 'buy' else cash + n * px - fee
        s.c.execute('insert into combo_trades(date,time,side,code,name,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?,?,?)', (s.day, hm, side, code, name, px, n, fee, cash, note)); s.c.commit()
        return cash

    def combo_buy(s, hm):
        p = kv(s.c, 'combo_pending_buy')
        if not p or p['date'] != s.day or p['at'] != hm:
            return
        setkv(s.c, 'combo_pending_buy', None); dd, rows = s.combo_rows()
        if not rows:
            log(s.c, 'fault', 'basket buy skipped, no list'); return
        Q = s.combo_quotes([r[1] for r in rows]); cash = kv(s.c, 'combo_cash'); pos = kv(s.c, 'combo_pos') or {}; got = []; skip = []
        for o, code, name in rows:
            x = Q.get(code)
            if code in pos:
                continue
            if not x or x['day'] != s.day or x['open'] <= 0 or x['px'] <= 0:
                skip.append(f'{code[:6]} 无成交'); continue
            if x['px'] >= limits(code, x['prev'])[0] - .0051:
                skip.append(f'{code[:6]} 涨停'); continue
            alloc = cash / (CK - len(got))          # what is left over the names still to buy, so whole-lot rounding does not pile up as idle cash
            n = int(alloc / (x['px'] * (1 + CFEE)) // LOT * LOT)
            if n <= 0:
                skip.append(f'{code[:6]} 不足一手'); continue
            cash = s.combo_trade(hm, 'buy', code, name or x['name'], x['px'], n, cash, f'名单第 {o}，行情 {x["qt"]}，卖一 {x["ask"]:.2f}')
            pos[code] = dict(name=name or x['name'], shares=n, price=x['px'], date=s.day); got.append(code[:6])
            setkv(s.c, 'combo_cash', cash); setkv(s.c, 'combo_pos', pos)
            if len(got) == CK:
                break
        s.safe(s.combo_mark, Q)
        log(s.c, 'trade', f'basket buy {got} from the list of {dd}; skipped {skip}')
        if len(got) < CK:
            log(s.c, 'fault', f'basket bought only {len(got)} of {CK} names')

    def combo_sell_open(s):
        """the open after the close that set the sell; a name that opens at its lower limit is sold at that day's close, a name without an opening trade waits"""
        ps = kv(s.c, 'combo_pending_sell')
        if not ps or ps >= s.day:
            return
        pos = kv(s.c, 'combo_pos') or {}; df = kv(s.c, 'combo_sell_close') or {}
        if df.get('date') != s.day:
            df = dict(date=s.day, codes=[])
        todo = [c for c in pos if c not in df['codes']]
        if not todo:
            if not pos:
                setkv(s.c, 'combo_pending_sell', None)
            return
        Q = s.combo_quotes(todo); cash = kv(s.c, 'combo_cash'); sold = []
        for code in todo:
            x = Q.get(code)
            if not x or x['day'] != s.day or x['open'] <= 0:
                continue
            if x['open'] <= limits(code, x['prev'])[1] + .0051:
                df['codes'].append(code); setkv(s.c, 'combo_sell_close', df); log(s.c, 'exit', f'{code} opened at the lower limit, to be sold at the close'); continue
            h = pos.pop(code); cash = s.combo_trade('09:30', 'sell', code, h['name'], x['open'], h['shares'], cash, 'open after close below MA5'); sold.append(code[:6])
            setkv(s.c, 'combo_cash', cash); setkv(s.c, 'combo_pos', pos)
        setkv(s.c, 'combo_sell_close', df)
        if not pos:
            setkv(s.c, 'combo_pending_sell', None)
        if sold:
            log(s.c, 'trade', f'basket sold at the open {sold}'); page.write(s.c, WEB)

    def combo_sell_close(s):
        df = kv(s.c, 'combo_sell_close') or {}; pos = kv(s.c, 'combo_pos') or {}; todo = [c for c in df.get('codes', []) if c in pos] if df.get('date') == s.day else []
        if not todo:
            return
        Q = s.combo_quotes(todo); cash = kv(s.c, 'combo_cash')
        for code in todo:
            x = Q.get(code)
            if x and x['day'] == s.day and x['px'] > 0:
                h = pos.pop(code); cash = s.combo_trade('15:00', 'sell', code, h['name'], x['px'], h['shares'], cash, 'close, opened at the lower limit')
                setkv(s.c, 'combo_cash', cash); setkv(s.c, 'combo_pos', pos)
        setkv(s.c, 'combo_sell_close', dict(date=s.day, codes=[]))
        if not pos:
            setkv(s.c, 'combo_pending_sell', None)

    def combo_mark(s, Q=None):
        """last prices of the holdings for the page and the daily value"""
        pos = kv(s.c, 'combo_pos') or {}; px = kv(s.c, 'combo_px') or {}
        if pos:
            Q = Q or s.combo_quotes(list(pos))
            for code in pos:
                x = Q.get(code)
                if x and x['px'] > 0:
                    px[code] = dict(px=x['px'], prev=x['prev'], qt=x['day'] + ' ' + x['qt'])
        px = {k: v for k, v in px.items() if k in pos}; setkv(s.c, 'combo_px', px); return px

    def combo_close_day(s, below, ma):
        pos = kv(s.c, 'combo_pos') or {}; cash = kv(s.c, 'combo_cash')
        if pos and below and not kv(s.c, 'combo_pending_sell'):
            setkv(s.c, 'combo_pending_sell', s.day)
        px = s.safe(s.combo_mark) or kv(s.c, 'combo_px') or {}
        mv = sum(h['shares'] * (px.get(code, {}).get('px') or h['price']) for code, h in pos.items())
        s.c.execute('insert or replace into combo_nav values(?,?,?,?,?)', (s.day, cash, mv, cash + mv, f'{len(pos)} 只' if pos else '')); s.c.commit()
        log(s.c, 'close', f'{s.day} basket nav {cash + mv:.2f}')

    def maybe_nightly(s, t):
        """start nightly.py once in each window; it leaves at once when the list is already current"""
        if s.night is not None and s.night.poll() is None:
            return
        hm = t.strftime('%H:%M'); w = next((a for a, b in NIGHT if a <= hm < b), None); key = t.strftime('%Y-%m-%d ') + str(w)
        if w is None or kv(s.c, 'nightly_slot') == key:
            return
        setkv(s.c, 'nightly_slot', key); os.makedirs(os.path.join(HERE, 'data'), exist_ok=True)
        s.night = subprocess.Popen([sys.executable, os.path.join(HERE, 'nightly.py')], cwd=HERE, stdout=open(os.path.join(HERE, 'data', 'nightly.log'), 'a'), stderr=subprocess.STDOUT)

    # ---- main loop
    def step(s):
        t = now(); hms = t.strftime('%H:%M:%S'); d = t.strftime('%F'); s.safe(s.maybe_nightly, t)
        if t.weekday() >= 5 or not ('09:20:00' <= hms <= '15:20:00'):
            time.sleep(30); return
        if '11:32:00' < hms < '12:58:00':
            time.sleep(20); return
        contract = g.front_contract(t.date())
        try:
            q = quotes(contract)
        except Exception as e:
            s.fault = f'{hms} quote error {type(e).__name__}'; print(s.fault, flush=True); time.sleep(POLL); return
        if q['day'] != d:
            time.sleep(20); return      # holiday or not open yet
        if s.day != d:
            s.open_day(d)
        s.fault = None; s.snaps.append(q); s.snaps = s.snaps[-400:]
        if hms >= '09:30:05':
            s.fill_sell(q)
            if hms <= '09:35:00':
                s.safe(s.combo_sell_open)
        for hm in g.SLOTS:
            wait = 30 if hm == '15:00' else 4
            b = datetime.strptime(d + ' ' + hm, '%Y-%m-%d %H:%M').replace(tzinfo=TZ)
            if b + timedelta(seconds=wait) <= t < b + timedelta(seconds=240):
                s.close_bar(hm)
        if hms >= '15:03:00':
            s.close_day(q)
        setkv(s.c, 'heartbeat', dict(ts=t.strftime('%F %T'), qt=q['qt'], c=q['c'], oi=q['oi'], etf=q['etf'], idx=q['idx'], contract=contract, pc=q['pc'], poi=q['poi']))
        if int(t.timestamp()) % 60 < POLL:
            s.safe(s.combo_mark); page.write(s.c, WEB)
        time.sleep(POLL)


if __name__ == '__main__':
    os.makedirs(os.path.dirname(DB), exist_ok=True); os.makedirs(WEB, exist_ok=True)
    b = Bot(); log(b.c, 'start', f'pid {os.getpid()}'); page.write(b.c, WEB)
    while True:
        try:
            b.step()
        except Exception:
            log(b.c, 'error', traceback.format_exc()[-400:]); time.sleep(10)
