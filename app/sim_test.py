"""Drives the real Bot through fake sessions to cover paths that may not occur live for weeks. Uses a temp DB and web dir."""
import os, sys, tempfile, json
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
os.environ['IF_WEB'] = tempfile.mkdtemp()
import daemon as dm, engine as g, page

dm.DB = os.path.join(tempfile.mkdtemp(), 't.db'); WEB = os.environ['IF_WEB']; dm.WEB = WEB
seed = json.load(open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'sim_fixture.json')))
INDEX = {'mode': 'mid'}; ETF = {'closes': []}


def fake_daily(sym, n):
    if sym == 'sh000905':
        base = [float(i) for i in range(1, 1101)]
        target = {'mid': 500.5, 'high': 1200.0, 'low': 10.5}[INDEX['mode']]     # share of the last 1000 below the prior close
        return [(f'2023-{i:04d}', x) for i, x in enumerate(base)] + [('2026-11-01', target)]
    return ETF['closes']


dm.daily = fake_daily
dm.history_bars = lambda *a: None


def fresh():
    dm.DB = os.path.join(tempfile.mkdtemp(), 't.db')
    b = dm.Bot()
    for d in seed['days']:
        b.c.execute('insert or replace into days values(?,?,?,?,?)', (d['date'], d['contract'], d['v2'], d['o2'], d['src']))
    b.c.commit(); return b


def q(day, hm, c, oi, etf, eopen=6.5, qt=None):
    return dict(day=day, qt=qt or hm + ':00', c=c, oi=oi, pc=4000.0, poi=50000.0, eday=day, eqt=hm + ':00', eopen=eopen, etf=etf, idx=6000.0, iday=day)


def session(b, day, fire_at='13:40', stop='15:00', etf=6.5):
    """flat market, then a jump in price and OI in the bars up to fire_at"""
    c, oi = 4000.0, 50000.0
    for hm in g.SLOTS:
        if hm > stop:
            break
        if fire_at and '13:15' <= hm <= fire_at:
            c += 12; oi += 700
        x = q(day, hm, c, oi, etf); b.snaps.append(x); b.close_bar(hm)
    return x


def st(b):
    return dict(cash=round(dm.kv(b.c, 'cash'), 2), shares=dm.kv(b.c, 'shares'), pb=dm.kv(b.c, 'pending_buy'), ps=dm.kv(b.c, 'pending_sell'))


ok = 0


def check(name, cond, info=''):
    global ok
    print(('PASS' if cond else 'FAIL'), name, info)
    ok += bool(cond)
    assert cond, name


# 1 mid level: signal, buy on the next bar close
b = fresh(); ETF['closes'] = [('2026-11-0%d' % i, 6.6) for i in range(1, 6)]
INDEX['mode'] = 'mid'; b.open_day('2026-11-09'); check('level mid', b.tag == 'mid', b.level)
x = session(b, '2026-11-09', etf=6.5); s = b.c.execute('select hm,action,tag from signals').fetchall(); t = b.c.execute('select side,time,price,shares,fee from trades').fetchall()
check('one signal only', len(s) == 1, s); check('bought next bar', len(t) == 1 and t[0][0] == 'buy' and t[0][1] == g.SLOTS[g.SLOTS.index(s[0][0]) + 1], t)
n = t[0][3]; check('whole lots and cash not negative', n % 100 == 0 and st(b)['cash'] >= 0, st(b)); check('fee is 0.05%', abs(t[0][4] - n * 6.5 * .0005) < 1e-6)
# 2 close above MA5 keeps the position
ETF['closes'] = [(f'2026-11-0{i}', 6.4) for i in range(1, 6)]; b.close_day(x); check('above MA5 holds', st(b)['ps'] is None and st(b)['shares'] == n, st(b))
nav = b.c.execute('select nav from nav').fetchone()[0]; check('nav marks position', abs(nav - (st(b)['cash'] + n * 6.5)) < .01, nav)
# 3 next day: signal while holding does not add
b.open_day('2026-11-10'); x = session(b, '2026-11-10', etf=6.0); r = b.c.execute("select action from signals where date='2026-11-10'").fetchone()
check('no add while holding', r and '不加仓' in r[0] and st(b)['shares'] == n, r)
# 4 close below MA5 sets the sell, next open sells
ETF['closes'] = [(f'2026-11-0{i}', 6.6) for i in range(1, 6)]; b.close_day(x); check('below MA5 marks sell', st(b)['ps'] == '2026-11-10', st(b))
b.open_day('2026-11-11'); b.fill_sell(q('2026-11-11', '09:30', 4000, 50000, 6.1, eopen=6.05)); t = b.c.execute('select side,price,shares,fee from trades order by id desc').fetchone()
check('sold at open', t[0] == 'sell' and t[1] == 6.05 and t[2] == n and st(b)['shares'] == 0, t); check('sell fee', abs(t[3] - n * 6.05 * .0005) < 1e-6)
# 5 same day after the sale the account may buy again
x = session(b, '2026-11-11', etf=6.2); check('re-entry after sale', st(b)['shares'] > 0, st(b))
# 6 high level: alert recorded, no trade
b2 = fresh(); INDEX['mode'] = 'high'; b2.open_day('2026-11-09'); check('level high', b2.tag == 'high', b2.level); session(b2, '2026-11-09', etf=6.5)
r = b2.c.execute('select action from signals').fetchone(); check('high does not open', r and '不开仓' in r[0] and st(b2)['shares'] == 0 and not b2.c.execute('select 1 from trades').fetchone(), r)
# 7 price jump without OI: no alert
b3 = fresh(); INDEX['mode'] = 'mid'; b3.open_day('2026-11-09'); c = 4000.0
for hm in g.SLOTS:
    if '13:15' <= hm <= '13:40':
        c += 12
    b3.snaps.append(q('2026-11-09', hm, c, 50000.0, 6.5)); b3.close_bar(hm)
