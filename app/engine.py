"""Pure calculations for the live rule in output/live_spec.json. Standard library only.
Bars are end-labelled 5-min slots. This file is replayed against history before deployment (live/replay_test.py)."""
import math
from datetime import date, timedelta

TAU30 = 2.191            # the fixed value used until 2026-12-04; now only the fallback when the rolling value cannot be computed
TAU_SHARE = 0.04         # the threshold is the value that this share of the previous TAU_N sessions reaches
TAU_N = 1000
TAU_MIN = 500            # fewer earlier sessions than this: no rolling value
WINDOW = ('13:05', '14:30')
LEVEL_N = 1000
HIGH = 2 / 3
LOW = 1 / 3
EXCLUDE = ('09:35', '09:40')


def _slots():
    s = [f'09:{m:02d}' for m in range(35, 60, 5)] + [f'10:{m:02d}' for m in range(0, 60, 5)] + [f'11:{m:02d}' for m in range(0, 35, 5)]
    s += [f'13:{m:02d}' for m in range(5, 60, 5)] + [f'14:{m:02d}' for m in range(0, 60, 5)] + ['15:00']
    assert len(s) == 48
    return s


SLOTS = _slots()


def third_friday(y, m):
    d = date(y, m, 1)
    return d + timedelta(days=(4 - d.weekday()) % 7 + 14)


def front_contract(d, prod='IF'):
    """nearest expiry that is not on its expiry day, as in build_fut.chain"""
    y, m = d.year, d.month
    while True:
        if d < third_friday(y, m):
            return f'{prod}{y % 100:02d}{m:02d}'
        m += 1
        if m == 13:
            y, m = y + 1, 1


def returns(bars, pc, poi):
    """bars: list of (hm, close, oi) in slot order. Returns list of (hm, r, doi); r/doi None when the previous value is unknown."""
    out = []; pcl, po = pc, poi; prev_i = None
    for hm, c, oi in bars:
        i = SLOTS.index(hm)
        contiguous = (prev_i is None and i == 0) or (prev_i is not None and i == prev_i + 1)
        r = math.log(c / pcl) if pcl and contiguous else None
        d = oi - po if po is not None and contiguous else None
        out.append((hm, r, d)); pcl, po, prev_i = c, oi, i
    return out


def day_stats(bars, pc, poi):
    """mean squared bar return and OI change over core bars; None unless all 48 bars exist"""
    if len(bars) != 48:
        return None
    x = [(r, d) for hm, r, d in returns(bars, pc, poi) if hm not in EXCLUDE and r is not None and d is not None]
    if not x:
        return None
    return sum(r * r for r, _ in x) / len(x), sum(d * d for _, d in x) / len(x)


def scales(prior):
    """prior: (v2, o2) of earlier days, oldest first. sig and soi from the last 20, needs at least 15."""
    p = prior[-20:]
    if len(p) < 15:
        return None
    return math.sqrt(sum(a for a, _ in p) / len(p)), math.sqrt(sum(b for _, b in p) / len(p))


def z30(rets, hm, sig, soi):
    """rets from returns(); last six bars ending at hm must all exist"""
    i = [x[0] for x in rets].index(hm)
    if i < 5:
        return None
    w = rets[i - 5:i + 1]
    if any(r is None or d is None for _, r, d in w):
        return None
    return sum(x[1] for x in w) / (sig * math.sqrt(6)), sum(x[2] for x in w) / (soi * math.sqrt(6))


def in_window(hm):
    return WINDOW[0] <= hm <= WINDOW[1]


def rolling_tau(strengths):
    """strengths: one number per earlier session, oldest first = the largest min(z30, oi30) of that session's 13:05-14:30 bars.
    Returns the value that TAU_SHARE of the last TAU_N sessions reach (with 1000 sessions: the 40th largest), or None when history is short.
    Set on the first session of each year from the sessions before it and kept for that year (output/live_spec.json)."""
    x = sorted(strengths[-TAU_N:])
    if len(x) < TAU_MIN:
        return None
    return x[math.ceil((1 - TAU_SHARE) * (len(x) - 1) - 1e-9)]


def day_strength(pairs):
    """pairs: (z30, oi30) of the window bars of one session; None when no bar has both"""
    v = [min(z, o) for z, o in pairs if z is not None and o is not None]
    return max(v) if v else None


def fires(z, o, tau=TAU30):
    return z >= tau and o >= tau


def level(closes):
    """closes: index closes oldest first, the last one is the prior close. Share of the previous 1000 below it."""
    if len(closes) < LEVEL_N + 1:
        return None
    p = closes[-1]; w = closes[-LEVEL_N - 1:-1]
    return sum(1 for x in w if x < p) / LEVEL_N


def level_tag(q):
    return 'high' if q > HIGH else ('low' if q < LOW else 'mid')


def below_ma5(closes):
    """closes oldest first, the last is today"""
    return len(closes) >= 5 and closes[-1] < sum(closes[-5:]) / 5