check('no OI no alert', not b3.c.execute('select 1 from signals').fetchone())
# 8 stale quote before the would-be fire: bar skipped, logged once, no signal from a window that contains the gap
b4 = fresh(); b4.open_day('2026-11-09'); c, oi = 4000.0, 50000.0
for hm in g.SLOTS:
    if hm > '13:50':
        break
    if '13:15' <= hm <= '13:40':
        c += 12; oi += 700
    stale = hm == '13:20'
    b4.snaps.append(q('2026-11-09', hm, c, oi, 6.5, qt='13:05:00' if stale else None))
    b4.close_bar(hm)
    if stale:
        b4.close_bar(hm); b4.close_bar(hm)
f = b4.c.execute("select count(*) from events where kind='fault'").fetchone()[0]
zs = b4.c.execute("select count(*) from bars where date='2026-11-09' and hm>='13:20' and hm<='13:50' and z30 is not null").fetchone()[0]
check('stale bar skipped and logged once', f == 1 and not b4.c.execute("select 1 from bars where hm='13:20'").fetchone(), f'faults {f}')
check('gap blocks signal', not b4.c.execute('select 1 from signals').fetchone() and zs == 0, f'z rows {zs}')
# 8b bug of 2026-11-23: buy, close below MA5 the same day, later polls that day must not sell at that day's open
b5 = fresh(); INDEX['mode'] = 'mid'; ETF['closes'] = [(f'2026-11-0{i}', 6.6) for i in range(1, 6)]; b5.open_day('2026-11-09')
x = session(b5, '2026-11-09', etf=6.5); n5 = st(b5)['shares']; b5.close_day(x)
for _ in range(3):
    b5.fill_sell(q('2026-11-09', '15:03', 4000, 50000, 6.5, eopen=6.0))
check('no same-day sell after close', st(b5)['shares'] == n5 and st(b5)['ps'] == '2026-11-09' and not b5.c.execute("select 1 from trades where side='sell'").fetchone(), st(b5))
b5.open_day('2026-11-10'); b5.fill_sell(q('2026-11-10', '09:30', 4000, 50000, 6.4, eopen=6.45)); t = b5.c.execute("select date,price from trades where side='sell'").fetchone()
check('sold next day open', t == ('2026-11-10', 6.45) and st(b5)['shares'] == 0, t)
# ---------------------------------------------------------------- stock basket account
SQ = {'fail': False, 'q': {}}


def fake_sq(codes):
    if SQ['fail']:
        raise OSError('quote source down')
    return {c: dict(SQ['q'][c]) for c in codes if c in SQ['q']}


dm.stock_quotes = fake_sq; dm.time.sleep = lambda x: None
CODES = [f'30000{i}.SZ' for i in range(1, 6)] + [f'6000{i:02d}.SH' for i in range(1, 20)]; NK = dm.CK
BOUGHT = [c_ for i, c_ in enumerate(CODES[:NK + 2]) if i not in (1, 3)]


def sq(day, px, prev=10.0, op=None, qt='13:45:03'):
    return dict(name='n', open=prev if op is None else op, prev=prev, px=px, bid=px - .01, ask=px + .01, day=day, qt=qt)


def with_list(bb, dd='2026-11-06'):
    for i, c_ in enumerate(CODES):
        bb.c.execute('insert or replace into combo_list values(?,?,?,?,?,?,?,?,?,?,?,?,?)', (dd, i + 1, c_, f'股{i + 1}', .02 - i * .001, i + 1, 10., 12., -.2, .04, 1.5, 1e8, 'BUY' if i < NK else 'reserve'))
    bb.c.commit()


def cst(bb):
    return dict(cash=round(dm.kv(bb.c, 'combo_cash'), 2), pos=dm.kv(bb.c, 'combo_pos') or {}, ps=dm.kv(bb.c, 'combo_pending_sell'), pb=dm.kv(bb.c, 'combo_pending_buy'))


# c1 signal: basket buys the first NK buyable names; a limit-up name and a name without a trade are replaced by reserves
c1 = fresh(); with_list(c1); INDEX['mode'] = 'mid'; ETF['closes'] = [(f'2026-11-0{i}', 6.4) for i in range(1, 6)]; D1 = '2026-11-09'
SQ['q'] = {c_: sq(D1, 10.5) for c_ in CODES}; SQ['q'][CODES[1]] = sq(D1, 12.0); SQ['q'][CODES[3]] = sq(D1, 0.0, op=0.0)        # 300002 at +20% limit, 300004 suspended
c1.open_day(D1); x = session(c1, D1, etf=6.5); t = c1.c.execute('select code,price,shares,fee,cash,time from combo_trades order by id').fetchall(); z = cst(c1)
check('basket bought the first NK buyable', [r[0] for r in t] == BOUGHT and len(BOUGHT) == NK, [r[0] for r in t])
lot0 = int(200000 / NK / (10.5 * 1.0015) // 100) * 100
check('basket near-equal slices, whole lots, 0.15% fee, little idle cash', all(r[2] % 100 == 0 and abs(r[3] - r[1] * r[2] * .0015) < 1e-6 and r[2] in (lot0, lot0 + 100) for r in t) and 0 <= z['cash'] < 10.5 * 100 * 1.0015, z['cash'])
check('basket and ETF filled on the same bar', t[0][5] == c1.c.execute('select time from trades').fetchone()[0] and st(c1)['shares'] > 0)
c1.close_day(x); nv = c1.c.execute('select cash,mv,nav from combo_nav').fetchone(); check('basket nav marks holdings', abs(nv[2] - (z['cash'] + sum(h['shares'] * 10.5 for h in z['pos'].values()))) < .01 and cst(c1)['ps'] is None, nv)
# c2 signal while holding adds nothing; close below MA5 marks the sell for both accounts
D2 = '2026-11-10'; SQ['q'] = {c_: sq(D2, 10.0) for c_ in CODES}; c1.open_day(D2); x = session(c1, D2, etf=6.0); check('basket no add while holding', len(c1.c.execute('select 1 from combo_trades').fetchall()) == NK)
ETF['closes'] = [(f'2026-11-0{i}', 6.6) for i in range(1, 6)]; c1.close_day(x); check('basket sell marked with the ETF', cst(c1)['ps'] == D2 and st(c1)['ps'] == D2, cst(c1)['ps'])
c1.combo_sell_open(); check('basket no same-day sell', len(cst(c1)['pos']) == NK)
# c3 next open: normal names sold at the open, one opens at the lower limit (sold at the close), one has no opening trade (waits a day)
D3 = '2026-11-11'; SQ['q'] = {c_: sq(D3, 9.9, op=9.8) for c_ in CODES}; SQ['q'][CODES[2]] = sq(D3, 8.0, op=8.0); SQ['q'][CODES[4]] = sq(D3, 0.0, op=0.0)
c1.open_day(D3); c1.fill_sell(q(D3, '09:30', 4000, 50000, 6.1, eopen=6.05)); c1.combo_sell_open(); c1.combo_sell_open(); z = cst(c1)
sl = c1.c.execute("select code,price,time from combo_trades where side='sell' order by id").fetchall()
check('basket sold the rest at the open', [r[0] for r in sl] == [c_ for c_ in BOUGHT if c_ not in (CODES[2], CODES[4])] and all(r[1] == 9.8 for r in sl) and sorted(z['pos']) == sorted([CODES[2], CODES[4]]) and z['ps'] == D2, sl)
SQ['q'][CODES[2]] = sq(D3, 8.3, op=8.0); x = session(c1, D3, fire_at=None, etf=6.1); sl = c1.c.execute("select code,price,time from combo_trades where side='sell' order by id").fetchall(); z = cst(c1)
check('lower-limit open sold at the close', sl[-1] == (CODES[2], 8.3, '15:00') and list(z['pos']) == [CODES[4]] and z['ps'] == D2, sl[-1])
c1.close_day(x); D4 = '2026-11-12'; SQ['q'] = {c_: sq(D4, 9.5, op=9.4) for c_ in CODES}; c1.open_day(D4); c1.combo_sell_open(); z = cst(c1)
check('suspended name sold when it reopens', not z['pos'] and z['ps'] is None and c1.c.execute("select price from combo_trades order by id desc").fetchone()[0] == 9.4, z)
tot = c1.c.execute("select sum(case side when 'buy' then -price*shares-fee else price*shares-fee end) from combo_trades").fetchone()[0]; check('basket cash equals the fills', abs(z['cash'] - (200000 + tot)) < .01, z['cash'])
# c4 no list: the ETF account trades as before, the basket logs a fault
c4 = fresh(); INDEX['mode'] = 'mid'; ETF['closes'] = [(f'2026-11-0{i}', 6.4) for i in range(1, 6)]; c4.open_day(D1); session(c4, D1, etf=6.5)
check('no list: ETF buys, basket does not', st(c4)['shares'] > 0 and not cst(c4)['pos'] and c4.c.execute("select 1 from events where kind='fault' and msg like '%no list%'").fetchone() is not None)
# c5 quote source down at the fill: error logged, ETF account unaffected, daemon keeps running
c5 = fresh(); with_list(c5); SQ['fail'] = True; c5.open_day(D1); x = session(c5, D1, etf=6.5); c5.close_day(x)
check('basket fault does not touch the ETF account', st(c5)['shares'] > 0 and not cst(c5)['pos'] and c5.c.execute("select 1 from events where kind='error' and msg like 'combo_buy%'").fetchone() is not None and c5.c.execute('select nav from nav').fetchone() is not None)
SQ['fail'] = False
# c6 high level: neither account trades
c6 = fresh(); with_list(c6); INDEX['mode'] = 'high'; c6.open_day(D1); session(c6, D1, etf=6.5); check('high level: basket does not open', not cst(c6)['pos'] and cst(c6)['pb'] is None and st(c6)['shares'] == 0)
INDEX['mode'] = 'mid'
# c7 stale list is flagged at the open
check('stale list flagged', dm.kv(c1.c, 'combo_today')['stale'] is True and dm.kv(c1.c, 'combo_today')['list_date'] == '2026-11-06')
h = page.render(c1.c); check('page shows the basket', '个股组合成交' in h and CODES[0][:6] in h and '510500 对照账户成交' in h)
h = page.render(c4.c); check('page renders without a list', '名单尚未生成' in h)
# 9 page renders with trades, signals and nav, and shows the pending sell
h = page.render(b.c); check('page has records', '买入' in h and '提示记录' in h and '510500' in h)
# ---- yearly rolling threshold (change of 2026-12-04): the value reached on 4% of the previous 1000 sessions, set on the year's first session
SEEDS = json.load(open(os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'seed', 'strength_seed.json')))['rows']


def seeded():
    x = fresh(); x.c.executemany("insert or ignore into strength values(?,?,'seed')", SEEDS); x.c.commit(); return x


def session_k(b, day, k, etf=6.5):
    """as session(), with the jump scaled by k"""
    c, oi = 4000.0, 50000.0
    for hm in g.SLOTS:
        if '13:15' <= hm <= '13:40':
            c += 12 * k; oi += 700 * k
        x = q(day, hm, c, oi, etf); b.snaps.append(x); b.close_bar(hm)
    return x


def strength_of(b, day):
    return g.day_strength(b.c.execute("select z30,oi30 from bars where date=? and hm>='13:05' and hm<='14:30'", (day,)).fetchall())


INDEX['mode'] = 'mid'; ETF['closes'] = [('2026-11-0%d' % i, 6.6) for i in range(1, 6)]
# r1 no history on record: the fixed value is used and nothing is stored
r0 = fresh(); r0.open_day('2026-11-09'); check('no history: fixed 2.191, not stored', r0.tau == g.TAU30 and dm.kv(r0.c, 'tau30_2026') is None, r0.tau)
session_k(r0, '2026-11-09', 1); full = strength_of(r0, '2026-11-09'); k_mid = 2.45 / full
# r2 with history: the 2026 value is computed from the sessions before 1 January and stored
r1 = seeded(); DB1 = dm.DB; r1.open_day('2026-11-09'); want = g.rolling_tau([v for d, v in SEEDS if d < '2026-01-01'])
check('2026 threshold from the previous 1000 sessions', abs(r1.tau - want) < 1e-12 and abs(want - 2.719) < .002 and dm.kv(r1.c, 'tau30_2026') == want and dm.kv(r1.c, 'today')['tau'] == want, r1.tau)
# r3 a signal between the old fixed value and the new one: the old rule fires, the new one does not
ra = fresh(); ra.open_day('2026-11-09'); session_k(ra, '2026-11-09', k_mid); sa = strength_of(ra, '2026-11-09')
x1 = session_k(r1, '2026-11-09', k_mid); s1 = strength_of(r1, '2026-11-09')
check('strength between 2.191 and the 2026 value', g.TAU30 < s1 < want and abs(s1 - sa) < 1e-9, s1)
check('old rule fires, rolling rule does not', ra.c.execute('select 1 from signals').fetchone() is not None and r1.c.execute('select 1 from signals').fetchone() is None and st(r1)['shares'] == 0)
# r4 the close stores the day's strength for later years
r1.close_day(x1); row = r1.c.execute("select s,src from strength where date='2026-11-09'").fetchone(); check('close stores the day strength', row is not None and abs(row[0] - s1) < 1e-12 and row[1] == 'live', row)
# r5 a strong signal still fires and buys on the next bar
r2 = seeded(); r2.open_day('2026-11-09'); session_k(r2, '2026-11-09', 1); sg = r2.c.execute('select hm,z30,oi30,action from signals').fetchone()
check('strong signal fires under the rolling rule', full > want and sg is not None and min(sg[1], sg[2]) >= want and st(r2)['shares'] > 0, (full, sg))
# r6 first session of a new year: a new value from the sessions before 1 January (own rows included), the old year's value untouched
r1.open_day('2027-01-04'); w27 = g.rolling_tau([r[0] for r in r1.c.execute("select s from strength where date<'2027-01-01' order by date").fetchall()])
check('2027 value set on the first session of 2027', abs(r1.tau - w27) < 1e-12 and dm.kv(r1.c, 'tau30_2027') == w27 and dm.kv(r1.c, 'tau30_2026') == want and w27 != want, (r1.tau, want))
r1.open_day('2027-01-05'); check('value kept for the rest of the year', r1.tau == w27)
# r7 a restart in the middle of the year reads the stored value even when history has changed
r1.c.execute("insert or replace into strength values('2026-12-30', 99, 'live')"); r1.c.commit(); dm.DB = DB1; r1b = dm.Bot(); r1b.open_day('2027-01-06'); fresh_value = g.rolling_tau([r[0] for r in r1b.c.execute("select s from strength where date<'2027-01-01' order by date").fetchall()])
check('restart reads the stored value, not a recomputed one', r1b.tau == w27 and fresh_value != w27, (r1b.tau, fresh_value))
h = page.render(r1.c); check('page shows the threshold in force', f'{w27:.2f}' in h and '按年滚动' in h)
print('all passed', ok)
