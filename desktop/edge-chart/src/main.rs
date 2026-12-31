#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! EDGE native chart: candles from the same OANDA feed as the web chart, drawn through the GPU.
//! Launched by the EDGE desktop shell. Reads EDGE_OANDA_TOKEN (and optional EDGE_OANDA_BASE) from the environment.

use chrono::{DateTime, Datelike, Offset, TimeZone, Timelike};
use chrono_tz::America::New_York;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ───────────────────────── style (edit to taste) ─────────────────────────
const BG: Color32 = Color32::BLACK;
const GRID: Color32 = Color32::from_rgb(0x1a, 0x32, 0x60); // web chart grid #1a3260
const AXIS_TXT: Color32 = Color32::from_rgb(0xe8, 0xf0, 0xff);
const UP_FILL: Color32 = Color32::from_rgb(0, 230, 118);
const UP_LINE: Color32 = Color32::from_rgb(4, 54, 31);
const DN_FILL: Color32 = Color32::from_rgb(255, 68, 68);
const DN_LINE: Color32 = Color32::from_rgb(74, 10, 10);
const BODY_RATIO: f32 = 0.70; // body width as a share of the bar spacing (NinjaTrader is ~0.70)
const WICK_PTS: f32 = 1.0; // wick + outline thickness in points (1px at 100% scaling, 2px at 150-200%)
const RIGHT_GAP_BARS: f32 = 8.0;
const RANGE_TICKS: f64 = 400.0; // the "400R" chart: every bar spans this many ticks (NQ/ES tick = 0.25 -> 100 points)
const EMA_FAST: usize = 14; // range chart: not drawn any more, still the T / M / B trend filter (14 vs 50); also the 2m EMA 14
const EMA_MID: usize = 28; // range chart: drawn in the 14's old colour
const EMA_SLOW: usize = 50;
const D_EMA_FAST: usize = 14; // daily chart, shown with the VWAP button: blue (purple on the intraday chart)
const D_EMA_SLOW: usize = 31; // red
const BIG_SWING: usize = 5; // 400R: big swings (NinjaTrader's Swing indicator, strength 5) = solid lines
const SMALL_SWING: usize = 2; // 400R: small swings = stars
const AXIS_W: f32 = 96.0;
const AXIS_H: f32 = 28.0;
// ─────────────────────────────────────────────────────────────────────────


#[derive(Clone, Copy, Debug)]
struct Candle {
    t: i64, // unix seconds, UTC
    e: i64, // ET wall-clock seconds (same as the web chart's "chart time")
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64, // volume (0 = the feed sent none)
    done: bool,
}

const SYMS: [(&str, &str); 7] = [
    ("ES", "SPX500_USD"),
    ("NQ", "NAS100_USD"),
    ("GC", "XAU_USD"),
    ("CL", "WTICO_USD"),
    ("NG", "NATGAS_USD"),
    ("DXY", ""), // NinjaTrader only (no OANDA feed): shown while EdgeFeed is connected for it
    ("BTC", "BTC-USD"), // Coinbase BTC-USD spot (public, no key); NinjaTrader's BTC futures take over while EdgeFeed is connected for it
];
const TFS: [(&str, &str, i64); 10] = [
    ("2m", "M2", 120),
    ("5m", "M5", 300),
    ("30m", "M30", 1800),
    ("1h", "H1", 3600),
    ("4h", "H4", 14400),
    ("8h", "H8", 28800),
    ("D", "D", 86400),
    ("W", "W", 604800),
    ("400R", "RANGE", 300), // range bars built from 1-minute candles (300 = treated like an intraday chart for sessions/levels)
    ("1k", "RANGE", 86400), // 1000 pt bars stacked from the 400R ones (the web's 1k chart); a bar lasts days, so none of the intraday extras
];
const INTRA_TFS: [&str; 4] = ["2m", "5m", "30m", "1h"];
const HTFS: [(&str, &str, u32); 4] = [("1H", "H1", 1500), ("4H", "H4", 1000), ("8H", "H8", 700), ("D", "D", 500)];
const FUTURES: [&str; 7] = ["ES", "NQ", "CL", "GC", "NG", "DXY", "BTC"]; // sessions open 18:00 ET (the web chart's FUTURES_ALIGN_SYMS)

fn inst_for(sym: &str) -> &'static str {
    SYMS.iter().find(|s| s.0 == sym).map(|s| s.1).unwrap_or("NAS100_USD")
}
fn tick_size(sym: &str) -> f64 {
    match sym {
        "GC" => 0.1,
        "CL" => 0.01,
        "NG" => 0.001,
        "DXY" => 0.005,
        "BTC" => 5.0,
        _ => 0.25,
    }
}
fn align_for(sym: &str) -> i64 {
    if sym == "BTC" {
        return -1; // UTC buckets (00:00 UTC days, Monday 00:00 UTC weeks) - see agg_m1
    }
    if FUTURES.contains(&sym) { 18 } else { 17 }
}

/// EDGE symbol names that map onto the symbols this chart knows.
fn canon_sym(s: &str) -> String {
    let s = s.to_uppercase();
    match s.as_str() {
        "MNQ" | "NNQ" => "NQ",
        "MES" | "NES" => "ES",
        "MGC" | "1OZ" | "QO" => "GC",
        "MCL" | "QM" => "CL",
        "MNG" | "QG" => "NG",
        "GOLD" => "GC",
        "OIL" => "CL",
        "NATGAS" => "NG",
        "DX" | "USDX" => "DXY",
        "MBT" => "BTC",
        other => other,
    }
    .to_string()
}

/// EDGE timeframe names -> this chart's labels
fn canon_tf(s: &str) -> String {
    let t = s.to_lowercase();
    let m = match t.as_str() {
        "1d" | "d" | "1y" | "1m" => "D",
        "1w" | "w" => "W",
        "400r" => "400R",
        "1000r" => "1k", // the web's name for it
        other => other,
    };
    if TFS.iter().any(|x| x.0 == m) { m.to_string() } else { "5m".to_string() }
}

fn off(t: i64) -> i64 {
    New_York.timestamp_opt(t, 0).single().map(|d| d.offset().fix().local_minus_utc() as i64).unwrap_or(-18000)
}

/// Alt+E puts the stop this many points past your entry.
const BE_PTS: f64 = 10.0;

/// One working NinjaTrader order on the chart's symbol.
#[derive(Clone, PartialEq)]
struct LiveOrd {
    id: String,
    is_stop: bool,                 // stop-type price (stop order) vs limit-type (limit / target)
    px: f64,
    val: Option<(f64, f64)>,       // exit orders only: (position average price, signed dollars per point)
    entry: bool,                   // a waiting ENTRY order (no position yet, or it adds to the position), not a stop / target
    buy: bool,
    qty: f64,
    acct: String,
    inst: String,                  // contract the order is on (NQ, MNQ, NNQ ...)
    oco: String,                   // EdgeFeed: the id a stop and its own target share ("" = unknown)
}

#[derive(Default)]
struct Shared {
    main: Vec<Candle>,
    daily: Vec<Candle>,
    m5: Vec<Candle>,
    h4: Vec<Candle>, // NQ 4h bars (18:00 ET anchor) behind the 4h 21 EMA on the 2m - 1h charts
    k1f: Option<K1Form>,     // the forming 1k bar and both EMAs up to the bar before it: the 400R chart moves its 1k lines with the live price from these
    k1e: Option<(f64, f64)>, // 1k EMA 13 / 50 of the NQ futures 1k bars (futures prices), kept by k1_poll
    k1l: Option<(f64, f64, i64)>, // previous 1k candle: high, low (futures prices) and when the forming one opened (ET wall-clock seconds), kept by k1_poll for the timeframe charts
    vol_seen: bool,          // the chart on screen has candles with volume (the daily VWAP button is hidden when it has none)
    k1b: Arc<Vec<Candle>>,   // the whole 400R history behind the 1k bars (futures prices, oldest first), kept by k1_poll: the 1k chart is stacked from it
    k1b_v: u64,              // bumps when k1b changes
    k1_fast: bool,           // the 1k chart is up without NinjaTrader: k1_poll reads the new rows as often as the 400R chart does
    k1_want: bool,           // a chart is showing the 1k EMAs (MA button or INTRADAY): k1_poll only works while this is set
    htf: Vec<Candle>,
    status: String,
    version: u64, // bumps when a fresh full load replaces the main data
    asked: (String, String), // symbol / timeframe last requested by the buttons
    want: u64,               // bumps when that changes
    have: u64,               // `want` of the request `main` belongs to: while they differ, `main` is the previous view and is not drawn
    nt: HashMap<String, Vec<Candle>>, // 1-minute futures bars pushed by NinjaTrader, per symbol
    nt_r: HashMap<String, Vec<Candle>>, // NinjaTrader's own 400-range bars (exact tick fills), per symbol; the 400R chart uses these when present
    nt_d: HashMap<String, Vec<Candle>>, // NinjaTrader's own daily bars (long history for D / W / levels)
    nt_conns: HashMap<String, usize>, // open NinjaTrader connections per symbol
    cfd_last: HashMap<String, (f64, i64)>, // newest OANDA 1m close per symbol (price, ms), kept by gap_poll: a ray placed on the futures chart measures its gap against it
    nt_owner: HashMap<String, String>, // canonical symbol -> raw NinjaTrader symbol that feeds it (MNQ and NQ must not both write the same bars)
    src: String,                      // "NT" or "OANDA" (shown in the toolbar)
    ord_sym: String,                  // chart symbol whose live orders the poller fetches
    entries: Vec<(f64, f64, f64, f64, String, String)>, // open positions on this symbol: (average price, +1 long / -1 short, contracts, dollars per point, account, contract e.g. NQ / NNQ)
    orders: Vec<LiveOrd>, // NinjaTrader orders working right now - futures prices, same as the NT candles
    toast: Option<(String, bool, std::time::Instant)>, // short message on the chart (text, ok, when)
    link_state: u8,                   // 2nd+ window: 1 = receiving NinjaTrader from the first window, 2 = first window is not sharing it
    force_cfd: bool,                  // the FUT | CFD switch is on CFD: ignore NinjaTrader and use the OANDA feed
    btc_ema: Arc<HashMap<String, Vec<Candle>>>, // Coinbase bars behind the BTC EMA-50 lines, per grain (M5 / H1 / D / W / H8)
    btc_ema_at: Option<std::time::Instant>,     // when they were last fetched (refreshed every 5 minutes)
    btc_ema_busy: bool,
    btc_tick: Option<(f64, i64)>, // latest Coinbase BTC-USD trade (price, unix seconds), from the websocket
    btc_ws_started: bool,
    tp_atms: Vec<AtmInfo>, // ATM templates found by EdgeFeed (trade panel)
    tp_accts: Vec<String>, // connected NinjaTrader accounts (trade panel)
    tp_up: bool, // EdgeFeed in NinjaTrader answered the last poll: the TRADE panel and button only exist while this is true
}

enum Req {
    Load { sym: String, tf: String, htf: String, seq: u64 }, // htf is an HTFS label, fetched in parallel with the main data
    Htf { sym: String, tf: String }, // tf is an HTFS label
    Nt { sym: String },              // NinjaTrader pushed new bars
    NtGone { sym: String },          // a NinjaTrader connection closed
}

fn fetch(base: &str, tok: &str, inst: &str, gran: &str, count: u32, align: i64) -> Result<Vec<Candle>, String> {
    fetch_ex(base, tok, inst, gran, count, align, None)
}

fn fetch_ex(base: &str, tok: &str, inst: &str, gran: &str, count: u32, align: i64, to: Option<i64>) -> Result<Vec<Candle>, String> {
    if inst.is_empty() {
        return Err("DXY only works while NinjaTrader is live (EdgeFeed on a DX chart)".into());
    }
    if inst == "BTC-USD" {
        return fetch_cb(gran, count, to);
    }
    let to_q = to
        .and_then(|t| DateTime::from_timestamp(t, 0))
        .map(|d| format!("&to={}", d.format("%Y-%m-%dT%H:%M:%SZ")))
        .unwrap_or_default();
    let wk = if gran == "W" { "&weeklyAlignment=Sunday" } else { "" };
    let url = format!(
        "{base}/v3/instruments/{inst}/candles?granularity={gran}&price=M&count={count}&alignmentTimezone=America%2FNew_York&dailyAlignment={align}{wk}{to_q}"
    );
    let resp = ureq::get(&url)
        .set("Authorization", &format!("Bearer {tok}"))
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("OANDA returned HTTP {code} (check the token)"),
            other => format!("network error: {other}"),
        })?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("bad JSON: {e}"))?;
    let arr = v["candles"].as_array().ok_or("no candles in response")?;
    let mut out: Vec<Candle> = Vec::with_capacity(arr.len());
    for c in arr {
        let t = c["time"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        let m = &c["mid"];
        let p = |k: &str| m[k].as_str().and_then(|s| s.parse::<f64>().ok());
        if let (Some(t), Some(o), Some(h), Some(l), Some(cl)) = (t, p("o"), p("h"), p("l"), p("c")) {
            let t = t.timestamp();
            if out.last().map_or(true, |x| t > x.t) {
                out.push(Candle { t, e: t + off(t), o, h, l, c: cl, v: c["volume"].as_f64().unwrap_or(0.0), done: c["complete"].as_bool() != Some(false) });
            }
        }
    }
    Ok(out)
}

// ───────────────────────── BTC from Coinbase (BTC-USD spot, public, no key) ─────────────────────────
static CB_GATE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// Coinbase's public API allows about 10 requests a second per IP: every request takes a slot here (about 7 a second in total, all threads together).
fn cb_gate() {
    let wait = {
        let mut g = CB_GATE.lock().unwrap();
        let now = std::time::Instant::now();
        let at = match *g {
            Some(t) if t > now => t,
            _ => now,
        };
        *g = Some(at + Duration::from_millis(140));
        at.saturating_duration_since(now)
    };
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
}
/// Coinbase granularity (seconds) a chart granularity is built from; bigger ones are rolled up from it.
fn cb_base(g: &str) -> i64 {
    match g {
        "M1" | "M2" => 60,
        "M5" => 300,
        "M30" => 900,
        "H1" | "H4" | "H8" => 3600,
        _ => 86400,
    }
}
/// Start of the bucket a time falls in: UTC aligned (4h / 8h / day from 00:00 UTC, week from Monday 00:00 UTC), like the web chart's BTC.
fn cb_bucket(g: &str, t: i64) -> i64 {
    if g == "W" {
        (t + 259200).div_euclid(604800) * 604800 - 259200
    } else {
        let s = gran_secs(g);
        t.div_euclid(s) * s
    }
}
/// The most bars one load can pull (40 pages of 300 rows).
fn cb_max_bars(g: &str) -> u32 {
    let per = (gran_secs(g) / cb_base(g)).max(1);
    (12000 / per) as u32
}
/// Rows (time, open, high, low, close), any order -> chart candles of granularity `g`, oldest first. The oldest bucket may be partial: dropped.
fn cb_roll(mut rows: Vec<(i64, f64, f64, f64, f64, f64)>, g: &str, now: i64, count: usize) -> Vec<Candle> {
    rows.sort_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    let span = gran_secs(g);
    let mut out: Vec<Candle> = vec![];
    let mut last_b = i64::MIN;
    for (t, o, h, l, c, v) in rows {
        let b = cb_bucket(g, t);
        if b == last_b {
            let k = out.last_mut().unwrap();
            k.h = k.h.max(h);
            k.l = k.l.min(l);
            k.c = c;
            k.v += v;
        } else {
            out.push(Candle { t: b, e: b + off(b), o, h, l, c, v, done: b + span <= now });
            last_b = b;
        }
    }
    if out.len() > 1 {
        out.remove(0);
    }
    if out.len() > count {
        let cut = out.len() - count;
        out.drain(..cut);
    }
    out
}
fn fetch_cb(gran: &str, count: u32, to: Option<i64>) -> Result<Vec<Candle>, String> {
    let base = cb_base(gran);
    let per = (gran_secs(gran) / base).max(1);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let want = ((count as i64 + 1) * per).min(12000);
    let fmt = |t: i64| DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default();
    let mut rows: Vec<(i64, f64, f64, f64, f64, f64)> = vec![];
    let mut end = to.unwrap_or(now);
    let mut pages = 0;
    while (rows.len() as i64) < want && pages < 40 {
        pages += 1;
        let start = end - 300 * base;
        let url = format!("https://api.exchange.coinbase.com/products/BTC-USD/candles?granularity={base}&start={}&end={}", fmt(start), fmt(end));
        cb_gate();
        let resp = ureq::get(&url)
            .set("User-Agent", "EDGE")
            .timeout(Duration::from_secs(15))
            .call()
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => format!("Coinbase returned HTTP {code}"),
                other => format!("network error: {other}"),
            })?;
        let v: serde_json::Value = resp.into_json().map_err(|e| format!("bad JSON: {e}"))?;
        let arr = v.as_array().ok_or("no candles in the Coinbase response")?;
        if arr.is_empty() {
            break; // start of history
        }
        for r in arr {
            // [time, low, high, open, close, volume]
            let f = |i: usize| r.get(i).and_then(|x| x.as_f64());
            if let (Some(t), Some(l), Some(h), Some(o), Some(c)) = (f(0), f(1), f(2), f(3), f(4)) {
                rows.push((t as i64, o, h, l, c, f(5).unwrap_or(0.0)));
            }
        }
        end = start;
    }
    if rows.is_empty() {
        return Err("no BTC candles from Coinbase".into());
    }
    Ok(cb_roll(rows, gran, now, count as usize))
}

// ───────────────────────── ENTRY pane (2m + INTRADAY only) ─────────────────────────
// The "ENTRY" ADMF Pine script with its saved settings: length 14, price factored in, A/D weight 0.7, SMA 20, Bollinger 2.
#[derive(Clone, Copy, Default)]
struct EntryPt {
    ln: Option<f64>,
    band: Option<(f64, f64, f64)>, // (MA, upper, lower)
}

fn entry_calc(cs: &[Candle]) -> Vec<EntryPt> {
    const LEN: usize = 14;
    const W: f64 = 0.7;
    const ML: usize = 20;
    let mut out = vec![EntryPt::default(); cs.len()];
    let (mut r, mut sum) = (0.0, 0.0);
    for i in 0..cs.len() {
        let c = cs[i];
        let mut q = 0.0;
        if i > 0 {
            let pc = cs[i - 1].c;
            let tr = (c.h - c.l).max((c.h - pc).abs()).max((c.l - pc).abs());
            if tr > 0.0 {
                q = (c.c - pc) / tr;
            }
        }
        let sign = if q > 0.0 { 1.0 } else if q < 0.0 { -1.0 } else { 0.0 };
        let x = c.v * (c.h + c.l + c.c) / 3.0 * ((1.0 - W) * q + sign * W);
        if i < LEN {
            sum += x;
            if i + 1 < LEN {
                continue;
            }
            r = sum / LEN as f64; // Pine ta.rma: seeded with the SMA
        } else {
            r = (r * (LEN - 1) as f64 + x) / LEN as f64;
        }
        out[i].ln = Some(r);
        if i + 1 < LEN + ML - 1 {
            continue;
        }
        let win = &out[i + 1 - ML..=i];
        let m = win.iter().filter_map(|p| p.ln).sum::<f64>() / ML as f64;
        let var = win.iter().filter_map(|p| p.ln).map(|v| (v - m) * (v - m)).sum::<f64>() / ML as f64;
        let d = 2.0 * var.sqrt(); // Pine ta.stdev (population)
        out[i].band = Some((m, m + d, m - d));
    }
    out
}

/// Draws bars `i0..=i1` into `r`. `x_of` is the price chart's own bar -> x mapping, so the two stay aligned.
fn entry_paint(painter: &egui::Painter, r: Rect, cs: &[Candle], i0: usize, i1: usize, x_of: &dyn Fn(usize) -> f32, hair: f32) {
    let start = i0.saturating_sub(600); // the 14-bar RMA has fully settled long before this
    let pts = entry_calc(&cs[start..=i1]);
    let at = |i: usize| pts[i - start];
    let (mut lo, mut hi) = (0.0f64, 0.0f64);
    for i in i0..=i1 {
        let p = at(i);
        for v in [p.ln, p.band.map(|b| b.0), p.band.map(|b| b.1), p.band.map(|b| b.2)].into_iter().flatten() {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if hi - lo <= 0.0 {
        return;
    }
    let pad = (hi - lo) * 0.07;
    let (lo, hi) = (lo - pad, hi + pad);
    let y = |v: f64| r.bottom() - ((v - lo) / (hi - lo)) as f32 * r.height();
    let clip = painter.with_clip_rect(r);
    let step = nice_step((hi - lo) / 4.0);
    let mut g = (lo / step).ceil() * step;
    while g < hi {
        clip.line_segment([Pos2::new(r.left(), y(g)), Pos2::new(r.right(), y(g))], Stroke::new(hair, GRID));
        g += step;
    }
    let series = |f: &dyn Fn(EntryPt) -> Option<f64>| -> Vec<Pos2> { (i0..=i1).filter_map(|i| f(at(i)).map(|v| Pos2::new(x_of(i), y(v)))).collect() };
    let (teal, red) = (Color32::from_rgb(0x26, 0xa6, 0x9a), Color32::from_rgb(0xef, 0x53, 0x50));
    let all = entry_calc(cs); // from all loaded candles, so scrolling never changes the tint or the marks
    { // tint: red under zero / green over zero while the bands are tight there (see entry_side)
        let (bw, y0, now_s) = (if i1 > i0 { (x_of(i1) - x_of(i0)) / (i1 - i0) as f32 } else { 6.0 }, y(0.0).clamp(r.top(), r.bottom()), now_ms() / 1000);
        let (mut run, mut rx) = (0i32, 0.0f32);
        for i in i0..=i1 + 1 {
            let k = if i <= i1 && cs[i].t + 120 <= now_s { entry_side(&all, i) } else { 0 };
            if k == run {
                continue;
            }
            if run != 0 {
                let x1 = x_of(i - 1) + bw / 2.0;
                let (rc, col) = if run < 0 { (Rect::from_min_max(Pos2::new(rx, y0), Pos2::new(x1, r.bottom())), hexc(0xff3b3b, 0.22)) } else { (Rect::from_min_max(Pos2::new(rx, r.top()), Pos2::new(x1, y0)), hexc(0x00c853, 0.20)) };
                clip.rect_filled(rc, 0.0, col);
            }
            run = k;
            rx = if k != 0 { x_of(i) - bw / 2.0 } else { 0.0 };
        }
    }
    { // faint shading between the two bands
        let (u, d) = (series(&|p| p.band.map(|b| b.1)), series(&|p| p.band.map(|b| b.2)));
        let col = Color32::from_rgba_unmultiplied(80, 130, 255, 23);
        let mut m = egui::Mesh::default();
        for (k, (a, b)) in u.iter().zip(d.iter()).enumerate() {
            m.colored_vertex(*a, col);
            m.colored_vertex(*b, col);
            if k > 0 { let n = (k * 2) as u32; m.add_triangle(n - 2, n - 1, n); m.add_triangle(n - 1, n + 1, n); }
        }
        clip.add(egui::Shape::mesh(m));
    }
    clip.extend(egui::Shape::dashed_line(&series(&|p| p.band.map(|b| b.1)), Stroke::new(1.3, Color32::from_rgb(0xff, 0x4d, 0x78)), 7.0, 6.0));
    clip.extend(egui::Shape::dashed_line(&series(&|p| p.band.map(|b| b.2)), Stroke::new(1.3, Color32::from_rgb(0x2f, 0xe0, 0x7a)), 7.0, 6.0));
    // zero line: one pixel-snapped bar per colour run, so there are no seams
    let px = 1.0 / hair; // physical pixels per point
    let snap = |v: f32| (v * px).round() / px;
    let (zy, zh) = (snap(y(0.0)), snap(1.2));
    let up_at = |i: usize| at(i).ln.map(|v| v >= 0.0);
    let mut i = i0 + 1;
    while i <= i1 {
        let Some(up) = up_at(i) else { i += 1; continue };
        let x0 = snap(x_of(i - 1));
        while i <= i1 && up_at(i) == Some(up) { i += 1; }
        clip.rect_filled(Rect::from_min_max(Pos2::new(x0, zy), Pos2::new(snap(x_of(i - 1)), zy + zh)), 0.0, if up { rgb(0x00e676) } else { red });
    }
    for (w, a) in [(13.0, 11u8), (9.5, 15), (6.5, 22), (4.0, 34)] { // soft glow around the main line
        clip.add(egui::Shape::line(series(&|p| p.ln), Stroke::new(w, Color32::from_rgba_unmultiplied(0xd4, 0xff, 0x00, a))));
    }
    clip.add(egui::Shape::line(series(&|p| p.ln), Stroke::new(2.0, Color32::from_rgb(0xd4, 0xff, 0x00))));
    // two-colour average: one continuous line per colour run, each segment coloured by the bar it ends on
    let side = |i: usize| match (at(i - 1).band, at(i).band, at(i).ln) {
        (Some(_), Some(b), Some(v)) => Some(v >= b.0),
        _ => None,
    };
    let ma = |i: usize| at(i).band.map(|b| Pos2::new(x_of(i), y(b.0)));
    let mut i = i0 + 1;
    while i <= i1 {
        let Some(up) = side(i) else { i += 1; continue };
        let mut run: Vec<Pos2> = ma(i - 1).into_iter().collect();
        while i <= i1 && side(i) == Some(up) {
            run.extend(ma(i));
            i += 1;
        }
        clip.add(egui::Shape::line(run, Stroke::new(2.0, if up { teal } else { red })));
    }
    { // 15m line (see entry_15m): blue dashed, a white dot where it turned, under the marks
        let p: Vec<usize> = entry_15m(cs, now_ms() / 1000).into_iter().filter(|&i| all[i].ln.is_some()).collect();
        let a = p.iter().rposition(|&i| i <= i0).unwrap_or(0);
        let b = p.iter().position(|&i| i >= i1).unwrap_or(p.len().saturating_sub(1));
        if !p.is_empty() && a <= b {
            let col = rgb(0x4d94ff);
            let v: Vec<Pos2> = p[a..=b].iter().map(|&i| Pos2::new(x_of(i), y(all[i].ln.unwrap_or(0.0)))).collect();
            for s in v.windows(2) {
                clip.extend(egui::Shape::dashed_line(s, Stroke::new(2.0, col), 10.0, 3.0)); // each piece starts its own dashes, so they don't crawl on scroll
            }
            for i in entry_15m_turns(&p, |i| all[i].ln.unwrap_or(0.0)) {
                if i >= i0 && i <= i1 {
                    clip.circle(Pos2::new(x_of(i), y(all[i].ln.unwrap_or(0.0))), 4.5, Color32::WHITE, Stroke::new(2.0, col));
                }
            }
            let k = p[p.len() - 1];
            if k <= i1 && x_of(k) + 30.0 < r.right() {
                clip.text(Pos2::new(x_of(k) + 6.0, y(all[k].ln.unwrap_or(0.0))), Align2::LEFT_CENTER, "15m", FontId::monospace(9.0), col);
            }
        }
    }
    // Bull / Bear swing marks. Filled dot = the turn (Bear pink, Bull orange). Ring on the line = the candle where the signal came in, with a stem to its label (Bear red, Bull green).
    // The label stays straight above (Bear) or below (Bull) its candle, clear of the line, the dots and the other labels where there is room.
    let ly = |i: usize| all[i].ln.map(|v| y(v)).unwrap_or(r.center().y);
    let sw: Vec<(usize, usize, bool, bool)> = entry_swings(cs, &all, now_ms() / 1000).into_iter().filter(|s| s.1 >= i0 && s.0 <= i1).collect();
    let bar = if i1 > i0 { (x_of(i1) - x_of(i0)) / (i1 - i0) as f32 } else { 6.0 };
    let near = (30.0 / bar.abs().max(0.5)).ceil() as usize + 1;
    // how many pieces of the yellow line near candle c run through this box
    let line_hit = |c: usize, b: Rect| -> usize {
        ((i0 + 1).max(c.saturating_sub(near))..=i1.min(c + near))
            .filter(|&i| {
                let (x0, x1, a0, a1) = (x_of(i - 1), x_of(i), ly(i - 1), ly(i));
                x1 >= b.left() && x0 <= b.right() && (0..=4).any(|q| { let t = q as f32 / 4.0; b.contains(Pos2::new(x0 + (x1 - x0) * t, a0 + (a1 - a0) * t)) })
            })
            .count()
    };
    let mut put: Vec<(f32, f32, f32)> = vec![]; // x, y, width of each label
    for &(_, i, bear, zero) in &sw {
        let (lw, x, yb) = (if zero { 46.0f32 } else { 34.0 }, x_of(i), ly(i));
        let sgn = if bear { -1.0f32 } else { 1.0 };
        let (mut best, mut bc) = ((yb + sgn * 14.0).min(r.bottom() - 10.0).max(r.top() + 10.0), f32::MAX);
        let mut dy = 18.0f32;
        while dy <= 100.0 {
            let b = yb + sgn * dy;
            if b >= r.top() + 9.0 && b <= r.bottom() - 9.0 {
                let mut c = dy * 0.06 + 4.0 * line_hit(i, Rect::from_center_size(Pos2::new(x, b), Vec2::new(lw + 6.0, 20.0))) as f32;
                c += 12.0 * sw.iter().filter(|q| (x_of(q.0) - x).abs() < lw / 2.0 + 6.0 && (ly(q.0) - b).abs() < 13.0).count() as f32;
                c += 30.0 * put.iter().filter(|q| (q.0 - x).abs() < (q.2 + lw) / 2.0 + 3.0 && (q.1 - b).abs() < 17.0).count() as f32;
                if c < bc {
                    bc = c;
                    best = b;
                }
            }
            dy += 4.0;
        }
        put.push((x, best, lw));
    }
    for (&(p, i, bear, zero), &(x, by, lw)) in sw.iter().zip(put.iter()) {
        let col = rgb(if bear { 0xff3b3b } else { 0x00c853 });
        let sy = ly(i);
        clip.line_segment([Pos2::new(x, sy), Pos2::new(x, by)], Stroke::new(1.0_f32, col));
        let lb = Rect::from_center_size(Pos2::new(x, by), Vec2::new(lw, 14.0));
        clip.rect_filled(lb, 3.0, col);
        clip.circle(Pos2::new(x, sy), 3.5, BG, Stroke::new(1.6_f32, col));
        clip.circle_filled(Pos2::new(x_of(p), ly(p)), 4.0, rgb(if bear { 0xff2bd6 } else { 0xff9f1a }));
        clip.text(lb.center(), Align2::CENTER_CENTER, match (bear, zero) { (true, false) => "Bear", (false, false) => "Bull", (true, true) => "Bear 0", _ => "Bull 0" }, FontId::monospace(10.0), Color32::WHITE);
    }
    { // DIV bars along the top (see entry_divs): same pink / cyan as the dots. Cyan drops to a second row where both are on
        let on = entry_divs(cs, &all, now_ms() / 1000);
        for (k, col) in [(1u8, rgb(0xff2bd6)), (2, rgb(0x00e5ff))] {
            let mut i = i0;
            while i <= i1 {
                if on[i] & k == 0 {
                    i += 1;
                    continue;
                }
                let (a, mut both) = (i, false);
                while i <= i1 && on[i] & k != 0 {
                    both |= on[i] == 3;
                    i += 1;
                }
                let (x0, x1) = (x_of(a) - bar / 2.0, x_of(i - 1) + bar / 2.0);
                let top = r.top() + if k == 2 && both { 8.0 } else { 1.0 };
                clip.rect_filled(Rect::from_min_max(Pos2::new(x0, top), Pos2::new(x1, top + 5.0)), 0.0, col);
                if x1 - x0 >= 20.0 && !put.iter().any(|q| x0 < q.0 + q.2 / 2.0 + 2.0 && x0 + 18.0 > q.0 - q.2 / 2.0 - 2.0 && q.1 - 7.0 < top + 17.0) {
                    clip.text(Pos2::new(x0 + 1.0, top + 11.0), Align2::LEFT_CENTER, "DIV", FontId::monospace(9.0), col);
                }
            }
        }
    }
}

/// DIV bars: pink = price made a new high and the line did not, cyan = price made a new low and the line did not. A heads-up, not an entry (scores in the note above).
/// Peak = the line's highest of the last 60 candles (lowest for cyan), on its own side of zero, having touched its band there or up to 5 candles before. Then all of these, at least 4 candles later:
///   1. price has beaten its high at that peak by 0.1 ATR(14), the line has not beaten the peak
///   2. the line's last 3 values are 0.2 of the band width or more under the peak
///   3. price still holds: it closes no more than 1 ATR under and no more than 2 ATR over its close at the peak, and since the peak it never closed more than 1.5 ATR under it
///   4. no break of over 2 hours (weekend, holiday) since the peak
/// Never drawn 16:15 - 17:00 ET (next to no volume). Drawn from the 2nd candle in a row. ATR is taken at the peak. Closed candles only, so a bar that is drawn never changes.
/// Returns 1 (pink) / 2 (cyan) / 3 (both) / 0 for every candle. Keep in step with edgeEntryDivs on the web.
fn entry_divs(cs: &[Candle], pts: &[EntryPt], now_s: i64) -> Vec<u8> {
    let mut on = vec![0u8; cs.len()];
    let mut n = cs.len().min(pts.len());
    while n > 0 && cs[n - 1].t + 120 > now_s {
        n -= 1;
    }
    let mut at: Vec<f64> = Vec::with_capacity(n);
    for i in 0..n {
        let c = &cs[i];
        let p = if i > 0 { cs[i - 1].c } else { c.o };
        let tr = (c.h - c.l).max((c.h - p).abs()).max((c.l - p).abs());
        at.push(if i > 0 { (at[i - 1] * 13.0 + tr) / 14.0 } else { tr });
    }
    for s in [1.0f64, -1.0] {
        let hi = |j: usize| if s > 0.0 { cs[j].h } else { -cs[j].l };
        let cl = |j: usize| s * cs[j].c;
        let ln = |j: usize| s * pts[j].ln.unwrap_or(0.0);
        let hit = |i: usize| -> bool {
            let mut q = i - 60;
            for j in q + 1..i {
                if ln(j) > ln(q) {
                    q = j;
                }
            }
            if i - q < 4 || !(ln(q) > 0.0) || !(ln(i) < ln(q)) {
                return false;
            }
            let touched = (q - 5..=q).any(|j| pts[j].band.map_or(false, |b| ln(j) >= if s > 0.0 { b.1 } else { -b.2 }));
            let w = pts[q].band.map_or(0.0, |b| b.1 - b.2);
            if !touched || !(ln(q) - ln(i).max(ln(i - 1)).max(ln(i - 2)) >= 0.2 * w) {
                return false;
            }
            let pc = cl(q - 1).max(cl(q)).max(cl(q + 1));
            if cl(i) < pc - at[q] || cl(i) > pc + 2.0 * at[q] {
                return false;
            }
            if (q + 1..=i).any(|j| cs[j].t - cs[j - 1].t > 7200 || pc - cl(j) > 1.5 * at[q]) {
                return false;
            }
            let nh = (q + 2..=i).map(|j| hi(j)).fold(f64::NEG_INFINITY, f64::max);
            nh > hi(q - 1).max(hi(q)).max(hi(q + 1)) + 0.1 * at[q]
        };
        let mut was = false;
        for i in 100..n {
            let now = !(975..1020).contains(&(cs[i].e.rem_euclid(86400) / 60)) && hit(i);
            if now && was {
                on[i] |= if s > 0.0 { 1 } else { 2 };
            }
            was = now;
        }
    }
    on
}

/// 15m line (blue dashed; white dot = the 15m turned): the 2m ENTRY read once per 15m candle, the way the TradingView 15m pane shows it. It is NOT ENTRY worked out from 15m candles (that one is about 10 times bigger and far slower).
/// Each point = the last 2m candle that has fully closed by the 15m close (:12, :28, :42, :58). A point locks when its 15m candle closes; until then the last point follows the newest 2m candle.
/// Checked against the TradingView 15m pane on Dec 31 2026: 5 points of 5 within 2K. Not an edge by itself over 21 months: all its marks 49.9%, rejects off zero 50.4%, off a band 49.2%, turns 49.6%.
/// Returns the candle indexes of the points. Keep in step with edgeEntry15 on the web.
fn entry_15m(cs: &[Candle], now_s: i64) -> Vec<usize> {
    let mut out: Vec<usize> = vec![];
    let mut last = i64::MIN;
    for (i, c) in cs.iter().enumerate() {
        let b = c.t.div_euclid(900);
        if c.t + 120 > (b + 1) * 900 {
            continue; // still open at the 15m close: it belongs to the next point
        }
        if b == last {
            *out.last_mut().unwrap() = i;
        } else {
            out.push(i);
            last = b;
        }
    }
    if !out.is_empty() && now_s < (last + 1) * 900 {
        out.pop(); // this 15m candle is still open
    }
    if !cs.is_empty() && out.last() != Some(&(cs.len() - 1)) {
        out.push(cs.len() - 1);
    }
    out
}

/// Where the 15m line turned: the points whose next point went the other way. Only closed 15m candles count (the last point is still live), so a dot comes one 15m candle after the turn and never moves or goes away. Keep in step with edgeEntry15Turns on the web.
fn entry_15m_turns(p: &[usize], ln: impl Fn(usize) -> f64) -> Vec<usize> {
    (1..p.len().saturating_sub(2)).filter(|&k| (ln(p[k]) - ln(p[k - 1])) * (ln(p[k + 1]) - ln(p[k])) < 0.0).map(|k| p[k]).collect()
}

/// ENTRY tint: the bands are tight (0.6 or less of their last 30 candles) while the line and its average hold one side of zero for 5 candles.
/// -1 = under zero (red), 1 = over zero (green), 0 = no tint. Keep in step with the tint in edgeEntryPaint on the web.
fn entry_side(pts: &[EntryPt], i: usize) -> i32 {
    if i < 63 {
        return 0;
    }
    let w = |j: usize| pts[j].band.map_or(0.0, |b| b.1 - b.2);
    let avg = (i - 30..i).map(|j| w(j)).sum::<f64>() / 30.0;
    if !(w(i) > 0.0) || w(i) > 0.6 * avg {
        return 0;
    }
    let hold = |k: f64| (i - 4..=i).all(|j| matches!((pts[j].ln, pts[j].band), (Some(v), Some(b)) if k * v > -0.1 * w(j) && k * b.0 > 0.0));
    if hold(-1.0) { -1 } else if hold(1.0) { 1 } else { 0 }
}

// ENTRY MARKS + TINTS: THE RULES AND HOW THEY SCORED (written Dec 31 2026). Same note in index.html (edgeEntrySwings) and main.rs (entry_swings): keep both in step.
// Scored on NQ 2m futures, all day, Jun 2025 - Dec 2026 (14,112 marks). Right = price moves 2 ATR(14) the mark's way before 2 ATR against, from the close where the label comes in. Coin flip = 50%.
// RULES (width = upper band - lower band; every mark waits for the line to come back 0.35 of the width, closed candles only, never repaints)
//   1. Bear / Bull      the line touches or crosses a band and turns there.                                      26 a day, 50.5% right
//   2. Bear 0 / Bull 0  the line turns within 0.10 of the width of the zero line.                                 8 a day, 50.8% right
//   3. Bear 0 / Bull 0  rejection off zero: pokes past zero, turns, and is back through zero when the label comes in. Up to 0.20 of the width past zero
//                       wherever the bands are, up to 0.25 if it misses the band by 0.08 or less, up to 0.35 if it misses by 0.03 or less.       6 a day, 50.5% right
//   All marks: 40 a day, 50.6% right (Bear 50.5, Bull 50.8; scored again with rule 3 on 21 months, 18,503 marks). They show where ENTRY turned. They are NOT an edge on their own.
// TINTS (bands 0.6 or less of their last-30-candle average width, line and average on one side of zero for 5 candles)
//   Red = under zero, 51.0% down after. Green = over zero, 51.8% up after. Read them as "squeeze", not direction.
// DIV BARS (thin bar on top of the pane: pink = price makes a new high and the line does not, cyan = price makes a new low and the line does not). Exact rule: see edgeEntryDivs / entry_divs
//   About 6 a day over 21 months, on 8% of the time, 50.7% right. Off 16:15 - 17:00 ET. They show the two disagreeing NOW, they do not time the turn. ATR is only the ruler.
//   Good examples it has to keep as ONE bar: Dec 24 2026 10:24-11:42 and Dec 30 2026 00:40-01:50 (both pink). It must draw nothing on Dec 29 2026 10:00-16:30 (sideways line).
//   Tried before: ending the bar on a fixed move from where it came on (cut the good ones into blips), a slope check on the last 20 candles (missed the long ones), no new high needed (10 a day, drew ones that are not divergence).
//   How long the bar has been on and how far the line is from zero do not tell the good ones from the bad ones.
// TRIED AND LEFT OUT (do not add again without new data)
//   Near touch alone (misses the band by up to 1%): 52.0% on 585 marks, no better than the rest; gave false marks on the live chart.
//   Bubble share under 40% faded: gap 2.6 points where it was found, 1.4 on fresh months.
//   Average slope on the 0 marks: looked good at first (52 v 49), backwards on fresh months (47.5 v 52.4).
//   Average on the mark's side of zero for the band marks: 52.9 v 49.6 at first, 50.0 v 50.5 on fresh months.
//   Band slope: agrees with the last 40 minutes 74% of the time, but only 49% with what comes next.
//   Waiting for a confirming candle, price trend, EMAs, VWAP side, volume, time of day: failed marks look the same as the ones that worked.
//   Divergence as a Bear / Bull label: 49.1%, 12 a day; big moves come just as often without it.
//   The line rejecting off its average: 49.1%; with band slope and the average's side of zero 51.2%, but 48.2% in the last 6 months.
// LEVELS (price turns within 0.5 ATR of the line and closes back on the mark's side)
//   Any fixed level 50.7%, VWAP / 5m EMAs 50.9%, D P 52.1%, PDH / PDL / PDC 51.0%, AH / AL about 47%.
//   PWH / PWL / PWC 61.6% on 401 marks, but about 50% on 70 marks of unseen data (mostly Mar - Jun 2025): NOT proven. Next check: same rule on ES.
/// ENTRY swings: the line touches a band, tops / bottoms out there, then comes back 0.35 of the band width. Top band = Bear, bottom band = Bull. ENTRY only, price is not used.
/// A swing that turns at the zero line (within 0.1 of the band width) instead of a band is marked too ("Bear 0" / "Bull 0").
/// So is a rejection off zero: it pokes past zero, turns, and is back through zero on the candle where it is known. Up to 0.2 of the band width past zero wherever the bands are,
/// up to 0.25 if it misses the band by 0.08 or less, up to 0.35 if it misses the band by 0.03 or less.
/// Closed candles only, so a mark never moves or goes away. Keep in step with edgeEntrySwings on the web.
/// Returns (the swing itself, the candle where it is known, is_bear, at the zero line).
fn entry_swings(cs: &[Candle], pts: &[EntryPt], now_s: i64) -> Vec<(usize, usize, bool, bool)> {
    let mut out = vec![];
    let mut n = cs.len().min(pts.len());
    while n > 0 && cs[n - 1].t + 120 > now_s {
        n -= 1;
    }
    let mut dir = 0i32;
    let mut ext: Option<(usize, f64, f64, f64)> = None; // bar, line, upper, lower
    for i in 0..n {
        let (Some(v), Some((_, up, dn))) = (pts[i].ln, pts[i].band) else { continue };
        if !(up - dn > 0.0) {
            continue;
        }
        let Some((p, ev, eu, ed)) = ext.filter(|e| !((dir >= 0 && v >= e.1) || (dir < 0 && v <= e.1))) else {
            ext = Some((i, v, up, dn)); // still running: move the extreme along
            continue;
        };
        if (v - ev).abs() <= 0.35 * (up - dn) {
            continue;
        }
        let at_band = if dir > 0 { ev >= eu } else { ev <= ed };
        let (ew, s) = (eu - ed, dir as f64);
        let (past, miss) = (s * ev / ew, (if dir > 0 { eu - ev } else { ev - ed }) / ew);
        let both = past > 0.0 && s * v < 0.0 && (past <= 0.2 || (past <= 0.25 && miss <= 0.08) || (past <= 0.35 && miss <= 0.03));
        if dir != 0 && (at_band || both || ev.abs() <= 0.1 * ew) {
            out.push((p, i, dir > 0, !at_band));
        }
        dir = if dir == 0 { -1 } else { -dir };
        ext = Some((i, v, up, dn));
    }
    out
}

fn merge(dst: &mut Vec<Candle>, new: Vec<Candle>) {
    for c in new {
        match dst.last().map(|l| l.t) {
            Some(lt) if c.t == lt => *dst.last_mut().unwrap() = c,
            Some(lt) if c.t > lt => dst.push(c),
            None => dst.push(c),
            _ => {
                if let Some(x) = dst.iter_mut().rev().take(6).find(|x| x.t == c.t) {
                    *x = c;
                }
            }
        }
    }
}

/// Range bars from 1-minute candles: each bar spans exactly `r` price units. Inside a minute the price is assumed to
/// travel open -> low -> high -> close (up candle) or open -> high -> low -> close (down candle), so bar edges are
/// approximate; real tick data would be exact.
fn range_bars(m1: &[Candle], r: f64) -> Vec<Candle> {
    let mut out: Vec<Candle> = vec![];
    let Some(f) = m1.first() else { return out };
    let mut price = f.o;
    let mut cur = Candle { t: f.t, e: f.e, o: price, h: price, l: price, c: price, v: 0.0, done: false };
    let mut guard = 0u32;
    for k in m1 {
        let path = if k.c >= k.o { [k.o, k.l, k.h, k.c] } else { [k.o, k.h, k.l, k.c] };
        for &target in &path {
            loop {
                guard += 1;
                if guard > 5_000_000 {
                    return out;
                }
                if target > price {
                    let cap = cur.l + r;
                    if target > cap + 1e-9 {
                        cur.h = cap;
                        cur.c = cap;
                        cur.done = true;
                        out.push(cur);
                        price = cap;
                        cur = Candle { t: k.t, e: k.e, o: cap, h: cap, l: cap, c: cap, v: 0.0, done: false };
                        continue;
                    }
                    price = target;
                    cur.h = cur.h.max(price);
                    cur.c = price;
                } else if target < price {
                    let cap = cur.h - r;
                    if target < cap - 1e-9 {
                        cur.l = cap;
                        cur.c = cap;
                        cur.done = true;
                        out.push(cur);
                        price = cap;
                        cur = Candle { t: k.t, e: k.e, o: cap, h: cap, l: cap, c: cap, v: 0.0, done: false };
                        continue;
                    }
                    price = target;
                    cur.l = cur.l.min(price);
                    cur.c = price;
                }
                break;
            }
        }
    }
    out.push(cur);
    out
}

/// ~5 trading days of 1-minute candles (several pages of 5000)
fn fetch_m1(base: &str, tok: &str, inst: &str, align: i64) -> Result<Vec<Candle>, String> {
    let mut all: Vec<Candle> = vec![];
    let mut to: Option<i64> = None;
    for _ in 0..4 {
        let page = fetch_ex(base, tok, inst, "M1", 5000, align, to)?;
        let Some(first) = page.first().map(|c| c.t) else { break };
        if all.first().map_or(false, |a| first >= a.t) {
            break; // no older candles came back
        }
        let keep_until = all.first().map_or(i64::MAX, |a| a.t);
        let mut merged: Vec<Candle> = page.into_iter().filter(|c| c.t < keep_until).collect();
        merged.extend(all);
        all = merged;
        to = Some(first);
    }
    if all.is_empty() { Err("no 1-minute data".into()) } else { Ok(all) }
}

// ───────────────────────── 400R from Supabase (the same NQ futures bars the web chart shows) ─────────────────────────
const SUPA_URL: &str = "https://uljrymfrvqosqtkevvwp.supabase.co";
const SUPA_KEY: &str = "sb_publishable_iT3naKNfVfmGAii0LGgMHA_qfV9LR6P"; // the public (publishable) key the web page already ships

fn jnum(v: &serde_json::Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

/// Rows of public.range_bars (NQ, 400 ticks) as (id, candle).
fn rb_rows(query: &str) -> Result<Vec<(i64, Candle)>, String> {
    let url = format!("{SUPA_URL}/rest/v1/range_bars?sym=eq.NQ&rng=eq.400&select=id,t,o,h,l,c,done&{query}");
    let resp = ureq::get(&url)
        .set("apikey", SUPA_KEY)
        .set("Authorization", &format!("Bearer {SUPA_KEY}"))
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("Supabase returned HTTP {code} for the 400R bars"),
            other => format!("network error: {other}"),
        })?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("bad JSON: {e}"))?;
    let arr = v.as_array().ok_or("no 400R rows in the response")?;
    let mut out = Vec::with_capacity(arr.len());
    for r in arr {
        if let (Some(id), Some(t), Some(o), Some(h), Some(l), Some(c)) = (r["id"].as_i64(), jnum(&r["t"]), jnum(&r["o"]), jnum(&r["h"]), jnum(&r["l"]), jnum(&r["c"])) {
            let t = t as i64;
            out.push((id, Candle { t, e: t + off(t), o, h, l, c, v: 0.0, done: r["done"].as_bool().unwrap_or(false) }));
        }
    }
    Ok(out)
}

/// The collector sometimes leaves a half-made row behind (done = false, and the next row starts at the same price): not a candle, drop it.
fn rb_drop_ghosts(rows: &mut Vec<(i64, Candle)>) {
    let mut i = 0;
    while i + 1 < rows.len() {
        if !rows[i].1.done && rows[i + 1].1.o == rows[i].1.o {
            rows.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Whole history (up to 6000 bars, oldest first): the saved rows plus the newer ones, or everything when nothing usable is saved. For a full download the newest 300 rows are requested on their own and handed to `on_first` as soon as they
/// arrive, so the chart (and its tick count / timer strip) opens after one small request; the older pages are requested at the same time.
fn rb_load(on_first: impl FnOnce(&[(i64, Candle)])) -> Result<Vec<(i64, Candle)>, String> {
    let saved = rb_ids_load(RB_IDS);
    if saved.len() >= RB_MIN {
        if let Some(mut rows) = rb_catch_up(&saved, 20)? {
            if rows.len() > 6000 {
                rows.drain(..rows.len() - 6000);
            }
            rb_drop_ghosts(&mut rows);
            on_first(&rows[rows.len().saturating_sub(300)..]);
            return Ok(rows);
        }
    }
    let hs: Vec<_> = (0..6usize)
        .map(|page| std::thread::spawn(move || rb_rows(&format!("order=id.desc&limit=1000&offset={}", 300 + page * 1000))))
        .collect();
    let mut acc = rb_rows("order=id.desc&limit=300&offset=0")?; // the newest page is the one that matters; older pages missing just means less history
    if acc.is_empty() {
        return Err("no 400R bars in Supabase yet".into());
    }
    let mut first = acc.clone();
    first.sort_by_key(|r| r.0);
    rb_drop_ghosts(&mut first);
    on_first(&first);
    let mut short = false;
    if acc.len() >= 300 {
        for h in hs {
            match h.join() {
                Ok(Ok(p)) => {
                    let n = p.len();
                    acc.extend(p);
                    if n < 1000 {
                        break;
                    }
                }
                _ => {
                    short = true;
                    break;
                }
            }
        }
    }
    acc.sort_by_key(|r| r.0);
    acc.dedup_by_key(|r| r.0);
    if short {
        // a page failed: keep the older bars already saved (only when they overlap, never leaving a hole)
        let saved = rb_saved();
        let (id0, t0) = (acc[0].0, acc[0].1.t);
        if saved.last().map_or(false, |l| l.t >= t0) {
            let older: Vec<Candle> = saved.into_iter().filter(|c| c.t < t0).collect();
            let n = older.len() as i64;
            // saved bars carry no row id; only the newest id is ever polled, so these just need to sort before it
            acc.splice(0..0, older.into_iter().enumerate().map(|(i, c)| (id0 - n + i as i64, c)));
        }
    }
    if acc.len() > 6000 {
        acc.drain(..acc.len() - 6000);
    }
    rb_drop_ghosts(&mut acc);
    Ok(acc)
}

/// New rows since the last one we hold (the last row itself is re-read: it is the forming bar). True when something changed.
fn rb_poll(rows: &mut Vec<(i64, Candle)>) -> Result<bool, String> {
    let last_id = rows.last().map(|r| r.0);
    let new = rb_rows(&format!("id=gte.{}&order=id.asc&limit=200", last_id.unwrap_or(0)))?;
    let mut changed = false;
    // the row we were following is gone or now holds another bar: the stored bars were rewritten (NinjaTrader's own bars came in,
    // or a contract roll). Emptying the list makes the next tick load them all again; what is on screen stays until then.
    if let Some(held) = rows.last() {
        if new.first().map_or(true, |n| n.0 != held.0 || n.1.t != held.1.t) {
            rows.clear();
            return Ok(false);
        }
    }
    for (id, c) in new {
        let last_id = rows.last().map(|r| r.0);
        if Some(id) == last_id {
            let l = rows.last().unwrap().1;
            if l.c != c.c || l.h != c.h || l.l != c.l || l.done != c.done {
                *rows.last_mut().unwrap() = (id, c);
                changed = true;
            }
        } else if last_id.map_or(true, |l| id > l) {
            rows.push((id, c));
            changed = true;
        }
    }
    rb_drop_ghosts(rows);
    Ok(changed)
}

/// How often the 400R chart asks Supabase for new bars while NinjaTrader is not feeding it. The cloud is written every 10 s at most, so 5 s is enough; once a minute while the market is shut
/// (weekend, 5-6 PM, holidays), from 15 minutes after the close so the last prices still come in. Every request counts toward the Supabase log and egress limits.
fn rb_every() -> Duration {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    rb_every_at(now + off(now))
}
fn rb_every_at(w: i64) -> Duration {
    Duration::from_secs(if ca_open(w) || ca_open(w - 900) { 5 } else { 60 })
}

// ───────────────────────── NinjaTrader feed ─────────────────────────
/// Bucket 1-minute bars into `secs` buckets aligned to the session start (align hour ET); weekly buckets start Sunday.
fn agg_m1(m1: &[Candle], secs: i64, align: i64, weekly: bool) -> Vec<Candle> {
    if align < 0 {
        // UTC-aligned buckets (BTC): 4h / 8h / day from 00:00 UTC, week from Monday 00:00 UTC (epoch day 4)
        let woff = if weekly { 4 * 86400 } else { 0 };
        let mut out: Vec<Candle> = vec![];
        let mut last_key = i64::MIN;
        for k in m1 {
            let key = (k.t - woff).div_euclid(secs);
            if key == last_key {
                let c = out.last_mut().unwrap();
                c.h = c.h.max(k.h);
                c.l = c.l.min(k.l);
                c.c = k.c;
                c.v += k.v;
            } else {
                let t0 = key * secs + woff;
                out.push(Candle { t: t0, e: t0 + off(t0), o: k.o, h: k.h, l: k.l, c: k.c, v: k.v, done: true });
                last_key = key;
            }
        }
        if let Some(l) = out.last_mut() {
            l.done = false;
        }
        return out;
    }
    let woff = if weekly { 3 * 86400 } else { 0 };
    let mut out: Vec<Candle> = vec![];
    let mut last_key = i64::MIN;
    for k in m1 {
        let key = (k.e - align * 3600 - woff).div_euclid(secs);
        if key == last_key {
            let c = out.last_mut().unwrap();
            c.h = c.h.max(k.h);
            c.l = c.l.min(k.l);
            c.c = k.c;
            c.v += k.v;
        } else {
            let e0 = key * secs + align * 3600 + woff;
            out.push(Candle { t: k.t - (k.e - e0), e: e0, o: k.o, h: k.h, l: k.l, c: k.c, v: k.v, done: true });
            last_key = key;
        }
    }
    if let Some(l) = out.last_mut() {
        l.done = false;
    }
    out
}

fn nt_ready(shared: &Arc<Mutex<Shared>>, sym: &str) -> bool {
    let s = shared.lock().unwrap();
    if s.force_cfd && !inst_for(sym).is_empty() {
        return false; // CFD selected (symbols with no OANDA feed, DXY / BTC, stay on NinjaTrader)
    }
    s.nt_conns.get(sym).copied().unwrap_or(0) > 0 && s.nt.get(sym).map_or(0, |v| v.len()) >= 2
}

/// Which NinjaTrader series exist for `sym`: (own 400-range bars, own daily bars). The main series is built from them, so when one arrives the bar count changes.
fn nt_sig(shared: &Arc<Mutex<Shared>>, sym: &str) -> (bool, bool) {
    let s = shared.lock().unwrap();
    (s.nt_r.get(sym).map_or(0, |v| v.len()) >= 2, s.nt_d.get(sym).map_or(0, |v| v.len()) >= 2)
}

fn htf_secs(gran: &str) -> i64 {
    match gran { "H1" => 3600, "H4" => 14400, "H8" => 28800, _ => 86400 }
}

/// The 1k chart's candles: the 400R history with NinjaTrader's own 400R bars on top while it is the source (`nt`), stacked into 1000 pt bars by k1_bars. Same rules as the web's ntMerge / ntBase:
/// the history only goes under NinjaTrader's bars when it reaches them (no hole) and is on the same prices (not from before a contract roll). Empty = nothing loaded yet.
fn k1_main(shared: &Arc<Mutex<Shared>>, nt: bool) -> Vec<Candle> {
    let (base, nr) = {
        let s = shared.lock().unwrap();
        (s.k1b.clone(), if nt { s.nt_r.get("NQ").cloned().unwrap_or_default() } else { vec![] })
    };
    k1_bars(&k1_merge(&base, nr)).into_iter().map(|b| b.0).collect()
}
fn k1_merge(base: &[Candle], nr: Vec<Candle>) -> Vec<Candle> {
    let Some(f) = nr.first().map(|c| c.t) else { return base.to_vec() };
    if base.last().map_or(true, |c| c.t < f) {
        return nr;
    }
    // how far the newest 60 shared bars sit from NinjaTrader's bar of the same time; the middle value decides
    let mut off: Vec<f64> = vec![];
    for b in base.iter().rev().take(60).take_while(|b| b.t >= f) {
        let n = &nr[nr.partition_point(|c| c.t <= b.t).saturating_sub(1)];
        off.push(if b.o > n.h { b.o - n.h } else if b.o < n.l { n.l - b.o } else { 0.0 });
    }
    off.sort_by(|a, b| a.total_cmp(b));
    if off.get(off.len() / 2).map_or(true, |d| *d > 50.0) {
        return nr;
    }
    let mut v: Vec<Candle> = base.iter().copied().take_while(|c| c.t < f).collect();
    v.extend(nr);
    v
}

/// Rebuild every feed (main, 5m, daily, HTF) from the NinjaTrader 1-minute bars. False when NinjaTrader has nothing for `sym`.
fn nt_apply(shared: &Arc<Mutex<Shared>>, sym: &str, tf: &str, htf_gran: Option<&str>) -> bool {
    if !nt_ready(shared, sym) {
        return false;
    }
    if (tf == "400R" || tf == "1k") && shared.lock().unwrap().nt_r.get(sym).map_or(0, |v| v.len()) < 2 {
        return false; // NinjaTrader has sent no 400R bars of its own: the 400R and 1k charts use the Supabase futures bars
    }
    if sym == "BTC" && (tf == "D" || tf == "W") {
        return false; // NinjaTrader's daily series is on the 18:00 ET session: BTC D / W come from Coinbase (UTC days, years of history)
    }
    let m1 = shared.lock().unwrap().nt.get(sym).cloned().unwrap_or_default();
    let al = align_for(sym);
    let nd = if sym == "BTC" { Vec::new() } else { shared.lock().unwrap().nt_d.get(sym).cloned().unwrap_or_default() };
    // daily / weekly come from NinjaTrader's daily series when it sent one (years of history), else from the 1-minute bars
    let daily_src: &[Candle] = if nd.len() >= 2 { &nd } else { &m1 };
    let nr = shared.lock().unwrap().nt_r.get(sym).cloned().unwrap_or_default();
    let main = if tf == "1k" {
        k1_main(shared, true)
    } else if tf == "400R" {
        if nr.len() >= 2 {
            let mut v = nr;
            if let Some(l) = v.last_mut() {
                l.done = false;
            }
            v
        } else {
            Vec::new() // never build futures 400R bars from 1-minute data: wait for NinjaTrader's own bars (the chart shows a notice)
        }
    } else if tf == "D" || tf == "W" {
        agg_m1(daily_src, if tf == "W" { 604800 } else { 86400 }, al, tf == "W")
    } else {
        let secs = TFS.iter().find(|t| t.0 == tf).map(|t| t.2).unwrap_or(300);
        agg_m1(&m1, secs, al, false)
    };
    let m5 = agg_m1(&m1, 300, al, false);
    let daily = agg_m1(daily_src, 86400, al, false);
    let htf = htf_gran.map(|g| agg_m1(if g == "D" { daily_src } else { &m1 }, htf_secs(g), al, false));
    let mut s = shared.lock().unwrap();
    s.main = main;
    s.m5 = m5;
    s.daily = daily;
    if let Some(h) = htf {
        s.htf = h;
    }
    s.src = "NT".into();
    true
}

/// NinjaTrader feed. The first chart window owns the NinjaTrader port and relays everything it accepts (127.0.0.1:7880) to the other
/// chart windows, so every window can show futures. If the owner closes, another window takes the port over by itself.
/// Wire format, one JSON object per line: {"sym":"NQ","reset":true,"bars":[[unix_utc_open,o,h,l,c,volume(optional)],...]} (history, then one-bar updates);
/// the relay adds {"sym":"NQ","gone":true} when NinjaTrader drops a symbol.
static RELAY: Mutex<Vec<mpsc::Sender<Arc<String>>>> = Mutex::new(Vec::new()); // one writer queue per joined window

fn relay_send(line: &str) {
    let msg = Arc::new(format!("{line}\n"));
    RELAY.lock().unwrap().retain(|c| c.send(msg.clone()).is_ok()); // a window that is gone has a dead queue: dropped here
}

/// A window that joined as a relay client gets a "relay ok" answer, then everything the owner already holds (history), then the live lines.
/// Each joined window has its own writer thread and queue: a slow window can never stall NinjaTrader's feed or the other windows,
/// and no socket timeout is used (Windows applies timeouts per socket handle, not per connection, which cut links on a quiet feed).
fn relay_attach(shared: &Arc<Mutex<Shared>>, mut st: std::net::TcpStream) {
    use std::io::Write;
    let _ = st.set_nodelay(true);
    let (qtx, qrx) = mpsc::channel::<Arc<String>>();
    let mut clients = RELAY.lock().unwrap(); // held while the snapshot is queued, so no live line slips between snapshot and stream
    let _ = qtx.send(Arc::new("{\"relay\":\"ok\"}\n".to_string()));
    {
        let s = shared.lock().unwrap();
        for (sym, n) in &s.nt_conns {
            if *n == 0 {
                continue;
            }
            let raw = s.nt_owner.get(sym).cloned().unwrap_or_else(|| sym.clone());
            for (is_d, src) in [(false, s.nt.get(sym)), (true, s.nt_d.get(sym))] {
                let Some(v) = src else { continue };
                for (k, chunk) in v.chunks(20000).enumerate() {
                    let bars: Vec<serde_json::Value> = chunk.iter().map(|c| serde_json::json!([c.t, c.o, c.h, c.l, c.c, c.v])).collect();
                    let mut o = serde_json::json!({ "sym": raw, "bars": bars });
                    if k == 0 {
                        o["reset"] = serde_json::json!(true);
                    }
                    if is_d {
                        o["tf"] = serde_json::json!("D");
                    }
                    let _ = qtx.send(Arc::new(format!("{o}\n")));
                }
            }
        }
    }
    {
        let s = shared.lock().unwrap();
        for (sym, n) in &s.nt_conns {
            if *n == 0 {
                continue;
            }
            let raw = s.nt_owner.get(sym).cloned().unwrap_or_else(|| sym.clone());
            if let Some(v) = s.nt_r.get(sym) {
                for (k, chunk) in v.chunks(20000).enumerate() {
                    let bars: Vec<serde_json::Value> = chunk.iter().map(|c| serde_json::json!([c.t, c.o, c.h, c.l, c.c, c.v])).collect();
                    let o = serde_json::json!({ "sym": raw, "tf": "R", "from": k * 20000, "bars": bars });
                    let _ = qtx.send(Arc::new(format!("{o}\n")));
                }
            }
        }
    }
    clients.push(qtx);
    drop(clients);
    std::thread::spawn(move || {
        for msg in qrx {
            if st.write_all(msg.as_bytes()).is_err() {
                ilog("relay: write to a joined window failed, dropping it");
                break;
            }
        }
    });
}

/// One NinjaTrader (or relay) line. Returns true when it was accepted. `relay` = the line came from the owner window, not from NinjaTrader.
fn nt_line(sh: &Arc<Mutex<Shared>>, tx: &mpsc::Sender<Req>, ctx: &egui::Context, line: &str, mine: &mut Vec<String>, relay: bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
    let sym = canon_sym(v["sym"].as_str().unwrap_or(""));
    if !SYMS.iter().any(|x| x.0 == sym) {
        return;
    }
    if relay && v["gone"].as_bool() == Some(true) {
        if let Some(i) = mine.iter().position(|m| *m == sym) {
            mine.remove(i);
            nt_drop(sh, tx, ctx, &sym, false);
        }
        return;
    }
    let bars: Vec<Candle> = v["bars"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|b| {
                    let f = |i: usize| b.get(i).and_then(|x| x.as_f64());
                    let t = f(0)? as i64;
                    Some(Candle { t, e: t + off(t), o: f(1)?, h: f(2)?, l: f(3)?, c: f(4)?, v: f(5).unwrap_or(0.0), done: true })
                })
                .collect()
        })
        .unwrap_or_default();
    let raw = v["sym"].as_str().unwrap_or("").to_uppercase();
    {
        let mut s = sh.lock().unwrap();
        // one raw symbol per chart symbol: a second feed (e.g. MNQ next to NQ) would overwrite the forming bar with slightly different prices
        let owner = s.nt_owner.entry(sym.clone()).or_insert_with(|| raw.clone()).clone();
        if owner != raw {
            if raw != sym {
                return; // MNQ / NNQ etc: the exact contract (NQ) owns the chart symbol
            }
            // the exact contract connected after a micro: it takes over and the micro's bars are dropped
            s.nt_owner.insert(sym.clone(), raw.clone());
            s.nt.remove(&sym);
            s.nt_r.remove(&sym);
            s.nt_d.remove(&sym);
            drop(s);
            ilog(&format!("{sym}: feed {raw} took over from {owner}"));
            s = sh.lock().unwrap();
        }
        if !mine.contains(&sym) {
            *s.nt_conns.entry(sym.clone()).or_insert(0) += 1;
            mine.push(sym.clone());
        }
        if v["tf"].as_str() == Some("R") {
            // 400-range bars: replace from bar index `from` on (several range bars can share one second, so no merge by time)
            let from = v["from"].as_u64().unwrap_or(0) as usize;
            let e = s.nt_r.entry(sym.clone()).or_default();
            if from <= e.len() {
                e.truncate(from);
                e.extend(bars);
                if e.len() > 60000 {
                    let cut = e.len() - 60000;
                    e.drain(..cut);
                }
            }
            drop(s);
            if !relay {
                relay_send(line);
            }
            let _ = tx.send(Req::Nt { sym });
            ctx.request_repaint();
            return;
        }
        let is_d = v["tf"].as_str() == Some("D");
        let e = if is_d { s.nt_d.entry(sym.clone()).or_default() } else { s.nt.entry(sym.clone()).or_default() };
        if v["reset"].as_bool() == Some(true) {
            e.clear();
        }
        merge(e, bars);
        if e.len() > 150000 {
            let cut = e.len() - 150000;
            e.drain(..cut);
        }
    }
    if !relay {
        relay_send(line);
    }
    let _ = tx.send(Req::Nt { sym });
    ctx.request_repaint();
}

/// Link diagnostics: %LOCALAPPDATA%\\EDGE\\chart-cache\\chart-link.log (kept small). Shows when a window joins / loses the NinjaTrader feed and why.
fn ilog(msg: &str) {
    use std::io::Write;
    let dir = cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join("chart-link.log");
    if std::fs::metadata(&p).map_or(false, |m| m.len() > 200_000) {
        let _ = std::fs::remove_file(&p);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{:.2} pid{} {}", now, std::process::id(), msg);
    }
}

/// This window lost its NinjaTrader link for `sym`. The drop only counts after 4 s with no reconnect, so a brief
/// reconnect doesn't make the FUT | CFD switch flicker or push a futures chart back onto CFD. The owner tells the other windows once the last connection for it is gone.
fn nt_drop(sh: &Arc<Mutex<Shared>>, tx: &mpsc::Sender<Req>, ctx: &egui::Context, sym: &str, owner: bool) {
    let (sh, tx, ctx, sym) = (sh.clone(), tx.clone(), ctx.clone(), sym.to_string());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        let mut gone = false;
        {
            let mut s = sh.lock().unwrap();
            if let Some(n) = s.nt_conns.get_mut(&sym) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    s.nt_owner.remove(&sym);
                    gone = true;
                }
            }
        }
        ilog(&format!("{sym}: link gone for good={gone} owner={owner}"));
        if gone && owner {
            relay_send(&format!("{{\"sym\":\"{sym}\",\"gone\":true}}"));
        }
        let _ = tx.send(Req::NtGone { sym });
        ctx.request_repaint();
    });
}

fn nt_listener(shared: Arc<Mutex<Shared>>, tx: mpsc::Sender<Req>, ctx: egui::Context) {
    let port: u16 = std::env::var("EDGE_NT_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(7878);
    let mut first = true;
    loop {
        let bound = TcpListener::bind(("127.0.0.1", port));
        if first && bound.is_err() {
            shared.lock().unwrap().force_cfd = true; // 2nd, 3rd... window: starts on CFD, the FUT | CFD switch can still move it to futures
        }
        first = false;
        if let Ok(l) = bound {
            // owner window: takes NinjaTrader's connections, and relays them to the other chart windows that join on the same port
            shared.lock().unwrap().link_state = 0;
            for st in l.incoming() {
                let Ok(st) = st else { continue };
                let (sh, tx, ctx) = (shared.clone(), tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let mut mine: Vec<String> = vec![];
                    let Ok(wr) = st.try_clone() else { return };
                    let mut n = 0;
                    ilog("owner: connection accepted");
                    for line in BufReader::new(st).lines() {
                        let line = match line {
                            Ok(l) => l,
                            Err(e) => {
                                ilog(&format!("owner: connection read error: {e}"));
                                break;
                            }
                        };
                        n += 1;
                        if n == 1 && line.len() < 64 && line.contains("\"relay\"") {
                            relay_attach(&sh, wr); // another chart window, not NinjaTrader
                            return;
                        }
                        nt_line(&sh, &tx, &ctx, &line, &mut mine, false);
                    }
                    ilog(&format!("owner: connection ended, symbols {:?}", mine));
                    for sym in mine {
                        nt_drop(&sh, &tx, &ctx, &sym, true);
                    }
                });
            }
            return;
        }
        // another window owns the port: join it and read the same feed
        let mut ok = false;
        if let Ok(mut st) = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(2)) {
            use std::io::Write;
            let _ = st.set_nodelay(true);
            let _ = st.set_read_timeout(Some(Duration::from_secs(3)));
            let Ok(rs) = st.try_clone() else { continue };
            let mut rd = BufReader::new(rs);
            if st.write_all(b"{\"relay\":true}\n").is_ok() {
                let mut hello = String::new();
                // an older chart build never answers: that shows as "not shared"
                let hello_ok = rd.read_line(&mut hello).is_ok() && hello.contains("ok");
                // Windows keeps the 3 s timeout on the handle that reads (the clone), so clear it there, not only on `st`
                let _ = rd.get_ref().set_read_timeout(None);
                let _ = st.set_read_timeout(None);
                if hello_ok {
                    ok = true;
                    shared.lock().unwrap().link_state = 1;
                    ctx.request_repaint();
                    let mut mine: Vec<String> = vec![];
                    ilog("client: joined the first window");
                    for line in rd.lines() {
                        let line = match line {
                            Ok(l) => l,
                            Err(e) => {
                                ilog(&format!("client: read error: {e}"));
                                break;
                            }
                        };
                        nt_line(&shared, &tx, &ctx, &line, &mut mine, true);
                    }
                    ilog(&format!("client: link ended, symbols {:?}", mine));
                    for sym in mine {
                        nt_drop(&shared, &tx, &ctx, &sym, false);
                    }
                }
            }
        }
        if !ok {
            ilog("client: could not join the first window");
        }
        shared.lock().unwrap().link_state = if ok { 0 } else { 2 };
        ctx.request_repaint();
        std::thread::sleep(Duration::from_millis(800)); // owner gone or not ready yet: try to take over / reconnect
    }
}

/// Polls EdgeFeed (127.0.0.1:7881/orders) for the orders NinjaTrader has working on the chart's symbol.
/// An order is live while its latest recorded event is "W" (working); fills and cancels end it.
/// With an open position in the order's account, an order on the opposite side is a stop / target; anything else is a waiting entry order.
/// Wakes order_poll early: EdgeFeed's push stream and a command that just succeeded both call this, so the lines redraw at once instead of after the next 1.5 s tick.
static WAKE: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());
fn wake_poll() {
    let (m, c) = &WAKE;
    *m.lock().unwrap() = true;
    c.notify_all();
}
fn wait_poll(ms: u64) {
    let (m, c) = &WAKE;
    let g = m.lock().unwrap();
    let (mut g, _) = c.wait_timeout_while(g, Duration::from_millis(ms), |w| !*w).unwrap();
    *g = false;
}

/// Listens to EdgeFeed's server-sent events (127.0.0.1:7881/stream): a tiny message arrives the moment NinjaTrader reports an order or a fill.
/// Reconnects by itself; while EdgeFeed is not running it just retries every second (the 1.5 s poll keeps working on its own).
fn order_stream() {
    loop {
        let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(2)).timeout_read(Duration::from_secs(30)).build();
        if let Ok(r) = agent.get("http://127.0.0.1:7881/stream").call() {
            for line in BufReader::new(r.into_reader()).lines() {
                let Ok(line) = line else { break };
                if line.starts_with("data:") {
                    wake_poll();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
}

fn order_poll(shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    let mut fails = 0u32; // polls in a row that got no answer (slow or busy NinjaTrader): keep the orders on screen until it is clearly gone
    loop {
        wait_poll(1500);
        let sym = shared.lock().unwrap().ord_sym.clone();
        if sym.is_empty() {
            continue;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let url = format!("http://127.0.0.1:7881/orders?sym={sym}&from={}&to={}", now - 259200, now + 120);
        let res = ureq::get(&url).timeout(Duration::from_secs(2)).call().ok().and_then(|r| r.into_json::<serde_json::Value>().ok());
        if res.is_none() {
            fails += 1;
            if fails < 4 {
                continue;
            }
        } else {
            fails = 0;
        }
        let mut live: Vec<LiveOrd> = vec![];
        let mut pos_e: Vec<(f64, f64, f64, f64, String, String)> = vec![];
        if let Some(v) = res {
            let pos: Vec<(String, f64, f64, f64, f64, String)> = v["pos"]
                .as_array()
                .map(|a| a.iter().filter_map(|q| Some((q[0].as_str()?.to_string(), q[1].as_f64()?, q[2].as_f64()?, q[3].as_f64()?, q[4].as_f64()?, q[5].as_str().unwrap_or("").to_string()))).collect())
                .unwrap_or_default();
            pos_e = pos.iter().map(|q| (q.3, q.1, q.2, q.4, q.0.clone(), q.5.clone())).collect();
            let mut last: HashMap<String, (i64, bool, f64, String, f64, bool, String, String)> = HashMap::new();
            if let Some(a) = v["orders"].as_array() {
                for e in a {
                    let (Some(t), Some(id), Some(k), Some(px), Some(st)) = (e[0].as_i64(), e[1].as_str(), e[2].as_str(), e[4].as_f64(), e[6].as_str()) else { continue };
                    if last.get(id).map_or(true, |o| t >= o.0) {
                        last.insert(id.to_string(), (t, k == "S", px, st.to_string(), e[5].as_f64().unwrap_or(0.0), e[3].as_str() == Some("B"), e[7].as_str().unwrap_or("").to_string(), e[8].as_str().unwrap_or("").to_string()));
                    }
                }
            }
            for (id, (_, is_stop, px, st, qty, buy, inst, oco)) in last {
                if st == "W" {
                    let acct = id.split('|').next().unwrap_or("").to_string();
                    let pz = pos.iter().find(|q| q.0 == acct && (inst.is_empty() || q.5 == inst));
                    // long position + a sell order (or short + buy) = it exits the trade
                    let exit = pz.map_or(false, |q| (q.1 > 0.0) != buy);
                    // what an exit order is worth: (price - average) x this, with this = direction x dollars per point x the order's contracts
                    let val = if exit { pz.map(|q| (q.3, q.1 * q.4 * if qty > 0.0 { qty } else { q.2 })) } else { None };
                    live.push(LiveOrd { id: id.clone(), is_stop, px, val, entry: !exit, buy, qty: if qty > 0.0 { qty } else { 1.0 }, acct, inst, oco });
                }
            }
            live.sort_by(|a, b| a.px.partial_cmp(&b.px).unwrap_or(std::cmp::Ordering::Equal));
        }
        let ents: Vec<(f64, f64, f64, f64, String, String)> = pos_e;
        let changed = {
            let mut s = shared.lock().unwrap();
            let c = s.orders != live || s.entries != ents;
            if c {
                s.orders = live;
                s.entries = ents;
            }
            c
        };
        if changed {
            ctx.request_repaint();
        }
    }
}
/// Pushes labels apart so none overlap (each keeps at least 28 px of its own).
fn spread_y(ys: &mut [f32]) {
    let mut idx: Vec<usize> = (0..ys.len()).collect();
    idx.sort_by(|a, b| ys[*a].partial_cmp(&ys[*b]).unwrap_or(std::cmp::Ordering::Equal));
    for w in 1..idx.len() {
        let prev = ys[idx[w - 1]];
        if ys[idx[w]] < prev + 28.0 {
            ys[idx[w]] = prev + 28.0;
        }
    }
}

/// The secret key EdgeFeed made on its first run (%APPDATA%\EdgeFeed\key.txt). Orders are only moved / closed for requests that carry it.
fn edge_key() -> String {
    let base = std::env::var("APPDATA").unwrap_or_default();
    if base.is_empty() {
        return String::new();
    }
    std::fs::read_to_string(std::path::Path::new(&base).join("EdgeFeed").join("key.txt")).map(|s| s.trim().to_string()).unwrap_or_default()
}
fn urlenc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{:02X}", b));
        }
    }
    o
}
/// Sends a move / close command to EdgeFeed (NinjaTrader). On a refusal the reason shows on the chart; on success the order lines simply
/// redraw from NinjaTrader's real order state a moment later.
fn send_cmd(shared: Arc<Mutex<Shared>>, ctx: egui::Context, path: String) {
    std::thread::spawn(move || {
        let key = edge_key();
        let url = format!("http://127.0.0.1:7881{path}");
        let mut rq = ureq::post(&url).timeout(Duration::from_secs(4));
        if !key.is_empty() {
            rq = rq.set("X-Edge-Key", &key);
        }
        let (ok, msg) = match rq.call() {
            Ok(r) => {
                let v = r.into_json::<serde_json::Value>().unwrap_or_default();
                if path.starts_with("/reverse") && v["ok"].as_bool() == Some(true) && v["rev"].as_bool() == Some(false) {
                    // EdgeFeed cancelled the stop and target first; if NinjaTrader then refused the reverse it puts them back and says so
                    let m = if v["restored"].as_bool() == Some(true) { "NinjaTrader refused the reverse (margin?). Your old stop and target were put back" } else { "Reverse not confirmed: check NinjaTrader (the old stop and target were cancelled)" };
                    (false, m.to_string())
                } else {
                    (v["ok"].as_bool().unwrap_or(false), v["err"].as_str().unwrap_or("NinjaTrader did not answer").to_string())
                }
            }
            Err(ureq::Error::Status(_, r)) => {
                let v = r.into_json::<serde_json::Value>().unwrap_or_default();
                (false, v["err"].as_str().unwrap_or("NinjaTrader link refused the command").to_string())
            }
            Err(_) => (false, "Can't reach EdgeFeed in NinjaTrader".to_string()),
        };
        if ok {
            // NinjaTrader acted (EdgeFeed already waited for the fill): re-read orders and positions now
            wake_poll();
            std::thread::sleep(Duration::from_millis(300));
            wake_poll();
        }
        if !ok {
            let msg: String = msg.chars().take(110).collect();
            shared.lock().unwrap().toast = Some((msg, false, std::time::Instant::now()));
            ctx.request_repaint();
        }
    });
}

// ───────────────────────── trade panel: entries with an ATM (Ctrl+B / Ctrl+S) ─────────────────────────
/// Symbols EdgeFeed can place orders for (its NQ / ES / CL / GC / NG families).
/// Panel choice meaning "no ATM": entry only. "<" cannot be in a Windows file name, so it never clashes with a template.
const NO_ATM: &str = "<none>";
const TRADE_SYMS: [&str; 5] = ["NQ", "ES", "CL", "GC", "NG"];
/// Contracts tradable per family: full size, micro (the default, index 1), then the nano / mini variants.
fn contracts_of(sym: &str) -> &'static [&'static str] {
    match sym {
        "NQ" => &["NQ", "MNQ", "NNQ"],
        "ES" => &["ES", "MES", "NES"],
        "CL" => &["CL", "MCL", "QM"],
        "GC" => &["GC", "MGC", "1OZ", "QO"],
        "NG" => &["NG", "MNG", "QG"],
        _ => &[],
    }
}
/// A contract name with only its first letter colored: micro (M..) orange, nano (NNQ / NES) fuchsia. NQ and NG are full size and stay plain.
/// PLACEHOLDER leaves the other letters to the widget's own text color.
fn ct_text(ui: &egui::Ui, prefix: &str, ct: &str, base: Color32) -> egui::text::LayoutJob {
    let col = match ct {
        "NNQ" | "NES" => Some(rgb(0xff00cc)),
        _ if ct.len() == 3 && ct.starts_with('M') => Some(rgb(0xff9f1c)),
        _ => None,
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    job.append(prefix, 0.0, egui::TextFormat::simple(font.clone(), base));
    match col {
        Some(c) => {
            job.append(&ct[..1], 0.0, egui::TextFormat::simple(font.clone(), c));
            job.append(&ct[1..], 0.0, egui::TextFormat::simple(font, base));
        }
        None => job.append(ct, 0.0, egui::TextFormat::simple(font, base)),
    }
    job
}
/// The saved choice if it belongs to this family, else the micro.
fn cfg0_ct(c: &TradeCfg) -> String {
    c.ct.clone()
}
fn contract_pick(sym: &str, ct: &str) -> String {
    let l = contracts_of(sym);
    if l.contains(&ct) { ct.to_string() } else { l.get(1).copied().unwrap_or("").to_string() }
}

/// One ATM template as EdgeFeed reports it: name, total contracts, stop and target in points per bracket (0 / empty when the template could not be read).
#[derive(Clone, Default, PartialEq)]
struct AtmInfo {
    n: String,
    q: f64,
    s: Vec<f64>,
    t: Vec<f64>,
}
/// Dollars per point, one contract.
fn point_usd(ct: &str) -> Option<f64> {
    Some(match ct {
        "NQ" => 20.0, "MNQ" => 2.0, "NNQ" => 0.2,
        "ES" => 50.0, "MES" => 5.0, "NES" => 0.5,
        "CL" => 1000.0, "MCL" => 100.0, "QM" => 500.0,
        "GC" => 100.0, "MGC" => 10.0, "1OZ" => 1.0, "QO" => 50.0,
        "NG" => 10000.0, "MNG" => 1000.0, "QG" => 2500.0,
        _ => return None,
    })
}
/// "$175", "$8.75", "$1,750"
fn usd(v: f64) -> String {
    let c = (v * 100.0).round() as i64;
    let d = (c / 100).to_string();
    let mut out = String::from("$");
    for (i, ch) in d.chars().enumerate() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if c % 100 != 0 {
        out.push_str(&format!(".{:02}", c % 100));
    }
    out
}
/// Minimum tick in points, per contract (NNQ / NES tick is 0.50, double the micro).
fn tick_pts(ct: &str) -> Option<f64> {
    Some(match ct {
        "NQ" | "MNQ" | "ES" | "MES" => 0.25, "NNQ" | "NES" => 0.5,
        "CL" | "MCL" => 0.01, "QM" => 0.025,
        "GC" | "MGC" => 0.10, "1OZ" | "QO" => 0.25,
        "NG" | "MNG" => 0.001, "QG" => 0.005,
        _ => return None,
    })
}
/// An ATM template is stored in ticks and EdgeFeed reports it in points of the symbol's own tick, so a contract with a bigger tick (NNQ, NES, QM, 1OZ, QG) covers more points for the same ticks.
fn atm_tick_scale(ct: &str) -> f64 {
    let fam = TRADE_SYMS.iter().find(|s| contracts_of(s).iter().any(|c| *c == ct));
    match (tick_pts(ct), fam.and_then(|f| tick_pts(f))) {
        (Some(c), Some(f)) if f > 0.0 => c / f,
        _ => 1.0,
    }
}
/// Contracts, stop (red) and target (green) with their dollar value for this contract and quantity (before commissions).
/// With several stops / targets the split between them isn't reported, so those show dollars for one contract.
fn atm_lines(a: &AtmInfo, ct: &str, qty: u32, plain: Color32) -> Vec<(String, Color32)> {
    if a.q <= 0.0 && a.s.is_empty() && a.t.is_empty() {
        return vec![(a.n.clone(), plain)];
    }
    let mut out = vec![(format!("{} contract{}", qty, if qty == 1 { "" } else { "s" }), plain)];
    let one = a.s.len() > 1 || a.t.len() > 1;
    let k = atm_tick_scale(ct);
    let (s_pts, t_pts): (Vec<f64>, Vec<f64>) = (a.s.iter().map(|x| x * k).collect(), a.t.iter().map(|x| x * k).collect());
    for (label, pts, sign, col) in [("Stop", &s_pts, "−", rgb(0xff4444)), ("Target", &t_pts, "+", rgb(0x00e676))] {
        if pts.is_empty() {
            continue;
        }
        let mut txt = format!("{label} {} pts", pts.iter().map(|x| format!("{}", (x * 100.0).round() / 100.0)).collect::<Vec<_>>().join(" / "));
        if let Some(pv) = point_usd(ct).filter(|_| pts.iter().all(|x| *x > 0.0)) {
            let n = if one { 1 } else { qty };
            let d = pts.iter().map(|x| format!("{sign}{}", usd(x * pv * n as f64))).collect::<Vec<_>>().join(" / ");
            txt.push_str(&format!(" · {d}{}", if one { " per contract" } else { "" }));
        }
        out.push((txt, col));
    }
    out
}

/// The order ticket opened from the chart: a price picked on the chart (or typed), and the order types NinjaTrader accepts at that price.
struct Tkt {
    px: f64,        // futures price of the order
    text: String,   // the price box
    pos: Pos2,      // where the ticket sits (screen)
    x: f32,         // screen x it was opened at (the ray button turns it into a time)
    compact: bool,  // right-click menu: just the two order buttons, no price box
    fresh: bool,    // first frame: the price box takes the keyboard
}

/// What the panel remembers between sessions: %LOCALAPPDATA%\EDGE\chart-cache\trade-panel.txt
#[derive(Clone)]
struct TradeCfg {
    acct: String,
    atm: String,
    qty: u32,
    ct: String, // contract to trade (e.g. MNQ, NNQ); empty or not in the symbol's family = the micro
    show: bool,
    x: f32,
    y: f32,
}
impl Default for TradeCfg {
    fn default() -> Self {
        TradeCfg { acct: String::new(), atm: String::new(), qty: 1, ct: String::new(), show: true, x: 24.0, y: 60.0 }
    }
}
fn trade_cfg_path() -> PathBuf {
    cache_dir().join("trade-panel.txt")
}
fn trade_cfg_load() -> TradeCfg {
    let mut c = TradeCfg::default();
    let Ok(t) = std::fs::read_to_string(trade_cfg_path()) else { return c };
    for l in t.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        match k {
            "acct" => c.acct = v.to_string(),
            "atm" => c.atm = v.to_string(),
            "qty" => c.qty = v.parse::<u32>().unwrap_or(1).clamp(1, 100),
            "ct" => c.ct = v.to_string(),
            "show" => c.show = v != "0",
            "x" => c.x = v.parse().unwrap_or(24.0),
            "y" => c.y = v.parse().unwrap_or(60.0),
            _ => {}
        }
    }
    c
}
fn trade_cfg_save(c: &TradeCfg) {
    let _ = std::fs::create_dir_all(cache_dir());
    let _ = std::fs::write(
        trade_cfg_path(),
        format!("acct={}\natm={}\nqty={}\nct={}\nshow={}\nx={}\ny={}\n", c.acct, c.atm, c.qty, c.ct, c.show as u8, c.x, c.y),
    );
}

/// Account, ATM, quantity and contract are shared with the web chart (and other GPU windows) through trade-sync.txt: the newest pick wins.
static TRADE_SYNC_FILE: Mutex<()> = Mutex::new(());
#[derive(Clone, Default, PartialEq)]
struct TradePick {
    acct: String,
    atm: String,
    qty: u32,
    ct: String,
}
fn trade_pick_of(c: &TradeCfg) -> TradePick {
    TradePick { acct: c.acct.clone(), atm: c.atm.clone(), qty: c.qty, ct: c.ct.clone() }
}
fn trade_sync_read() -> Option<(i64, TradePick)> {
    let t = std::fs::read_to_string(cache_dir().join("trade-sync.txt")).ok()?;
    let (mut ts, mut p) = (0i64, TradePick::default());
    for l in t.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        match k {
            "ts" => ts = v.parse().unwrap_or(0),
            "acct" => p.acct = v.to_string(),
            "atm" => p.atm = v.to_string(),
            "qty" => p.qty = v.parse::<u32>().unwrap_or(1).clamp(1, 100),
            "ct" => p.ct = v.to_string(),
            _ => {}
        }
    }
    (ts > 0).then_some((ts, p))
}
fn trade_sync_write(ts: i64, p: &TradePick) {
    let _ = std::fs::create_dir_all(cache_dir());
    let path = cache_dir().join("trade-sync.txt");
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, format!("ts={}\nacct={}\natm={}\nqty={}\nct={}\n", ts, p.acct, p.atm, p.qty, p.ct)).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
/// One step for a GPU window: publish its own new pick, or take a newer one.
fn trade_sync_step(tp: &mut TradeCfg, ts: &mut i64, seen: &mut TradePick) {
    let _g = TRADE_SYNC_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let file = trade_sync_read();
    let file_ts = file.as_ref().map_or(0, |f| f.0);
    let mine = trade_pick_of(tp);
    if *ts > 0 && mine != *seen {
        *ts = now_ms().max(file_ts + 1); // picked in this window just now
        trade_sync_write(*ts, &mine);
    } else if let Some((t, p)) = file.filter(|f| f.0 > *ts) {
        *ts = t;
        (tp.acct, tp.atm, tp.qty, tp.ct) = (p.acct, p.atm, p.qty.max(1), p.ct);
    } else if *ts > 1 && file_ts < *ts {
        trade_sync_write(*ts, &mine); // an earlier write did not land (file briefly locked): try again
    } else if file_ts == 0 && !mine.acct.is_empty() {
        *ts = 1; // first run: offer what this window has (the web chart seeds with 2, so it wins a first-time tie)
        trade_sync_write(*ts, &mine);
    } else if *ts == 0 {
        *ts = 1;
    }
    *seen = trade_pick_of(tp);
}
/// Only Edge's own pages may change which account orders go to.
fn trade_origin_ok(head: &str) -> bool {
    let origin = head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("origin")).map(|(_, v)| v.trim()).unwrap_or("");
    let host = origin.split("://").nth(1).unwrap_or("").split(':').next().unwrap_or("");
    matches!(host, "mulamone.github.io" | "tauri.localhost" | "localhost" | "127.0.0.1")
}
/// POST /trade from the web chart: keep the newer of its pick and ours, answer with that one.
fn trade_sync_http(body: &[u8]) -> String {
    let v = serde_json::from_slice::<serde_json::Value>(body).unwrap_or(serde_json::Value::Null);
    let text = |k: &str| v[k].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(80).collect::<String>();
    let ts = v["ts"].as_i64().unwrap_or(0);
    let _g = TRADE_SYNC_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let mut cur = trade_sync_read().unwrap_or_default();
    if ts > cur.0 && ts <= now_ms() + 60_000 {
        cur = (ts, TradePick { acct: text("acct"), atm: text("atm"), qty: v["qty"].as_u64().unwrap_or(1).clamp(1, 100) as u32, ct: text("ct") });
        trade_sync_write(cur.0, &cur.1);
    }
    serde_json::json!({"ts": cur.0, "acct": cur.1.acct, "atm": cur.1.atm, "qty": cur.1.qty, "ct": cur.1.ct}).to_string()
}

/// Keeps the ATM template list and the connected accounts fresh (EdgeFeed /atms and /balance). Quiet when EdgeFeed is not running.
fn trade_poll(shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    let mut first = true;
    loop {
        std::thread::sleep(Duration::from_millis(if first { 700 } else { 3000 }));
        first = false;
        let sym = shared.lock().unwrap().ord_sym.clone();
        if sym.is_empty() {
            continue;
        }
        let get = |url: String| ureq::get(&url).timeout(Duration::from_secs(2)).call().ok().and_then(|r| r.into_json::<serde_json::Value>().ok());
        let atms = get(format!("http://127.0.0.1:7881/atms?sym={sym}"));
        let bal = get("http://127.0.0.1:7881/balance".to_string());
        let mut changed = false;
        {
            let up = atms.is_some() || bal.is_some();
            let mut s = shared.lock().unwrap();
            if s.tp_up != up {
                s.tp_up = up;
                changed = true;
            }
        }
        if let Some(v) = atms {
            let list: Vec<AtmInfo> = v["atms"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            let nums = |k: &str| x[k].as_array().map(|a| a.iter().filter_map(|y| y.as_f64()).collect::<Vec<f64>>()).unwrap_or_default();
                            Some(AtmInfo { n: x["n"].as_str()?.to_string(), q: x["q"].as_f64().unwrap_or(0.0), s: nums("s"), t: nums("t") })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut s = shared.lock().unwrap();
            if s.tp_atms != list {
                s.tp_atms = list;
                changed = true;
            }
        }
        if let Some(v) = bal {
            let list: Vec<String> = v["accts"].as_array().map(|a| a.iter().filter_map(|x| x[0].as_str().map(|n| n.to_string())).collect()).unwrap_or_default();
            let mut s = shared.lock().unwrap();
            if s.tp_accts != list {
                s.tp_accts = list;
                changed = true;
            }
        }
        if changed {
            ctx.request_repaint();
        }
    }
}

/// POST /place to EdgeFeed. The toast shows the answer and the whole round trip in ms.
fn place_order(shared: Arc<Mutex<Shared>>, ctx: egui::Context, query: String, label: String) {
    std::thread::spawn(move || {
        let key = edge_key();
        let url = format!("http://127.0.0.1:7881/place?{query}");
        let t0 = std::time::Instant::now();
        let mut rq = ureq::post(&url).timeout(Duration::from_secs(4));
        if !key.is_empty() {
            rq = rq.set("X-Edge-Key", &key);
        }
        let (ok, msg) = match rq.call() {
            Ok(r) => {
                let v = r.into_json::<serde_json::Value>().unwrap_or_default();
                (v["ok"].as_bool().unwrap_or(false), v["err"].as_str().unwrap_or("NinjaTrader did not answer").to_string())
            }
            Err(ureq::Error::Status(_, r)) => {
                let v = r.into_json::<serde_json::Value>().unwrap_or_default();
                (false, v["err"].as_str().unwrap_or("NinjaTrader link refused the order").to_string())
            }
            Err(_) => (false, "Can't reach EdgeFeed in NinjaTrader".to_string()),
        };
        let text = if ok { format!("{label}  ·  {} ms", t0.elapsed().as_millis()) } else { msg.chars().take(110).collect::<String>() };
        shared.lock().unwrap().toast = Some((text, ok, std::time::Instant::now()));
        if ok {
            wake_poll();
            std::thread::sleep(Duration::from_millis(300));
            wake_poll();
        }
        ctx.request_repaint();
    });
}

// ───────────────────────── candle cache (disk + memory, delta refresh) ─────────────────────────
type Cache = Arc<Mutex<HashMap<(String, String), Vec<Candle>>>>;

// ═════════ horizontal rays: right-click the chart ═════════
// A ray starts at the clicked bar and runs right (optionally left too). Right-click a ray to edit it, drag it to move it.
// Rays are kept per symbol in %LOCALAPPDATA%\EDGE\chart-cache\chart-rays.json ({"rays":{"NQ":[...]},"del":[ids]}); t is REAL unix seconds, u the ms of the
// last edit (the newest edit wins, deletes leave a tombstone). Every chart window polls that file. One window also serves it on 127.0.0.1:7882 so the EDGE
// desktop page can swap rays with it (and from there the phone / cloud), the same way it already talks to EdgeFeed on 7881.
#[derive(Clone, PartialEq)]
struct Ray {
    id: String,
    t: i64,
    p: f64,
    col: String,
    txt: String,
    ta: String, // text position: "r" right (default), "c" center
    dash: String, // "" solid, "7 5" dashed, "2 4" dotted
    w: i64,
    ext: bool,
    lk: bool, // locked: cannot be dragged, nudged or re-priced
    u: i64,
    // p is the futures price. c = CFD price, set only when the ray was placed on a CFD chart (then c is the real one and p follows from it).
    // g = gap (CFD minus futures) on the ray's own anchor candle, valid while gt == Some(t). gt == Some(0): waiting. All None: a ray from before this.
    c: Option<f64>,
    g: Option<f64>,
    gt: Option<i64>,
}
/// SESSION GAP (NQ, since 29 Dec 2026): every NQ ray and the 1kH / 1kM / 1kL lines use ONE gap on the CFD charts. The web page sets it once per trading day (raySesLock in index.html) and sends it
/// with the rays as bas["NQ@S"]; it then stays put until the next session. This chart only reads it. A ray's futures price (p) is the real one. Rays with `c` (from before a contract roll) keep their own price.
const RAY_SES: &str = "NQ@S";
static RAY_SES_ON: AtomicBool = AtomicBool::new(false); // this window's symbol uses the session gap (`cur` is that gap then)
/// The gap a ray is drawn with on a CFD chart: the session gap (NQ), else the one it froze when placed (`g`), else the current one (`cur`).
fn ray_gap(r: &Ray, cur: f64) -> f64 {
    if r.c.is_none() && RAY_SES_ON.load(Ordering::Relaxed) {
        return cur;
    }
    match (r.gt == Some(r.t), r.g) {
        (true, Some(g)) => g,
        _ => cur,
    }
}
// ===== RAY GAP NOTES (read this if rays are off the candles) =====
// Rays are stored on NinjaTrader FUTURES prices (Ray.p). The OANDA CFD has no expiry and trades below the futures by a gap that shrinks about 2.5 points a day (about -274 on 20 Dec 2026).
// gap = CFD minus futures. On a CFD chart a ray is shown at p + gap. RayDb.bas[sym] = (gap, ms measured, "nt"|"web") is the CURRENT gap, newest wins, and travels with the rays file
// (shared with the web chart through 127.0.0.1:7882/rays and the cloud). Ray.g / Ray.gt = the gap a ray froze when placed (valid while gt == Some(t)); ray_gap() uses it, else the current gap.
// gap_poll (App::new) pairs NinjaTrader 1-minute bars with OANDA M1 candles of the same closed minute, keeps a day of samples, and stores the median of the newest 600 (20 needed).
// A reading is stored when it moved 1 point or more or the stored one is over an hour old. A contract roll (the futures chart switches, the CFD does not) shows as a jump over GAP_STEP:
// three minutes in a row that far from the stored gap replace it and the older samples are dropped. Old rays keep their frozen gap and stay on the same CFD candles.
// The web chart (index.html, "RAY GAP NOTES") also measures the gap on its own from EdgeFeed, and gave every existing ray the measured gap once on 20 Dec 2026.
// If rays are off: check the stored gap in the rays file (bas), each ray's g, and that NinjaTrader and the OANDA token are live; set bas by hand to the real CFD minus futures at one moment.
/// The newest reading is the gap. A reading is stored when it moved 1 point or more, or the stored one is over an hour old.
const GAP_STEP: f64 = 60.0; // a reading this far from the stored gap is a futures contract switch (a roll): only the minutes after it count
fn gap_accept(old: Option<&(f64, i64, String)>, v: f64, now: i64) -> bool {
    old.map_or(true, |o| (o.0 - v).abs() >= 1.0 || now - o.1 > 3_600_000)
}
/// Does reading `x` replace `o` when two copies meet? The newer one.
fn gap_newer(o: &(f64, i64, String), x: &(f64, i64, String)) -> bool {
    x.1 > o.1
}
/// The ray's price on this kind of chart.
fn ray_shown(r: &Ray, cfd: bool, cur: f64) -> f64 {
    match (cfd, r.c) {
        (true, Some(c)) => c,
        (true, None) => r.p + ray_gap(r, cur),
        (false, Some(c)) => c - ray_gap(r, cur),
        (false, None) => r.p,
    }
}
/// Place the ray at price `v` of this kind of chart (set r.t first).
fn ray_set(r: &mut Ray, v: f64, cfd: bool, cur: f64) {
    if RAY_SES_ON.load(Ordering::Relaxed) {
        // NQ: the futures price is the real one, every CFD chart adds the session gap (on a CFD chart `cur` is that gap)
        r.c = None;
        r.p = if cfd { v - cur } else { v };
        r.g = Some(cur);
        r.gt = Some(r.t);
        return;
    }
    if r.gt != Some(r.t) {
        r.gt = Some(0);
    }
    if cfd {
        r.c = Some(v);
        r.p = v - ray_gap(r, cur);
    } else {
        // placed on the futures chart: freeze the gap it was placed with, so a contract roll (new gap) never moves it on the CFD chart
        r.c = None;
        r.p = v;
        if cur != 0.0 {
            r.g = Some(cur);
            r.gt = Some(r.t);
        }
    }
}
#[derive(Clone, Default)]
struct RayDb {
    map: BTreeMap<String, Vec<Ray>>,
    del: Vec<String>,
    bas: BTreeMap<String, (f64, i64, String)>, // (gap, ms measured, source "nt" or "web"); symbol -> (CFD price minus futures price, ms measured): rays are stored on futures prices, CFD charts add this
}
/// One step Ctrl+Z can undo: a move (`was` -> `to`) or a delete (`del` = the rays that went). Kept in this window only; the undo itself syncs like any edit.
struct RayStep {
    n: u64,
    sym: String,
    id: String,
    was: Option<Ray>,
    to: Option<Ray>,
    del: Vec<Ray>,
    key: bool,
    at: std::time::Instant,
}
/// Same place? (the price the ray owns, and its start)
fn ray_same_pos(a: &Ray, b: &Ray) -> bool {
    a.t == b.t
        && match (a.c, b.c) {
            (Some(x), Some(y)) => (x - y).abs() < 1e-6,
            (None, None) => (a.p - b.p).abs() < 1e-6,
            _ => false,
        }
}
struct RayMenu {
    id: String,
    pos: Pos2,
    txt: String,
    px: String,  // price box text
    px0: String, // what the box showed before typing
    p0: Option<Ray>, // the ray when the price box was entered; Esc puts its price back
    armed: bool,
}
struct RayAdd {
    pos: Pos2,
    px: f64,
    t: i64,
}
const RAY_COLS: [&str; 9] = ["#2f80ff", "#ffb020", "#00804a", "#c62828", "#c084fc", "#ffffff", "#8a94a6", "#b4e332", "#00e5ff"];
const RAY_TPL: [(&str, &str, i64); 3] = [("BZ", "#056656", 3), ("Z", "#90bff9", 2), ("1K", "#c0fce4", 4)]; // one-click ray templates: name, colour, width
// 1K also sets solid, the text "1K" in the center and Extend left, and on NQ moves the ray to the nearest 1k round number (every 1,250 points of the futures price). A locked ray keeps its price.
const RAY_1K_STEP: f64 = 1250.0;
const RAY_PORT: u16 = 7882;
static RAY_FILE: Mutex<()> = Mutex::new(());

fn ray_path() -> PathBuf {
    cache_dir().join("chart-rays.json")
}
/// Small padlock, shackle closed when locked.
fn padlock(p: &egui::Painter, c: Pos2, col: Color32, locked: bool) {
    p.rect_filled(Rect::from_min_size(Pos2::new(c.x - 5.0, c.y - 0.5), Vec2::new(10.0, 7.0)), 1.5, col);
    let top = c.y - 3.0;
    let mut pts: Vec<Pos2> = vec![Pos2::new(c.x - 3.0, c.y)];
    pts.extend((0..=8).map(|i| {
        let a = std::f32::consts::PI * (1.0 + i as f32 / 8.0);
        Pos2::new(c.x + 3.0 * a.cos(), top + 3.0 * a.sin())
    }));
    if locked {
        pts.push(Pos2::new(c.x + 3.0, c.y));
    }
    p.add(egui::Shape::line(pts, Stroke::new(1.5, col)));
}
fn ray_col(s: &str) -> Color32 {
    let s = s.trim_start_matches('#');
    u32::from_str_radix(s, 16).ok().filter(|_| s.len() == 6).map(rgb).unwrap_or(rgb(0x2f80ff))
}
fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
fn ray_parse(v: &serde_json::Value) -> Option<Ray> {
    let num = |k: &str| v[k].as_i64().or_else(|| v[k].as_f64().map(|f| f.round() as i64));
    Some(Ray {
        id: v["id"].as_str()?.to_string(),
        t: num("t")?,
        p: v["p"].as_f64()?,
        // older bright green / red rays move to the darker ones
        col: match v["col"].as_str().unwrap_or("#2f80ff") {
            "#00e676" => "#00804a",
            "#ff4444" => "#c62828",
            c => c,
        }
        .to_string(),
        txt: v["txt"].as_str().unwrap_or("").chars().take(40).collect(),
        ta: if v["ta"].as_str() == Some("c") { "c".to_string() } else { "r".to_string() },
        dash: v["dash"].as_str().unwrap_or("").to_string(),
        w: num("w").unwrap_or(2).clamp(1, 4),
        ext: v["ext"].as_bool() == Some(true),
        lk: v["lk"].as_bool() == Some(true),
        u: num("u").unwrap_or(0),
        c: v["c"].as_f64(),
        g: v["g"].as_f64(),
        gt: num("gt"),
    })
}
fn ray_db_from(v: &serde_json::Value) -> RayDb {
    let mut db = RayDb::default();
    if let Some(o) = v["rays"].as_object() {
        for (sym, list) in o {
            let l: Vec<Ray> = list.as_array().map(|a| a.iter().filter_map(ray_parse).collect()).unwrap_or_default();
            if !l.is_empty() {
                let key = SYMS.iter().find(|s| s.1 == sym.as_str()).map(|s| s.0.to_string()).unwrap_or_else(|| sym.clone()); // NAS100_USD -> NQ
                db.map.entry(key).or_default().extend(l);
            }
        }
    }
    if let Some(a) = v["del"].as_array() {
        db.del = a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
    }
    if let Some(o) = v["bas"].as_object() {
        for (sym, b) in o {
            if let (Some(x), Some(u)) = (b["v"].as_f64(), b["u"].as_i64().or_else(|| b["u"].as_f64().map(|f| f as i64))) {
                let src = b["s"].as_str().unwrap_or("nt").to_string();
                if !(src == "web" && u < 1_796_212_000_000) { // drops the wrong gap the first web estimate saved
                    db.bas.insert(sym.clone(), (x, u, src));
                }
            }
        }
    }
    db
}
fn ray_db_json(db: &RayDb) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for (sym, list) in &db.map {
        let a: Vec<serde_json::Value> = list
            .iter()
            .map(|r| {
                let mut j = serde_json::json!({"id": r.id, "t": r.t, "p": r.p, "col": r.col, "txt": r.txt, "ta": r.ta, "dash": r.dash, "w": r.w, "ext": r.ext, "u": r.u});
                if r.lk {
                    j["lk"] = true.into();
                }
                if let Some(c) = r.c {
                    j["c"] = c.into();
                }
                if let Some(g) = r.g {
                    j["g"] = g.into();
                }
                if let Some(gt) = r.gt {
                    j["gt"] = gt.into();
                }
                j
            })
            .collect();
        m.insert(sym.clone(), serde_json::Value::Array(a));
    }
    let bas: serde_json::Map<String, serde_json::Value> = db.bas.iter().map(|(k, (v, u, src))| (k.clone(), serde_json::json!({"v": v, "u": u, "s": src}))).collect();
    serde_json::json!({"rays": m, "del": db.del, "bas": bas})
}
/// Newest edit wins per ray id; a tombstone removes the ray everywhere.
fn ray_merge(a: &RayDb, b: &RayDb) -> RayDb {
    let mut del = a.del.clone();
    for d in &b.del {
        if !del.contains(d) {
            del.push(d.clone());
        }
    }
    if del.len() > 300 {
        del = del.split_off(del.len() - 300);
    }
    let mut best: HashMap<String, (String, Ray)> = HashMap::new();
    for db in [a, b] {
        for (sym, list) in &db.map {
            for r in list {
                if del.contains(&r.id) {
                    continue;
                }
                let keep = best.get(&r.id).map_or(false, |(_, o)| o.u >= r.u);
                if !keep {
                    best.insert(r.id.clone(), (sym.clone(), r.clone()));
                }
            }
        }
    }
    let mut map: BTreeMap<String, Vec<Ray>> = BTreeMap::new();
    for (_, (sym, r)) in best {
        map.entry(sym).or_default().push(r);
    }
    for l in map.values_mut() {
        l.sort_by(|x, y| x.id.cmp(&y.id));
    }
    let mut bas = a.bas.clone();
    for (k, v) in &b.bas {
        if bas.get(k).map_or(true, |o| gap_newer(o, v)) {
            bas.insert(k.clone(), v.clone());
        }
    }
    RayDb { map, del, bas }
}
fn ray_read() -> RayDb {
    std::fs::read_to_string(ray_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .map(|v| ray_db_from(&v))
        .unwrap_or_default()
}
fn ray_mtime() -> Option<SystemTime> {
    std::fs::metadata(ray_path()).and_then(|m| m.modified()).ok()
}
/// Merge `db` into the shared file and return what the file now holds.
fn ray_commit(db: &RayDb) -> RayDb {
    let _g = RAY_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let cur = ray_read();
    let m = ray_merge(&cur, db);
    if ray_db_json(&m) != ray_db_json(&cur) {
        let _ = std::fs::create_dir_all(cache_dir());
        let p = ray_path();
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, ray_db_json(&m).to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
    m
}
/// 127.0.0.1:7882  GET /rays -> the file, POST /rays (same JSON) -> merged into the file, answer = the merged file. Another window takes the port over if the owner closes.
fn ray_server() {
    loop {
        let Ok(l) = TcpListener::bind(("127.0.0.1", RAY_PORT)) else {
            std::thread::sleep(Duration::from_secs(4));
            continue;
        };
        for s in l.incoming() {
            if let Ok(st) = s {
                std::thread::spawn(move || ray_http(st));
            }
        }
    }
}
fn ray_http(mut st: std::net::TcpStream) {
    use std::io::{Read, Write};
    let _ = st.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > 65536 {
            return;
        }
        match st.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut it = first.split_whitespace();
    let (method, path) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let clen = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(1_000_000);
    let mut body: Vec<u8> = buf[head_end + 4..].to_vec();
    while body.len() < clen {
        match st.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    let cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Private-Network: true\r\nCache-Control: no-store\r\nConnection: close\r\n";
    let reply = if method == "OPTIONS" {
        format!("HTTP/1.1 204 No Content\r\n{cors}Content-Length: 0\r\n\r\n")
    } else if path == "/trade" && method == "POST" {
        if trade_origin_ok(&head) {
            let b = trade_sync_http(&body);
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cors}Content-Length: {}\r\n\r\n{b}", b.len())
        } else {
            format!("HTTP/1.1 403 Forbidden\r\n{cors}Content-Length: 0\r\n\r\n")
        }
    } else if path == "/rsi" && method == "POST" {
        if trade_origin_ok(&head) {
            let b = rsi_cfg_save(&body);
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cors}Content-Length: {}\r\n\r\n{b}", b.len())
        } else {
            format!("HTTP/1.1 403 Forbidden\r\n{cors}Content-Length: 0\r\n\r\n")
        }
    } else if path == "/rbfix" && method == "POST" {
        if trade_origin_ok(&head) {
            let b = rb_fix_http(&body);
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cors}Content-Length: {}\r\n\r\n{b}", b.len())
        } else {
            format!("HTTP/1.1 403 Forbidden\r\n{cors}Content-Length: 0\r\n\r\n")
        }
    } else if path == "/k1dis" && method == "POST" {
        if trade_origin_ok(&head) {
            let b = k1_dis_http(&body);
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cors}Content-Length: {}\r\n\r\n{b}", b.len())
        } else {
            format!("HTTP/1.1 403 Forbidden\r\n{cors}Content-Length: 0\r\n\r\n")
        }
    } else if path.starts_with("/rays") && (method == "GET" || method == "POST") {
        let db = if method == "POST" {
            let v = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or(serde_json::Value::Null);
            ray_commit(&ray_db_from(&v))
        } else {
            let _g = RAY_FILE.lock().unwrap_or_else(|e| e.into_inner());
            ray_read()
        };
        let b = ray_db_json(&db).to_string();
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cors}Content-Length: {}\r\n\r\n{b}", b.len())
    } else {
        format!("HTTP/1.1 404 Not Found\r\n{cors}Content-Length: 0\r\n\r\n")
    };
    let _ = st.write_all(reply.as_bytes());
}

/// Whenever NinjaTrader is feeding a symbol, measure CFD minus futures (same minute, last 1m close of each) and keep it in the ray file, so the
/// CFD charts (here and on the web) can shift rays onto the CFD price. Runs in the background whatever view is open; follows the roll by itself.
/// 1k EMA 13 / 50 of the NQ futures 1k bars, the same maths as the web chart (the web's k1Calc): the whole saved 400R history from Supabase, stacked into 1k bars, EMA of the closes seeded with the first close.
/// Runs only while a chart shows them (Shared.k1_want); the history is kept on disk and only the newest rows are read (at start, then every minute). Futures prices: the chart adds the futures -> CFD gap when it is on CFD candles.
fn k1_poll(shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    let mut rows: Vec<(i64, Candle)> = vec![];
    let mut last_try: Option<std::time::Instant> = None;
    let mut last_save: Option<std::time::Instant> = None;
    let mut saved_id: Option<i64> = None;
    let mut failed = false; // the last read got no answer
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let (want, fast) = {
            let s = shared.lock().unwrap();
            (s.k1_want, s.k1_fast)
        };
        if !want {
            continue;
        }
        let every = if !fast { Duration::from_secs(60) } else if failed { Duration::from_secs(20) } else { rb_every() };
        if last_try.map_or(false, |t| t.elapsed() < every) {
            continue;
        }
        last_try = Some(std::time::Instant::now());
        // the saved history plus the newer rows; everything only when nothing is saved or the stored bars were rewritten
        let first = rows.is_empty();
        let mut unchecked = false;
        if first {
            rows = rb_ids_load(RB_ALL);
        }
        let got = match rb_catch_up(&rows, if first { 20 } else { 3 }) {
            Ok(Some(v)) => Some(v),
            Ok(None) => rb_all().ok().filter(|v| !v.is_empty()).map(|v| {
                last_save = None;
                v
            }),
            Err(_) => None,
        };
        failed = got.is_none();
        match got {
            Some(v) => {
                let grew = v.last().map(|r| r.0) != saved_id;
                rows = v;
                if grew && last_save.map_or(true, |t| t.elapsed() > Duration::from_secs(600)) {
                    rb_ids_save(RB_ALL, &rows);
                    saved_id = rows.last().map(|r| r.0);
                    last_save = Some(std::time::Instant::now());
                }
            }
            None if first => {
                // not checked against Supabase yet: try again next minute. Until then the saved history is used only when the PC's own bars (rb_view) carry on from it without a hole
                let end = rows.last().map_or(0, |r| r.1.t);
                if rb_fix_load().last().map_or(true, |g| g.f.is_none() || end < g.s - 1) {
                    rows.clear();
                }
                unchecked = true;
            }
            None => {} // a failed refresh keeps the last good history
        }
        if rows.is_empty() {
            continue;
        }
        let mut clean = rows.clone();
        rb_drop_ghosts(&mut clean);
        let cs: Vec<Candle> = rb_view(&clean);
        if cs.is_empty() {
            continue;
        }
        let bars = k1_bars(&cs);
        let ema_n = |len: f64, n: usize| -> Option<f64> {
            let mut v: Option<f64> = None;
            for (b, _) in &bars[..n] {
                v = Some(match v {
                    None => b.c,
                    Some(x) => x + (b.c - x) * 2.0 / (len + 1.0),
                });
            }
            v
        };
        let ema = |len: f64| -> f64 { (ema_n(len, bars.len()).unwrap_or(0.0) * 4.0).round() / 4.0 };
        let form = match (bars.last(), ema_n(13.0, bars.len() - 1), ema_n(50.0, bars.len() - 1)) {
            (Some((b, _)), Some(e13), Some(e50)) => Some(K1Form { e13, e50, h: b.h, l: b.l }),
            _ => None,
        };
        {
            let mut s = shared.lock().unwrap();
            s.k1e = Some((ema(13.0), ema(50.0)));
            s.k1f = form;
            let same = s.k1b.len() == cs.len() && s.k1b.first().map(|c| c.t) == cs.first().map(|c| c.t) && s.k1b.iter().rev().zip(cs.iter().rev()).take(700).all(|(a, b)| a.t == b.t && a.o == b.o && a.h == b.h && a.l == b.l && a.c == b.c);
            if !same {
                s.k1b = Arc::new(cs);
                s.k1b_v += 1;
            }
            s.k1l = match bars.len() {
                n if n > 1 => Some((bars[n - 2].0.h, bars[n - 2].0.l, bars[n - 1].0.e)),
                _ => None,
            };
        }
        if unchecked {
            rows.clear(); // read and checked from the start again next minute
        }
        ctx.request_repaint();
    }
}
#[derive(Clone, Copy)]
struct K1Form {
    e13: f64,
    e50: f64,
    h: f64,
    l: f64,
}
impl K1Form {
    /// EMA 13 / 50 with the forming bar at price `px`. Past the bar's 1000 points it has closed at its far end: held there until k1_poll reads the next bar.
    fn at(&self, px: f64) -> (f64, f64) {
        let c = px.clamp(self.h - 1000.0, self.l + 1000.0);
        let f = |e: f64, len: f64| ((e + (c - e) * 2.0 / (len + 1.0)) * 4.0).round() / 4.0;
        (f(self.e13, 13.0), f(self.e50, 50.0))
    }
}
fn gap_poll(shared: Arc<Mutex<Shared>>, base: String, tok: String) {
    let mut samples: HashMap<String, Vec<(i64, f64)>> = HashMap::new(); // the last day of closed-minute gaps per symbol: the day's gap is their middle value, not one thin print
    loop {
        std::thread::sleep(Duration::from_secs(10));
        for (sym, inst) in SYMS.iter() {
            if *sym == "BTC" || inst.is_empty() {
                continue;
            }
            let nt = {
                let s = shared.lock().unwrap();
                if s.nt_conns.get(*sym).copied().unwrap_or(0) == 0 {
                    continue;
                }
                s.nt.get(*sym).and_then(|v| v.iter().rev().find(|b| b.done)).map(|b| (b.t, b.c)) // last CLOSED minute: both feeds agree on it
            };
            let Some((nt_t, nt_c)) = nt else { continue };
            let Ok(cs) = fetch(&base, &tok, inst, "M1", 3, align_for(sym)) else { continue };
            let Some(c) = cs.iter().rev().find(|c| c.t == nt_t && c.done) else { continue };
            if let Some(lc) = cs.last() {
                shared.lock().unwrap().cfd_last.insert(sym.to_string(), (lc.c, now_ms()));
            }
            let gap = c.c - nt_c;
            if !gap.is_finite() || gap.abs() > 2000.0 {
                continue;
            }
            let sm = samples.entry(sym.to_string()).or_default();
            if sm.last().map_or(true, |x| x.0 != nt_t) {
                sm.push((nt_t, gap));
            }
            sm.retain(|x| nt_t - x.0 <= 86400);
            let old = ray_read().bas.get(*sym).cloned();
            // a contract switch: the last three minutes all sit far from the stored gap (one odd print never counts)
            let step = old.as_ref().map_or(false, |o| sm.len() >= 3 && sm[sm.len() - 3..].iter().all(|x| (o.0 - x.1).abs() > GAP_STEP));
            if step {
                let keep = sm.len() - 3;
                sm.drain(..keep);
            }
            if gap_accept(old.as_ref(), gap, now_ms()) && (step || old.as_ref().map_or(true, |o| (o.0 - gap).abs() <= GAP_STEP)) {
                let mut v: Vec<f64> = sm[sm.len().saturating_sub(600)..].iter().map(|x| x.1).collect();
                v.sort_by(|a, b| a.total_cmp(b));
                let val = if v.len() >= 20 { v[v.len() / 2] } else { gap };
                let mut d = RayDb::default();
                d.bas.insert(sym.to_string(), (val, now_ms(), "nt".to_string()));
                ray_commit(&d);
            }
        }
        ray_align(&shared, &base, &tok);
    }
}
/// Give every ray the gap of its own anchor candle, once. A new or moved ray takes the median CFD minus futures of the matching minutes within half an
/// hour of its anchor, so it waits until NinjaTrader has those bars. A ray from before this was saved locks at the gap in use now, so it does not move.
fn ray_align(shared: &Arc<Mutex<Shared>>, base: &str, tok: &str) {
    let cur = {
        let _g = RAY_FILE.lock().unwrap_or_else(|e| e.into_inner());
        ray_read()
    };
    let mut d = RayDb::default();
    for (sym, list) in &cur.map {
        for r in list {
            if r.g.is_some() && r.gt == Some(r.t) {
                continue;
            }
            let gap = if r.c.is_none() && r.gt.is_none() {
                cur.bas.get(sym).map(|b| b.0)
            } else {
                ray_anchor_gap(shared, base, tok, sym, r.t)
            };
            let Some(gap) = gap else { continue };
            let mut n = r.clone();
            n.g = Some(gap);
            n.gt = Some(n.t);
            if let Some(c) = n.c {
                n.p = c - gap;
            }
            n.u += 1; // newer than the copy without a gap, older than any real edit
            d.map.entry(sym.clone()).or_default().push(n);
        }
    }
    if !d.map.is_empty() {
        ray_commit(&d);
    }
}
fn ray_anchor_gap(shared: &Arc<Mutex<Shared>>, base: &str, tok: &str, sym: &str, t: i64) -> Option<f64> {
    let inst = SYMS.iter().find(|s| s.0 == sym).map(|s| s.1).filter(|i| sym != "BTC" && !i.is_empty())?;
    let (from, to) = (t - 1800, t + 1800);
    let nt: HashMap<i64, f64> = {
        let s = shared.lock().unwrap();
        let v = s.nt.get(sym)?;
        let a = v.partition_point(|b| b.t < from);
        v[a..].iter().take_while(|b| b.t < to).filter(|b| b.done).map(|b| (b.t, b.c)).collect()
    };
    if nt.len() < 5 {
        return None;
    }
    let cs = fetch_ex(base, tok, inst, "M1", 60, align_for(sym), Some(to.min(now_ms() / 1000 - 60))).ok()?; // OANDA refuses a time in the future
    let mut diff: Vec<f64> = cs.iter().filter(|c| c.done).filter_map(|c| nt.get(&c.t).map(|x| c.c - x)).filter(|g| g.is_finite() && g.abs() <= 2000.0).collect();
    if diff.len() < 5 {
        return None;
    }
    diff.sort_by(|a, b| a.total_cmp(b));
    Some(diff[diff.len() / 2])
}
fn htf_count(g: &str) -> usize {
    HTFS.iter().find(|h| h.1 == g).map(|h| h.2 as usize).unwrap_or(500)
}
fn tail_n(mut v: Vec<Candle>, n: usize) -> Vec<Candle> {
    if v.len() > n {
        let cut = v.len() - n;
        v.drain(..cut);
    }
    v
}
fn gran_secs(g: &str) -> i64 {
    match g { "M1" => 60, "M2" => 120, "M5" => 300, "M30" => 1800, "H1" => 3600, "H4" => 14400, "H8" => 28800, "D" => 86400, "W" => 604800, _ => 300 }
}
fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("EDGE").join("chart-cache")
}
fn cache_file(sym: &str, g: &str) -> PathBuf {
    cache_dir().join(format!("{sym}_{g}.bin"))
}
const REC: usize = 49; // t i64, o h l c f64, done u8, v f64
fn cache_load(sym: &str, g: &str) -> Vec<Candle> {
    let Ok(b) = std::fs::read(cache_file(sym, g)) else { return vec![] };
    if b.len() < 8 || &b[..4] != b"EDC2" {
        return vec![];
    }
    let n = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
    if b.len() != 8 + n * REC {
        return vec![];
    }
    let f = |c: &[u8], i: usize| f64::from_le_bytes(c[i..i + 8].try_into().unwrap());
    b[8..]
        .chunks_exact(REC)
        .map(|c| {
            let t = i64::from_le_bytes(c[0..8].try_into().unwrap());
            Candle { t, e: t + off(t), o: f(c, 8), h: f(c, 16), l: f(c, 24), c: f(c, 32), v: f(c, 41), done: c[40] != 0 }
        })
        .collect()
}
fn cache_save(sym: &str, g: &str, cs: &[Candle]) {
    let _ = std::fs::create_dir_all(cache_dir());
    let mut b: Vec<u8> = Vec::with_capacity(8 + cs.len() * REC);
    b.extend_from_slice(b"EDC2");
    b.extend_from_slice(&(cs.len() as u32).to_le_bytes());
    for c in cs {
        b.extend_from_slice(&c.t.to_le_bytes());
        for v in [c.o, c.h, c.l, c.c] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.push(c.done as u8);
        b.extend_from_slice(&c.v.to_le_bytes());
    }
    let p = cache_file(sym, g);
    static SEQ: AtomicU64 = AtomicU64::new(0); // two threads can save the same series at once: never share a temp file
    let tmp = p.with_extension(format!("tmp{}", SEQ.fetch_add(1, Ordering::SeqCst)));
    if std::fs::write(&tmp, b).is_ok() {
        if std::fs::rename(&tmp, &p).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}
// ── The same 400R / 1k bars as the web chart ──
// Supabase's copy can have holes. The web page (desktop app) works out which NinjaTrader bars it lacks and POSTs them to 127.0.0.1:7882/rbfix; they are kept in a file every chart window reads.
// Same rules as the web's rbPatch: in the time from s up to e the stored rows are replaced by b (drawing only, the stored rows stay as they are).
struct RbSeg {
    s: i64,
    e: i64,
    b: Vec<Candle>,
    f: Option<Candle>, // the bar that was forming when NinjaTrader was last read
}
fn rb_fix_path() -> PathBuf {
    cache_dir().join("rb400fix.json")
}
fn rb_fix_time() -> Option<SystemTime> {
    std::fs::metadata(rb_fix_path()).and_then(|m| m.modified()).ok()
}
fn rb_fix_parse(v: &serde_json::Value) -> Option<(i64, Vec<RbSeg>)> {
    let ts = v["ts"].as_f64()? as i64;
    let bar = |a: &serde_json::Value, done: bool| -> Option<Candle> {
        let a = a.as_array().filter(|a| a.len() == 5)?;
        let n: Vec<f64> = a.iter().filter_map(|x| x.as_f64()).collect();
        if n.len() != 5 {
            return None;
        }
        let t = n[0] as i64;
        Some(Candle { t, e: t + off(t), o: n[1], h: n[2], l: n[3], c: n[4], v: 0.0, done })
    };
    let mut out = vec![];
    for g in v["seg"].as_array()? {
        let (Some(s), Some(e), Some(b)) = (g["s"].as_f64(), g["e"].as_f64(), g["b"].as_array()) else { continue };
        let b: Vec<Candle> = b.iter().filter_map(|x| bar(x, true)).collect();
        if e > s && !b.is_empty() {
            out.push(RbSeg { s: s as i64, e: e as i64, b, f: bar(&g["f"], true) });
        }
    }
    Some((ts, out))
}
/// POST /rbfix: keep it when it is newer than the file.
fn rb_fix_http(body: &[u8]) -> String {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((ts, _)) = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| rb_fix_parse(&v)) else { return "{\"ok\":false}".into() };
    let have = std::fs::read(rb_fix_path()).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v["ts"].as_f64()).map_or(-1, |t| t as i64);
    if ts > have {
        let _ = std::fs::create_dir_all(cache_dir());
        let tmp = rb_fix_path().with_extension("tmp");
        if std::fs::write(&tmp, body).is_err() || std::fs::rename(&tmp, rb_fix_path()).is_err() {
            return "{\"ok\":false}".into();
        }
    }
    "{\"ok\":true}".into()
}
fn rb_fix_load() -> Vec<RbSeg> {
    std::fs::read(rb_fix_path()).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| rb_fix_parse(&v)).map_or(vec![], |x| x.1)
}
fn rb_fix_apply(rows: Vec<Candle>, segs: &[RbSeg]) -> Vec<Candle> {
    let mut out = rows;
    for g in segs {
        let Some(t0) = out.first().map(|c| c.t) else { break };
        if g.e - 2 <= t0 {
            continue; // older than what is loaded
        }
        let mut b: Vec<Candle> = g.b.iter().copied().filter(|c| g.s >= t0 || c.t >= t0).collect();
        if b.is_empty() {
            continue;
        }
        let i0 = out.iter().position(|c| c.t >= g.s).unwrap_or(out.len());
        let i1 = (i0..out.len()).find(|&i| out[i].t >= g.e - 2).unwrap_or(out.len());
        let (p, q) = (if i0 > 0 { Some(out[i0 - 1]) } else { None }, out.get(i1).copied());
        let d1 = p.map_or(0.0, |p| b[0].o - p.c);
        let d2 = q.map_or(0.0, |q| b[b.len() - 1].c - q.o);
        let rolled = if p.is_some() && q.is_some() { d1 * d2 > 0.0 && d1.abs().min(d2.abs()) > 100.0 } else { d1.abs() > 400.0 };
        if rolled {
            continue; // off by the same amount on both sides: prices from before a contract roll
        }
        if let Some(f) = g.f {
            if !q.map_or(false, |q| (q.t - f.t).abs() <= 2) {
                b.push(Candle { done: q.is_some(), ..f });
            }
        }
        out.splice(i0..i1, b);
    }
    out
}
/// Stored rows as they are drawn.
fn rb_view(rows: &[(i64, Candle)]) -> Vec<Candle> {
    rb_fix_apply(rows.iter().map(|r| r.1).collect(), &rb_fix_load())
}

/// The 400R bars saved from the last visit, so a new window paints them at once. Nothing if the file is over 3 days old.
fn rb_saved() -> Vec<Candle> {
    let age = std::fs::metadata(cache_file("NQ", "400R")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.map_or(false, |a| a.as_secs() < 259_200) { cache_load("NQ", "400R") } else { vec![] }
}
/// The 1k chart opens on the saved 400R history (the file k1_poll keeps) until that thread has checked it against Supabase. Not when the file is over 3 days old.
fn k1_seed(shared: &Arc<Mutex<Shared>>) {
    if !shared.lock().unwrap().k1b.is_empty() {
        return;
    }
    let age = std::fs::metadata(cache_file("NQ", RB_ALL)).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.map_or(true, |a| a.as_secs() >= 259_200) {
        return;
    }
    let mut rows = rb_ids_load(RB_ALL);
    rb_drop_ghosts(&mut rows);
    let cs = rb_view(&rows);
    let mut s = shared.lock().unwrap();
    if s.k1b.is_empty() && !cs.is_empty() {
        s.k1b = Arc::new(cs);
        s.k1b_v += 1;
    }
}
fn rb_save(rows: &[(i64, Candle)]) {
    cache_save("NQ", "400R", &rows.iter().map(|r| r.1).collect::<Vec<_>>());
    if rows.len() >= RB_MIN {
        rb_ids_save(RB_IDS, rows);
    }
}
// EGRESS: the Supabase rows kept on disk WITH their row ids (stored in the unused volume field), so a new window only downloads the bars since then.
const RB_IDS: &str = "400Rids"; // the newest 6000 rows (400R chart)
const RB_ALL: &str = "400Rall"; // the whole history (1k EMAs)
const RB_MIN: usize = 5500; // fewer saved rows than this may be a cut-short download: not topped up
fn rb_ids_save(g: &str, rows: &[(i64, Candle)]) {
    cache_save("NQ", g, &rows.iter().map(|r| Candle { v: r.0 as f64, ..r.1 }).collect::<Vec<_>>());
}
fn rb_ids_load(g: &str) -> Vec<(i64, Candle)> {
    cache_load("NQ", g).into_iter().map(|c| (c.v as i64, Candle { v: 0.0, ..c })).collect()
}
/// `base` plus the newer rows. Reads from the n-th last saved bar on, so the overlap proves the stored bars are still the same ones.
/// When only the newest ones were corrected by NinjaTrader, rb_splice replaces just those. Ok(None) = all of them were rewritten (import, contract roll) or nothing is saved: download everything.
fn rb_catch_up(base: &[(i64, Candle)], n: usize) -> Result<Option<Vec<(i64, Candle)>>, String> {
    if base.is_empty() {
        return Ok(None);
    }
    let mut i0 = base.len().saturating_sub(n);
    while i0 > 0 && !base[i0].1.done {
        i0 -= 1;
    }
    let mut p = rb_rows(&format!("id=gte.{}&order=id.asc&limit=1000", base[i0].0))?;
    let mut full = p.len() == 1000;
    while full {
        let more = rb_rows(&format!("id=gt.{}&order=id.asc&limit=1000", p[p.len() - 1].0))?;
        full = more.len() == 1000;
        p.extend(more);
    }
    if p.first().map(|r| r.0) != Some(base[i0].0) {
        return rb_splice(base);
    }
    let by: HashMap<i64, Candle> = p.iter().copied().collect();
    for (id, b) in &base[i0..] {
        match by.get(id) {
            None if b.done => return rb_splice(base),
            None => {} // a half-made row the collector removed
            Some(c) => {
                if c.t != b.t || c.o != b.o || (b.done && (c.h != b.h || c.l != b.l || c.c != b.c)) {
                    return rb_splice(base);
                }
            }
        }
    }
    let mut out = base[..i0].to_vec();
    out.extend(p);
    Ok(Some(out))
}
/// The newest saved bars no longer match: NinjaTrader corrected the ones built while it was closed. It never reaches back more than its last 600 bars, so step back 700: when the
/// first 20 from there still match, everything older does too, and only the rest is replaced (about 65 KB, not the whole history). Same rule as the web page's rangeSplice.
/// Ok(None) = no match there either (NinjaTrader import, contract roll): download everything.
fn rb_splice(base: &[(i64, Candle)]) -> Result<Option<Vec<(i64, Candle)>>, String> {
    let mut i0 = base.len().saturating_sub(700);
    while i0 > 0 && !base[i0].1.done {
        i0 -= 1;
    }
    if i0 == 0 {
        return Ok(None);
    }
    let mut p = rb_rows(&format!("id=gte.{}&order=id.asc&limit=1000", base[i0].0))?;
    let by: HashMap<i64, Candle> = p.iter().copied().collect();
    let fits = base[i0..].iter().filter(|r| r.1.done).take(20).all(|(id, b)| {
        by.get(id).map_or(false, |c| c.t == b.t && c.o == b.o && c.h == b.h && c.l == b.l && c.c == b.c)
    });
    if !fits || p.first().map(|r| r.0) != Some(base[i0].0) {
        return Ok(None);
    }
    let mut full = p.len() == 1000;
    while full {
        let more = rb_rows(&format!("id=gt.{}&order=id.asc&limit=1000", p[p.len() - 1].0))?;
        full = more.len() == 1000;
        p.extend(more);
    }
    let mut out = base[..i0].to_vec();
    out.extend(p);
    Ok(Some(out))
}
/// Every stored 400R row, oldest first. A failed page is an error: a half-read history would give the wrong EMA.
fn rb_all() -> Result<Vec<(i64, Candle)>, String> {
    let mut rows: Vec<(i64, Candle)> = vec![];
    loop {
        let q = match rows.last() {
            Some(r) => format!("order=id.asc&limit=1000&id=gt.{}", r.0),
            None => "order=id.asc&limit=1000".to_string(),
        };
        let p = rb_rows(&q)?;
        let n = p.len();
        rows.extend(p);
        if n < 1000 {
            return Ok(rows);
        }
    }
}
/// Memory first, then disk.
fn cached_get(cache: &Cache, sym: &str, g: &str) -> Vec<Candle> {
    let key = (sym.to_string(), g.to_string());
    if let Some(v) = cache.lock().unwrap().get(&key) {
        return v.clone();
    }
    let v = cache_load(sym, g);
    if !v.is_empty() {
        cache.lock().unwrap().insert(key, v.clone());
    }
    v
}
/// Latest `full_n` candles. With a cached copy that is deep enough, only the candles since its last bar are fetched
/// (one small request) and appended; otherwise a full fetch. The result is saved to disk.
fn load_series(base: &str, tok: &str, sym: &str, g: &str, full_n: u32, al: i64, seed: Vec<Candle>) -> Result<Vec<Candle>, String> {
    let inst = inst_for(sym);
    let full_n = if sym == "BTC" { full_n.min(cb_max_bars(g)) } else { full_n }; // Coinbase page cap
    let mut cs = seed;
    if cs.len() as u32 >= full_n * 9 / 10 && cs.len() >= 50 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let last = cs[cs.len() - 1].t;
        let missing = ((now - last) / gran_secs(g)).max(0) + 4;
        if missing <= 2500 {
            let new = fetch(base, tok, inst, g, missing as u32, al)?;
            if let Some(f) = new.first().map(|c| c.t) {
                cs.retain(|c| c.t < f);
                cs.extend(new);
                if cs.len() > 5000 {
                    let cut = cs.len() - 5000;
                    cs.drain(..cut);
                }
                cache_save(sym, g, &cs);
                return Ok(cs);
            }
        }
    }
    let full = fetch(base, tok, inst, g, full_n, al)?;
    cache_save(sym, g, &full);
    Ok(full)
}
/// Quietly warm the cache for the other timeframes (two at a time) so switching to them is instant.
fn prefetch(base: &str, tok: &str, sym: &str, skip: &str, cache: &Cache, pgen: &Arc<AtomicU64>, my: u64) {
    let grans: Vec<&'static str> = ["M2", "M5", "M30", "H1", "H4", "H8", "D", "W"].into_iter().filter(|g| *g != skip).collect();
    for lane in 0..2usize {
        let (b, t, sy, ca, ge) = (base.to_string(), tok.to_string(), sym.to_string(), cache.clone(), pgen.clone());
        let mine: Vec<&'static str> = grans.iter().enumerate().filter(|(i, _)| i % 2 == lane).map(|(_, g)| *g).collect();
        std::thread::spawn(move || {
            for g in mine {
                if ge.load(Ordering::SeqCst) != my {
                    return; // symbol changed: stop
                }
                let seed = cached_get(&ca, &sy, g);
                if let Ok(cs) = load_series(&b, &t, &sy, g, 3000, align_for(&sy), seed) {
                    ca.lock().unwrap().insert((sy.clone(), g.to_string()), cs);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
    }
}

fn worker(rx: mpsc::Receiver<Req>, tx_self: mpsc::Sender<Req>, shared: Arc<Mutex<Shared>>, ctx: egui::Context, base: String, tok: String) {
    let mut cur_tf = String::new();
    let mut cur_seq = 0u64; // `seq` of the last Load handled
    let mut src_sig = (false, false); // nt_sig() the main series was last built from
    let mut nt_active = false;
    let mut cur: Option<(String, String)> = None; // (sym, main gran)
    let mut htf_cur: Option<(String, String)> = None; // (sym, htf gran)
    let mut tick = 0u32;
    let mut last_cfd = false; // feed the aux data (daily / 5m / HTF) was loaded from
    let mut data_sym = String::new(); // symbol the daily / 5m / HTF data currently belong to
    let cache: Cache = Arc::new(Mutex::new(HashMap::new())); // candles per (symbol, OANDA granularity), backed by disk
    let pf_gen = Arc::new(AtomicU64::new(0));
    let mut pf_done: HashSet<String> = HashSet::new();
    let mut m1raw: Vec<Candle> = vec![];
    let mut rb: Vec<(i64, Candle)> = vec![]; // NQ 400R rows from Supabase (id, bar)
    let mut rb_at: Option<std::time::Instant> = None; // last time the 400R asked Supabase (see rb_every)
    let mut fix_seen = rb_fix_time(); // the /rbfix file the bars on screen were last drawn with
    let mut k1_seen = 0u64; // Shared.k1b_v the 1k chart on screen was last built from
    let set_status = |s: &str| {
        shared.lock().unwrap().status = s.to_string();
        ctx.request_repaint();
    };
    // NinjaTrader pushes a line per tick and the whole history in chunks. Each Req::Nt used to rebuild every series from up to 150k
    // 1-minute bars (clone + 3-4 aggregations), so a burst queued up behind itself and the chart lagged far behind NinjaTrader.
    // Now a burst is coalesced: at most one rebuild per NT_GAP, and a skipped one is replayed as soon as the queue is quiet.
    const NT_GAP: Duration = Duration::from_millis(100);
    let mut nt_last = std::time::Instant::now() - Duration::from_secs(10);
    let mut nt_dirty = false;
    // The CFD / Supabase refresh runs on the clock. It used to run only after 2 s with no message at all, and NinjaTrader's feed never
    // goes quiet that long, so a CFD window froze for as long as NinjaTrader was streaming.
    const POLL: Duration = Duration::from_secs(2);
    let mut last_poll = std::time::Instant::now();
    let mut last_aux = std::time::Instant::now(); // 1k: the daily / 5m refresh keeps its own 2 s step
    loop {
        let poll = if cur_tf == "1k" { Duration::from_millis(500) } else { POLL }; // 1k: k1_poll does the asking, here its bars are only picked up
        let due = !nt_active && last_poll.elapsed() >= poll;
        let wait = if nt_dirty { NT_GAP } else if nt_active { poll } else { poll.saturating_sub(last_poll.elapsed()) };
        match if due { Err(mpsc::RecvTimeoutError::Timeout) } else { rx.recv_timeout(wait) } {
            Ok(Req::Load { sym, tf, htf, seq }) => {
                if seq < shared.lock().unwrap().want {
                    continue; // a newer button press is waiting (or this is a late retry of an old view): never load it over the current one
                }
                cur_seq = seq;
                // daily / 5m / HTF data belong to the symbol, not the timeframe: keep them when only the timeframe changes
                let cfd_now = shared.lock().unwrap().force_cfd;
                let feed_changed = cfd_now != last_cfd; // futures prices and CFD prices differ: nothing may carry over
                last_cfd = cfd_now;
                let same_sym = data_sym == sym && !feed_changed;
                if !same_sym {
                    pf_gen.fetch_add(1, Ordering::SeqCst);
                    pf_done.clear();
                    let mut s = shared.lock().unwrap();
                    if feed_changed {
                        s.main.clear();
                    }
                    s.daily.clear();
                    s.m5.clear();
                    s.h4.clear();
                    s.htf.clear();
                }
                let gran = TFS.iter().find(|t| t.0 == tf).map(|t| t.1).unwrap_or("M5");
                let al = align_for(&sym);
                cur_tf = tf.clone();
                let hg: Option<&'static str> = HTFS.iter().find(|h| h.0 == htf).map(|h| h.1);
                let is_1k = tf == "1k";
                if is_1k {
                    k1_seed(&shared); // the saved history shows at once, k1_poll brings the newest bars
                    k1_seen = shared.lock().unwrap().k1b_v;
                }
                if nt_apply(&shared, &sym, &tf, hg) {
                    nt_active = true;
                    src_sig = nt_sig(&shared, &sym);
                    data_sym = sym.clone();
                    htf_cur = hg.map(|g| (sym.clone(), g.to_string()));
                    cur = Some((sym.clone(), gran.to_string()));
                    {
                        let mut s = shared.lock().unwrap();
                        s.status.clear();
                        s.version += 1;
                        s.have = s.have.max(seq);
                    }
                    ctx.request_repaint();
                    continue;
                }
                nt_active = false;
                shared.lock().unwrap().src = "OANDA".into();
                let is_range = gran == "RANGE";
                // paint from the memory / disk cache straight away, then catch up with a small request
                // 400R: the bars kept from the last visit show at once (then a small request catches up), like every other timeframe
                let now_s = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let rb_warm = is_range && sym == "NQ" && rb.last().map_or(false, |r| now_s - r.1.t < 3600);
                fix_seen = rb_fix_time();
                let seed_main: Vec<Candle> = if is_1k {
                    k1_main(&shared, false)
                } else if rb_warm {
                    rb_view(&rb)
                } else if is_range && sym == "NQ" {
                    let old = if rb.is_empty() { rb_fix_apply(rb_saved(), &rb_fix_load()) } else { rb_view(&rb) };
                    rb.clear(); // only freshly loaded rows are ever polled: topping up old ones could leave a gap
                    old
                } else if is_range {
                    vec![]
                } else {
                    cached_get(&cache, &sym, gran)
                };
                let shown = !seed_main.is_empty();
                if shown {
                    {
                        let mut s = shared.lock().unwrap();
                        s.main = seed_main.clone();
                        s.status.clear();
                        s.version += 1;
                        s.have = s.have.max(seq);
                    }
                    cur = Some((sym.clone(), gran.to_string()));
                    ctx.request_repaint();
                } else {
                    // nothing saved for this view: no old symbol / timeframe candles under the new label while it loads
                    {
                        let mut s = shared.lock().unwrap();
                        s.main.clear();
                        s.have = s.have.max(seq);
                    }
                    cur = None;
                    set_status("loading…");
                    ctx.request_repaint();
                }
                if !same_sym {
                    let sd = cached_get(&cache, &sym, "D");
                    let sm = cached_get(&cache, &sym, "M5");
                    let s4 = cached_get(&cache, &sym, "H4");
                    let sh = hg.map(|g| cached_get(&cache, &sym, g)).unwrap_or_default();
                    let mut s = shared.lock().unwrap();
                    if !sd.is_empty() { s.daily = sd; }
                    if !sm.is_empty() { s.m5 = sm; }
                    if !s4.is_empty() { s.h4 = s4; }
                    if !sh.is_empty() { s.htf = tail_n(sh, hg.map_or(500, htf_count)); }
                }
                // levels (D), 5m and the HTF gaps load at the same time as the main candles
                let need_aux = {
                    let s = shared.lock().unwrap();
                    !same_sym || s.daily.is_empty() || s.m5.is_empty()
                };
                let need_htf = hg.is_some() && (!same_sym || htf_cur.as_ref().map_or(true, |h| Some(h.1.as_str()) != hg) || shared.lock().unwrap().htf.is_empty());
                let job = |g: &'static str, n: u32, seed: Vec<Candle>| {
                    let (b, t, sy) = (base.clone(), tok.clone(), sym.clone());
                    std::thread::spawn(move || load_series(&b, &t, &sy, g, n, al, seed))
                };
                let h_d = if need_aux { Some(job("D", 800, cached_get(&cache, &sym, "D"))) } else { None };
                let h_m5 = if need_aux && gran != "M5" { Some(job("M5", 3000, cached_get(&cache, &sym, "M5"))) } else { None };
                let h_h4 = if need_aux && sym == "NQ" && gran != "H4" { Some(job("H4", 300, cached_get(&cache, &sym, "H4"))) } else { None }; // 4h 21 EMA on the 2m - 1h charts
                let h_htf = if need_htf {
                    hg.map(|g| job(g, HTFS.iter().find(|h| h.1 == g).map(|h| h.2).unwrap_or(500), cached_get(&cache, &sym, g)))
                } else {
                    None
                };
                let mut early = false; // the 400R chart already opened on the newest bars (see rb_load)
                let res = if is_1k {
                    Ok(seed_main) // nothing saved: "loading…" until k1_poll has the history
                } else if is_range && sym == "NQ" && rb_warm {
                    rb_poll(&mut rb).map(|_| rb_view(&rb))
                } else if is_range && sym == "NQ" {
                    if !shown {
                        set_status("loading 400R bars…");
                    }
                    rb_load(|first| {
                        // newest bars are in: open the chart now, the older history swaps in behind it without moving the view
                        let first = rb_view(first);
                        let mut s = shared.lock().unwrap();
                        if !shown {
                            s.main = first;
                            s.status.clear();
                            s.version += 1;
                            early = true;
                        } else if let Some(f) = first.first().map(|c| c.t) {
                            // saved bars on screen: put the newest rows on top of them, but only when they overlap (never leave a hole)
                            if seed_main.last().map_or(false, |l| l.t >= f) {
                                s.main = seed_main.iter().copied().filter(|c| c.t < f).chain(first.iter().copied()).collect();
                            }
                        }
                        drop(s);
                        ctx.request_repaint();
                    })
                    .map(|rows| {
                        let bars: Vec<Candle> = rb_view(&rows);
                        rb_save(&rows);
                        rb = rows;
                        bars
                    })
                } else if is_range {
                    set_status("building range bars…");
                    fetch_m1(&base, &tok, inst_for(&sym), al).map(|m| {
                        let bars = range_bars(&m, RANGE_TICKS * tick_size(&sym));
                        m1raw = m;
                        bars
                    })
                } else {
                    load_series(&base, &tok, &sym, gran, 3000, al, seed_main)
                };
                match res {
                    Ok(cs) => {
                        if !is_range {
                            cache.lock().unwrap().insert((sym.clone(), gran.to_string()), cs.clone());
                        }
                        let mut s = shared.lock().unwrap();
                        s.main = cs;
                        s.status.clear();
                        if !shown && !early {
                            s.version += 1; // a cached view was already shown (and zoomed); the refresh just swaps the data in
                        }
                        cur = Some((sym.clone(), gran.to_string()));
                    }
                    Err(e) => {
                        cur = Some((sym.clone(), gran.to_string())); // so a NinjaTrader feed that connects later is picked up
                        if !(shown && is_range) {
                            set_status(&e); // 400R with saved bars on screen stays quiet and retries
                        }
                        continue;
                    }
                }
                ctx.request_repaint();
                if need_aux && gran == "M5" {
                    let m = shared.lock().unwrap().main.clone(); // the main 5m candles double as the EMA / NY-open feed
                    shared.lock().unwrap().m5 = m;
                }
                if let Some(Ok(d)) = h_d.map(|h| h.join()).and_then(|r| r.ok()) {
                    cache.lock().unwrap().insert((sym.clone(), "D".to_string()), d.clone());
                    shared.lock().unwrap().daily = d;
                }
                if let Some(Ok(m)) = h_m5.map(|h| h.join()).and_then(|r| r.ok()) {
                    cache.lock().unwrap().insert((sym.clone(), "M5".to_string()), m.clone());
                    shared.lock().unwrap().m5 = m;
                }
                if let Some(Ok(b)) = h_h4.map(|h| h.join()).and_then(|r| r.ok()) {
                    cache.lock().unwrap().insert((sym.clone(), "H4".to_string()), b.clone());
                    shared.lock().unwrap().h4 = b;
                }
                if let (Some(h), Some(g)) = (h_htf, hg) {
                    if let Ok(Ok(b)) = h.join() {
                        cache.lock().unwrap().insert((sym.clone(), g.to_string()), b.clone());
                        shared.lock().unwrap().htf = tail_n(b, htf_count(g));
                        htf_cur = Some((sym.clone(), g.to_string()));
                    }
                }
                data_sym = sym.clone();
                ctx.request_repaint();
                if sym == "NQ" && !is_range && rb.is_empty() {
                    // preload 400R, like the other timeframes, so its button paints at once
                    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); // one preload at a time
                    std::thread::spawn(|| {
                        if BUSY.swap(true, Ordering::SeqCst) {
                            return;
                        }
                        let age = std::fs::metadata(cache_file("NQ", "400R")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                        if age.map_or(true, |a| a.as_secs() > 600) {
                            if let Ok(rows) = rb_load(|_| {}) {
                                rb_save(&rows);
                            }
                        }
                        BUSY.store(false, Ordering::SeqCst);
                    });
                }
                if !pf_done.contains(&sym) && sym != "BTC" {
                    pf_done.insert(sym.clone());
                    prefetch(&base, &tok, &sym, gran, &cache, &pf_gen, pf_gen.load(Ordering::SeqCst));
                }
            }
            Ok(Req::Htf { sym, tf }) => {
                if let Some(h) = HTFS.iter().find(|h| h.0 == tf) {
                    if htf_cur.as_ref().map_or(false, |c| c.0 == sym && c.1 == h.1) && !shared.lock().unwrap().htf.is_empty() {
                        continue; // already loaded together with the main data
                    }
                    if nt_active && cur.as_ref().map_or(false, |c| c.0 == sym) && nt_ready(&shared, &sym) {
                        let m1 = shared.lock().unwrap().nt.get(&sym).cloned().unwrap_or_default();
                        shared.lock().unwrap().htf = agg_m1(&m1, htf_secs(h.1), align_for(&sym), false);
                        htf_cur = Some((sym, h.1.to_string()));
                        ctx.request_repaint();
                    } else {
                        // candles already loaded in the background (prefetch) paint at once, then only the newest ones are fetched
                        let seed = cached_get(&cache, &sym, h.1);
                        if seed.last().map_or(false, |c| now_ms() / 1000 - c.t < 4 * 86400) {
                            shared.lock().unwrap().htf = tail_n(seed.clone(), h.2 as usize);
                            htf_cur = Some((sym.clone(), h.1.to_string()));
                            ctx.request_repaint();
                        }
                        if let Ok(b) = load_series(&base, &tok, &sym, h.1, h.2, align_for(&sym), seed) {
                            cache.lock().unwrap().insert((sym.clone(), h.1.to_string()), b.clone());
                            shared.lock().unwrap().htf = tail_n(b, h.2 as usize);
                            htf_cur = Some((sym, h.1.to_string()));
                            ctx.request_repaint();
                        }
                    }
                }
            }
            Ok(Req::Nt { sym }) => {
                if nt_last.elapsed() < NT_GAP {
                    nt_dirty = true; // rebuilt from the latest data when the burst pauses (Timeout arm below)
                    continue;
                }
                nt_last = std::time::Instant::now();
                nt_dirty = false;
                if let Some((cs, _)) = cur.clone() {
                    if cs == sym {
                        let hg = htf_cur.as_ref().filter(|h| h.0 == sym).map(|h| h.1.clone());
                        let sig = nt_sig(&shared, &sym);
                        if nt_apply(&shared, &sym, &cur_tf, hg.as_deref()) {
                            // NinjaTrader's own 400R / daily bars arrived after the first 1-minute data: the main series is replaced by one with a
                            // different bar count, so the old scroll position would point at bars from a day ago. Re-apply the default view.
                            let swapped = ((cur_tf == "400R" || cur_tf == "1k") && sig.0 != src_sig.0) || ((cur_tf == "D" || cur_tf == "W") && sig.1 != src_sig.1);
                            src_sig = sig;
                            if !nt_active {
                                nt_active = true;
                                let mut s = shared.lock().unwrap();
                                s.version += 1;
                                s.status.clear();
                            } else if swapped {
                                shared.lock().unwrap().version += 1;
                            }
                            ctx.request_repaint();
                        }
                    }
                }
            }
            Ok(Req::NtGone { sym }) => {
                if nt_active && cur.as_ref().map_or(false, |c| c.0 == sym) && !nt_ready(&shared, &sym) {
                    nt_active = false;
                    shared.lock().unwrap().src = "OANDA".into();
                    let hl = htf_cur.as_ref().and_then(|h| HTFS.iter().find(|x| x.1 == h.1)).map(|x| x.0).unwrap_or("4H");
                    let _ = tx_self.send(Req::Load { sym: sym.clone(), tf: cur_tf.clone(), htf: hl.to_string(), seq: cur_seq });
                    if let Some(h) = htf_cur.as_ref().and_then(|h| HTFS.iter().find(|x| x.1 == h.1)) {
                        let _ = tx_self.send(Req::Htf { sym, tf: h.0.to_string() });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if nt_dirty {
                    // a skipped NinjaTrader update is still waiting: apply it now (the series are rebuilt from everything received so far)
                    nt_dirty = false;
                    if let Some((s, _)) = cur.clone() {
                        nt_last = std::time::Instant::now() - NT_GAP;
                        let _ = tx_self.send(Req::Nt { sym: s });
                    }
                    continue;
                }
                if cur_tf == "1k" && cur.is_some() {
                    // new rows from k1_poll (under NinjaTrader's bars while it is the source)
                    let v = shared.lock().unwrap().k1b_v;
                    if v != k1_seen {
                        k1_seen = v;
                        let bars = k1_main(&shared, nt_active);
                        shared.lock().unwrap().main = bars;
                        ctx.request_repaint();
                    }
                }
                if nt_active {
                    continue; // NinjaTrader is the live source; no OANDA polling
                }
                if cur_tf == "1k" && last_aux.elapsed() < POLL {
                    last_poll = std::time::Instant::now();
                    continue;
                }
                last_aux = std::time::Instant::now();
                last_poll = std::time::Instant::now();
                tick += 1;
                if let Some((sym, gran)) = &cur {
                    let al = align_for(sym);
                    if cur_tf == "1k" {
                        // k1_poll keeps its bars fresh, see above
                    } else if gran == "RANGE" && sym == "NQ" {
                        let ask = rb_at.map_or(true, |t| t.elapsed() >= rb_every());
                        if ask {
                            rb_at = Some(std::time::Instant::now());
                        }
                        if rb.is_empty() && !ask {
                            // waiting for the next try
                        } else if rb.is_empty() {
                            // the load failed (saved bars may be on screen): retry the whole history
                            if let Ok(rows) = rb_load(|_| {}) {
                                rb_save(&rows);
                                rb = rows;
                                let mut s = shared.lock().unwrap();
                                if s.main.is_empty() {
                                    s.version += 1; // nothing was on screen yet: open on the newest bars
                                }
                                s.main = rb_view(&rb);
                                s.status.clear();
                            } else {
                                // Supabase does not answer: the saved bars still take the web page's newest ones
                                let (fixed, old) = (rb_fix_time(), rb_saved());
                                if fixed != fix_seen && !old.is_empty() {
                                    fix_seen = fixed;
                                    let v = rb_fix_apply(old, &rb_fix_load());
                                    shared.lock().unwrap().main = v;
                                }
                            }
                        } else {
                            let last = rb.last().map(|r| r.0);
                            let fixed = rb_fix_time(); // the web page sent other bars for the holes: draw them even when no new row came in (or Supabase does not answer)
                            let polled = ask && matches!(rb_poll(&mut rb), Ok(true));
                            if rb.is_empty() {
                                rb_at = None; // the stored bars were rewritten: load them again on the next tick
                            }
                            if !rb.is_empty() && (polled || fixed != fix_seen) {
                                fix_seen = fixed;
                                let v = rb_view(&rb);
                                shared.lock().unwrap().main = v;
                                if rb.last().map(|r| r.0) != last {
                                    rb_save(&rb); // a new bar opened
                                }
                            }
                        }
                    } else if gran == "RANGE" {
                        if let Ok(cs) = fetch(&base, &tok, inst_for(sym), "M1", 3, al) {
                            merge(&mut m1raw, cs);
                            let bars = range_bars(&m1raw, RANGE_TICKS * tick_size(sym));
                            shared.lock().unwrap().main = bars;
                        }
                    } else if let Ok(cs) = fetch(&base, &tok, inst_for(sym), gran, 3, al) {
                        merge(&mut shared.lock().unwrap().main, cs);
                    }
                    if tick % 15 == 0 {
                        if let Ok(cs) = fetch(&base, &tok, inst_for(sym), "M5", 3, al) {
                            merge(&mut shared.lock().unwrap().m5, cs);
                        }
                        if let Ok(cs) = fetch(&base, &tok, inst_for(sym), "D", 2, al) {
                            merge(&mut shared.lock().unwrap().daily, cs);
                        }
                        if sym == "NQ" && gran != "H4" {
                            if let Ok(cs) = fetch(&base, &tok, inst_for(sym), "H4", 2, al) {
                                merge(&mut shared.lock().unwrap().h4, cs);
                            }
                        }
                        if let Some((hs, hg)) = &htf_cur {
                            // everything since the last bar, so a refresh that failed earlier can't leave a hole
                            let last = shared.lock().unwrap().htf.last().map_or(0, |c| c.t);
                            let miss = if last > 0 { ((now_ms() / 1000 - last) / gran_secs(hg)).clamp(0, 497) as u32 + 3 } else { 3 };
                            if let Ok(cs) = fetch(&base, &tok, inst_for(hs), hg, miss, align_for(hs)) {
                                merge(&mut shared.lock().unwrap().htf, cs);
                            }
                        }
                    }
                    ctx.request_repaint();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

// ───────────────────────── helpers ─────────────────────────
fn nice_step(raw: f64) -> f64 {
    let p = 10f64.powf(raw.abs().max(1e-9).log10().floor());
    let f = raw / p;
    let n = if f <= 1.0 { 1.0 } else if f <= 2.0 { 2.0 } else if f <= 2.5 { 2.5 } else if f <= 5.0 { 5.0 } else { 10.0 };
    n * p
}

fn fmt_price(p: f64, step: f64) -> String {
    let d = if step >= 0.1 { 2 } else { 4 };
    format!("{p:.d$}")
}

fn et(t: i64) -> DateTime<chrono_tz::Tz> {
    New_York.timestamp_opt(t, 0).single().unwrap_or_else(|| New_York.timestamp_opt(0, 0).unwrap())
}

// ───────── 4H / 8H candle close alert (same rules as the web chart's caState) ─────────
// 4H closes 22:00, 02:00, 06:00, 10:00, 14:00 and the 17:00 halt; 8H closes 02:00, 10:00, 17:00 (New York). No alert while the market is shut:
// weekends, the 17-18 break and exchange holidays (the same calendar as the web's msHolYear). Times below are New York wall-clock seconds.
const CA_H4: [i64; 6] = [2, 6, 10, 14, 17, 22];
const CA_COL: [u32; 6] = [0, 0x8fb4ff, 0xffab00, 0xff4444, 0x00e676, 0x00d4d4]; // last hour, 15 min, 5 min, closed, NEW
fn ca_wall(t: i64) -> i64 {
    et(t).naive_local().and_utc().timestamp()
}
/// Exchange holiday on the New York day holding wall second `w`: Some(0) = closed all day, Some(halt secs) = early halt, None = normal day.
fn ca_hol(w: i64) -> Option<i64> {
    let day = DateTime::from_timestamp(w, 0)?.date_naive();
    let y = day.year();
    let nd = |m: u32, d: u32| chrono::NaiveDate::from_ymd_opt(y, m, d);
    let dow = |m: u32, d: u32| nd(m, d).map_or(0, |x| x.weekday().num_days_from_sunday());
    let nth = |m: u32, wd: u32, n: u32| 1 + (wd + 7 - dow(m, 1)) % 7 + (n - 1) * 7;
    let obs = |m: u32, d: u32| {
        let x = nd(m, d)?;
        Some(match x.weekday().num_days_from_sunday() { 6 => x.pred_opt()?, 0 => x.succ_opt()?, _ => x })
    };
    let (noon, late) = (13 * 3600, 13 * 3600 + 900); // the usual halt (12:00 CT) and the 1:15 PM one
    let mut l: Vec<(Option<chrono::NaiveDate>, i64)> = Vec::new();
    if dow(1, 1) != 6 {
        l.push((obs(1, 1), 0));
    }
    l.push((nd(1, nth(1, 1, 3)), noon));
    l.push((nd(2, nth(2, 1, 3)), noon));
    {
        let (a, b, c) = (y % 19, y / 100, y % 100);
        let (d, e, f) = (b / 4, b % 4, (b + 8) / 25);
        let g = (b - f + 1) / 3;
        let h = (19 * a + b - d - g + 15) % 30;
        let (i, k) = (c / 4, c % 4);
        let ll = (32 + 2 * e + 2 * i - h - k) % 7;
        let m = (a + 11 * h + 22 * ll) / 451;
        let mo = (h + ll - 7 * m + 114) / 31;
        let da = (h + ll - 7 * m + 114) % 31 + 1;
        l.push((nd(mo as u32, da as u32).and_then(|x| x.checked_sub_days(chrono::Days::new(2))), 0)); // Good Friday
    }
    l.push((nd(5, 31 - (dow(5, 31) + 7 - 1) % 7), noon)); // Memorial Day
    if y >= 2022 {
        l.push((obs(6, 19), noon));
    }
    l.push((obs(7, 4), noon));
    if dow(7, 4) == 2 {
        l.push((nd(7, 3), noon));
    }
    l.push((nd(9, nth(9, 1, 1)), noon));
    let tg = nth(11, 4, 4);
    l.push((nd(11, tg), late));
    l.push((nd(11, tg + 1), late));
    let xm = obs(12, 25);
    l.push((xm, 0));
    if (1..=5).contains(&dow(12, 24)) && xm != nd(12, 24) {
        l.push((nd(12, 24), late));
    }
    l.into_iter().find(|(d, _)| *d == Some(day)).map(|x| x.1)
}
/// Futures trading at New York wall second `w`.
fn ca_open(w: i64) -> bool {
    let sec = w.rem_euclid(86400);
    let dow = (w.div_euclid(86400) + 4).rem_euclid(7); // 1970-01-01 was a Thursday; 0 = Sunday
    if (17 * 3600..18 * 3600).contains(&sec) || dow == 6 || (dow == 5 && sec >= 17 * 3600) || (dow == 0 && sec < 18 * 3600) {
        return false;
    }
    if sec >= 18 * 3600 {
        return ca_hol(w + 86400) != Some(0); // the evening session belongs to the next day
    }
    ca_hol(w).map_or(true, |h| sec < h)
}
/// Seconds the futures market was open between two New York wall-clock times (same as the web's mktTime): the 17:00 break, weekends, holidays and early halts do not count.
fn ca_open_secs(a: i64, b: i64) -> i64 {
    let mut out = 0;
    for day in a.div_euclid(86400).max(b.div_euclid(86400) - 400)..=b.div_euclid(86400) {
        let dow = (day + 4).rem_euclid(7);
        if dow == 6 {
            continue;
        }
        let d0 = day * 86400;
        let end = if dow == 0 { 0 } else { ca_hol(d0).unwrap_or(17 * 3600) };
        out += ((d0 + end).min(b) - d0.max(a)).max(0);
        if dow != 5 && ca_hol(d0 + 86400) != Some(0) {
            out += ((d0 + 86400).min(b) - (d0 + 18 * 3600).max(a)).max(0);
        }
    }
    out
}
/// Next lines: the coming WEEK / MONTH / QUARTER / YEAR line as (candles ahead of the newest one, label, colour). Same rules as the web chart's nextLines.
/// Counted over the hours the market is open: weekends, the 17:00 break, holidays and early halts are skipped (BTC never closes). `week` / `month_w`: the WEEK line on the
/// daily chart and the MONTH lines on the weekly chart are shown only with their buttons on.
fn next_lines(last: &Candle, tf: &str, secs: i64, anchor: i64, sym: &str, week: bool, month_w: bool) -> Vec<(i64, &'static str, u32)> {
    let utc = sym == "BTC";
    let (weekly, daily) = (tf == "W", tf == "D");
    let big = weekly || daily || tf == "8h"; // quarter / year lines
    // [week, month, quarter, year] of a trading day; a kind this chart does not show stays 0
    let keys = |dk: i64| -> [i64; 4] {
        let (y, m, _) = ymd(dk * 86400);
        [if weekly || (daily && !week) { 0 } else { (dk + 3).div_euclid(7) }, y * 12 + m, if big { y * 4 + m / 3 } else { 0 }, if big { y } else { 0 }]
    };
    // seconds a trading day is open, counted from its session start, and the start of its first candle (DXY futures open at 20:00, Sundays at 18:00)
    let span = |dk: i64| -> i64 {
        if utc {
            return 86400;
        }
        if matches!(weekday(dk), 0 | 6) {
            return 0;
        }
        match ca_hol(dk * 86400) {
            Some(0) => 0,
            h => h.unwrap_or(17 * 3600) + anchor,
        }
    };
    let bars = |dk: i64| -> i64 {
        let sp = span(dk);
        if sp == 0 { 0 } else { (sp + secs - 1).div_euclid(secs) - if sym == "DXY" && weekday(dk) != 1 { 7200 / secs } else { 0 } }
    };
    let s = gt(last, utc) + anchor;
    let need = [!weekly && (!daily || week), true, big, big];
    let mut got = [false; 4];
    let mut out = vec![];
    let mut dk = s.div_euclid(86400);
    let mut a = keys(if weekly { dk + 2 } else { dk });
    let mut cnt = if weekly { 0 } else { ((span(dk) + secs - 1).div_euclid(secs) - 1 - s.rem_euclid(86400) / secs).max(0) };
    for _ in 0..380 {
        dk += if weekly { 7 } else { 1 };
        let nb = if weekly { 1 } else { bars(dk) };
        if nb == 0 {
            continue;
        }
        let b = keys(if weekly { dk + 2 } else { dk });
        let ch: [bool; 4] = std::array::from_fn(|i| a[i] != b[i]);
        if (0..4).any(|i| need[i] && !got[i] && ch[i]) {
            let l = if ch[3] { ("YEAR", 0xe8f0ff) } else if ch[2] { ("QUARTER", 0xffc83d) } else if ch[1] { ("MONTH", 0xb06aff) } else { ("WEEK", 0x2ec4b6) };
            if !(weekly && l.0 == "MONTH" && !month_w) {
                out.push((cnt + 1, l.0, l.1));
            }
        }
        for i in 0..4 {
            got[i] |= ch[i];
        }
        if (0..4).all(|i| got[i] || !need[i]) {
            break;
        }
        a = b;
        cnt += nb;
    }
    out
}
/// Is candle `i` the first one of a 4H bar? Some(true) = of an 8H bar too. `align` = align_for(): the ET hour the day starts, or < 0 for UTC buckets (BTC).
fn h4_start(cs: &[Candle], i: usize, align: i64) -> Option<bool> {
    let tm = |c: &Candle| if align < 0 { c.t } else { c.e - align * 3600 };
    let t = tm(&cs[i]);
    if i == 0 {
        // nothing before it to compare with: only when it sits exactly on a start
        return if t.rem_euclid(14400) == 0 { Some(t.rem_euclid(28800) == 0) } else { None };
    }
    let p = tm(&cs[i - 1]);
    if t.div_euclid(14400) == p.div_euclid(14400) { None } else { Some(t.div_euclid(28800) != p.div_euclid(28800)) }
}

/// (phase, seconds to the close, the close as wall seconds, 8H closes too). Phase: 0 none, 1 last hour, 2 last 15 min, 3 last 5 min, 4 just closed (9 s), 5 first hour of the new candle.
fn ca_state(now: i64) -> (u8, i64, i64, bool) {
    let w = ca_wall(now);
    let d0 = w - w.rem_euclid(86400);
    let mut list: Vec<i64> = Vec::new();
    for k in -3..=3 {
        for h in CA_H4 {
            let t = d0 + k * 86400 + h * 3600;
            if ca_open(t - 1) {
                list.push(t);
            }
        }
    }
    list.sort();
    let is8 = |t: i64| matches!(t.rem_euclid(86400) / 3600, 2 | 10 | 17);
    let nx = list.iter().copied().find(|&t| t > w);
    let pv = list.iter().copied().filter(|&t| t <= w).last();
    if let Some(t) = nx {
        let r = t - w;
        if r <= 3600 {
            return (if r <= 300 { 3 } else if r <= 900 { 2 } else { 1 }, r, t, is8(t));
        }
    }
    if let Some(t) = pv {
        if w - t < 9 {
            return (4, 0, t, is8(t));
        }
        let mut s = t;
        let mut n = 0;
        while !ca_open(s) && n < 96 {
            s += 3600; // the new candle starts when the market opens again (18:00 after the 17:00 halt)
            n += 1;
        }
        if w >= s && w < s + 3600 {
            return (5, 0, t, is8(t));
        }
    }
    (0, 0, 0, false)
}
fn ca_time_txt(t: i64) -> String {
    let h = t.rem_euclid(86400) / 3600;
    format!("{}:00 {} ET", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" })
}

fn hexc(h: u32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied((h >> 16) as u8, (h >> 8) as u8, h as u8, (alpha * 255.0) as u8)
}
fn rgb(h: u32) -> Color32 {
    hexc(h, 1.0)
}

fn ymd(secs: i64) -> (i64, i64, i64) {
    let d = DateTime::from_timestamp(secs, 0).map(|d| d.naive_utc()).unwrap_or_default();
    (d.year() as i64, d.month0() as i64, d.day() as i64)
}
fn weekday(day_idx: i64) -> i64 {
    (day_idx + 4).rem_euclid(7) // 0 = Sunday
}

fn dash_h(p: &egui::Painter, x0: f32, x1: f32, y: f32, on: f32, offl: f32, s: Stroke) {
    let mut x = x0;
    while x < x1 {
        p.hline(x..=(x + on).min(x1), y, s);
        x += on + offl;
    }
}
fn dash_v(p: &egui::Painter, x: f32, y0: f32, y1: f32, on: f32, offl: f32, s: Stroke) {
    let mut y = y0;
    while y < y1 {
        p.vline(x, y..=(y + on).min(y1), s);
        y += on + offl;
    }
}
/// Dashes laid out on the chart's own x axis, so they move with the candles instead of crawling while you pan.
/// One line segment, optionally dashed (6 on / 4 off).
fn dash_seg(p: &egui::Painter, a: Pos2, b: Pos2, st: Stroke, dashed: bool) {
    if !dashed {
        p.line_segment([a, b], st);
        return;
    }
    let d = b - a;
    let len = d.length();
    if len < 0.5 {
        return;
    }
    let u = d / len;
    let mut t = 0.0;
    while t < len {
        let e = (t + 6.0).min(len);
        p.line_segment([a + u * t, a + u * e], st);
        t += 10.0;
    }
}
fn dashed_by_x(p: &egui::Painter, pts: &[Pos2], anchor: f32, on: f32, offl: f32, st: Stroke) {
    let per = on + offl;
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b.x - a.x < 1e-3 {
            continue;
        }
        let mut x = a.x;
        let mut guard = 0;
        while x < b.x && guard < 64 {
            guard += 1;
            let u = (x - anchor).rem_euclid(per);
            let (is_on, rem) = if u < on { (true, on - u) } else { (false, per - u) };
            let nx = (x + rem.max(0.01)).min(b.x);
            if is_on {
                let t0 = (x - a.x) / (b.x - a.x);
                let t1 = (nx - a.x) / (b.x - a.x);
                p.line_segment([Pos2::new(x, a.y + (b.y - a.y) * t0), Pos2::new(nx, a.y + (b.y - a.y) * t1)], st);
            }
            x = nx;
        }
    }
}
fn text_w(p: &egui::Painter, s: &str, f: &FontId) -> f32 {
    p.layout_no_wrap(s.to_string(), f.clone(), Color32::WHITE).size().x
}
/// Soft drop shadow + faint light rim so tags lift off the black background and off the candles behind them.
fn tag_box(p: &egui::Painter, r: Rect, fill: Color32) {
    p.add(egui::Shadow { offset: [0, 2], blur: 8, spread: 0, color: Color32::from_black_alpha(150) }.as_shape(r, 4.0));
    p.rect_filled(r, 4.0, fill);
    p.rect_stroke(r, 4.0, Stroke::new(1.0, Color32::from_white_alpha(28)), egui::StrokeKind::Inside);
}
/// Order label: dark plate, bright accent edge + stripe, large light text - readable on any candle colour.
fn order_tag(p: &egui::Painter, r: Rect, accent: Color32, txt: &str, tcol: Color32, f: FontId) {
    tag_box(p, r, rgb(0x0a1424));
    p.rect_stroke(r, 4.0, Stroke::new(1.5, accent), egui::StrokeKind::Inside);
    p.rect_filled(Rect::from_min_size(r.min, Vec2::new(6.0, r.height())), 4.0, accent);
    p.text(Pos2::new(r.left() + 14.0, r.center().y), Align2::LEFT_CENTER, txt, f, tcol);
}
fn pill(p: &egui::Painter, r: Rect, fill: Color32, text: &str, tcol: Color32, f: FontId) {
    tag_box(p, r, fill);
    p.text(r.center(), Align2::CENTER_CENTER, text, f, tcol);
}
/// Four-corner colour gradient rectangle (GPU mesh).
fn grad_rect(p: &egui::Painter, r: Rect, tl: Color32, tr: Color32, br: Color32, bl: Color32) {
    let mut m = egui::Mesh::default();
    m.colored_vertex(r.left_top(), tl);
    m.colored_vertex(r.right_top(), tr);
    m.colored_vertex(r.right_bottom(), br);
    m.colored_vertex(r.left_bottom(), bl);
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    p.add(egui::Shape::mesh(m));
}
/// Soft fill between a line and the bottom of the plot, fading to nothing.
fn fill_under(p: &egui::Painter, pts: &[Pos2], col: u32, bottom: f32) {
    let mut m = egui::Mesh::default();
    for (k, pt) in pts.iter().enumerate() {
        m.colored_vertex(*pt, hexc(col, 0.12));
        m.colored_vertex(Pos2::new(pt.x, bottom), hexc(col, 0.0));
        if k > 0 {
            let b = (k * 2) as u32;
            m.add_triangle(b - 2, b - 1, b);
            m.add_triangle(b - 1, b + 1, b);
        }
    }
    p.add(egui::Shape::mesh(m));
}
/// Nicer fonts when available: fonts next to the exe (font_mono.ttf / font_ui.ttf) win, else Windows' Consolas / Segoe UI.
fn setup_fonts(ctx: &egui::Context) {
    use std::sync::Arc;
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let find = |own: &str, sys: &[&str]| -> Option<Vec<u8>> {
        if let Some(d) = &dir {
            if let Ok(b) = std::fs::read(d.join(own)) {
                return Some(b);
            }
        }
        sys.iter().find_map(|p| std::fs::read(p).ok())
    };
    let mut fonts = egui::FontDefinitions::default();
    if let Some(b) = find("font_mono.ttf", &["C:\\Windows\\Fonts\\consola.ttf"]) {
        fonts.font_data.insert("edge_mono".into(), Arc::new(egui::FontData::from_owned(b)));
        fonts.families.entry(egui::FontFamily::Monospace).or_default().insert(0, "edge_mono".into());
    }
    if let Some(b) = find("font_ui.ttf", &["C:\\Windows\\Fonts\\segoeui.ttf"]) {
        fonts.font_data.insert("edge_ui".into(), Arc::new(egui::FontData::from_owned(b)));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "edge_ui".into());
    }
    ctx.set_fonts(fonts);
}
fn lum_text(col: u32) -> Color32 {
    let l = 0.299 * ((col >> 16) & 255) as f32 + 0.587 * ((col >> 8) & 255) as f32 + 0.114 * (col & 255) as f32;
    if l > 150.0 { rgb(0x041018) } else { Color32::WHITE }
}

// ───────────────────────── RSI pane (D / W, only while the FVG button is on) ─────────────────────────
// Same look as the Edge web chart's RSI lane: RSI 14 (Wilder) with its 14-bar average, a 30-70 band, green shade above 70 and red below 30
// that is strongest at the extreme and fades toward the level. Colours are the Edge defaults (Edge cyan line, orange average).
const RSI_OB: u32 = 0x00e676; // above 70
const RSI_OS: u32 = 0xff4444; // below 30
const RSI_AUTO: bool = true; // fit the pane to the visible RSI like TradingView (false = fixed 0-100)

/// The RSI settings of the Edge web chart (Settings > RSI), so this pane looks and behaves the same. The web page POSTs them to 127.0.0.1:7882/rsi whenever they change;
/// they are kept in a small file next to the rays, and every window re-reads it when it changes. Until the web has sent any, these are the web defaults.
#[derive(Clone, Copy)]
struct RsiCfg {
    line: u32,
    ma: u32,
    band: u32, // colour of the 30-70 band
    l50: u8,   // 0 subtle, 1 clear, 2 bold
    sh: f32,   // overbought / oversold shade strength, 0.10 - 0.90
    dv: bool,  // Bull / Bear divergence signals
    fm: u8,    // the still-forming candle: 0 live, 1 live but dashed with a dot until it closes, 2 hidden (the RSI stops at the last closed candle)
}
impl Default for RsiCfg {
    fn default() -> Self {
        RsiCfg { line: 0x00e5ff, ma: 0xff9f1a, band: 0x00e5ff, l50: 1, sh: 0.60, dv: true, fm: 0 }
    }
}
fn rsi_cfg_from(v: &serde_json::Value) -> RsiCfg {
    let mut c = RsiCfg::default();
    match v["p"].as_str().unwrap_or("cyan") {
        "gold" => (c.line, c.ma, c.band) = (0xffd54a, 0xe8f0ff, 0xffd54a),
        "white" => (c.line, c.ma, c.band) = (0xffffff, 0x00e5ff, 0x8fa3c7),
        "orange" => (c.line, c.ma, c.band) = (0xff9f1a, 0x00e5ff, 0xff9f1a),
        _ => {}
    }
    c.l50 = match v["l50"].as_str().unwrap_or("clear") {
        "subtle" => 0,
        "bold" => 2,
        _ => 1,
    };
    if let Some(x) = v["sh"].as_f64() {
        c.sh = (x / 100.0).clamp(0.10, 0.90) as f32;
    }
    if let Some(b) = v["dv"].as_bool() {
        c.dv = b;
    }
    c.fm = match v["fm"].as_str().unwrap_or("live") {
        "dash" => 1,
        "hide" => 2,
        _ => if v["cl"].as_bool() == Some(true) { 2 } else { 0 }, // an older web build saved "Closed bars only" as cl
    };
    c
}
fn rsi_cfg_path() -> PathBuf {
    cache_dir().join("rsi-cfg.json")
}
static RSI_CACHE: Mutex<Option<(Option<SystemTime>, RsiCfg)>> = Mutex::new(None);
fn rsi_cfg() -> RsiCfg {
    let mt = std::fs::metadata(rsi_cfg_path()).and_then(|m| m.modified()).ok();
    let mut g = RSI_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, c)) = *g {
        if t == mt {
            return c;
        }
    }
    let c = std::fs::read_to_string(rsi_cfg_path()).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).map_or(RsiCfg::default(), |v| rsi_cfg_from(&v));
    *g = Some((mt, c));
    c
}
/// The OR (opening range) button: one choice for every chart, shared with the web chart and other GPU windows through or-cfg.txt ("<ms> <0|1>"). The newest press wins.
static OR_FILE: Mutex<()> = Mutex::new(());
fn or_read() -> (i64, bool) {
    let t = std::fs::read_to_string(cache_dir().join("or-cfg.txt")).unwrap_or_default();
    let mut it = t.split_whitespace();
    let ts = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    (ts, it.next() == Some("1"))
}
fn or_write(ts: i64, on: bool) {
    let _ = std::fs::create_dir_all(cache_dir());
    let path = cache_dir().join("or-cfg.txt");
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, format!("{ts} {}", on as u8)).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
/// The web page sends its choice along with the RSI settings; keep the newer one and answer with it.
fn or_merge(v: Option<&serde_json::Value>) -> serde_json::Value {
    let _g = OR_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let (mut ts, mut on) = or_read();
    if let Some(v) = v {
        let wts = v["ts"].as_i64().unwrap_or(0);
        if wts > ts {
            ts = wts;
            on = v["on"].as_bool().unwrap_or(false);
            or_write(ts, on);
        }
    }
    serde_json::json!({ "ts": ts, "on": on })
}
/// The 4h RSI button, shared with the web chart the same way as OR: "<ts> <0|1>", the newest press wins. The web sends its own as h4 / h4t inside the RSI settings.
static RSI4_FILE: Mutex<()> = Mutex::new(());
fn rsi4_read() -> (i64, bool) {
    let t = std::fs::read_to_string(cache_dir().join("rsi4-cfg.txt")).unwrap_or_default();
    let mut it = t.split_whitespace();
    let ts = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    (ts, it.next() == Some("1"))
}
fn rsi4_write(ts: i64, on: bool) {
    let _ = std::fs::create_dir_all(cache_dir());
    let path = cache_dir().join("rsi4-cfg.txt");
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, format!("{ts} {}", on as u8)).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
fn rsi4_merge(v: &serde_json::Value) -> serde_json::Value {
    let _g = RSI4_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let (mut ts, mut on) = rsi4_read();
    if let Some(won) = v["h4"].as_bool() {
        let wts = v["h4t"].as_i64().unwrap_or(0);
        if wts >= ts && (wts, won) != (ts, on) { // same time = nothing pressed here since (or never): the web's choice counts
            (ts, on) = (wts, won);
            rsi4_write(ts, on);
        }
    }
    serde_json::json!({ "ts": ts, "on": on })
}

/// HIDE ALL: the outlined box at the top of the price scale, as wide as the scale.
fn hide_box(plot: Rect) -> Rect {
    Rect::from_min_size(Pos2::new(plot.right() + 3.5, plot.top() + 3.5), Vec2::new(AXIS_W - 7.0, 26.0))
}
/// POST /rsi from the web page: keep the settings (only when they parse as a JSON object).
fn rsi_cfg_save(body: &[u8]) -> String {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(body) else { return "{}".to_string() };
    let Some(o) = v.as_object_mut() else { return "{}".to_string() };
    let or = or_merge(o.remove("or").as_ref()); // not part of the RSI settings file
    let or = serde_json::json!({ "or": or, "h4": rsi4_merge(&v) }).to_string();
    let _ = std::fs::create_dir_all(cache_dir());
    let (p, tmp) = (rsi_cfg_path(), rsi_cfg_path().with_extension("tmp"));
    if std::fs::read_to_string(&p).map_or(false, |t| t == v.to_string()) {
        return or; // unchanged: leave the file (and its time) alone
    }
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
    or
}

/// RSI 14 of the closes and its 14-bar average, one entry per candle (None until there is enough history).
fn rsi_calc(cs: &[Candle]) -> (Vec<Option<f64>>, Vec<Option<f64>>) {
    const L: usize = 14;
    let n = cs.len();
    let (mut r, mut m) = (vec![None; n], vec![None; n]);
    let (mut g, mut l) = (0.0f64, 0.0f64);
    for i in 1..n {
        let d = cs[i].c - cs[i - 1].c;
        let (u, w) = (d.max(0.0), (-d).max(0.0));
        if i <= L {
            g += u / L as f64;
            l += w / L as f64;
            if i < L {
                continue;
            }
        } else {
            g = (g * (L as f64 - 1.0) + u) / L as f64;
            l = (l * (L as f64 - 1.0) + w) / L as f64;
        }
        r[i] = Some(if l == 0.0 { if g == 0.0 { 50.0 } else { 100.0 } } else { 100.0 - 100.0 / (1.0 + g / l) });
    }
    for i in (2 * L - 1)..n {
        let w = &r[i + 1 - L..=i];
        if w.iter().all(|v| v.is_some()) {
            m[i] = Some(w.iter().flatten().sum::<f64>() / L as f64);
        }
    }
    (r, m)
}

/// Shade between the RSI line and a level (70 above / 30 below), strongest at the extreme and fading to a faint tint at the level.
fn rsi_shade(clip: &egui::Painter, pts: &[(f32, f64)], level: f64, above: bool, col: u32, sh: f32, y: &dyn Fn(f64) -> f32) {
    let inside = |v: f64| if above { v >= level } else { v <= level };
    let mut seq: Vec<(f32, f64)> = Vec::with_capacity(pts.len() + 8);
    for k in 0..pts.len() {
        if k > 0 {
            let (a, b) = (pts[k - 1], pts[k]);
            if inside(a.1) != inside(b.1) && a.1 != b.1 {
                let t = ((level - a.1) / (b.1 - a.1)) as f32; // the line crosses the level between these two bars
                seq.push((a.0 + (b.0 - a.0) * t, level));
            }
        }
        seq.push(pts[k]);
    }
    let alpha = |v: f64| {
        let d = if above { v - level } else { level - v };
        sh * (0.06 + 0.94 * ((d / 25.0).clamp(0.0, 1.0) as f32))
    };
    let by = y(level);
    let mut m = egui::Mesh::default();
    for k in 1..seq.len() {
        let (a, b) = (seq[k - 1], seq[k]);
        if !(inside(a.1) && inside(b.1)) {
            continue;
        }
        let n0 = m.vertices.len() as u32;
        m.colored_vertex(Pos2::new(a.0, y(a.1)), hexc(col, alpha(a.1)));
        m.colored_vertex(Pos2::new(b.0, y(b.1)), hexc(col, alpha(b.1)));
        m.colored_vertex(Pos2::new(b.0, by), hexc(col, alpha(level)));
        m.colored_vertex(Pos2::new(a.0, by), hexc(col, alpha(level)));
        m.add_triangle(n0, n0 + 1, n0 + 2);
        m.add_triangle(n0, n0 + 2, n0 + 3);
    }
    if !m.vertices.is_empty() {
        clip.add(egui::Shape::mesh(m));
    }
}

/// The RSI pane under the candles. `r` is the pane inside the plot; the level numbers (70 / 50 / 30) go in the price axis column to its right.
/// `hov` = the bar under the pointer (the title shows its values). Returns (top, height, low, high) of the pane's scale so the crosshair can read a value off a pixel row.
/// Regular RSI divergences, TradingView rules: RSI pivots with 5 bars each side, previous pivot 5 to 60 bars back.
/// Returns (earlier pivot, later pivot, is_bear). Bear = price higher high with RSI lower high; Bull = price lower low with RSI higher low.
fn rsi_div(cs: &[Candle], r: &[Option<f64>]) -> Vec<(usize, usize, bool)> {
    const LB: usize = 5;
    let (mut out, n) = (vec![], cs.len().min(r.len()));
    let (mut pl, mut ph): (Option<usize>, Option<usize>) = (None, None);
    if n <= 2 * LB {
        return out;
    }
    for i in LB..(n - LB) {
        let Some(v) = r[i] else { continue };
        let (mut lo, mut hi) = (true, true);
        for j in (i - LB)..=(i + LB) {
            match r[j] {
                None => {
                    lo = false;
                    hi = false;
                    break;
                }
                Some(w) => {
                    if w < v {
                        lo = false;
                    }
                    if w > v {
                        hi = false;
                    }
                }
            }
        }
        if lo {
            if let Some(p) = pl {
                if i - p >= 5 && i - p <= 60 && v > r[p].unwrap_or(f64::MAX) && cs[i].l < cs[p].l {
                    out.push((p, i, false));
                }
            }
            pl = Some(i);
        }
        if hi {
            if let Some(p) = ph {
                if i - p >= 5 && i - p <= 60 && v < r[p].unwrap_or(f64::MIN) && cs[i].h > cs[p].h {
                    out.push((p, i, true));
                }
            }
            ph = Some(i);
        }
    }
    out
}

fn rsi_paint(painter: &egui::Painter, r: Rect, cs: &[Candle], i0: usize, i1: usize, x_of: &dyn Fn(usize) -> f32, hair: f32, _axis_w: f32, hov: Option<usize>, closed: bool) -> Option<(f32, f32, f64, f64)> {
    if cs.is_empty() || i1 >= cs.len() || i0 > i1 {
        return None;
    }
    let (top, h) = (r.top() + 8.0, r.height() - 16.0);
    if h < 20.0 {
        return None;
    }
    let start = i0.saturating_sub(300); // Wilder smoothing has settled long before this
    let cfg = rsi_cfg();
    let n_all = cs.len();
    let forming = !cs[n_all - 1].done && !closed; // market closed (no price change for 10 min): the last point is final, drawn solid
    let hold = cfg.fm == 2 && forming && n_all - 1 > start; // hidden: left out of the RSI until it closes
    let (mut rv, mut mv) = if hold { rsi_calc(&cs[start..n_all - 1]) } else { rsi_calc(&cs[start..]) };
    if hold {
        rv.push(None);
        mv.push(None);
    }
    let (mut lo, mut hi) = (0.0f64, 100.0f64);
    if RSI_AUTO {
        lo = 30.0; // 30 and 70 always stay in view
        hi = 70.0;
        for i in i0..=i1 {
            for v in [rv[i - start], mv[i - start]].into_iter().flatten() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
        let pd = (hi - lo) * 0.06;
        lo = (lo - pd).max(0.0);
        hi = (hi + pd).min(100.0);
    }
    let y = |v: f64| top + ((hi - v) / (hi - lo)) as f32 * h;
    painter.rect_filled(r, 0.0, Color32::from_rgb(5, 5, 5));
    let clip = painter.with_clip_rect(r);
    let small = FontId::monospace(10.0);
    let dim = Color32::from_rgb(0x8f, 0xa3, 0xc7);
    clip.rect_filled(Rect::from_min_max(Pos2::new(r.left(), y(70.0)), Pos2::new(r.right(), y(30.0))), 0.0, hexc(cfg.band, 0.10));
    // levels: 70 / 30 dashed; the 50 line follows the web "50 line" setting (subtle / clear / bold)
    let l50 = match cfg.l50 {
        0 => (Stroke::new(hair, hexc(0x8fa3c7, 0.35)), 1.0, 4.0, dim),
        2 => (Stroke::new(hair * 1.5, hexc(0xe8f0ff, 0.90)), 0.0, 0.0, AXIS_TXT),
        _ => (Stroke::new(hair, hexc(0xe8f0ff, 0.70)), 6.0, 3.0, AXIS_TXT),
    };
    for (lv, st, dash, gap, lab_col) in [
        (70.0, Stroke::new(hair, hexc(0x8fa3c7, 0.75)), 5.0, 4.0, dim),
        (50.0, l50.0, l50.1, l50.2, l50.3),
        (30.0, Stroke::new(hair, hexc(0x8fa3c7, 0.75)), 5.0, 4.0, dim),
    ] {
        let yy = y(lv);
        if dash > 0.0 {
            clip.extend(egui::Shape::dashed_line(&[Pos2::new(r.left(), yy), Pos2::new(r.right(), yy)], st, dash, gap));
        } else {
            clip.line_segment([Pos2::new(r.left(), yy), Pos2::new(r.right(), yy)], st);
        }
        painter.text(Pos2::new(r.right() + 6.0, yy), Align2::LEFT_CENTER, format!("{}", lv as i32), small.clone(), lab_col);
    }
    let pts_of = |v: &Vec<Option<f64>>| -> Vec<(f32, f64)> { (i0..=i1).filter_map(|i| v[i - start].map(|q| (x_of(i), q))).collect() };
    let (pr, pm) = (pts_of(&rv), pts_of(&mv));
    rsi_shade(&clip, &pr, 70.0, true, RSI_OB, cfg.sh, &y);
    rsi_shade(&clip, &pr, 30.0, false, RSI_OS, cfg.sh, &y);
    let line = |pts: &[(f32, f64)], col: u32, w: f32| {
        if pts.len() >= 2 {
            clip.add(egui::Shape::line(pts.iter().map(|&(x, v)| Pos2::new(x, y(v))).collect(), Stroke::new(w, rgb(col))));
        }
    };
    // dashed mode: the newest, still-forming candle's segment is drawn dashed and dimmed with a dot at the live value
    let x_new = x_of(n_all - 1);
    let at_new = |p: &(f32, f64)| (p.0 - x_new).abs() < 0.5;
    let dashed = cfg.fm == 1 && forming && i1 == n_all - 1 && pr.last().map_or(false, at_new);
    let pr_s: &[(f32, f64)] = if dashed { &pr[..pr.len() - 1] } else { &pr[..] };
    let pm_s: &[(f32, f64)] = if dashed && pm.last().map_or(false, at_new) { &pm[..pm.len() - 1] } else { &pm[..] };
    line(pm_s, cfg.ma, 1.5);
    line(pr_s, cfg.line, 1.8);
    if dashed {
        let seg = |s: &[(f32, f64)], full: &[(f32, f64)], col: u32, w: f32| {
            if let (Some(a), Some(b)) = (s.last(), full.last()) {
                if s.len() < full.len() {
                    clip.extend(egui::Shape::dashed_line(&[Pos2::new(a.0, y(a.1)), Pos2::new(b.0, y(b.1))], Stroke::new(w, hexc(col, 0.5)), 4.0, 3.0));
                }
            }
        };
        seg(pm_s, &pm, cfg.ma, 1.5);
        seg(pr_s, &pr, cfg.line, 1.8);
        if let Some(p) = pr.last() {
            clip.circle_filled(Pos2::new(p.0, y(p.1)), 2.5, rgb(cfg.line));
        }
    }
    if cfg.dv {
        for (a, b, bear) in rsi_div(&cs[start..], &rv) {
            let (ai, bi) = (a + start, b + start);
            if bi < i0 || ai > i1 {
                continue;
            }
            let (Some(va), Some(vb)) = (rv[a], rv[b]) else { continue };
            let col = if bear { 0xff3b3b } else { 0x00c853 };
            let (pa, pb) = (Pos2::new(x_of(ai), y(va)), Pos2::new(x_of(bi), y(vb)));
            clip.line_segment([pa, pb], Stroke::new(2.0_f32, rgb(col)));
            let ly = if bear { (pb.y - 14.0).max(r.top() + 10.0) } else { (pb.y + 14.0).min(r.bottom() - 10.0) };
            let lb = Rect::from_center_size(Pos2::new(pb.x, ly), Vec2::new(34.0, 14.0));
            clip.rect_filled(lb, 3.0, rgb(col));
            clip.text(lb.center(), Align2::CENTER_CENTER, if bear { "Bear" } else { "Bull" }, FontId::monospace(10.0), Color32::WHITE);
        }
    }
    // title: the RSI and MA values follow the hovered bar, else the newest
    let hh = hov.map_or(cs.len() - 1, |i| i.clamp(start, cs.len() - 1)); // the title shows the bar under the pointer, else the newest
    if let Some(tr) = rv[hh - start] {
        let tm = mv[hh - start];
        let (t1, t2) = (String::new(), format!("{:.2}  ", tr));
        let t3 = tm.map(|v| format!("{:.2}", v)).unwrap_or_default();
        let (w1, w2, w3) = (text_w(painter, &t1, &small), text_w(painter, &t2, &small), text_w(painter, &t3, &small));
        let ty = r.top() + 11.0;
        clip.rect_filled(Rect::from_min_size(Pos2::new(r.left() + 24.0, r.top() + 4.0), Vec2::new(w1 + w2 + w3 + 8.0, 14.0)), 0.0, hexc(0x040d1a, 0.75));
        clip.text(Pos2::new(r.left() + 28.0, ty), Align2::LEFT_CENTER, &t1, small.clone(), dim);
        clip.text(Pos2::new(r.left() + 28.0 + w1, ty), Align2::LEFT_CENTER, &t2, small.clone(), rgb(cfg.line));
        clip.text(Pos2::new(r.left() + 28.0 + w1 + w2, ty), Align2::LEFT_CENTER, &t3, small.clone(), rgb(cfg.ma));
    }
    Some((top, h, lo, hi))
}

// ───────────────────────── FVG ─────────────────────────
struct Zone {
    i0: usize,
    lo: f64,
    hi: f64,
}
struct DoneZone {
    i0: usize,
    i1: usize,
    lo: f64,
    hi: f64,
}

/// 3-candle fair value gaps. Open ones shrink as price trades back into them; fully filled ones are dropped (last 5 kept grey).
fn fvg(cs: &[Candle]) -> (Vec<Zone>, Vec<DoneZone>) {
    let (mut zones, mut done) = (vec![], vec![]);
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1; // only completed candles form gaps
    }
    for i in 2..n {
        let (a, c) = (&cs[i - 2], &cs[i]);
        let (mut lo, mut hi, up);
        if c.l > a.h {
            lo = a.h;
            hi = c.l;
            up = true;
        } else if c.h < a.l {
            lo = c.h;
            hi = a.l;
            up = false;
        } else {
            continue;
        }
        let (lo0, hi0) = (lo, hi);
        let mut closed = None;
        for j in (i + 1)..cs.len() {
            let k = &cs[j];
            if up {
                if k.l <= lo {
                    closed = Some(j);
                    break;
                }
                if k.l < hi {
                    hi = k.l;
                }
            } else {
                if k.h >= hi {
                    closed = Some(j);
                    break;
                }
                if k.h > lo {
                    lo = k.h;
                }
            }
        }
        match closed {
            None => zones.push(Zone { i0: i - 2, lo, hi }),
            Some(j) => done.push(DoneZone { i0: i - 2, i1: j, lo: lo0, hi: hi0 }),
        }
    }
    done.sort_by_key(|d| d.i1);
    let k = done.len().saturating_sub(5);
    (zones, done.split_off(k))
}

struct HZone {
    e0: i64,
    lo0: f64,
    hi0: f64,
    lo: f64,
    hi: f64,
    up: bool,
}

/// Open higher-timeframe gaps (orange); the part price already filled is kept so it can be drawn periwinkle.
fn htf_zones(bars: &[Candle]) -> Vec<HZone> {
    let mut n = bars.len();
    while n > 0 && !bars[n - 1].done {
        n -= 1;
    }
    let mut out = vec![];
    for i in 2..n {
        let (a, c) = (&bars[i - 2], &bars[i]);
        let (lo, hi, up);
        if c.l > a.h {
            lo = a.h;
            hi = c.l;
            up = true;
        } else if c.h < a.l {
            lo = c.h;
            hi = a.l;
            up = false;
        } else {
            continue;
        }
        let mut z = HZone { e0: a.e, lo0: lo, hi0: hi, lo, hi, up };
        let mut shut = false;
        for k in &bars[(i + 1)..] {
            if up {
                if k.l <= z.lo0 {
                    shut = true;
                    break;
                }
                if k.l < z.hi {
                    z.hi = k.l;
                }
            } else {
                if k.h >= z.hi0 {
                    shut = true;
                    break;
                }
                if k.h > z.lo {
                    z.lo = k.h;
                }
            }
        }
        if !shut {
            out.push(z);
        }
    }
    out
}

// ───────────────────────── previous-period levels ─────────────────────────
#[derive(Clone, Copy, PartialEq)]
enum Per {
    Day,
    Week,
    Month,
    Quarter,
    Year,
}
fn key_of(p: Per, e: i64, anchor: i64) -> i64 {
    let s = e + anchor;
    let day = s.div_euclid(86400);
    let (y, m, _) = ymd(s);
    match p {
        Per::Day => day,
        Per::Week => (day + 3).div_euclid(7), // Monday-start trading week (Sunday's open shifts into Monday)
        Per::Month => y * 12 + m,
        Per::Quarter => y * 4 + m / 3,
        Per::Year => y,
    }
}

/// Grouping time of a candle: BTC trades 24/7 and the web chart groups it on UTC days / weeks / months (00:00 UTC);
/// every other symbol groups on the ET wall clock plus the session anchor.
fn gt(c: &Candle, utc: bool) -> i64 {
    if utc { c.t } else { c.e }
}

#[derive(Clone, Copy)]
struct Hlc {
    h: f64,
    l: f64,
    c: f64,
    first: i64,
}
fn agg(ds: &[Candle], p: Per, anchor: i64, utc: bool) -> BTreeMap<i64, Hlc> {
    let mut m: BTreeMap<i64, Hlc> = BTreeMap::new();
    for d in ds {
        let k = key_of(p, gt(d, utc), anchor);
        let x = m.entry(k).or_insert(Hlc { h: f64::MIN, l: f64::MAX, c: d.c, first: gt(d, utc) });
        x.h = x.h.max(d.h);
        x.l = x.l.min(d.l);
        x.c = d.c;
    }
    m
}

/// One OR (opening range): high, low, and the first / last trading day it covers (day numbers).
#[derive(Clone, Copy, Debug, PartialEq)]
struct OrRange {
    h: f64,
    l: f64,
    a: i64,
    b: i64,
}
const OR_Q: usize = 0; // QOR: the weekly candle at the QUARTER line (a week belongs to its Wednesday's quarter)
const OR_F: usize = 1; // QM: the first month of the quarter (dashed)
const OR_M: usize = 2; // MOR: the first weekly candle of the month (a split week goes to the month of its Wednesday)
const OR_W: usize = 3; // WOR: the first session of the week
const OR_D: usize = 4; // MD: the first trading day of the month (thin dashed, daily chart and lower)
const OR_T: usize = 5; // TUE: Tuesday, only the side(s) where it traded beyond WOR (dashed; see or_side)
const OR_Y: usize = 6; // YOR: the whole first quarter (Jan to Mar), shown only once it is complete, until Dec 31; its lines start at the range, in January (see or_y_week)
const OR_COL: [u32; 7] = [0xf5d0a9, 0x94806a, 0xf0abfc, 0x4a78b5, 0xb07fba, 0x4a78b5, 0xb5b04a];
const OR_TAG: [[&str; 2]; 7] = [["QORH", "QORL"], ["QMH", "QML"], ["MORH", "MORL"], ["WORH", "WORL"], ["MDH", "MDL"], ["TUEH", "TUEL"], ["YORH", "YORL"]];
/// Trading days (day number, high, low) up to the newest candle on the chart: the daily candles, with the day(s) still trading kept fresh from the chart's own candles.
fn or_days(cs: &[Candle], ds: &[Candle], anchor: i64, utc: bool, weekly: bool) -> Vec<(i64, f64, f64)> {
    let dk = |c: &Candle| (gt(c, utc) + anchor).div_euclid(86400);
    let Some(last) = cs.last() else { return vec![] };
    let cap = dk(last) + if weekly { 6 } else { 0 };
    let mut m: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    for d in &ds[ds.len().saturating_sub(400)..] { // 400 days: more than a full year (YOR) plus the days before it
        let k = dk(d);
        if k <= cap {
            let x = m.entry(k).or_insert((d.h, d.l));
            *x = (x.0.max(d.h), x.1.min(d.l));
        }
    }
    let Some(&newest) = m.keys().next_back() else { return vec![] };
    if weekly {
        // a weekly candle only stands for a day while it is that week's first one; after that only its close is new
        let mo = dk(last);
        let now = if utc { now_ms() / 1000 } else { et(now_ms() / 1000).naive_local().and_utc().timestamp() + anchor };
        let today = now.div_euclid(86400);
        if mo > newest {
            m.insert(mo, (last.h, last.l));
        } else if newest == today {
            let (h, l) = if mo == newest { (last.h, last.l) } else { (last.c, last.c) };
            let x = m.entry(newest).or_insert((h, l));
            *x = (x.0.max(h), x.1.min(l));
        }
    } else {
        for c in cs.iter().rev() {
            let k = dk(c);
            if k < newest {
                break;
            }
            let x = m.entry(k).or_insert((c.h, c.l));
            *x = (x.0.max(c.h), x.1.min(c.l));
        }
    }
    m.into_iter().map(|(k, (h, l))| (k, h, l)).collect()
}
/// The ranges of the CURRENT quarter / month / week (the last day in `days` is today). Same rules as the web chart's orRanges.
fn or_ranges(days: &[(i64, f64, f64)]) -> [Option<OrRange>; 7] {
    let mut out = [None; 7];
    let (Some(first), Some(last)) = (days.first(), days.last()) else { return out };
    let ym = |dk: i64| {
        let (y, m, _) = ymd(dk * 86400);
        y * 12 + m
    };
    let wk = |dk: i64| (dk + 3).div_euclid(7);
    let wm = |dk: i64| ym(wk(dk) * 7 - 1); // the month a week belongs to = its Wednesday's
    let wq = |dk: i64| wm(dk).div_euclid(3);
    let cur = last.0;
    let make = |l: Vec<&(i64, f64, f64)>| -> Option<OrRange> {
        let (a, b) = (l.first()?.0, l.last()?.0);
        if first.0 >= a {
            return None; // the period is not fully loaded
        }
        Some(OrRange { h: l.iter().fold(f64::MIN, |m, x| m.max(x.1)), l: l.iter().fold(f64::MAX, |m, x| m.min(x.2)), a, b })
    };
    let (cm, cq) = (ym(cur), wq(cur));
    let q0 = days.iter().find(|x| wq(x.0) == cq).map_or(0, |x| wk(x.0));
    out[OR_Q] = make(days.iter().filter(|x| wk(x.0) == q0).collect());
    out[OR_F] = make(days.iter().filter(|x| ym(x.0) == cm.div_euclid(3) * 3).collect());
    let m0 = days.iter().find(|x| wm(x.0) == wm(cur)).map_or(0, |x| wk(x.0));
    out[OR_M] = make(days.iter().filter(|x| wk(x.0) == m0).collect()); // the whole first week, also when it starts in the month before
    out[OR_W] = make(days.iter().filter(|x| wk(x.0) == wk(cur)).take(1).collect());
    out[OR_D] = make(days.iter().filter(|x| ym(x.0) == cm).take(1).collect());
    out[OR_T] = make(days.iter().filter(|x| wk(x.0) == wk(cur) && (x.0 + 3).rem_euclid(7) == 1).collect());
    if !or_side(&out, OR_T, 0) && !or_side(&out, OR_T, 1) {
        out[OR_T] = None; // Tuesday stayed inside the first session's range
    }
    let y0 = cm.div_euclid(12) * 12;
    if cm - y0 >= 3 {
        out[OR_Y] = make(days.iter().filter(|x| (y0..y0 + 3).contains(&ym(x.0))).collect()); // the first quarter, only when it is complete
    }
    out
}
/// Weekly chart: YOR's first weekly candle (its Monday). A week belongs to its Wednesday's year, like the YEAR line there. `a` = any day of the year's first quarter.
/// The box ends like QM's: with the last candle that has a day of the range in it.
fn or_y_week(a: i64) -> i64 {
    let y = ymd(a * 86400).0;
    let d = chrono::NaiveDate::from_ymd_opt(y as i32, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).map_or(a, |d| d.and_utc().timestamp().div_euclid(86400));
    let w = (d + 3).div_euclid(7);
    (if ymd((w * 7 - 1) * 86400).0 < y { w + 1 } else { w }) * 7 - 3 // that week's Wednesday is still in the year before
}
/// The day number of the newest trading day whose session has closed: 17:00 ET, by the clock (BTC: 00:00 UTC).
fn closed_day(now: i64, utc: bool) -> i64 {
    if utc { now.div_euclid(86400) - 1 } else { (now + off(now) + 7 * 3600).div_euclid(86400) - 1 } // 17:00 ET + 7h = the next day
}
/// The daily candles for the FRD / FGD / INSIDE labels: the newest day(s) brought up to date from the chart's own candles (`own`; not on the 400R chart, which is on futures
/// prices), and a day marked done as soon as its session has closed, without waiting for the feed (that only happens at the 18:00 reopen, after the weekend on a Friday).
fn sig_days(cs: &[Candle], ds: &[Candle], anchor: i64, utc: bool, own: bool, now: i64) -> Vec<Candle> {
    let dk = |c: &Candle| (gt(c, utc) + anchor).div_euclid(86400);
    let mut out = ds.to_vec();
    if let (true, Some(newest), Some(dk0)) = (own, ds.last().map(|d| dk(d)), cs.first().map(|c| dk(c))) {
        for c in &cs[cs.partition_point(|c| dk(c) < newest)..] {
            let k = dk(c);
            let l = out.len() - 1;
            if dk(&out[l]) == k {
                let d = &mut out[l];
                d.h = d.h.max(c.h);
                d.l = d.l.min(c.l);
                d.c = c.c;
            } else if k != dk0 {
                out.push(Candle { done: false, ..*c }); // the chart's first day may be cut off: not used
            }
        }
    }
    let closed = closed_day(now, utc);
    for d in out.iter_mut().rev().take(10) {
        d.done |= dk(d) <= closed;
    }
    out
}
/// Quarter number of a day (year * 4 + 0..3).
fn quarter_of(dk: i64) -> i64 {
    let (y, m, _) = ymd(dk * 86400);
    y * 4 + m / 3
}
/// Open and close of every calendar quarter in the daily candles; the first one is only partly loaded and left out.
fn quarter_oc(ds: &[Candle], anchor: i64, utc: bool) -> BTreeMap<i64, (f64, f64)> {
    let mut m: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    for d in ds {
        m.entry(quarter_of((gt(d, utc) + anchor).div_euclid(86400))).or_insert((d.o, d.c)).1 = d.c;
    }
    m.pop_first();
    m
}
/// The quarter of the session trading now, or of the next one once today's has closed / over the weekend: an older quarter is finished.
fn quarter_now(now: i64, utc: bool) -> i64 {
    let dk = closed_day(now, utc) + 1;
    quarter_of(dk + if utc { 0 } else { match weekday(dk) { 6 => 2, 0 => 1, _ => 0 } })
}

/// Is this line (j: 0 = high, 1 = low) of range k drawn? Always, except Tuesday's: only a side where it traded beyond the week's first session.
fn or_side(r: &[Option<OrRange>; 7], k: usize, j: usize) -> bool {
    if k != OR_T {
        return true;
    }
    matches!((r[OR_T], r[OR_W]), (Some(t), Some(w)) if w.a < t.a && if j == 0 { t.h > w.h } else { t.l < w.l })
}

struct Lv {
    rank: i32,
    k: String,
    price: f64,
    col: u32,
    piv: bool, // pivot line: solid, outlined tag
    w: f32,
}

/// Intraday PIV: daily (30m and lower only, `with_day`) / weekly / monthly / quarterly pivots of the current period from the prior period's H / L / C.
/// R3 / S3 of a set only appear once that set's R2 or S2 has traded in the current period.
fn intraday_pivots(ds: &[Candle], cs: &[Candle], cur_e: i64, anchor: i64, utc: bool, with_day: bool) -> Vec<Lv> {
    let mut out = vec![];
    if ds.len() < 3 {
        return out;
    }
    let mut di = ds.len() - 1;
    while di > 0 && gt(&ds[di], utc) > cur_e {
        di -= 1;
    }
    for (rank, pre, per) in [(9, "Q", Per::Quarter), (8, "M", Per::Month), (7, "W", Per::Week), (6, "D", Per::Day)] {
        if per == Per::Day && !with_day {
            continue;
        }
        let ck = key_of(per, gt(&ds[di], utc), anchor);
        let x: Hlc = if per == Per::Day {
            // the daily candle before the one holding the newest chart candle (what the PD tags use); a stale daily series (no bar for the newest candle's day) draws nothing
            if di < 1 || key_of(Per::Day, cur_e, anchor) != ck {
                continue;
            }
            let d = &ds[di - 1];
            Hlc { h: d.h, l: d.l, c: d.c, first: gt(d, utc) }
        } else {
            let m = agg(ds, per, anchor, utc);
            let Some(x) = m.get(&(ck - 1)) else { continue };
            *x
        };
        if x.first <= gt(&ds[0], utc) {
            continue;
        }
        let p = (x.h + x.l + x.c) / 3.0;
        let rg = x.h - x.l;
        let (r2, s2) = (p + rg, p - rg);
        let hit = cs.iter().any(|c| key_of(per, gt(c, utc), anchor) == ck && (c.h >= r2 || c.l <= s2));
        for (n, v, x3) in [("R3", x.h + 2.0 * (p - x.l), true), ("R2", r2, false), ("R1", 2.0 * p - x.l, false), ("P", p, false), ("S1", 2.0 * p - x.h, false), ("S2", s2, false), ("S3", x.l - 2.0 * (x.h - p), true)] {
            if x3 && !hit {
                continue;
            }
            let col = if n == "P" { 0xcc5500 } else if n.starts_with('R') { 0xff4444 } else { 0x00e676 };
            out.push(Lv { rank, k: format!("{pre} {n}"), price: v, col, piv: true, w: if n == "P" { 2.0 } else { 1.0 } });
        }
    }
    out
}

/// Intraday mode: previous day / week / month / quarter / year high, low and close.
fn intraday_levels(ds: &[Candle], cur_e: i64, anchor: i64, utc: bool) -> Vec<Lv> {
    let mut lv = vec![];
    if ds.len() < 3 {
        return lv;
    }
    let mut di = ds.len() - 1;
    while di > 0 && gt(&ds[di], utc) > cur_e {
        di -= 1;
    }
    const DAYC: [u32; 3] = [0x00b862, 0xff4444, 0xb8c4d9];
    const MONC: [u32; 3] = [0xa3e635, 0xff7a59, 0x8a3ffc];
    let mut add = |rank: i32, pre: &str, h: f64, l: f64, c: f64, cols: [u32; 3]| {
        for (s, p, col) in [("H", h, cols[0]), ("L", l, cols[1]), ("C", c, cols[2])] {
            if p.is_finite() {
                lv.push(Lv { rank, k: format!("{pre}{s}"), price: p, col, piv: false, w: 1.0 });
            }
        }
    };
    for (rank, pre, per, cols) in [(5, "PY", Per::Year, MONC), (4, "PQ", Per::Quarter, DAYC), (3, "PM", Per::Month, MONC), (2, "PW", Per::Week, DAYC)] {
        let m = agg(ds, per, anchor, utc);
        let ck = key_of(per, gt(&ds[di], utc), anchor);
        if let Some(x) = m.get(&(ck - 1)) {
            if x.first > gt(&ds[0], utc) {
                add(rank, pre, x.h, x.l, x.c, cols);
            }
        }
    }
    if di >= 1 {
        let d = &ds[di - 1];
        add(1, "PD", d.h, d.l, d.c, DAYC);
    }
    lv.sort_by(|a, b| b.rank.cmp(&a.rank));
    lv
}

/// FRD / FGD / INSIDE for one session day (`cu`) against the day before it (`pv`):
///  FRD = red candle (close < open) after a green day · FGD = green candle (close > open) after a red day (a doji, or the same colour as the day before, is neither).
///  `brk`: "broke low" = the FRD also closed below the prior day's low · "broke high" = the FGD closed above the prior day's high.
///  `inside`: the day's whole range sat inside the prior day's range. INSIDE alone = an inside day that did not flip colour.
/// Same rule as the web chart (day labels on 30m and lower + the "YEST:" badge, INTRADAY only).
#[derive(Clone, Copy)]
struct SigDay {
    k: Option<&'static str>,
    inside: bool,
    brk: Option<&'static str>,
}
fn sig_class(cu: &Candle, pv: &Candle) -> Option<SigDay> {
    let inside = cu.h <= pv.h && cu.l >= pv.l;
    let (mut k, mut brk) = (None, None);
    if cu.c < cu.o && pv.c > pv.o {
        k = Some("FRD");
        if cu.c < pv.l {
            brk = Some("broke low");
        }
    } else if cu.c > cu.o && pv.c < pv.o {
        k = Some("FGD");
        if cu.c > pv.h {
            brk = Some("broke high");
        }
    }
    if k.is_none() && !inside {
        return None;
    }
    Some(SigDay { k, inside, brk })
}
const SIG_RED: u32 = 0xff4444;
const SIG_GRN: u32 = 0x00b862;
const SIG_BLU: u32 = 0x8ab4ff;
/// Text + colour of the two label lines: line 1 = FRD / FGD / INSIDE, line 2 = "inside" / "broke low" / "broke high" (or none).
fn sig_parts(r: &SigDay) -> ((&'static str, u32), Option<(&'static str, u32)>) {
    let kc = match r.k {
        Some("FRD") => SIG_RED,
        Some("FGD") => SIG_GRN,
        _ => SIG_BLU,
    };
    let l1 = (r.k.unwrap_or("INSIDE"), kc);
    let mut l2 = None;
    if r.k.is_some() {
        if r.inside {
            l2 = Some(("inside", SIG_BLU));
        } else if let Some(b) = r.brk {
            l2 = Some((b, kc));
        }
    }
    (l1, l2)
}

struct Group {
    i0: usize,
    i1: usize,
    h: f64,
    l: f64,
    c: f64,
}
/// Normal mode: each period shows the prior period's high / low / close (day for <=30m, week for 1h/4h, month for D).
fn period_groups(cs: &[Candle], ds: &[Candle], per: Per, anchor: i64, extra: i64, utc: bool) -> Vec<Group> {
    let m = agg(ds, per, anchor, utc);
    let mut out: Vec<Group> = vec![];
    let mut cur_k = i64::MIN;
    for (i, c) in cs.iter().enumerate() {
        let k = key_of(per, gt(c, utc) + extra, anchor);
        if k != cur_k {
            cur_k = k;
            if let Some((_, x)) = m.range(..k).next_back() {
                out.push(Group { i0: i, i1: i, h: x.h, l: x.l, c: x.c });
            } else {
                out.push(Group { i0: i, i1: i, h: f64::NAN, l: f64::NAN, c: f64::NAN });
            }
        } else if let Some(g) = out.last_mut() {
            g.i1 = i;
        }
    }
    out
}

/// Coinbase BTC-USD ticker websocket (24/7, public, no key) - the web chart's live BTC feed. Runs for the whole session once BTC is
/// first shown; reconnects after 3 s when the socket drops or goes silent for 20 s (the heartbeat channel ticks every second).
fn btc_ws(shared: Arc<Mutex<Shared>>, ctx: egui::Context) {
    loop {
        let run = || -> Result<(), String> {
            let tcp = std::net::TcpStream::connect(("ws-feed.exchange.coinbase.com", 443)).map_err(|e| e.to_string())?;
            tcp.set_read_timeout(Some(Duration::from_secs(20))).map_err(|e| e.to_string())?;
            let _ = tcp.set_nodelay(true);
            let (mut ws, _) = tungstenite::client_tls("wss://ws-feed.exchange.coinbase.com", tcp).map_err(|e| e.to_string())?;
            ws.send(tungstenite::Message::Text(
                r#"{"type":"subscribe","product_ids":["BTC-USD"],"channels":["ticker","heartbeat"]}"#.into(),
            ))
            .map_err(|e| e.to_string())?;
            let mut last_paint = std::time::Instant::now();
            loop {
                let m = ws.read().map_err(|e| e.to_string())?;
                let tungstenite::Message::Text(txt) = m else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(txt.as_str()) else { continue };
                if v["type"].as_str() != Some("ticker") {
                    continue;
                }
                let Some(px) = v["price"].as_str().and_then(|x| x.parse::<f64>().ok()) else { continue };
                let ts = v["time"]
                    .as_str()
                    .and_then(|x| DateTime::parse_from_rfc3339(x).ok())
                    .map(|d| d.timestamp())
                    .unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0));
                shared.lock().unwrap().btc_tick = Some((px, ts));
                if last_paint.elapsed() > Duration::from_millis(40) {
                    last_paint = std::time::Instant::now();
                    ctx.request_repaint();
                }
            }
        };
        let _ = run();
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Bars for one BTC EMA grain. With saved bars on disk only the missing tail is fetched (a request or two instead of dozens).
fn btc_ema_load(g: &str, need: u32, cached: &[Candle]) -> Result<Vec<Candle>, String> {
    let per = gran_secs(g);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    if cached.len() as u32 + 5 >= need {
        if let Some(l) = cached.last() {
            let tail = (((now - l.t) / per).max(0) as u32 + 3).min(need);
            if tail < need {
                if let Ok(t) = fetch_cb(g, tail, None) {
                    if let Some(f) = t.first() {
                        if f.t <= l.t + per {
                            let mut out: Vec<Candle> = cached.iter().filter(|c| c.t < f.t).cloned().collect();
                            out.extend(t);
                            return Ok(out);
                        }
                    }
                }
            }
        }
    }
    fetch_cb(g, need, None)
}

/// BTC chart: EMA 50 of other timeframes (the web chart's lines): (tag, grain, bars to fetch, length, colour, green/red by direction, dashed, width)
const BTC_EMAS: [(&str, &str, u32, usize, u32, bool, bool, f32); 6] = [
    ("5m", "M5", 1200, 50, 0xfacc15, false, true, 1.0),
    ("1h", "H1", 1200, 50, 0x22c55e, true, true, 2.0),
    ("1d", "D", 700, 50, 0x38bdf8, false, false, 2.0),
    ("1w", "W", 260, 50, 0xe879f9, false, false, 2.0),
    ("8h", "H8", 600, 50, 0xfb923c, false, false, 2.0),
    ("5m 200", "M5", 1200, 200, 0x3b82f6, false, false, 2.0),
];

/// (chart candle index, EMA value) points for one BTC EMA line - same placement rules as the web chart:
/// a higher timeframe gives one point per COMPLETED bar (plus the live value at the last candle), a lower / equal one follows every candle.
fn btc_ema_pts(b: &[Candle], len: usize, cs: &[Candle], secs: i64, per: i64) -> Vec<(usize, f64)> {
    let n = cs.len();
    let mut out: Vec<(usize, f64)> = vec![];
    if b.len() < len + 1 || n == 0 {
        return out;
    }
    let closes: Vec<f64> = b.iter().map(|c| c.c).collect();
    let e = ema_of(&closes, len);
    // last bar index with open time <= lim (or < lim)
    let last_idx = |lim: i64, strict: bool| -> Option<usize> {
        let k = b.partition_point(|x| if strict { x.t < lim } else { x.t <= lim });
        if k == 0 { None } else { Some(k - 1) }
    };
    let pt_at = |t: i64| -> Option<f64> {
        let j = if per > secs {
            let k = last_idx(t, false)?;
            if b[k].t + per <= t { k as i64 } else { k as i64 - 1 }
        } else {
            last_idx(t + secs, true)? as i64
        };
        if j < 0 { None } else { e[j as usize] }
    };
    if per > secs {
        let c0 = cs[0].t;
        let (mut seed, mut last_ci): (Option<f64>, i64) = (None, -1);
        for j in 0..b.len() - 1 {
            let Some(v) = e[j] else { continue };
            let tc = b[j + 1].t;
            if tc <= c0 {
                seed = Some(v);
                continue;
            }
            let ci = cs.partition_point(|c| c.t < tc);
            if ci >= n {
                break;
            }
            if let Some(sv) = seed.take() {
                out.push((0, sv));
                last_ci = 0;
            }
            if ci as i64 > last_ci {
                out.push((ci, v));
                last_ci = ci as i64;
            }
        }
        if let Some(pe) = pt_at(cs[n - 1].t) {
            if last_ci == n as i64 - 1 {
                if let Some(l) = out.last_mut() { l.1 = pe; }
            } else {
                out.push((n - 1, pe));
            }
        }
    } else {
        for (i, c) in cs.iter().enumerate() {
            if let Some(v) = pt_at(c.t) {
                out.push((i, v));
            }
        }
    }
    out
}

// NO STEPS: every EMA line in Edge is drawn smooth, one point per candle (a higher-timeframe EMA ramps between its closes); never as a stair-step.
/// VWAP of the current anchor period (NQ, hlc3, like TradingView). Returns the index of the period's first candle and, for every candle from there on,
/// (vwap, std). The std is volume-weighted: sqrt(sum(v*p*p)/sum(v) - vwap^2), reset at each anchor. Bars before any volume has traded are NaN.
/// `key` maps a candle's ET wall-clock seconds to its period: the session (18:00 ET) or the week (Sunday 18:00 ET).
fn vwap_period(cs: &[Candle], key: fn(i64) -> i64) -> (usize, Vec<(f64, f64)>) {
    let n = cs.len();
    if n == 0 {
        return (0, vec![]);
    }
    let k = key(cs[n - 1].e);
    let mut s = n - 1;
    while s > 0 && key(cs[s - 1].e) == k {
        s -= 1;
    }
    let (mut sv, mut spv, mut spv2) = (0.0f64, 0.0f64, 0.0f64);
    let mut out = Vec::with_capacity(n - s);
    for c in &cs[s..] {
        let v = if c.v > 0.0 { c.v } else { 0.0 };
        let tp = (c.h + c.l + c.c) / 3.0;
        if tp.is_finite() {
            sv += v;
            spv += v * tp;
            spv2 += v * tp * tp;
        }
        if sv > 0.0 {
            let m = spv / sv;
            out.push((m, (spv2 / sv - m * m).max(0.0).sqrt()));
        } else {
            out.push((f64::NAN, 0.0));
        }
    }
    (s, out)
}
fn vwap_session_key(e: i64) -> i64 {
    (e + 21600).div_euclid(86400)
}
fn vwap_week_key(e: i64) -> i64 {
    ((e + 21600).div_euclid(86400) - 4).div_euclid(7) // epoch day 0 is a Thursday: Monday (after the +6h shift) = day 4 of the week
}

/// Like `vwap_period`, but the period key comes from the whole candle (the daily chart's month and the weekly chart's quarter follow the MONTH / QUARTER
/// separator lines, which group the bars by their own time rules).
fn vwap_period_by(cs: &[Candle], key: &dyn Fn(&Candle) -> i64) -> (usize, Vec<(f64, f64)>) {
    let n = cs.len();
    if n == 0 {
        return (0, vec![]);
    }
    let k = key(&cs[n - 1]);
    let mut s = n - 1;
    while s > 0 && key(&cs[s - 1]) == k {
        s -= 1;
    }
    let (mut sv, mut spv, mut spv2) = (0.0f64, 0.0f64, 0.0f64);
    let mut out = Vec::with_capacity(n - s);
    for c in &cs[s..] {
        let v = if c.v > 0.0 { c.v } else { 0.0 };
        let tp = (c.h + c.l + c.c) / 3.0;
        if tp.is_finite() {
            sv += v;
            spv += v * tp;
            spv2 += v * tp * tp;
        }
        if sv > 0.0 {
            let m = spv / sv;
            out.push((m, (spv2 / sv - m * m).max(0.0).sqrt()));
        } else {
            out.push((f64::NAN, 0.0));
        }
    }
    (s, out)
}
fn ema_of(src: &[f64], len: usize) -> Vec<Option<f64>> {
    let k = 2.0 / (len as f64 + 1.0);
    let (mut s, mut v) = (0.0, 0.0);
    let mut out = vec![None; src.len()];
    for i in 0..src.len() {
        if i + 1 < len {
            s += src[i];
        } else if i + 1 == len {
            s += src[i];
            v = s / len as f64;
            out[i] = Some(v);
        } else {
            v = src[i] * k + v * (1.0 - k);
            out[i] = Some(v);
        }
    }
    out
}
/// last index i with bars[i].e < lim
fn last_before(bars: &[Candle], lim: i64) -> Option<usize> {
    let p = bars.partition_point(|b| b.e < lim);
    if p == 0 { None } else { Some(p - 1) }
}
/// 5m EMA(len) sampled per chart candle (steps on 5m+ charts, smoothed per candle below 5m)
fn ema_points(cs: &[Candle], m5: &[Candle], len: usize, per: i64) -> Vec<(usize, f64)> {
    let closes: Vec<f64> = m5.iter().map(|b| b.c).collect();
    let ema = ema_of(&closes, len);
    let mut pts = vec![];
    if cs.is_empty() {
        return pts;
    }
    if per < 300 {
        let a = 1.0 - (1.0 - 2.0 / (len as f64 + 1.0)).powf(per as f64 / 300.0);
        let mut e = last_before(m5, cs[0].e + 1).and_then(|j| ema[j]).unwrap_or(cs[0].c);
        for (i, c) in cs.iter().enumerate() {
            e += a * (c.c - e);
            pts.push((i, e));
        }
        return pts;
    }
    for (i, c) in cs.iter().enumerate() {
        if let Some(j) = last_before(m5, c.e + per) {
            if m5[j].e < c.e - 300 {
                continue;
            }
            if let Some(v) = ema[j] {
                pts.push((i, v));
            }
        }
    }
    pts
}

// NO STEPS: every EMA line in Edge is drawn smooth, one point per candle (a higher-timeframe EMA ramps between its closes); never as a stair-step.
/// 4h EMA(21) on a 2m - 1h chart, no steps. Each 4h bar's line runs from the previous 4h EMA to that bar's 4h EMA (so it lands exactly on the 4h chart's value at every 4h close);
/// the forming 4h bar ends on the LIVE 4h EMA. `h4` = 4h bars (18:00 ET anchor), `cs` = chart candles.
fn h4_ema_pts(cs: &[Candle], h4: &[Candle], per: i64) -> Vec<(usize, f64)> {
    const L: usize = 21;
    let mut pts = vec![];
    let nb = h4.len();
    if cs.is_empty() || nb <= L + 1 {
        return pts;
    }
    let closes: Vec<f64> = h4.iter().map(|b| b.c).collect();
    let em = ema_of(&closes, L);
    let k = 2.0 / (L as f64 + 1.0);
    let last_c = cs[cs.len() - 1].c;
    // pass 1: the 4h bar each candle sits in, and how many candles each bar really has (the 17:00-18:00 break leaves fewer than 4h / per)
    let mut jj: Vec<Option<usize>> = Vec::with_capacity(cs.len());
    let mut cn = vec![0usize; nb];
    for c in cs.iter() {
        let p = h4.partition_point(|b| b.e <= c.e); // bars that start at or before this candle
        let mut j = None;
        if p >= 1 {
            let end = if p < nb { h4[p].e } else { h4[p - 1].e + 14400 };
            if c.e < end {
                j = Some(p - 1);
                cn[p - 1] += 1;
            }
        }
        jj.push(j);
    }
    // pass 2: a finished bar ramps over the candles it really has, so the line lands on that bar's 4h EMA on its LAST candle and the next bar starts from the same value (no notch at a break);
    // the forming bar ramps the same way over the candles so far, so it ends on the live 4h EMA.
    let mut seen = vec![0usize; nb];
    for (i, c) in cs.iter().enumerate() {
        let Some(j) = jj[i] else { continue };
        if j < 1 {
            continue;
        }
        let (Some(prev), Some(cur)) = (em[j - 1], em[j]) else { continue };
        let forming = j == nb - 1 && !h4[j].done;
        let tgt = if forming { (1.0 - k) * prev + k * last_c } else { cur };
        seen[j] += 1;
        let f = seen[j] as f64 / cn[j] as f64;
        pts.push((i, prev + f * (tgt - prev)));
    }
    pts
}
/// Daily EMA(len) on an intraday chart, no steps. Each day's line runs from the previous daily EMA to that day's daily EMA (so it lands exactly on the
/// daily chart's value at every daily close); today's line ends on the LIVE daily EMA (the forming daily bar). `ds` = daily bars, `cs` = chart candles.
fn d_ema_pts(cs: &[Candle], ds: &[Candle], len: usize, per: i64) -> Vec<(usize, f64)> {
    let mut pts = vec![];
    let done: Vec<&Candle> = ds.iter().filter(|d| d.done).collect();
    if cs.is_empty() || ds.is_empty() || done.len() <= len + 1 {
        return pts;
    }
    let base = ds[ds.len() - 1].e.rem_euclid(86400); // daily bars start at this ET time of day (17:00 or 18:00)
    let key = |e: i64| (e - base).div_euclid(86400);
    let keys: Vec<i64> = done.iter().map(|d| key(d.e)).collect();
    let closes: Vec<f64> = done.iter().map(|d| d.c).collect();
    let em = ema_of(&closes, len);
    let k = 2.0 / (len as f64 + 1.0);
    let n = cs.len();
    let (dk_last, last_c) = (key(cs[n - 1].e), cs[n - 1].c);
    let mut gl = vec![0i64; n]; // last candle time of each candle's day
    let mut cur = 0i64;
    for i in (0..n).rev() {
        if i == n - 1 || key(cs[i].e) != key(cs[i + 1].e) {
            cur = cs[i].e;
        }
        gl[i] = cur;
    }
    for i in 0..n {
        let dk = key(cs[i].e);
        let j = keys.partition_point(|&q| q < dk); // first completed daily bar of this day or later
        if j < 1 {
            continue;
        }
        let Some(prev) = em[j - 1] else { continue };
        let tgt = if j < keys.len() && keys[j] == dk {
            match em[j] {
                Some(v) => v,
                None => continue,
            }
        } else if dk == dk_last {
            (1.0 - k) * prev + k * last_c // today: the live (forming) daily EMA
        } else {
            continue; // a day with no daily bar (holiday gap)
        };
        let t0 = dk * 86400 + base + if base == 17 * 3600 { 3600 } else { 0 };
        let den = gl[i] + per - t0;
        let f = if den <= 0 { 1.0 } else { (((cs[i].e + per - t0) as f64) / den as f64).clamp(0.0, 1.0) };
        pts.push((i, prev + f * (tgt - prev)));
    }
    pts
}

/// NinjaTrader's Swing indicator (same rules as its source), run on the completed bars. Prices within `eps` count as equal, like ApproxCompare.
/// Returns (high line per bar, low line per bar, confirmed swing-high bars, confirmed swing-low bars).
/// The lines follow NinjaTrader's plot: only the latest swing is shown, a newer swing replaces it, and a bar that trades through it clears it.
fn nt_swing(cs: &[Candle], s: usize, eps: f64) -> (Vec<Option<f64>>, Vec<Option<f64>>, Vec<usize>, Vec<usize>) {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1; // the forming bar is not processed (Calculate = OnBarClose)
    }
    let k = 2 * s + 1;
    let mut hp: Vec<Option<f64>> = vec![None; cs.len()];
    let mut lp: Vec<Option<f64>> = vec![None; cs.len()];
    let (mut ph, mut pl): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
    let (mut ch, mut cl) = (0.0f64, 0.0f64);
    for i in 0..n {
        if i + 1 < k {
            continue;
        }
        let w = &cs[i + 1 - k..=i];
        let cand = w[s].h;
        let is_h = (0..s).all(|j| w[j].h < cand - eps) && (s + 1..k).all(|j| w[j].h <= cand + eps);
        if is_h {
            ch = cand;
            ph.push(i - s);
            for j in 0..=s {
                hp[i - j] = Some(ch);
            }
        } else if cs[i].h > ch + eps || ch == 0.0 {
            ch = 0.0;
            hp[i] = None;
        } else {
            hp[i] = Some(ch);
        }
        let cand = w[s].l;
        let is_l = (0..s).all(|j| w[j].l > cand + eps) && (s + 1..k).all(|j| w[j].l >= cand - eps);
        if is_l {
            cl = cand;
            pl.push(i - s);
            for j in 0..=s {
                lp[i - j] = Some(cl);
            }
        } else if cs[i].l < cl - eps || cl == 0.0 {
            cl = f64::MAX;
            lp[i] = None;
        } else {
            lp[i] = Some(cl);
        }
    }
    (hp, lp, ph, pl)
}
/// Early swing candidate (the dashed stage before the strength-2 star): the newest closed bar `i + 1` closed through the extreme of bar `i`
/// (a high: closed below bar i's low; a low: closed above bar i's high), and the 5 bars before `i` were all lower (higher for a low).
/// It lives only until the next bar closes (then it is a star or gone), or until the forming bar trades through the extreme.
/// `left` = how many bars before `i` must be lower (5 = strong dash, 2 = weak dash that catches pullbacks inside a trend).
/// Returns (candidate high bar, candidate low bar).
fn nt_early(cs: &[Candle], eps: f64, left: usize) -> (Option<usize>, Option<usize>) {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    if n < left + 2 {
        return (None, None);
    }
    let i = n - 2;
    let (b, nx) = (&cs[i], &cs[i + 1]);
    let live = cs.get(n); // forming bar, if any
    let hi = (i - left..i).all(|j| cs[j].h < b.h - eps) && nx.h <= b.h + eps && nx.c < b.l && live.map_or(true, |f| f.h <= b.h + eps);
    let lo = (i - left..i).all(|j| cs[j].l > b.l + eps) && nx.l >= b.l - eps && nx.c > b.h && live.map_or(true, |f| f.l >= b.l - eps);
    (if hi { Some(i) } else { None }, if lo { Some(i) } else { None })
}
/// Temporary strength-1 swing (the first rung of the ladder): the newest closed bar sits lower/higher than the bar before it and the forming bar
/// so far holds above/below it. It lasts until that bar closes (then it turns into a dash, or it is gone).
/// Returns (candidate high bar, candidate low bar).
fn nt_temp(cs: &[Candle], eps: f64) -> (Option<usize>, Option<usize>) {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    if n < 2 {
        return (None, None);
    }
    let Some(f) = cs.get(n) else { return (None, None) };
    let (i, b, p) = (n - 1, &cs[n - 1], &cs[n - 2]);
    (
        if p.h < b.h - eps && f.h <= b.h + eps { Some(i) } else { None },
        if p.l > b.l + eps && f.l >= b.l - eps { Some(i) } else { None },
    )
}
/// Bars in a row before `i` that are lower than it (higher, for a low).
fn nt_behind(cs: &[Candle], i: usize, is_high: bool, eps: f64) -> usize {
    (0..i).rev().take_while(|&j| if is_high { cs[j].h < cs[i].h - eps } else { cs[j].l > cs[i].l + eps }).count()
}
fn nt_through(c: &Candle, is_high: bool, v: f64, eps: f64) -> bool {
    if is_high { c.h > v + eps } else { c.l < v - eps }
}
/// Pressure = confirmed dash with exactly 1 bar behind. It stays until price trades through it, a newer one replaces it,
/// or a Nova / Supernova forms on that side. Returns (high bar, low bar).
fn nt_pressure(cs: &[Candle], eps: f64) -> (Option<usize>, Option<usize>) {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    let sw = nt_swing(cs, 2, eps);
    let side = |is_high: bool| {
        let mut cur: Option<usize> = None;
        // a star made on either side (the bar its 2nd holding candle closes) also removes the pressure
        let made: Vec<usize> = sw.2.iter().chain(sw.3.iter()).map(|k| k + 2).collect();
        for j in 1..cs.len() {
            if let Some(i) = cur {
                let v = if is_high { cs[i].h } else { cs[i].l };
                if nt_through(&cs[j], is_high, v, eps) {
                    cur = None;
                }
            }
            if made.contains(&j) {
                cur = None; // no new pressure forms on the bar a star is made; the next one waits for its own bar
                continue;
            }
            if j >= n {
                continue;
            }
            let (i, b, nx) = (j - 1, &cs[j - 1], &cs[j]);
            let formed = if is_high { nx.h <= b.h + eps && nx.c < b.l } else { nx.l >= b.l - eps && nx.c > b.h };
            if !formed {
                continue;
            }
            match nt_behind(cs, i, is_high, eps) {
                0 => {}
                1 => cur = Some(i),
                _ => cur = None,
            }
        }
        cur
    };
    (side(true), side(false))
}
/// 2 = Horizon (glow), 1 = 5+ bars behind and still holding (ring), 0 = regular star.
fn nt_star_kind(cs: &[Candle], k: usize, is_high: bool, is_big: bool, eps: f64) -> u8 {
    if is_big {
        return 2;
    }
    let v = if is_high { cs[k].h } else { cs[k].l };
    if nt_behind(cs, k, is_high, eps) < 5 || cs[k + 1..].iter().any(|c| nt_through(c, is_high, v, eps)) {
        return 0;
    }
    1
}
/// NQ 250 pt swings, worked out from the 400R (100 pt) bars. Returns (confirmed, possible), each as (400R bar, is high, price).
/// Confirmed = strength-2 swings of the 250 pt range bars. Possible = glow stars (strength 5) that can still become one.
#[allow(clippy::type_complexity)]
fn nt_250(cs: &[Candle], eps: f64) -> (Vec<(usize, bool, f64)>, Vec<(usize, bool, f64)>, Vec<u8>) {
    const R: f64 = 250.0;
    const T: f64 = 0.25;
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    let (mut stars, mut poss) = (vec![], vec![]);
    let mut kinds: Vec<u8> = vec![]; // per star: 2 = strength 5 (gold), 1 = can still get there, 0 = it cannot
    if n == 0 {
        return (stars, poss, kinds);
    }
    let mut big: Vec<Candle> = vec![];
    let mut at: Vec<(usize, usize)> = vec![]; // per 250 pt bar: the 400R bar that made its (high, low)
    let mut cur = Candle { o: cs[0].o, h: cs[0].o, l: cs[0].o, c: cs[0].o, done: false, ..cs[0] };
    let mut cat = (0usize, 0usize);
    let mut ses = (cs[0].e + 21_600).div_euclid(86_400); // e = ET wall clock, so the day turns over at 18:00 ET
    for i in 0..n {
        let k = cs[i];
        let day = (k.e + 21_600).div_euclid(86_400);
        if day != ses {
            // new session: a new 250 bar, like the real 250 chart
            cur.done = true;
            big.push(cur);
            at.push(cat);
            cur = Candle { o: k.o, h: k.o, l: k.o, c: k.o, done: false, ..k };
            cat = (i, i);
            ses = day;
        }
        let path = if k.c >= k.o { [k.o, k.l, k.h, k.c] } else { [k.o, k.h, k.l, k.c] };
        for p in path {
            loop {
                let next = if p > cur.l + R {
                    let top = cur.l + R;
                    if top > cur.h {
                        cur.h = top;
                        cat.0 = i;
                    }
                    cur.c = top;
                    top + T
                } else if p < cur.h - R {
                    let bot = cur.h - R;
                    if bot < cur.l {
                        cur.l = bot;
                        cat.1 = i;
                    }
                    cur.c = bot;
                    bot - T
                } else {
                    break;
                };
                cur.done = true;
                big.push(cur);
                at.push(cat);
                cur = Candle { o: next, h: next, l: next, c: next, done: false, ..k };
                cat = (i, i);
            }
            if p > cur.h {
                cur.h = p;
                cat.0 = i;
            }
            if p < cur.l {
                cur.l = p;
                cat.1 = i;
            }
            cur.c = p;
        }
    }
    big.push(cur);
    at.push(cat);
    let (_, _, sh, sl) = nt_swing(&big, 2, eps);
    let (_, _, fh, fl) = nt_swing(cs, 5, eps);
    let (_, _, gh, gl) = nt_swing(&big, 5, eps);
    for (is_high, small, five) in [(true, sh, fh), (false, sl, fl)] {
        let price = |c: &Candle| if is_high { c.h } else { c.l };
        let bar = |k: usize| if is_high { at[k].0 } else { at[k].1 };
        let sg = if is_high { 1.0 } else { -1.0 };
        let first = stars.len();
        let g5 = if is_high { &gh } else { &gl };
        for &k in &small {
            let v = price(&big[k]);
            kinds.push(if g5.contains(&k) {
                2
            } else if k >= 5
                && (1..=5).all(|d| sg * price(&big[k - d]) < sg * v - eps)
                && !big[k + 1..].iter().any(|b| sg * price(b) > sg * v + eps)
            {
                1
            } else {
                0
            });
            stars.push((bar(k), is_high, v));
        }
        let mine = &stars[first..];
        for &j in &five {
            let v = price(&cs[j]);
            if mine.iter().any(|&(i, _, p)| i.abs_diff(j) <= 5 && (p - v).abs() <= eps) {
                continue;
            }
            // the 250 pt bar whose extreme this swing made (bar order follows the 400R bars, so search by position)
            let lo = at.partition_point(|a| (if is_high { a.0 } else { a.1 }) < j);
            let Some(k) = (lo..big.len()).take_while(|&k| bar(k) == j).find(|&k| price(&big[k]) == v) else { continue };
            if k < 2 || !(sg * price(&big[k - 1]) < sg * v - eps && sg * price(&big[k - 2]) < sg * v - eps) {
                continue;
            }
            if cs[j + 1..].iter().any(|c| nt_through(c, is_high, v, eps)) {
                continue;
            }
            poss.push((j, is_high, v));
        }
    }
    (stars, poss, kinds)
}
/// Previous 1k candle on the 400R chart: (high, low, 400R bar where the forming 1k bar opened). None until one 1k bar has closed.
/// A 1k bar is 1000 points tall, stacked from the 400R bars with the same rules as the web chart's rangeAgg(rows, 1000): the bar closes at its far end and
/// the next one opens one tick beyond, running on across sessions. Inside a 400R bar the path is open > low > high > close (up) or open > high > low > close (down).
fn k1_levels(cs: &[Candle]) -> Option<(f64, f64, usize)> {
    const R: f64 = 1000.0;
    const T: f64 = 0.25;
    let f = cs.first()?;
    let (mut ch, mut cl, mut start) = (f.o, f.o, 0usize);
    let mut prev: Option<(f64, f64)> = None;
    for (i, k) in cs.iter().enumerate() {
        let path = if k.c >= k.o { [k.o, k.l, k.h, k.c] } else { [k.o, k.h, k.l, k.c] };
        for p in path {
            loop {
                let next = if p > cl + R {
                    let top = cl + R;
                    if top > ch {
                        ch = top;
                    }
                    top + T
                } else if p < ch - R {
                    let bot = ch - R;
                    if bot < cl {
                        cl = bot;
                    }
                    bot - T
                } else {
                    break;
                };
                prev = Some((ch, cl));
                (ch, cl, start) = (next, next, i);
            }
            ch = ch.max(p);
            cl = cl.min(p);
        }
    }
    prev.map(|(h, l)| (h, l, start))
}
/// The 1k candles stacked from the 400R bars (same rules as k1_levels), each with the 400R bar it opened on. The last one is the forming one (done = false).
fn k1_bars(cs: &[Candle]) -> Vec<(Candle, usize)> {
    const R: f64 = 1000.0;
    const T: f64 = 0.25;
    let mut out: Vec<(Candle, usize)> = vec![];
    let Some(f) = cs.first() else { return out };
    let (mut ch, mut cl, mut start, mut op) = (f.o, f.o, 0usize, f.o);
    for (i, k) in cs.iter().enumerate() {
        let path = if k.c >= k.o { [k.o, k.l, k.h, k.c] } else { [k.o, k.h, k.l, k.c] };
        for p in path {
            loop {
                let (next, close) = if p > cl + R {
                    let top = cl + R;
                    if top > ch {
                        ch = top;
                    }
                    (top + T, top)
                } else if p < ch - R {
                    let bot = ch - R;
                    if bot < cl {
                        cl = bot;
                    }
                    (bot - T, bot)
                } else {
                    break;
                };
                out.push((Candle { t: cs[start].t, e: cs[start].e, o: op, h: ch, l: cl, c: close, v: 0.0, done: true }, start));
                (ch, cl, start, op) = (next, next, i, next);
            }
            ch = ch.max(p);
            cl = cl.min(p);
        }
    }
    let last = cs[cs.len() - 1];
    out.push((Candle { t: cs[start].t, e: cs[start].e, o: op, h: ch, l: cl, c: last.c, v: 0.0, done: false }, start));
    out
}
/// EMA of the 1k closes, first close as the seed (the web's 1k chart and k1_poll do the same).
fn k1_ema(cs: &[Candle], len: f64) -> Vec<f64> {
    let mut v = cs.first().map_or(0.0, |c| c.c);
    cs.iter()
        .map(|c| {
            v += (c.c - v) * 2.0 / (len + 1.0);
            v
        })
        .collect()
}
/// Swing lines of the 1k chart (the web's swing1k) as (from bar, to bar, price, colour): strength 2, red highs and green lows, plus in lavender the newest strength 1 of each side while it
/// is unbroken and not yet strength 2. EXTEND: every strength 2 line runs on until price hits it. Lines still running end at the newest bar.
fn k1_swing_lines(cs: &[Candle], ext: bool, eps: f64) -> Vec<(usize, usize, f64, u32)> {
    let mut out = vec![];
    let n = cs.len();
    if n == 0 {
        return out;
    }
    let (two, one) = (nt_swing(cs, 2, eps), nt_swing(cs, 1, eps));
    for (runs, k2, k1, hi) in [(&two.0, &two.2, &one.2, true), (&two.1, &two.3, &one.3, false)] {
        let col = if hi { 0xff4444 } else { 0x00e676 };
        let px = |i: usize| if hi { cs[i].h } else { cs[i].l };
        if ext {
            for &i in k2.iter() {
                let v = px(i);
                out.push((i, (i + 1..n).find(|&j| if hi { cs[j].h >= v } else { cs[j].l <= v }).unwrap_or(n - 1), v, col));
            }
        } else {
            out.extend(swing_runs(runs).into_iter().map(|(a, b, v)| (a, if b + 2 >= n { n - 1 } else { b }, v, col)));
        }
        if let Some(&i) = k1.last().filter(|i| !k2.contains(i)) {
            let v = px(i);
            if !cs[i + 1..].iter().any(|c| nt_through(c, hi, v, eps)) {
                out.push((i, n - 1, v, 0xc4b5fd));
            }
        }
    }
    out
}
/// One 1k status icon: kind 3 = strength 1 coming (dotted star), 1 = strength 1 (gray star), 2 = strength 2 (comet), 5 = strength 5 (galaxy).
/// `t` = chart time (ET) of the 400R bar that made the swing, the same id the web chart uses, so a cleared icon is cleared on both.
#[derive(Clone, Copy, PartialEq, Debug)]
struct K1Icon {
    kind: u8,
    high: bool,
    t: i64,
}
/// The icons to show: for every kind and side the newest 1k swing, if price has not broken it; one swing shows only its strongest kind.
/// Same rules as the web chart's k1Swings + icon list (the swings run on the 1k candles, strengths 1, 2 and 5, and the "coming" check on the newest closed one).
fn k1_icons(cs: &[Candle]) -> Vec<K1Icon> {
    const EPS: f64 = 0.125;
    if cs.len() < 2 {
        return vec![];
    }
    let kb = k1_bars(cs);
    let bars: Vec<Candle> = kb.iter().map(|b| b.0).collect();
    let nb = bars.len();
    if nb < 3 {
        return vec![];
    }
    let (one, two, five) = (nt_swing(&bars, 1, EPS), nt_swing(&bars, 2, EPS), nt_swing(&bars, 5, EPS));
    let px = |j: usize, hi: bool| if hi { bars[j].h } else { bars[j].l };
    // the 400R bar where the 1k extreme was made (first bar of the 1k candle that touched it)
    let key_of = |j: usize, hi: bool| -> Option<i64> {
        let v = px(j, hi);
        let i0 = kb[j].1;
        let end = (if j + 1 < nb { kb[j + 1].1 } else { cs.len() - 1 }).min(cs.len() - 1);
        (i0..=end).find(|&i| ((if hi { cs[i].h } else { cs[i].l }) - v).abs() < 0.13).map(|i| cs[i].e)
    };
    let broken = |j: usize, hi: bool| {
        let v = px(j, hi);
        bars[j + 1..].iter().any(|b| if hi { b.h > v + EPS } else { b.l < v - EPS })
    };
    let mut live: Vec<(u8, bool, usize, i64)> = vec![]; // kind, high, 1k bar, time id
    for hi in [true, false] {
        let (o, t2, t5) = if hi { (&one.2, &two.2, &five.2) } else { (&one.3, &two.3, &five.3) };
        for (kind, list) in [(5u8, t5), (2u8, t2)] {
            if let Some((j, t)) = list.iter().rev().find_map(|&j| key_of(j, hi).map(|t| (j, t))) {
                if !broken(j, hi) {
                    live.push((kind, hi, j, t));
                }
            }
        }
        if let Some(&k) = o.last() {
            if !t2.contains(&k) && !broken(k, hi) {
                if let Some(t) = key_of(k, hi) {
                    live.push((1, hi, k, t));
                }
            }
        }
    }
    // strength 1 coming: the newest closed 1k candle made a new extreme over the one before it and the forming candle has not gone through it yet
    let mut n = nb;
    while n > 0 && !bars[n - 1].done {
        n -= 1;
    }
    if n > 1 && n < nb {
        let (j, f) = (n - 1, &bars[n]);
        if bars[j - 1].h < bars[j].h - EPS && f.h <= bars[j].h + EPS {
            if let Some(t) = key_of(j, true) {
                live.push((3, true, j, t));
            }
        }
        if bars[j - 1].l > bars[j].l + EPS && f.l >= bars[j].l - EPS {
            if let Some(t) = key_of(j, false) {
                live.push((3, false, j, t));
            }
        }
    }
    let mut out: Vec<K1Icon> = vec![];
    for hi in [true, false] {
        let mut taken: Vec<i64> = vec![];
        for kind in [5u8, 2, 1, 3] {
            if let Some(&(_, _, _, t)) = live.iter().find(|x| x.0 == kind && x.1 == hi) {
                if !taken.contains(&t) {
                    taken.push(t);
                    out.push(K1Icon { kind, high: hi, t });
                }
            }
        }
    }
    let ord = |k: u8| match k {
        3 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    };
    out.sort_by_key(|i| (ord(i.kind), !i.high));
    out
}
fn k1_icon_name(i: &K1Icon) -> String {
    let n = match i.kind {
        3 => "1k strength 1 coming",
        1 => "1k strength 1",
        2 => "1k strength 2",
        _ => "1k strength 5",
    };
    format!("{n}, {}", if i.high { "high" } else { "low" })
}
/// Width an icon takes in the toolbar.
fn k1_icon_w(kind: u8) -> f32 {
    if kind == 2 { 38.0 } else { 24.0 }
}
/// Paints one icon centred in `r`: the swing's mark with a green dot (high) or red dot (low) in the middle.
fn k1_icon_paint(p: &egui::Painter, r: Rect, kind: u8, high: bool) {
    let dotc = if high { rgb(0xff2a2a) } else { rgb(0x1fe05a) };
    let gray = rgb(0x8b94a7);
    let lav = rgb(0xc4b5fd);
    let star_pts = |c: Pos2, rad: f32| -> Vec<Pos2> {
        (0..10)
            .map(|k| {
                let a = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
                let rr = if k % 2 == 0 { rad } else { rad * 0.45 };
                Pos2::new(c.x + rr * a.cos(), c.y + rr * a.sin())
            })
            .collect()
    };
    let mut c = r.center();
    match kind {
        3 => {
            c.y += 0.5;
            let pts = star_pts(c, 10.5);
            for k in 0..10 {
                let (a, b) = (pts[k], pts[(k + 1) % 10]);
                let len = (b - a).length();
                let steps = (len / 3.0).ceil().max(1.0) as usize;
                for s in 0..steps {
                    let f = s as f32 / steps as f32;
                    p.circle_filled(a + (b - a) * f, 0.9, gray);
                }
            }
        }
        1 => {
            c.y += 0.5;
            star_shape(p, c, 10.5, gray);
        }
        2 => {
            // the comet: tail up-left for a high, down-left for a low (like the comets on the chart); the star sits at the right end
            c = Pos2::new(r.right() - 11.0, r.center().y);
            let sy = if high { -1.0 } else { 1.0 };
            p.add(egui::Shape::convex_polygon(vec![Pos2::new(c.x - 32.0, c.y + 9.0 * sy), Pos2::new(c.x, c.y - 4.5), Pos2::new(c.x, c.y + 4.5)], Color32::from_rgba_unmultiplied(196, 181, 253, 110), Stroke::NONE));
            p.circle_filled(c, 10.0, Color32::from_rgba_unmultiplied(196, 181, 253, 90));
            star_shape(p, c, 8.5, lav);
        }
        _ => {
            vortex(p, c, 11.0);
        }
    }
    p.circle_filled(c, 3.2, Color32::from_rgb(4, 13, 26));
    p.circle_filled(c, 2.6, dotc);
}
/// Icons the person cleared with the X: "<kind><h|l>" -> the swing's time id that was cleared. A newer swing (other id) shows again.
/// Shared with the web chart (and other GPU windows) through k1-dis.txt: the newest clear wins ("ts" = when).
static K1_DIS_FILE: Mutex<()> = Mutex::new(());
fn k1_dis_read() -> (i64, std::collections::HashMap<String, i64>) {
    let mut m = std::collections::HashMap::new();
    let mut ts = 0i64;
    if let Ok(t) = std::fs::read_to_string(cache_dir().join("k1-dis.txt")) {
        for l in t.lines() {
            let Some((k, v)) = l.split_once('=') else { continue };
            if k == "ts" {
                ts = v.parse().unwrap_or(0);
            } else if k1_dis_key_ok(k) {
                if let Ok(x) = v.parse::<i64>() {
                    m.insert(k.to_string(), x);
                }
            }
        }
    }
    (ts, m)
}
fn k1_dis_key_ok(k: &str) -> bool {
    matches!(k.as_bytes(), [b'1' | b'2' | b'3' | b'5', b'h' | b'l'])
}
fn k1_dis_write(ts: i64, m: &std::collections::HashMap<String, i64>) {
    let _ = std::fs::create_dir_all(cache_dir());
    let path = cache_dir().join("k1-dis.txt");
    let tmp = path.with_extension("tmp");
    let mut t = format!("ts={ts}\n");
    for (k, v) in m {
        t += &format!("{k}={v}\n");
    }
    if std::fs::write(&tmp, t).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
/// POST /k1dis from the web chart: {"_ts": ms, "1l": id, ...}. Keep the newer of its list and ours, answer with that one.
fn k1_dis_http(body: &[u8]) -> String {
    let v = serde_json::from_slice::<serde_json::Value>(body).unwrap_or(serde_json::Value::Null);
    let ts = v["_ts"].as_i64().unwrap_or(0);
    let _g = K1_DIS_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let (mut cur_ts, mut cur) = k1_dis_read();
    if ts > cur_ts && ts <= now_ms() + 60_000 {
        cur.clear();
        if let Some(o) = v.as_object() {
            for (k, x) in o {
                if k1_dis_key_ok(k) {
                    if let Some(n) = x.as_i64() {
                        cur.insert(k.clone(), n);
                    }
                }
            }
        }
        cur_ts = ts;
        k1_dis_write(cur_ts, &cur);
    }
    let mut o = serde_json::Map::new();
    o.insert("_ts".to_string(), serde_json::json!(cur_ts));
    for (k, n) in &cur {
        o.insert(k.clone(), serde_json::json!(n));
    }
    serde_json::Value::Object(o).to_string()
}
/// Horizontal line with a repeating dash pattern (dash, gap, dash, gap ...), left to right.
fn dash_pattern(p: &egui::Painter, x0: f32, x1: f32, y: f32, pat: &[f32], st: Stroke) {
    let (mut x, mut k) = (x0, 0usize);
    while x < x1 {
        let len = pat[k % pat.len()];
        if k % 2 == 0 {
            p.line_segment([Pos2::new(x, y), Pos2::new((x + len).min(x1), y)], st);
        }
        x += len;
        k += 1;
    }
}
/// The galaxy mark of the 1k button: a tilted two-tone vortex with a soft glow.
fn vortex(p: &egui::Painter, c: Pos2, r: f32) {
    p.circle_filled(c, r, Color32::from_rgba_unmultiplied(150, 110, 255, 60));
    p.circle_filled(c, r * 0.62, Color32::from_rgba_unmultiplied(150, 110, 255, 60));
    let (sn, cs) = (-28.0f32.to_radians()).sin_cos();
    for (rmax, rgbv, w) in [(r * 0.95, (196u8, 181u8, 253u8), 1.7f32), (r * 0.6, (255, 255, 255), 1.0)] {
        for k in 0..2 {
            let pts: Vec<Pos2> = (0..=24)
                .map(|i| {
                    let f = i as f32 / 24.0;
                    let t = f * 4.0 + k as f32 * std::f32::consts::PI;
                    let rr = 1.0 + f * (rmax - 1.0);
                    let (x, y) = (rr * t.cos(), rr * t.sin() * 0.45);
                    Pos2::new(c.x + x * cs - y * sn, c.y + x * sn + y * cs)
                })
                .collect();
            p.add(egui::Shape::line(pts, Stroke::new(w, Color32::from_rgb(rgbv.0, rgbv.1, rgbv.2))));
        }
    }
    p.circle_filled(c, 1.6, Color32::WHITE);
}
/// 250 pt comet: three streaks = possible, long tail with a white star = confirmed. The tail points left, away from the candles.
fn comet_250(p: &egui::Painter, c: Pos2, is_high: bool, possible: bool, kind: u8) {
    let col: u32 = if is_high { 0xff2a2a } else { 0x1fe05a };
    let m = 1.1f32;
    let a = (if is_high { -0.5f32 } else { 0.5 }).atan2(-1.0);
    let (ux, uy) = (a.cos(), a.sin());
    let at = |l: f32, s: f32| Pos2::new(c.x + (ux * l - uy * s) * m, c.y + (uy * l + ux * s) * m);
    if possible {
        for (s, l, al) in [(-7.0, 26.0, 0.6), (0.0, 40.0, 1.0), (7.0, 26.0, 0.6)] {
            p.line_segment([at(9.0, s), at(l, s)], Stroke::new(2.0 * m, hexc(col, al)));
        }
    } else {
        for (w, l, al) in [(10.0, 58.0, 0.22), (6.0, 40.0, 0.4)] {
            p.add(egui::Shape::convex_polygon(vec![at(0.0, w), at(l, 0.0), at(0.0, -w)], hexc(col, al), Stroke::NONE));
        }
    }
    p.circle_filled(c, if possible { 15.0 } else { 15.0 * m }, hexc(col, 0.2));
    p.circle_filled(c, if possible { 10.0 } else { 11.0 * m }, hexc(col, 0.35));
    star_shape(p, c, if possible { 9.0 } else { 10.0 * m }, if possible { rgb(col) } else if kind == 2 { rgb(0xffc400) } else { Color32::WHITE });
    if kind == 1 {
        p.circle_stroke(c, 15.0, Stroke::new(2.0, rgb(0xffc400)));
    }
}
/// M / T trade signals on the 400R chart (same rules as the web chart), on closed bars only.
/// M = the 3rd close in a row the same way (once per run: the candle before the run is not the same colour). T = weak 2-bar dash (bright WITH the 14/50 trend; pivot with 2 higher bars before, next closed bar closes through its extreme).
/// No lockout. Stop = trigger bar's other end -/+ 0.25, `end` = bar that hit it (or the newest bar while open).
/// `wt` = with the trend (EMA14 vs EMA50 and close vs EMA50); `cl` = against-trend M that closes within 60 pts of the 50 (or past it) after a >250 pt move against it in the 10 bars before.
struct NtSig {
    i: usize,
    d: i8,
    is_t: bool,
    stop: f64,
    end: usize,
    wt: bool,
    cl: bool,
    br: bool, // bright arrow = with the 14/50 trend (M and T); against the trend it is dim
}
fn nt_signals(cs: &[Candle], e14: &[Option<f64>], e50: &[Option<f64>], eps: f64) -> Vec<NtSig> {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    let mut out = Vec::new();
    for t in 60..n {
        let b = &cs[t];
        let i = t - 1;
        let mut cand: Vec<(i8, u8)> = Vec::new(); // (direction, 0 = M, 1 = T with the trend, 2 = T against it)
        let t_long = cs[i - 2].l > cs[i].l + eps && cs[i - 1].l > cs[i].l + eps && b.l >= cs[i].l - eps && b.c > cs[i].h;
        let t_short = cs[i - 2].h < cs[i].h - eps && cs[i - 1].h < cs[i].h - eps && b.h <= cs[i].h + eps && b.c < cs[i].l;
        let (up, dn) = match (e14[t], e50[t]) {
            (Some(f), Some(sl)) => (f > sl && b.c > sl, f < sl && b.c < sl),
            _ => (false, false),
        };
        if t_long {
            cand.push((1, if up { 1 } else { 2 }));
        }
        if t_short {
            cand.push((-1, if dn { 1 } else { 2 }));
        }
        if b.c > b.o && cs[t - 1].c > cs[t - 1].o && cs[t - 2].c > cs[t - 2].o && !(cs[t - 3].c > cs[t - 3].o) {
            cand.push((1, 0));
        }
        if b.c < b.o && cs[t - 1].c < cs[t - 1].o && cs[t - 2].c < cs[t - 2].o && !(cs[t - 3].c < cs[t - 3].o) {
            cand.push((-1, 0));
        }
        for (d, kind) in cand {
            let is_t = kind != 0;
            let stop = if d > 0 { b.l - 0.25 } else { b.h + 0.25 };
            if (b.c - stop).abs() < 1.0 {
                continue;
            }
            let mut end = cs.len() - 1;
            for j in t + 1..cs.len() {
                let x = &cs[j];
                let hit = if d > 0 { x.l <= stop } else { x.h >= stop };
                if hit {
                    end = j;
                    break;
                }
            }
            let wt = match (e14[t], e50[t]) {
                (Some(f), Some(sl)) => {
                    if d > 0 { f > sl && b.c > sl } else { f < sl && b.c < sl }
                }
                _ => false,
            };
            let cl = false;
            out.push(NtSig { i: t, d, is_t, stop, end, wt, cl, br: wt });
        }
    }
    out
}
/// B signals on the 400R chart (same rules as the web chart): a closed bar closes beyond the last solid strength-5 swing line that is still showing (high for a long, low for a short),
/// only WITH the 14/50 trend. `br` (bright) = outside regular hours (before 9:30 / after 16:00 ET) AND the B bar is the 1st or 2nd same-colour close of its run.
struct NtBrk {
    i: usize,
    d: i8,
    br: bool,
}
fn nt_breaks(cs: &[Candle], e14: &[Option<f64>], e50: &[Option<f64>], eps: f64) -> Vec<NtBrk> {
    let mut n = cs.len();
    while n > 0 && !cs[n - 1].done {
        n -= 1;
    }
    const K: usize = 5;
    let (mut ph, mut pl) = (Vec::new(), Vec::new());
    if n > 2 * K {
        for i in K..n - K {
            if (i - K..i).all(|j| cs[j].h < cs[i].h - eps) && (i + 1..=i + K).all(|j| cs[j].h <= cs[i].h + eps) {
                ph.push(i);
            }
            if (i - K..i).all(|j| cs[j].l > cs[i].l + eps) && (i + 1..=i + K).all(|j| cs[j].l >= cs[i].l - eps) {
                pl.push(i);
            }
        }
    }
    let mut out = Vec::new();
    let (mut a, mut b) = (0usize, 0usize);
    for t in 60..n {
        while a < ph.len() && ph[a] + K <= t {
            a += 1;
        }
        while b < pl.len() && pl[b] + K <= t {
            b += 1;
        }
        let (Some(f), Some(sl)) = (e14[t], e50[t]) else { continue };
        // the solid line is gone once any bar has traded through it, so there is no B on it any more
        let hh = if a > 0 { Some(cs[ph[a - 1]].h).filter(|&h| (ph[a - 1] + 1..t).all(|j| cs[j].h <= h + eps)) } else { None };
        let ll = if b > 0 { Some(cs[pl[b - 1]].l).filter(|&l| (pl[b - 1] + 1..t).all(|j| cs[j].l >= l - eps)) } else { None };
        let (c, pc) = (cs[t].c, cs[t - 1].c);
        let longs = hh.map_or(false, |h| c > h && pc <= h);
        let shorts = ll.map_or(false, |l| c < l && pc >= l);
        for (d, hit) in [(1i8, longs), (-1i8, shorts)] {
            if !hit {
                continue;
            }
            let wt_b = if d > 0 { f > sl && c > sl } else { f < sl && c < sl };
            out.push(NtBrk { i: t, d, br: wt_b });
        }
    }
    out
}
/// Runs of equal levels -> (first bar, last bar, price)
fn swing_runs(pl: &[Option<f64>]) -> Vec<(usize, usize, f64)> {
    let mut out: Vec<(usize, usize, f64)> = vec![];
    for (i, v) in pl.iter().enumerate() {
        let Some(v) = *v else { continue };
        match out.last_mut() {
            Some(r) if r.1 + 1 == i && (r.2 - v).abs() < 1e-9 => r.1 = i,
            _ => out.push((i, i, v)),
        }
    }
    out
}
/// Five-point star (filled mesh)
fn star_shape(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let mut m = egui::Mesh::default();
    m.colored_vertex(c, col);
    for k in 0..10 {
        let a = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
        let rr = if k % 2 == 0 { r } else { r * 0.45 };
        m.colored_vertex(Pos2::new(c.x + rr * a.cos(), c.y + rr * a.sin()), col);
    }
    for k in 0..10u32 {
        m.add_triangle(0, 1 + k, 1 + (k + 1) % 10);
    }
    p.add(egui::Shape::mesh(m));
}

// ── chart linking: native chart windows sharing the same colour group mirror zoom/scroll (by TIME) and the crosshair ──
const LINK_COLORS: [(u8, u8, u8); 5] = [(0, 212, 212), (0, 230, 118), (251, 191, 36), (255, 68, 68), (168, 85, 247)];
const LINK_PORT: u16 = 7879;

// Tiny local hub: the first chart window to start owns 127.0.0.1:7879 and relays JSON lines between all windows.
// If the hub window closes, the others reconnect and one of them takes over.
fn link_thread(out_rx: mpsc::Receiver<String>, in_tx: mpsc::Sender<String>, ctx: egui::Context) {
    use std::io::Write;
    let port: u16 = std::env::var("EDGE_LINK_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(LINK_PORT);
    loop {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
            let clients: Arc<Mutex<Vec<std::net::TcpStream>>> = Arc::new(Mutex::new(vec![]));
            {
                let (cl, tx, ctx) = (clients.clone(), in_tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    for st in l.incoming().flatten() {
                        let _ = st.set_nodelay(true);
                        if let Ok(w) = st.try_clone() {
                            cl.lock().unwrap().push(w);
                        }
                        let (cl2, tx2, ctx2) = (cl.clone(), tx.clone(), ctx.clone());
                        std::thread::spawn(move || {
                            for line in BufReader::new(st).lines().map_while(Result::ok) {
                                let msg = format!("{line}\n");
                                cl2.lock().unwrap().retain_mut(|c| c.write_all(msg.as_bytes()).is_ok());
                                let _ = tx2.send(line);
                                ctx2.request_repaint();
                            }
                        });
                    }
                });
            }
            // hub's own messages go to every client and straight to the local window's inbox is not needed (own id is ignored)
            while let Ok(m) = out_rx.recv() {
                let msg = format!("{m}\n");
                clients.lock().unwrap().retain_mut(|c| c.write_all(msg.as_bytes()).is_ok());
            }
            return;
        }
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(mut w) => {
                let _ = w.set_nodelay(true);
                let Ok(r) = w.try_clone() else { continue };
                let (tx, ctx2) = (in_tx.clone(), ctx.clone());
                let reader = std::thread::spawn(move || {
                    for line in BufReader::new(r).lines().map_while(Result::ok) {
                        let _ = tx.send(line);
                        ctx2.request_repaint();
                    }
                });
                loop {
                    match out_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(m) => {
                            if w.write_all(format!("{m}\n").as_bytes()).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if reader.is_finished() {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(400)),
        }
    }
}

struct App {
    link_tx: mpsc::Sender<String>,
    link_rx: mpsc::Receiver<String>,
    link_id: String,
    link_g: Option<usize>,          // colour group (None = unlinked)
    link_peers: HashMap<String, std::time::Instant>,
    link_last: Option<(i64, i64)>,  // last shared visible time range (unix secs)
    link_xh_rng: bool,              // the linked crosshair comes from a 400R chart
    link_src: String,               // timeframe link_last came from: only the SAME timeframe scrolls / zooms together
    link_sent: std::time::Instant,
    link_xh_sent: bool,
    link_xh: Option<(i64, f64, std::time::Instant)>, // other window's crosshair: time, price
    bar_over: bool,
    bar_x: f32,
    sym: String,
    tf: String,
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::Sender<Req>,
    spacing: f32,
    right_idx: f32, // fractional index shown at the right edge of the plot
    seen_version: u64,
    anch: Option<(usize, i64, i64, f32, f64)>, // last frame's series (bar count, first bar, last bar) and its right edge (index, time): keeps the view on the same time when a different series is swapped in
    has_token: bool,
    intraday: bool,
    show_fvg: bool,
    show_htf: bool,
    htf_i: usize,
    hide_nums: bool,
    k1_lv: bool, // 400R: previous 1k candle high / mid / low (1kH, 1kM, 1kL); on by default
    k1_ic_memo: Option<((usize, i64, i64, u64, u64, u64), Vec<K1Icon>)>, // the 1k status icons for the bars they were worked out from
    k1_dis: std::collections::HashMap<String, i64>, // icons cleared with the X (see K1_DIS_FILE)
    k1_dis_ts: i64,
    k1_dis_dirty: bool,
    k1_dis_chk: Option<std::time::Instant>,
    k1_memo: Option<((usize, i64, i64, u64, u64, u64), Option<(f64, f64, usize)>)>, // k1_levels result for the bars it was worked out from: only redone when a bar is added or the forming bar moves
    note: String,
    show_pw: bool, // 30m: previous-week lines (off by default, like the web chart)
    show_pm: bool, // 8h: previous-month lines
    show_pq: bool, // D: previous-quarter lines
    show_ma: bool, // MA button (NQ, 2m - 1h): the timeframe MAs + 4h 21 + 1k lines + the VWAPs (INTRADAY shows the MAs by itself)
    show_vwap_d: bool, // VWAP button (D chart): the monthly VWAP and D 14 / D 31; off by default, not saved
    show_vwap: bool, // VWAP button (NQ, INTRADAY only): the weekly / session VWAP; on by default, not saved
    or_on: bool, // OR button: opening-range lines on every chart (see OR_FILE); shared with the web chart, starts off
    or_ts: i64,
    or_chk: Option<std::time::Instant>,
    rsi4: bool, // RSI button (4h): the RSI pane, the 4h 21 EMA and 1kH / 1kM / 1kL; shared with the web chart (see RSI4_FILE), starts off
    rsi4_ts: i64,
    hide_all: bool, // HIDE ALL (the A key, or a click on the outlined box at the top of the price scale): candles only. This window only, never saved: always starts off
    show_piv_i: bool, // intraday PIV (on by default)
    show_piv: bool, // D / W / 4h / 1h: pivots of the current month (D), quarter (W) or week (4h, 1h) - off by default
    show_py: bool, // W: previous-year lines
    manual: Option<(f64, f64)>, // manual price range (after dragging the price axis / panning vertically); None = auto-fit
    drag_mode: u8,              // 1 = plot drag, 2 = price-axis drag, 3 = measure (shift + drag)
    ord_drag: Option<(String, bool, f64)>, // a stop / target being dragged: (order id, is stop, price under the pointer)
    ord_grp: Vec<String>,                  // other orders that move together with ord_drag (a merged label dragged by its body)
    ord_owner: String,                     // id of the label the drag started on
    ord_pend_grp: Vec<String>,             // the same, while the move waits for NinjaTrader
    ord_pend: Option<(String, f64, std::time::Instant)>, // a move sent to NinjaTrader, held on screen until NinjaTrader shows it
    close_sent: Option<std::time::Instant>, // last X click (ignores a double click)
    rev_sent: Option<std::time::Instant>, // last reverse click (own timer, so Close right after a reverse still works)
    meas_p0: Option<Pos2>,      // where the measure drag started (screen)
    meas: Option<(f32, f64, f32, f64)>, // measure: (bar idx, price) start and end
    meas_w: f32,                // widest label so far (keeps the label from jittering as the text changes)
    vdrag: f32,
    fling: f32,                 // pan momentum, bars per second
    zoom_t: Option<(f32, f32)>, // eased wheel zoom: (target spacing, anchor x)
    hk: Option<char>, // chart key pressed this frame: i d w f p o v n, 3 to 8 = timeframes (it presses that button), + - zoom
    xh_last: Option<Pos2>,      // last crosshair position, kept while it fades out
    xh_off: bool,               // a click on the chart hides / shows the crosshair lines (like the web chart)
    show_wk_d: bool,            // D: a vertical line at the start of each week (off by default)
    show_mo_w: bool,            // W: a vertical line at the start of each month (off by default)
    swing_ext: bool,            // 400R: big swing lines run on until price hits them (off by default = NinjaTrader's own Swing plot)
    title_green: bool,          // window title bar currently painted green (futures feed live)
    ca_memo: (i64, (u8, i64, i64, bool)), // 4H / 8H close alert: (second it was worked out, ca_state)
    ca_title: String,           // window title as last sent (the plain-text countdown sits after the name, e.g. NQ 400R — Matrix)
    ca_fired: i64,              // close (wall seconds) the flash and pop-up have been shown for
    ca_flash: Option<std::time::Instant>, // chart flash at the close
    ca_toast: Option<(Vec<(String, u32)>, std::time::Instant)>, // the close pop-up: (text pieces with colours, when)
    px_seen: (String, String, usize, f64, f64, f64, std::time::Instant), // (sym, tf, bars, last close / high / low, when they last changed): no change for 10 min = market closed
    tp: TradeCfg,                                       // trade panel choices (saved between sessions)
    tp_saved: (String, String, u32, String, bool, i32, i32), // what trade-panel.txt currently holds
    tp_ts: i64,        // when the shared pick this window holds was made
    tp_seen: TradePick, // the pick as of the last sync, to tell a local change apart
    tp_cmd: Option<u8>,                                 // B/Even (e), Reverse (r) or Flat (f) clicked in the panel; run by the same code as Alt+E / Alt+R / Alt+F
    tp_cmd_now: Option<u8>,                             // the one being handled this frame
    tkt: Option<Tkt>,                                   // order ticket open on the chart (click the + on the crosshair, or right-click)
    rays: RayDb,                                        // horizontal rays (all symbols), mirrored in chart-rays.json
    rays_mt: Option<SystemTime>,                        // modified time of that file as we last saw it
    rays_chk: std::time::Instant,                       // last time we looked at the file
    ray_geo: Vec<(String, f32, f32)>,                   // last frame's rays on screen: (id, start x, y), for hit tests
    ray_drag: Option<String>,                           // the ray being dragged
    ray_was: Option<Ray>,                               // that ray as it was when the drag began
    ray_undo: Vec<RayStep>,                             // what Ctrl+Z can undo, newest last
    ray_step_n: u64,
    ray_toast: Option<(String, u64, std::time::Instant)>, // "Ray deleted  UNDO" pop-up: text, its step, since when
    ray_sel: Option<String>,                            // the selected ray (only this one can be dragged)
    ray_gn: f64,                                        // gap a ray placed on this chart saves: live CFD price minus this chart's own last price (the futures chart), else ray_bas
    ray_bas: f64,                                       // latest futures->CFD gap for this chart's symbol (rays not yet aligned use it)
    ray_cfd: bool,                                      // this chart shows CFD prices
    ray_grab: f32,                                      // pointer x minus the ray's start x when the drag began
    ray_menu: Option<RayMenu>,                          // the edit menu
    ray_add: Option<RayAdd>,                            // the "add ray" menu (when the order ticket isn't what right-click opens)
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, sym: String, tf: String, base: String, tok: String) -> Self {
        setup_fonts(&cc.egui_ctx);
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        cc.egui_ctx.set_visuals(v);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel();
        let has_token = !tok.is_empty();
        {
            let (sh, ctx) = (shared.clone(), cc.egui_ctx.clone());
            let (tx2, ctx2, sh2) = (tx.clone(), ctx.clone(), sh.clone());
            std::thread::spawn(move || nt_listener(sh2, tx2, ctx2));
            let (sh4, ctx4) = (sh.clone(), ctx.clone());
            std::thread::spawn(move || order_poll(sh4, ctx4));
            std::thread::spawn(order_stream);
            let (sh5, ctx5) = (sh.clone(), ctx.clone());
            std::thread::spawn(move || trade_poll(sh5, ctx5));
            let (sh6, ctx6) = (sh.clone(), ctx.clone());
            std::thread::spawn(move || k1_poll(sh6, ctx6));
            if has_token {
                let (shg, bg, tg) = (sh.clone(), base.clone(), tok.clone());
                std::thread::spawn(move || gap_poll(shg, bg, tg));
            }
            let tx3 = tx.clone();
            std::thread::spawn(move || worker(rx, tx3, sh, ctx, base, tok));
        }
        let (link_tx, out_rx) = mpsc::channel();
        let (in_tx, link_rx) = mpsc::channel();
        {
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || link_thread(out_rx, in_tx, ctx));
        }
        let link_id = format!("{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0));
        let tp0 = trade_cfg_load();
        std::thread::spawn(ray_server);
        let app = App {
            link_tx,
            link_rx,
            link_id,
            link_g: None,
            link_peers: HashMap::new(),
            link_last: None,
            link_src: String::new(),
            link_xh_rng: false,
            link_sent: std::time::Instant::now(),
            link_xh: None,
            link_xh_sent: false,
            bar_over: false,
            sym,
            tf,
            shared,
            tx,
            spacing: 13.0,
            right_idx: 0.0,
            seen_version: 0,
            anch: None,
            has_token,
            intraday: false,
            show_fvg: true,
            show_htf: true,
            htf_i: 1,
            hide_nums: false,
            k1_lv: true,
            k1_ic_memo: None,
            k1_dis: std::collections::HashMap::new(),
            k1_dis_ts: 0,
            k1_dis_dirty: false,
            k1_dis_chk: None,
            k1_memo: None,
            bar_x: 0.0,
            note: String::new(),
            show_pw: false,
            show_pm: true,
            show_pq: true,
            show_ma: false,
            show_vwap: true,
            show_vwap_d: false,
            or_on: false,
            or_ts: 0,
            or_chk: None,
            rsi4: false,
            rsi4_ts: 0,
            hide_all: false,
            show_piv_i: true,
            show_piv: false,
            show_py: true,
            manual: None,
            drag_mode: 0,
            ord_drag: None,
            ord_grp: vec![],
            ord_owner: String::new(),
            ord_pend_grp: vec![],
            ord_pend: None,
            close_sent: None,
            rev_sent: None,
            meas_p0: None,
            meas: None,
            meas_w: 0.0,
            vdrag: 0.0,
            fling: 0.0,
            zoom_t: None,
            hk: None,
            xh_last: None,
            xh_off: false,
            show_wk_d: false,
            show_mo_w: false,
            swing_ext: false,
            title_green: false,
            ca_memo: (0, (0, 0, 0, false)),
            ca_title: String::new(),
            ca_fired: 0,
            ca_flash: None,
            ca_toast: None,
            px_seen: (String::new(), String::new(), 0, 0.0, 0.0, 0.0, std::time::Instant::now()),
            tp: tp0.clone(),
            tp_ts: 0,
            tp_seen: TradePick::default(),
            tp_saved: (tp0.acct.clone(), tp0.atm.clone(), tp0.qty, tp0.ct.clone(), tp0.show, tp0.x.round() as i32, tp0.y.round() as i32),
            tp_cmd: None,
            tp_cmd_now: None,
            tkt: None,
            rays: ray_read(),
            rays_mt: ray_mtime(),
            rays_chk: std::time::Instant::now(),
            ray_geo: Vec::new(),
            ray_drag: None,
            ray_was: None,
            ray_undo: vec![],
            ray_step_n: 0,
            ray_toast: None,
            ray_sel: None,
            ray_bas: 0.0,
            ray_gn: 0.0,
            ray_cfd: false,
            ray_grab: 0.0,
            ray_menu: None,
            ray_add: None,
        };
        app.reload();
        app
    }

    /// 1k chart, bottom right: where the forming bar is. Red end = where it closes down (high - 1000), green end = where it closes up (low + 1000), blue = the range so far, white tick = price.
    /// Then the percent filled and how long it has been open, counting open-market time only (it stands still while the market is shut). Same as the web 1k chart.
    fn k1_meter(&self, p: &egui::Painter, plot: Rect, pane_h: f32, b: &Candle) {
        const FULL: f64 = 1000.0;
        let now = ca_wall(now_ms() / 1000);
        if ca_open(now) && self.px_seen.6.elapsed() > Duration::from_secs(600) {
            return; // open, but no price for 10 minutes: nothing to time
        }
        let d = ca_open_secs(b.e, now);
        let time: Vec<(String, u32)> = if d >= 86400 {
            vec![(format!("{}d", d / 86400), 0xffffff), (format!(" {}h {}m ", d % 86400 / 3600, d % 3600 / 60), 0x00e5ff), (format!("{}s", d % 60), 0xffffff)]
        } else {
            vec![(format!("{:02}:{:02}:{:02}", d / 3600, d % 3600 / 60, d % 60), 0x00e5ff)]
        };
        let (big, small) = (FontId::monospace(14.0), FontId::monospace(13.0));
        let used = ((b.h - b.l) / FULL).clamp(0.0, 1.0) as f32;
        let at = (((b.c - b.l) / FULL) as f32).clamp(0.0, used);
        let pct = format!("{}%", (used * 100.0).round());
        let ws: Vec<f32> = time.iter().map(|t| text_w(p, &t.0, &big)).collect();
        let (w_pct, w_time, bar_w, gap) = (text_w(p, &pct, &small), ws.iter().sum::<f32>(), 90.0f32, 8.0f32);
        let (rx, by) = (plot.right() - 8.0, plot.bottom() + pane_h - 8.0);
        let lx = rx - (bar_w + gap + w_pct + gap + 1.0 + gap + w_time);
        let cy = by - 8.0;
        p.rect_filled(Rect::from_min_max(Pos2::new(lx - 6.0, by - 19.0), Pos2::new(rx + 4.0, by + 3.0)), 0.0, hexc(0x040d1a, 0.75));
        p.rect_filled(Rect::from_min_size(Pos2::new(lx, cy - 4.0), Vec2::new(bar_w, 8.0)), 0.0, rgb(0x12233a));
        // the bar's width covers everywhere price can still go: from high - 1000 to low + 1000
        let span = 2.0 - used;
        let x0 = (1.0 - used) / span * bar_w;
        p.rect_filled(Rect::from_min_size(Pos2::new(lx + x0, cy - 4.0), Vec2::new(used / span * bar_w, 8.0)), 0.0, rgb(0x3b82f6));
        let mark = |x: f32, c: Color32| p.rect_filled(Rect::from_min_size(Pos2::new(lx + x.clamp(0.0, bar_w - 2.0), cy - 7.0), Vec2::new(2.0, 14.0)), 0.0, c);
        mark(0.0, rgb(0xff5252));
        mark(bar_w - 2.0, rgb(0x00e676));
        mark(x0 + at / span * bar_w - 1.0, Color32::WHITE);
        let mut x = lx + bar_w + gap;
        p.text(Pos2::new(x, cy), Align2::LEFT_CENTER, pct, small, rgb(0x00e676));
        x += w_pct + gap;
        p.line_segment([Pos2::new(x, by - 15.0), Pos2::new(x, by - 1.0)], Stroke::new(1.0, rgb(0x2a3d57)));
        x += 1.0 + gap;
        for (t, w) in time.iter().zip(&ws) {
            p.text(Pos2::new(x, by), Align2::LEFT_BOTTOM, &t.0, big.clone(), rgb(t.1));
            x += w;
        }
    }

    fn reload(&self) {
        let seq = {
            let mut s = self.shared.lock().unwrap();
            if s.asked.0 != self.sym || s.asked.1 != self.tf {
                s.asked = (self.sym.clone(), self.tf.clone());
                s.want += 1;
            }
            s.want
        };
        let _ = self.tx.send(Req::Load { sym: self.sym.clone(), tf: self.tf.clone(), htf: HTFS[self.htf_i].0.to_string(), seq });
        let _ = self.tx.send(Req::Htf { sym: self.sym.clone(), tf: HTFS[self.htf_i].0.to_string() });
    }

    /// Ctrl+B / Ctrl+S and the panel's buttons: one entry through the chosen ATM, using the account, ATM and quantity saved in the TRADE panel.
    fn trade_fire(&mut self, ctx: &egui::Context, buy: bool, limit: bool) {
        let now = std::time::Instant::now();
        let sh = self.shared.clone();
        let say = |m: &str, ok: bool| {
            sh.lock().unwrap().toast = Some((m.to_string(), ok, now));
            ctx.request_repaint();
        };
        if !TRADE_SYMS.contains(&self.sym.as_str()) {
            say("Trading works on NQ, ES, CL, GC and NG", false);
            return;
        }
        if !sh.lock().unwrap().tp_up {
            say("NinjaTrader is not connected", false);
            return;
        }
        if self.tp.acct.is_empty() {
            say("Pick an account in the TRADE panel first", false);
            return;
        }
        if self.tp.atm.is_empty() {
            say("Pick an ATM in the TRADE panel first", false);
            return;
        }
        let (src_nt, last) = {
            let s = sh.lock().unwrap();
            (s.src == "NT", s.main.last().map(|c| c.c).unwrap_or(0.0))
        };
        if limit && (!src_nt || last <= 0.0) {
            say("Limit orders need the futures price (FUT)", false);
            return;
        }
        let inst = contract_pick(&self.sym, &self.tp.ct);
        let qty = self.tp.qty.clamp(1, 100);
        let query = format!(
            "acct={}&sym={}&inst={}&side={}&qty={}&atm={}&type={}&px={}",
            urlenc(&self.tp.acct),
            self.sym,
            inst,
            if buy { "B" } else { "S" },
            qty,
            if self.tp.atm == NO_ATM { String::new() } else { urlenc(&self.tp.atm) },
            if limit { "L" } else { "M" },
            if limit { format!("{last:.5}") } else { "0".to_string() }
        );
        let label = format!("{} {} {}{}{}", if buy { "BUY" } else { "SELL" }, qty, inst, if limit { " limit" } else { "" }, if self.tp.atm == NO_ATM { " (no ATM)" } else { "" });
        say(&format!("{label}…"), true);
        place_order(sh.clone(), ctx.clone(), query, label);
    }

    /// An order from the chart ticket: limit or stop at `px`, with the account, contract, quantity and ATM chosen in the TRADE panel.
    /// `last_c` is the price on screen: a ticket left open while the market ran through its price is refused here (and again by EdgeFeed).
    fn ticket_place(&mut self, ctx: &egui::Context, buy: bool, stop: bool, px: f64, last_c: f64) {
        let now = std::time::Instant::now();
        let sh = self.shared.clone();
        let say = |m: &str, ok: bool| {
            sh.lock().unwrap().toast = Some((m.to_string(), ok, now));
            ctx.request_repaint();
        };
        if self.tp.acct.is_empty() {
            say("Pick an account in the TRADE panel first", false);
            return;
        }
        if self.tp.atm.is_empty() {
            say("Pick an ATM in the TRADE panel first", false);
            return;
        }
        let tk = tick_size(&self.sym);
        let right_side = match (stop, buy) {
            (true, true) => px > last_c + tk * 0.5,
            (true, false) => px < last_c - tk * 0.5,
            (false, true) => px < last_c - tk * 0.5,
            (false, false) => px > last_c + tk * 0.5,
        };
        if !right_side {
            say("The price moved: that order is now on the wrong side of the market", false);
            return;
        }
        let inst = contract_pick(&self.sym, &self.tp.ct);
        let qty = self.tp.qty.clamp(1, 100);
        let query = format!(
            "acct={}&sym={}&inst={}&side={}&qty={}&atm={}&type={}&px={}",
            urlenc(&self.tp.acct),
            self.sym,
            inst,
            if buy { "B" } else { "S" },
            qty,
            if self.tp.atm == NO_ATM { String::new() } else { urlenc(&self.tp.atm) },
            if stop { "S" } else { "L" },
            format!("{px:.5}")
        );
        let label = format!("{} {} {} {} @ {}{}", if buy { "BUY" } else { "SELL" }, qty, inst, if stop { "stop" } else { "limit" }, fmt_price(px, tk), if self.tp.atm == NO_ATM { " (no ATM)" } else { "" });
        say(&format!("{label}…"), true);
        place_order(sh.clone(), ctx.clone(), query, label);
    }

    /// Writes the panel choices to disk when they changed (once the mouse is up, so a drag does not write the file on every frame). Runs every frame, panel shown or not.
    fn trade_persist(&mut self, ctx: &egui::Context) {
        trade_sync_step(&mut self.tp, &mut self.tp_ts, &mut self.tp_seen);
        ctx.request_repaint_after(Duration::from_millis(500)); // pick up a change made on the web while idle
        let sig = (self.tp.acct.clone(), self.tp.atm.clone(), self.tp.qty, self.tp.ct.clone(), self.tp.show, self.tp.x.round() as i32, self.tp.y.round() as i32);
        if sig != self.tp_saved && !ctx.input(|i| i.pointer.any_down()) {
            trade_cfg_save(&self.tp);
            self.tp_saved = sig;
        }
    }

    /// The floating TRADE panel (toolbar TRADE button shows / hides it). It only holds the choices; Ctrl+B / Ctrl+S work with it hidden.
    fn trade_panel(&mut self, ctx: &egui::Context) {
        if !self.tp.show || !TRADE_SYMS.contains(&self.sym.as_str()) || !self.shared.lock().unwrap().tp_up {
            return;
        }
        let (atms, accts) = {
            let s = self.shared.lock().unwrap();
            (s.tp_atms.clone(), s.tp_accts.clone())
        };
        let sym = self.sym.clone();
        let cts = contracts_of(&sym);
        let cur_ct = contract_pick(&sym, &cfg0_ct(&self.tp));
        let grey = rgb(0x96a5c3);
        let mut cfg = self.tp.clone();
        let mut fire: Option<(bool, bool)> = None;
        let mut cmd: Option<u8> = None;
        let frame = egui::Frame::new()
            .fill(rgb(0x0a1424))
            .stroke(Stroke::new(1.0, rgb(0x2a3a58)))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::same(10));
        let resp = egui::Window::new("trade_panel")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .frame(frame)
            .default_pos(Pos2::new(cfg.x, cfg.y))
            .show(ctx, |ui| {
                ui.set_width(216.0);
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 7.0);
                ui.label(ct_text(ui, "TRADE   ", &cur_ct, rgb(0xc9d6f0)));
                ui.horizontal(|ui| {
                    ui.add_sized([34.0, 20.0], egui::Label::new(egui::RichText::new("Acct").small().color(grey)));
                    let shown = if cfg.acct.is_empty() { "pick account".to_string() } else { cfg.acct.clone() };
                    egui::ComboBox::from_id_salt("tp_acct").width(150.0).selected_text(shown).show_ui(ui, |ui| {
                        for a in &accts {
                            ui.selectable_value(&mut cfg.acct, a.clone(), a);
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_sized([34.0, 20.0], egui::Label::new(egui::RichText::new("ATM").small().color(grey)));
                    let shown = if cfg.atm.is_empty() { "pick ATM".to_string() } else if cfg.atm == NO_ATM { "No ATM".to_string() } else { cfg.atm.clone() };
                    let before = cfg.atm.clone();
                    egui::ComboBox::from_id_salt("tp_atm").width(150.0).selected_text(shown).show_ui(ui, |ui| {
                        ui.selectable_value(&mut cfg.atm, NO_ATM.to_string(), "No ATM");
                        for a in &atms {
                            ui.selectable_value(&mut cfg.atm, a.n.clone(), &a.n);
                        }
                    });
                    if cfg.atm != before {
                        if let Some(a) = atms.iter().find(|a| a.n == cfg.atm) {
                            if a.q >= 1.0 {
                                cfg.qty = (a.q.round() as u32).clamp(1, 100); // the template's own size is the starting quantity
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_sized([34.0, 20.0], egui::Label::new(egui::RichText::new("Qty").small().color(grey)));
                    ui.add(egui::DragValue::new(&mut cfg.qty).range(1..=100).speed(0.1));
                });
                ui.horizontal(|ui| {
                    ui.add_sized([34.0, 20.0], egui::Label::new(egui::RichText::new("Cont").small().color(grey)));
                    egui::ComboBox::from_id_salt("tp_ct").width(150.0).selected_text(ct_text(ui, "", &cur_ct, Color32::PLACEHOLDER)).show_ui(ui, |ui| {
                        for c in cts {
                            let t = ct_text(ui, "", c, Color32::PLACEHOLDER);
                            ui.selectable_value(&mut cfg.ct, c.to_string(), t);
                        }
                    });
                });
                let info = match atms.iter().find(|a| a.n == cfg.atm) {
                    _ if cfg.atm == NO_ATM => vec![("No ATM\nEntry only, no stop or target".to_string(), grey)],
                    Some(a) => atm_lines(a, &contract_pick(&sym, &cfg.ct), cfg.qty, grey),
                    None => vec![("Pick an account and an ATM".to_string(), grey)],
                };
                egui::Frame::new().fill(rgb(0x060d1a)).stroke(Stroke::new(1.0, rgb(0x1a2a48))).corner_radius(4.0).inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (line, col) in info {
                        ui.label(egui::RichText::new(line).small().color(col));
                    }
                });
                ui.columns(2, |c| {
                    let w = c[0].available_width();
                    if c[0].add_sized([w, 32.0], egui::Button::new(egui::RichText::new("BUY").strong().color(rgb(0x041018))).fill(rgb(0x00e676))).clicked() {
                        fire = Some((true, false));
                    }
                    if c[1].add_sized([w, 32.0], egui::Button::new(egui::RichText::new("SELL").strong().color(Color32::WHITE)).fill(rgb(0xff4444))).clicked() {
                        fire = Some((false, false));
                    }
                });
                ui.columns(2, |c| {
                    let w = c[0].available_width();
                    if c[0].add_sized([w, 24.0], egui::Button::new(egui::RichText::new("Buy limit").small().color(rgb(0x00e676)))).clicked() {
                        fire = Some((true, true));
                    }
                    if c[1].add_sized([w, 24.0], egui::Button::new(egui::RichText::new("Sell limit").small().color(rgb(0xff4444)))).clicked() {
                        fire = Some((false, true));
                    }
                });
                ui.columns(3, |c| {
                    let w = c[0].available_width();
                    if c[0].add_sized([w, 24.0], egui::Button::new(egui::RichText::new("B/Even").small())).clicked() {
                        cmd = Some(b'e');
                    }
                    if c[1].add_sized([w, 24.0], egui::Button::new(egui::RichText::new("Reverse").small())).clicked() {
                        cmd = Some(b'r');
                    }
                    if c[2].add_sized([w, 24.0], egui::Button::new(egui::RichText::new("Flat").small())).clicked() {
                        cmd = Some(b'f');
                    }
                });
            });
        if let Some(r) = resp {
            let p = r.response.rect.min;
            if (p.x - cfg.x).abs() > 0.5 || (p.y - cfg.y).abs() > 0.5 {
                cfg.x = p.x;
                cfg.y = p.y;
            }
        }
        self.tp = cfg;
        if let Some((b, l)) = fire {
            self.trade_fire(ctx, b, l);
        }
        if cmd.is_some() {
            self.tp_cmd = cmd;
            ctx.request_repaint();
        }
    }
}

impl App {
    fn ca_now(&mut self) -> (u8, i64, i64, bool) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        if self.ca_memo.0 != now {
            self.ca_memo = (now, ca_state(now));
        }
        self.ca_memo.1
    }
    /// Colour (true = green) of the NQ 4h / 8h candle that just closed, from the 4h bars this window holds (18:00 ET anchor). None when they aren't loaded.
    fn ca_colors(&self, close_w: i64, h8: bool) -> (Option<bool>, Option<bool>) {
        if self.sym != "NQ" {
            return (None, None);
        }
        let s = self.shared.lock().unwrap();
        let bars: &Vec<Candle> = if self.tf == "4h" { &s.main } else { &s.h4 };
        let hr = close_w.rem_euclid(86400) / 3600;
        let s4 = close_w - if hr == 17 { 10800 } else { 14400 }; // the 14:00 bar ends at the 17:00 halt
        let s8 = close_w - if hr == 17 { 25200 } else { 28800 };
        let c4 = bars.iter().rev().find(|b| b.e == s4).map(|b| b.c >= b.o);
        let c8 = if h8 {
            let v: Vec<&Candle> = bars.iter().filter(|b| b.e >= s8 && b.e < close_w).collect();
            if v.is_empty() || v[0].e != s8 { None } else { Some(v[v.len() - 1].c >= v[0].o) }
        } else {
            None
        };
        (c4, c8)
    }
    fn rays_poll(&mut self) {
        if self.rays_chk.elapsed() < Duration::from_millis(1000) {
            return;
        }
        self.rays_chk = std::time::Instant::now();
        let mt = ray_mtime();
        if mt != self.rays_mt {
            self.rays_mt = mt;
            if self.ray_menu.is_none() && self.ray_drag.is_none() {
                let f = {
                    let _g = RAY_FILE.lock().unwrap_or_else(|e| e.into_inner());
                    ray_read()
                };
                self.rays = ray_merge(&self.rays, &f);
            }
        }
    }
    fn rays_save(&mut self) {
        self.rays = ray_commit(&self.rays);
        self.rays_mt = ray_mtime();
    }
    /// which ray (if any) is under this screen point, from last frame's drawing
    fn ray_hit_geo(&self, p: Pos2, plot: Rect) -> Option<String> {
        if !plot.contains(p) {
            return None;
        }
        let near = |g: &&(String, f32, f32)| (p.y - g.2).abs() <= if self.ray_sel.as_deref() == Some(g.0.as_str()) { 9.0 } else { 6.0 } && p.x >= g.1 - 6.0; // the selected ray's grip is 16px tall
        // the selected ray wins when rays sit close together
        self.ray_geo.iter().filter(near).find(|g| self.ray_sel.as_deref() == Some(g.0.as_str())).or_else(|| self.ray_geo.iter().rev().find(near)).map(|g| g.0.clone())
    }
    fn ray_locked(&self, id: &str) -> bool {
        self.rays.map.get(&self.sym).map_or(false, |l| l.iter().any(|r| r.id == id && r.lk))
    }
    fn ray_touch(&mut self, id: &str) {
        let now = now_ms();
        if let Some(r) = self.rays.map.get_mut(&self.sym).and_then(|l| l.iter_mut().find(|r| r.id == id)) {
            r.u = now;
        }
        self.rays_save();
    }
    /// HIDE ALL on / off. Hidden rays can't stay selected, open or in a drag.
    fn hide_set(&mut self, on: bool) {
        self.hide_all = on;
        if on {
            self.ray_sel = None;
            self.ray_menu = None;
            self.ray_geo.clear();
        }
    }
    fn ray_new(&mut self, t: i64, p: f64) {
        self.hide_all = false; // a new ray is never added out of sight
        let now = now_ms();
        let id = format!("g{:x}{:x}", now, (SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) & 0xfff));
        let mut r = Ray { id, t, p: 0.0, col: RAY_COLS[0].to_string(), txt: String::new(), ta: "r".to_string(), dash: String::new(), w: 2, ext: false, lk: false, u: now, c: None, g: None, gt: Some(0) };
        ray_set(&mut r, p, self.ray_cfd, self.ray_gn);
        self.rays.map.entry(self.sym.clone()).or_default().push(r);
        self.rays_save();
    }
    fn ray_get(&self, id: &str) -> Option<Ray> {
        self.rays.map.get(&self.sym).and_then(|l| l.iter().find(|r| r.id == id)).cloned()
    }
    fn ray_step(&mut self, id: String, was: Option<Ray>, to: Option<Ray>, del: Vec<Ray>, key: bool) -> u64 {
        self.ray_step_n += 1;
        self.ray_undo.push(RayStep { n: self.ray_step_n, sym: self.sym.clone(), id, was, to, del, key, at: std::time::Instant::now() });
        if self.ray_undo.len() > 50 {
            self.ray_undo.remove(0);
        }
        self.ray_step_n
    }
    /// Remember a move for Ctrl+Z (`was` = the ray before it). `key`: arrow taps close together count as one move.
    fn ray_moved(&mut self, was: Ray, key: bool) {
        let Some(now) = self.ray_get(&was.id) else { return };
        if ray_same_pos(&now, &was) {
            return;
        }
        if let Some(l) = self.ray_undo.last_mut() {
            if key && l.key && l.sym == self.sym && l.id == was.id && l.at.elapsed() < Duration::from_millis(1500) && l.to.as_ref().map_or(false, |t| ray_same_pos(t, &was)) {
                l.to = Some(now);
                l.at = std::time::Instant::now();
                return;
            }
        }
        self.ray_step(was.id.clone(), Some(was), Some(now), vec![], key);
    }
    /// After a delete: remember the rays and offer UNDO.
    fn ray_gone(&mut self, gone: Vec<Ray>) {
        if gone.is_empty() {
            return;
        }
        let txt = if gone.len() > 1 { format!("{} rays deleted", gone.len()) } else { "Ray deleted".to_string() };
        let n = self.ray_step(String::new(), None, None, gone, false);
        self.ray_toast = Some((txt, n, std::time::Instant::now()));
    }
    /// Undo one certain step (the pop-up's button) or the newest one of this symbol. A deleted id stays deleted everywhere (its tombstone), so a ray that comes back gets a new id.
    fn ray_undo_last(&mut self, only: Option<u64>) {
        let mut i = self.ray_undo.len();
        while i > 0 {
            i -= 1;
            if only.map_or(self.ray_undo[i].sym != self.sym, |n| self.ray_undo[i].n != n) {
                continue;
            }
            if self.ray_undo[i].del.is_empty() {
                let cur = self.ray_get(&self.ray_undo[i].id);
                if cur.as_ref().map_or(false, |r| r.lk) {
                    continue; // locked rays stay put
                }
                let s = self.ray_undo.remove(i);
                let (Some(cur), Some(was), Some(to)) = (cur, s.was, s.to) else { continue };
                if !ray_same_pos(&cur, &to) {
                    continue; // moved somewhere else since
                }
                if let Some(r) = self.rays.map.get_mut(&self.sym).and_then(|l| l.iter_mut().find(|r| r.id == s.id)) {
                    (r.t, r.p, r.c, r.g, r.gt) = (was.t, was.p, was.c, was.g, was.gt);
                }
                self.ray_touch(&s.id);
                return;
            }
            let s = self.ray_undo.remove(i);
            let now = now_ms();
            for (k, r) in s.del.into_iter().enumerate() {
                let id = format!("g{:x}{:x}{:x}", now, k, SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) & 0xfff);
                for q in self.ray_undo.iter_mut().filter(|q| q.id == r.id) {
                    q.id = id.clone(); // earlier moves of this ray can still be undone
                }
                self.rays.map.entry(s.sym.clone()).or_default().push(Ray { id, u: now, ..r });
            }
            if self.ray_toast.as_ref().map_or(false, |t| t.1 == s.n) {
                self.ray_toast = None;
            }
            self.rays_save();
            return;
        }
    }
    /// "Ray deleted  [UNDO]", bottom centre, 5 seconds (same look as the web chart's).
    fn ray_toast_ui(&mut self, ctx: &egui::Context) {
        let Some((txt, n, at)) = self.ray_toast.clone() else { return };
        if at.elapsed() >= Duration::from_secs(5) {
            self.ray_toast = None;
            return;
        }
        let mut undo = false;
        egui::Area::new(egui::Id::new("ray_undo")).order(egui::Order::Foreground).anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -96.0)).show(ctx, |u| {
            egui::Frame::new().fill(rgb(0x112444)).stroke(Stroke::new(1.0, rgb(0xff8c00))).corner_radius(6.0).inner_margin(egui::Margin::symmetric(14, 10)).show(u, |u| {
                u.horizontal(|u| {
                    u.spacing_mut().item_spacing.x = 14.0;
                    u.label(egui::RichText::new(&txt).monospace().size(12.0).color(rgb(0xe8f0ff)));
                    undo = u.add(egui::Button::new(egui::RichText::new("UNDO").monospace().size(11.0).color(rgb(0xff8c00))).fill(rgb(0x112444)).stroke(Stroke::new(1.0, rgb(0xff8c00)))).clicked();
                });
            });
        });
        if undo {
            self.ray_undo_last(Some(n));
            self.ray_toast = None;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }
    fn ray_delete(&mut self, id: &str) {
        let gone: Vec<Ray> = self.ray_get(id).into_iter().collect();
        if let Some(l) = self.rays.map.get_mut(&self.sym) {
            l.retain(|r| r.id != id);
        }
        self.rays.map.retain(|_, l| !l.is_empty());
        if !self.rays.del.iter().any(|d| d == id) {
            self.rays.del.push(id.to_string());
        }
        self.rays_save();
        self.ray_gone(gone);
    }
    /// delete every ray of the current symbol (a tombstone each, so the other windows and the web chart drop them too)
    fn ray_clear_all(&mut self) {
        let ids: Vec<String> = self.rays.map.get(&self.sym).map(|l| l.iter().map(|r| r.id.clone()).collect()).unwrap_or_default();
        let gone = self.rays.map.remove(&self.sym).unwrap_or_default();
        for id in ids {
            if !self.rays.del.iter().any(|d| *d == id) {
                self.rays.del.push(id);
            }
        }
        self.ray_sel = None;
        self.ray_menu = None;
        self.ray_drag = None;
        self.rays_save();
        self.ray_gone(gone);
    }
    fn ray_menu_ui(&mut self, ctx: &egui::Context) {
        let Some(mut m) = self.ray_menu.take() else { return };
        let Some(r0) = self.rays.map.get(&self.sym).and_then(|l| l.iter().find(|r| r.id == m.id)).cloned() else { return };
        let mut nr = r0.clone();
        let mut keep = true;
        let mut del = false;
        // price box: follows the ray (arrows, drag) until something is typed in it
        let step = tick_size(&self.sym);
        let (bas, cfd, gn) = (self.ray_bas, self.ray_cfd, self.ray_gn);
        if m.px == m.px0 {
            m.px = fmt_price(ray_shown(&r0, cfd, bas), step);
            m.px0 = m.px.clone();
        }
        let mut px_done = false;
        let mut px_in = false;
        let grey = rgb(0x6f86ad);
        let frame = egui::Frame::new().fill(rgb(0x0a1424)).stroke(Stroke::new(1.0, rgb(0x2a3a58))).corner_radius(10.0).inner_margin(egui::Margin::same(10));
        let area = egui::Area::new(egui::Id::new("ray_menu")).order(egui::Order::Foreground).fixed_pos(m.pos).sense(Sense::drag()).show(ctx, |u| {
            frame.show(u, |u| {
                u.set_width(250.0);
                u.label(egui::RichText::new("TEMPLATE").size(10.0).color(grey));
                u.horizontal(|u| {
                    for (name, c, w) in RAY_TPL {
                        let (rc, rs) = u.allocate_exact_size(Vec2::splat(12.0), Sense::click());
                        u.painter().circle_filled(rc.center(), 5.0, ray_col(c));
                        if u.selectable_label(nr.col == c && nr.w == w, name).clicked() || rs.clicked() {
                            nr.col = c.to_string();
                            nr.w = w;
                            if name == "1K" {
                                nr.dash = String::new();
                                nr.txt = "1K".to_string();
                                m.txt = nr.txt.clone();
                                nr.ta = "c".to_string();
                                nr.ext = true;
                                let lv = (ray_shown(&nr, false, bas) / RAY_1K_STEP).round() * RAY_1K_STEP;
                                if self.sym == "NQ" && !nr.lk && lv > 0.0 {
                                    ray_set(&mut nr, lv, false, if cfd { bas } else { gn });
                                    m.px = fmt_price(ray_shown(&nr, cfd, bas), step);
                                    m.px0 = m.px.clone();
                                }
                            }
                        }
                    }
                });
                u.add_space(4.0);
                u.label(egui::RichText::new("COLOR").size(10.0).color(grey));
                u.horizontal(|u| {
                    u.spacing_mut().item_spacing.x = 5.0;
                    for c in RAY_COLS {
                        let (rc, rs) = u.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                        u.painter().circle_filled(rc.center(), 8.0, ray_col(c));
                        if nr.col == c {
                            u.painter().circle_stroke(rc.center(), 9.5, Stroke::new(2.0, Color32::WHITE));
                        }
                        if rs.clicked() {
                            nr.col = c.to_string();
                        }
                    }
                    let cc = ray_col(&nr.col);
                    let mut c3 = [cc.r(), cc.g(), cc.b()];
                    if u.color_edit_button_srgb(&mut c3).changed() {
                        nr.col = format!("#{:02x}{:02x}{:02x}", c3[0], c3[1], c3[2]);
                    }
                });
                u.add_space(4.0);
                u.horizontal(|u| {
                    u.spacing_mut().item_spacing.x = 6.0;
                    u.vertical(|u| {
                        u.label(egui::RichText::new("TEXT").size(10.0).color(grey));
                        let te = u.add(egui::TextEdit::singleline(&mut m.txt).hint_text("Add text").char_limit(40).desired_width(154.0));
                        if te.changed() {
                            nr.txt = m.txt.clone();
                        }
                    });
                    u.vertical(|u| {
                        u.label(egui::RichText::new("PRICE").size(10.0).color(grey));
                        let pid = egui::Id::new("ray_px");
                        // Up/Down in the box: one tick, the ray follows (taken before the box sees them)
                        let n = if !nr.lk && u.memory(|f| f.has_focus(pid)) {
                            u.input_mut(|i| {
                                if !i.modifiers.is_none() {
                                    return 0;
                                }
                                i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) as i64 - i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) as i64
                            })
                        } else {
                            0
                        };
                        if n != 0 {
                            // anything typed but not applied yet is the starting point
                            let typed = m.px.trim().replace(',', "").parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0);
                            let from = match typed {
                                Some(v) if m.px != m.px0 => if cfd { v } else { (v / step).round() * step },
                                _ => ray_shown(&r0, cfd, bas),
                            };
                            ray_set(&mut nr, ((from + n as f64 * step) * 1e8).round() / 1e8, cfd, gn);
                            m.px = fmt_price(ray_shown(&nr, cfd, bas), step);
                            m.px0 = m.px.clone();
                        }
                        let pe = u.add(egui::TextEdit::singleline(&mut m.px).id(pid).interactive(!nr.lk).char_limit(12).desired_width(f32::INFINITY));
                        if pe.gained_focus() {
                            m.p0 = Some(r0.clone());
                        }
                        px_done = pe.lost_focus();
                        px_in = pe.has_focus() || px_done;
                    });
                });
                u.add_space(4.0);
                u.label(egui::RichText::new("TEXT POSITION").size(10.0).color(grey));
                u.horizontal(|u| {
                    for (name, v) in [("Center", "c"), ("Right", "r")] {
                        if u.selectable_label(nr.ta == v, name).clicked() {
                            nr.ta = v.to_string();
                        }
                    }
                });
                u.add_space(4.0);
                u.label(egui::RichText::new("STYLE").size(10.0).color(grey));
                u.horizontal(|u| {
                    for (name, v) in [("Solid", ""), ("Dashed", "7 5"), ("Dotted", "2 4")] {
                        if u.selectable_label(nr.dash == v, name).clicked() {
                            nr.dash = v.to_string();
                        }
                    }
                });
                u.add_space(4.0);
                u.label(egui::RichText::new("WIDTH").size(10.0).color(grey));
                u.horizontal(|u| {
                    for w in 1..=4i64 {
                        if u.selectable_label(nr.w == w, w.to_string()).clicked() {
                            nr.w = w;
                        }
                    }
                });
                u.add_space(4.0);
                u.checkbox(&mut nr.ext, "Extend left");
                u.add_space(4.0);
                u.horizontal(|u| {
                    u.spacing_mut().item_spacing.x = 6.0;
                    let dl = egui::Button::new(egui::RichText::new(if m.armed { "Click again to confirm" } else { "Delete ray" }).color(rgb(0xff8f9b))).fill(rgb(0x0a1424)).stroke(Stroke::new(1.0, rgb(0x5a2a33))).min_size(Vec2::new(u.available_width() - 40.0, 26.0));
                    if u.add(dl).clicked() {
                        if m.armed {
                            del = true;
                        } else {
                            m.armed = true;
                        }
                    }
                    let (rc, rs) = u.allocate_exact_size(Vec2::new(34.0, 26.0), Sense::click());
                    let ink = if nr.lk { rgb(0x22d3ee) } else { rgb(0x9fb3d6) };
                    u.painter().rect_filled(rc, 8.0, if nr.lk { rgb(0x0e3550) } else { rgb(0x0a1424) });
                    u.painter().rect_stroke(rc, 8.0, Stroke::new(1.0, if nr.lk { ink } else { rgb(0x2a3d63) }), egui::StrokeKind::Inside);
                    padlock(u.painter(), rc.center(), ink, nr.lk);
                    if rs.on_hover_text(if nr.lk { "Unlock ray" } else { "Lock ray" }).clicked() {
                        nr.lk = !nr.lk;
                    }
                });
            });
        });
        if area.response.dragged() { // the menu moves by its empty space and labels (buttons and boxes keep their own clicks)
            let sr = ctx.content_rect();
            m.pos += area.response.drag_delta();
            m.pos.x = m.pos.x.clamp(sr.left() + 4.0, (sr.right() - area.response.rect.width() - 4.0).max(sr.left() + 4.0));
            m.pos.y = m.pos.y.clamp(sr.top() + 4.0, (sr.bottom() - area.response.rect.height() - 4.0).max(sr.top() + 4.0));
        }
        let over = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.response.rect.contains(p) || ctx.layer_id_at(p).map_or(false, |l| l != area.response.layer_id && l.order == egui::Order::Foreground));
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || (ctx.input(|i| i.pointer.any_pressed()) && !over) {
            keep = false;
        }
        // a typed price applies on Enter or when the box / menu is left; Esc drops it
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if let Some(o) = m.p0.as_ref().filter(|_| px_in && !r0.lk) {
                (nr.p, nr.c, nr.g, nr.gt) = (o.p, o.c, o.g, o.gt);
            }
            m.px = m.px0.clone();
        } else if (px_done || !keep) && !r0.lk && m.px != m.px0 {
            if let Some(v) = m.px.trim().replace(',', "").parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0) {
                // a typed CFD price is kept exact, a futures price goes to the tick
                ray_set(&mut nr, if cfd { v } else { (v / step).round() * step }, cfd, gn);
            }
            m.px = m.px0.clone(); // shows the ray's price again next frame
        }
        if del {
            self.ray_delete(&m.id);
            keep = false;
        } else if nr != r0 {
            let id = m.id.clone();
            if let Some(r) = self.rays.map.get_mut(&self.sym).and_then(|l| l.iter_mut().find(|r| r.id == id)) {
                *r = nr;
            }
            self.ray_touch(&id);
            self.ray_moved(r0, px_in && !px_done); // price box: Up / Down steps count as one move, a typed price is its own
        }
        if keep {
            self.ray_menu = Some(m);
        }
        ctx.request_repaint();
    }
    fn ray_add_ui(&mut self, ctx: &egui::Context) {
        let Some(a) = self.ray_add.take() else { return };
        let mut keep = true;
        let mut add = false;
        let mut clear = false;
        let n_rays = self.rays.map.get(&self.sym).map_or(0, |l| l.len());
        let armed_id = egui::Id::new("ray_clear_armed");
        let armed = ctx.data(|d| d.get_temp::<bool>(armed_id)).unwrap_or(false);
        let frame = egui::Frame::new().fill(rgb(0x0a1424)).stroke(Stroke::new(1.0, rgb(0x2a3a58))).corner_radius(8.0).inner_margin(egui::Margin::same(8));
        let area = egui::Area::new(egui::Id::new("ray_add")).order(egui::Order::Foreground).fixed_pos(a.pos).show(ctx, |u| {
            frame.show(u, |u| {
                let b = egui::Button::new(egui::RichText::new(format!("Add horizontal ray at {}", fmt_price(a.px, tick_size(&self.sym)))).monospace().size(14.0).color(Color32::WHITE)).fill(rgb(0x0a1424)).stroke(Stroke::new(1.5, rgb(0x22d3ee)));
                if u.add(b).clicked() {
                    add = true;
                }
                if n_rays > 0 {
                    // delete every ray of this symbol: the first click arms it, the second deletes
                    u.add_space(4.0);
                    let label = if armed { "Click again to confirm".to_string() } else { format!("Delete all rays ({n_rays})") };
                    let db = egui::Button::new(egui::RichText::new(label).monospace().size(14.0).color(if armed { rgb(0xffd0d6) } else { rgb(0xff8f9b) }))
                        .fill(if armed { rgb(0x5a1d28) } else { rgb(0x0a1424) })
                        .stroke(Stroke::new(1.5, rgb(0xff4d5e)))
                        .min_size(Vec2::new(u.available_width(), 0.0));
                    if u.add(db).clicked() {
                        if armed {
                            clear = true;
                        } else {
                            ctx.data_mut(|d| d.insert_temp(armed_id, true));
                        }
                    }
                }
            });
        });
        let over = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.response.rect.contains(p));
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || (ctx.input(|i| i.pointer.any_pressed()) && !over) {
            keep = false;
        }
        if add {
            self.ray_new(a.t, a.px);
            keep = false;
        }
        if clear {
            self.ray_clear_all();
            keep = false;
        }
        if !keep {
            ctx.data_mut(|d| d.insert_temp(armed_id, false)); // the next menu starts unarmed
        }
        if keep {
            self.ray_add = Some(a);
        }
        ctx.request_repaint();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        trade_sync_step(&mut self.tp, &mut self.tp_ts, &mut self.tp_seen); // before any order key: never send on a stale account
        // Ctrl+B buys, Ctrl+S sells (market, through the ATM chosen in the TRADE panel). Works with the panel hidden; a held key does not repeat.
        {
            let (hb, hs) = ctx.input(|i| {
                let (mut b, mut s) = (false, false);
                for e in &i.events {
                    if let egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } = e {
                        if modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                            if *key == egui::Key::B {
                                b = true;
                            }
                            if *key == egui::Key::S {
                                s = true;
                            }
                        }
                    }
                }
                (b, s)
            });
            if hb != hs && (self.shared.lock().unwrap().tp_up || !self.tp.acct.is_empty()) {
                self.trade_fire(&ctx, hb, false);
            }
        }
        // T shows / hides the TRADE panel (like the TRADE button). Not while typing or with a list open; it never places an order.
        if !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx) {
            let t = ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::T, pressed: true, repeat: false, modifiers, .. } if modifiers.is_none())));
            if t && TRADE_SYMS.contains(&self.sym.as_str()) && self.shared.lock().unwrap().tp_up {
                self.tp.show = !self.tp.show;
            }
        }
        // Chart keys, same as the web chart: I INTRADAY, D daily, W weekly, 3 5m (with INTRADAY on: 5m and 2m back and forth), 4 30m, 5 1h, 6 4h, 7 8h, 8 400R, 9 1k, F FVG, H HTF gaps (INTRADAY only), P pivots, O opening range, V the MA, VWAP or 4h RSI button (never two on one chart), N the # button (round numbers), A hide / show everything, + / - zoom. Plain press only (Alt+R / Alt+F trade keys never get here), not while typing.
        self.hk = None;
        if !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx) {
            self.hk = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat, modifiers: m, .. } if !m.ctrl && !m.alt && !m.command && !m.mac_cmd => match key {
                        egui::Key::Plus | egui::Key::Equals => Some('+'), // a held + or - keeps zooming
                        egui::Key::Minus => Some('-'),
                        _ if *repeat || m.shift => None,
                        egui::Key::Num3 => Some('3'),
                        egui::Key::Num4 => Some('4'),
                        egui::Key::Num5 => Some('5'),
                        egui::Key::Num6 => Some('6'),
                        egui::Key::Num7 => Some('7'),
                        egui::Key::Num8 => Some('8'),
                        egui::Key::Num9 => Some('9'),
                        egui::Key::I => Some('i'),
                        egui::Key::D => Some('d'),
                        egui::Key::W => Some('w'),
                        egui::Key::F => Some('f'),
                        egui::Key::H => Some('h'),
                        egui::Key::P => Some('p'),
                        egui::Key::O => Some('o'),
                        egui::Key::V => Some('v'),
                        egui::Key::N => Some('n'),
                        egui::Key::A => Some('a'),
                        _ => None,
                    },
                    _ => None,
                })
            });
        }
        if self.hk == Some('a') {
            self.hk = None;
            self.hide_set(!self.hide_all);
        }
        // Backspace / Delete deletes the selected ray (not a locked one); Ctrl+Z undoes the last ray move or delete of this symbol. Not while typing.
        if self.ray_drag.is_none() && !self.hide_all && !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx) {
            let (del, undo) = ctx.input(|i| {
                let (mut d, mut z) = (false, false);
                for e in &i.events {
                    if let egui::Event::Key { key, pressed: true, repeat: false, modifiers: m, .. } = e {
                        d |= matches!(key, egui::Key::Backspace | egui::Key::Delete) && m.is_none();
                        z |= *key == egui::Key::Z && (m.ctrl || m.command) && !m.alt && !m.shift;
                    }
                }
                (d, z)
            });
            if del {
                if let Some(id) = self.ray_sel.clone().filter(|id| self.ray_get(id).map_or(false, |r| !r.lk)) {
                    self.ray_menu = None;
                    self.ray_sel = None;
                    self.ray_delete(&id);
                }
            } else if undo {
                self.ray_menu = None;
                self.ray_undo_last(None);
            }
        }
        self.tp_cmd_now = self.tp_cmd.take();
        // the title bar turns green while the futures (NinjaTrader) feed is the one on screen
        let nt_on = self.shared.lock().unwrap().src == "NT";
        if nt_on != self.title_green {
            self.title_green = nt_on;
            set_title_green(frame, nt_on);
        }
        fit_window(frame);
        // 4H / 8H close alert: plain-text countdown in the window title (Windows draws that bar, so no colours there), and the flash + pop-up once per close
        {
            let ca = self.ca_now();
            let lb = if ca.3 { "4H + 8H" } else { "4H" };
            // symbol and timeframe first, so the windows can be told apart in the app switcher
            let name = format!("{} {}{} — Matrix", self.sym, self.tf, if self.intraday && INTRA_TFS.contains(&self.tf.as_str()) { " INTRADAY" } else { "" });
            let t = match ca.0 {
                0 => name,
                4 => format!("{name}  ·  {lb} closed"),
                5 => format!("{name}  ·  NEW {lb}"),
                _ => format!("{name}  ·  {} close {}:{:02}", lb, ca.1 / 60, ca.1 % 60),
            };
            if t != self.ca_title {
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(t.clone()));
                self.ca_title = t;
            }
            // repaint just as the next second starts, so the countdown changes on the second (the usual 500 ms repaint could leave it up to half a second late)
            ctx.request_repaint_after(Duration::from_millis(1002 - now_ms().rem_euclid(1000) as u64));
            if ca.0 == 4 && self.ca_fired != ca.2 {
                self.ca_fired = ca.2;
                self.ca_flash = Some(std::time::Instant::now());
                let (c4, c8) = self.ca_colors(ca.2, ca.3);
                let mut v: Vec<(String, u32)> = vec![(format!("{} closed", lb), 0xffffff)]; // first piece = the title line, the rest = the second line
                for (name, c) in [("4H", c4), ("8H", if ca.3 { c8 } else { None })] {
                    if let Some(g) = c {
                        v.push((format!("{}{} ", if v.len() > 1 { " · " } else { "" }, name), 0x9fb3d6));
                        v.push((if g { "green" } else { "red" }.to_string(), if g { 0x00e676 } else { 0xff5c6c }));
                    }
                }
                v.push((format!("{}{}", if v.len() > 1 { " · " } else { "" }, ca_time_txt(ca.2)), 0x9fb3d6));
                self.ca_toast = Some((v, std::time::Instant::now()));
            }
        }
        {
            let mut s = self.shared.lock().unwrap();
            if s.ord_sym != self.sym {
                s.ord_sym = self.sym.clone(); // the order poller follows the symbol on screen
                s.orders.clear();
                s.entries.clear();
            }
        }
        // ── toolbar ──
        egui::Panel::top("bar").show(ui, |ui| {
            let avail = ui.available_width();
            ui.horizontal(|ui| {
                let over = self.bar_over;
                // 4H / 8H close countdown: pinned at the left, outside the part of the toolbar that scrolls (like LINK on the right)
                let ca = self.ca_now();
                let mut ca_w = 0.0;
                if ca.0 > 0 {
                    let col = CA_COL[ca.0 as usize];
                    let blink = ca.0 == 3 && (now_ms() / 500) % 2 == 1; // last 5 minutes: blinks red
                    let lb = if ca.3 { "4H+8H" } else { "4H" };
                    let (a, b) = match ca.0 {
                        5 => ("NEW".to_string(), lb.to_string()),
                        4 => (lb.to_string(), "CLOSED".to_string()),
                        _ => (lb.to_string(), format!("{:>5}", format!("{}:{:02}", ca.1 / 60, ca.1 % 60))), // fixed width: the toolbar does not shift as it counts
                    };
                    let fr = egui::Frame::new().fill(if blink { rgb(col) } else { hexc(col, 0.15) }).stroke(Stroke::new(1.0, rgb(col))).corner_radius(4.0).inner_margin(egui::Margin::symmetric(7, 1));
                    let r = fr
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(egui::RichText::new(a).monospace().strong().color(if blink { Color32::WHITE } else { rgb(col) }));
                                ui.label(egui::RichText::new(b).monospace().strong().color(Color32::WHITE));
                            });
                        })
                        .response;
                    ca_w = r.rect.width() + ui.spacing().item_spacing.x;
                }
                if over && ui.small_button("‹").clicked() {
                    self.bar_x = (self.bar_x - 300.0).max(0.0);
                }
                if over && ui.rect_contains_pointer(ui.max_rect()) {
                    let d = ui.input(|i| i.smooth_scroll_delta.x + i.smooth_scroll_delta.y);
                    if d != 0.0 {
                        self.bar_x = (self.bar_x - d).max(0.0); // wheel or trackpad swipe over the toolbar scrolls it sideways
                    }
                }
                let out = egui::ScrollArea::horizontal()
                    .id_salt("barscroll")
                    .max_width((avail - if over { 60.0 } else { 14.0 } - if self.link_g.is_some() || !self.link_peers.is_empty() { 52.0 } else { 0.0 } - ca_w).max(100.0))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .horizontal_scroll_offset(self.bar_x)
                    .show(ui, |ui| {
                ui.horizontal(|ui| {
                let mut changed = false;
                // FUT | CFD: shown only while NinjaTrader is feeding this symbol
                if self.shared.lock().unwrap().nt_conns.get(&self.sym).copied().unwrap_or(0) > 0 {
                    let is_fut = !self.shared.lock().unwrap().force_cfd || inst_for(&self.sym).is_empty();
                    let fut = egui::RichText::new("FUT").strong().color(if is_fut { Color32::from_rgb(0, 230, 118) } else { Color32::from_rgb(150, 165, 195) });
                    let cfd = egui::RichText::new("CFD").strong().color(if !is_fut { Color32::from_rgb(77, 163, 255) } else { Color32::from_rgb(150, 165, 195) });
                    if ui.selectable_label(is_fut, fut).clicked() && !is_fut {
                        self.shared.lock().unwrap().force_cfd = false;
                        changed = true;
                    }
                    if ui.selectable_label(!is_fut, cfd).clicked() && is_fut {
                        if inst_for(&self.sym).is_empty() {
                            self.shared.lock().unwrap().toast = Some((format!("{} has no CFD feed", self.sym), false, std::time::Instant::now()));
                        } else {
                            self.shared.lock().unwrap().force_cfd = true;
                            changed = true;
                        }
                    }
                    ui.separator();
                }
                for (s, inst) in SYMS.iter() {
                    // NinjaTrader-only symbols appear while their feed is connected (or when already selected)
                    if inst.is_empty() && self.sym != *s && self.shared.lock().unwrap().nt_conns.get(*s).copied().unwrap_or(0) == 0 {
                        continue;
                    }
                    if ui.selectable_label(self.sym == *s, *s).clicked() && self.sym != *s {
                        self.sym = s.to_string();
                        changed = true;
                    }
                }
                ui.separator();
                // 400R and 1k exist for NQ only: leaving NQ while on one falls back to 5m
                if matches!(self.tf.as_str(), "400R" | "1k") && self.sym != "NQ" {
                    self.tf = "5m".to_string();
                    changed = true;
                }
                let to_2m = self.hk == Some('3') && self.intraday && self.tf == "5m"; // INTRADAY: 3 goes back and forth between 5m and 2m (worked out once, before the loop changes the timeframe)
                for (t, _, _) in TFS.iter() {
                    if matches!(*t, "400R" | "1k") && self.sym != "NQ" {
                        continue;
                    }
                    if *t == "2m" && !self.intraday && self.tf != "2m" {
                        continue; // 2m only with INTRADAY on (as on the web chart); kept while it is the chart on screen
                    }
                    let tk = match *t { "5m" => '3', "30m" => '4', "1h" => '5', "4h" => '6', "8h" => '7', "400R" => '8', "1k" => '9', "D" => 'd', "W" => 'w', _ => ' ' };
                    let key = if to_2m { *t == "2m" } else { self.hk == Some(tk) };
                    let resp = if *t == "1k" {
                        // the galaxy mark, as on the web chart's button
                        let resp = ui.selectable_label(self.tf == *t, "      ").on_hover_text("1k (1000 pt bars)");
                        vortex(ui.painter(), resp.rect.center(), 9.5);
                        resp
                    } else {
                        ui.selectable_label(self.tf == *t, *t)
                    };
                    if (resp.clicked() || key) && self.tf != *t {
                        self.tf = t.to_string();
                        changed = true;
                    }
                }
                if !INTRA_TFS.contains(&self.tf.as_str()) {
                    self.intraday = false;
                    if self.hk == Some('i') {
                        // I on a chart without the INTRADAY button (4h and up, 400R): 30m INTRADAY, like the web chart's button
                        self.hk = None;
                        self.tf = "30m".to_string();
                        self.intraday = true;
                        self.seen_version = u64::MAX;
                        changed = true;
                    }
                }
                ui.separator();
                if INTRA_TFS.contains(&self.tf.as_str()) && (ui.selectable_label(self.intraday, "INTRADAY").clicked() || self.hk == Some('i')) {
                    self.intraday = !self.intraday;
                    self.seen_version = u64::MAX; // re-apply the default zoom for the new mode
                }
                if self.sym == "NQ" && INTRA_TFS.contains(&self.tf.as_str()) {
                    if self.intraday {
                        // INTRADAY already shows every MA, so there the button switches the VWAPs only
                        if ui.selectable_label(self.show_vwap, "VWAP").on_hover_text("Show / hide the weekly (2 std) and session (1 std) VWAP").clicked() || self.hk == Some('v') {
                            self.show_vwap = !self.show_vwap;
                        }
                    } else if ui.selectable_label(self.show_ma, "MA").on_hover_text("Moving averages: 5m 20 / 5m 50 (5m chart), 2m 14 (2m chart), D 14 / D 31, 4h 21 and the 1k 13 / 1k 50 lines, plus the weekly / session VWAP").clicked() || self.hk == Some('v') {
                        self.show_ma = !self.show_ma;
                    }
                }
                if self.tf == "4h" {
                    let on = self.rsi4;
                    let txt = egui::RichText::new("RSI").color(if on { rgb(0x00e5ff) } else { Color32::from_rgb(150, 165, 195) });
                    let resp = if on { ui.add(egui::Button::new(txt).fill(hexc(0x00e5ff, 0.12)).stroke(Stroke::new(1.0, rgb(0x00e5ff)))) } else { ui.selectable_label(false, txt) };
                    if resp.on_hover_text("RSI pane, 4h 21 EMA and 1kH / 1kM / 1kL").clicked() || self.hk == Some('v') {
                        let _g = RSI4_FILE.lock().unwrap_or_else(|e| e.into_inner());
                        self.rsi4 = !self.rsi4;
                        self.rsi4_ts = now_ms().max(self.rsi4_ts + 1).max(rsi4_read().0 + 1);
                        rsi4_write(self.rsi4_ts, self.rsi4);
                    }
                }
                if ui.selectable_label(self.show_fvg, "FVG").clicked() || self.hk == Some('f') {
                    self.show_fvg = !self.show_fvg;
                }
                if matches!(self.tf.as_str(), "400R" | "1k") {
                    let on = self.swing_ext;
                    let ext_txt = egui::RichText::new("EXTEND").strong().color(if on { Color32::from_rgb(26, 18, 0) } else { Color32::from_rgb(150, 165, 195) });
                    let resp = if on {
                        ui.add(egui::Button::new(ext_txt).fill(Color32::from_rgb(255, 176, 32)))
                    } else {
                        ui.selectable_label(false, ext_txt)
                    };
                    if resp.on_hover_text("Big swing lines keep running until price hits them (off: only the latest swing line, like NinjaTrader)").clicked() {
                        self.swing_ext = !self.swing_ext;
                    }
                }
                if self.intraday {
                    let htf_txt = egui::RichText::new("HTF").color(if self.show_htf { Color32::from_rgb(0xc8, 0xa1, 0x65) } else { Color32::from_rgb(150, 165, 195) });
                    if ui.selectable_label(self.show_htf, htf_txt).clicked() || self.hk == Some('h') {
                        self.show_htf = !self.show_htf;
                    }
                    if self.show_htf {
                        for (i, h) in HTFS.iter().enumerate() {
                            if ui.selectable_label(self.htf_i == i, h.0).clicked() && self.htf_i != i {
                                self.htf_i = i;
                                let _ = self.tx.send(Req::Htf { sym: self.sym.clone(), tf: h.0.to_string() });
                            }
                        }
                    }
                }
                if !self.intraday {
                    let (lbl, flag) = match self.tf.as_str() {
                        "30m" => ("PW", Some(&mut self.show_pw)),
                        "8h" => ("PM", Some(&mut self.show_pm)),
                        "D" => ("PQ", Some(&mut self.show_pq)),
                        "W" => ("PY", Some(&mut self.show_py)),
                        _ => ("", None),
                    };
                    if let Some(f) = flag {
                        if ui.selectable_label(*f, lbl).clicked() {
                            *f = !*f;
                        }
                    }
                }
                if self.intraday || matches!(self.tf.as_str(), "D" | "W" | "4h" | "1h" | "2m" | "5m" | "30m") {
                    let (lbl, tip) = match self.tf.as_str() {
                        "2m" | "5m" | "30m" if self.intraday => ("PIV", "Daily, weekly, monthly and quarterly pivots, tagged D / W / M / Q; R3 / S3 of a set appear once that set's R2 or S2 trades"),
                        _ if self.intraday => ("PIV", "Weekly, monthly and quarterly pivots, tagged W / M / Q; R3 / S3 of a set appear once that set's R2 or S2 trades"),
                        "2m" | "5m" | "30m" => ("PIV", "Today's pivots from the prior day (P, R1, R2, S1, S2); R3 / S3 appear once R2 or S2 trades"),
                        "D" => ("PIV", "This month's pivots (P, R1, R2, S1, S2); R3 / S3 appear once R2 or S2 trades"),
                        "W" => ("PIV", "This quarter's pivots (P, R1, R2, S1, S2); R3 / S3 appear once R2 or S2 trades"),
                        _ => ("PIV", "This week's pivots (P, R1, R2, S1, S2); R3 / S3 appear once R2 or S2 trades"),
                    };
                    let flag = if self.intraday { &mut self.show_piv_i } else { &mut self.show_piv };
                    let piv_txt = egui::RichText::new(lbl).color(if *flag { Color32::from_rgb(0xcc, 0x55, 0x00) } else { Color32::from_rgb(150, 165, 195) });
                    if ui.selectable_label(*flag, piv_txt).on_hover_text(tip).clicked() || self.hk == Some('p') {
                        *flag = !*flag;
                    }
                }
                if !self.intraday {
                    let (lbl, flag) = match self.tf.as_str() {
                        "D" => ("WEEK", Some(&mut self.show_wk_d)),
                        "W" => ("MONTH", Some(&mut self.show_mo_w)),
                        _ => ("", None),
                    };
                    if let Some(f) = flag {
                        if ui.selectable_label(*f, lbl).on_hover_text(if lbl == "WEEK" { "Line at the start of each week" } else { "Line at the start of each month" }).clicked() {
                            *f = !*f;
                        }
                    }
                }
                if (self.tf == "D" || self.tf == "8h") && !self.intraday && self.shared.lock().unwrap().vol_seen {
                    if ui.selectable_label(self.show_vwap_d, "VWAP").on_hover_text(if self.tf == "8h" { "Monthly, quarterly and weekly VWAP (from the latest MONTH / QUARTER line, weekly from Sunday 18:00 ET)" } else { "Monthly VWAP with 2 std bands (from the latest MONTH line), D 14 and D 31" }).clicked() || self.hk == Some('v') {
                        self.show_vwap_d = !self.show_vwap_d;
                    }
                }
                if self.tf == "400R" {
                    let on = self.k1_lv;
                    let k_txt = egui::RichText::new("1K").strong().color(if on { Color32::from_rgb(0xc4, 0xb5, 0xfd) } else { Color32::from_rgb(150, 165, 195) });
                    let resp = if on { ui.add(egui::Button::new(k_txt).fill(hexc(0xc4b5fd, 0.12)).stroke(Stroke::new(1.0, rgb(0xc4b5fd)))) } else { ui.selectable_label(false, k_txt) };
                    if resp.on_hover_text("Previous 1k candle high / mid / low (1kH, 1kM, 1kL)").clicked() {
                        self.k1_lv = !self.k1_lv;
                    }
                }
                if self.tf == "400R" {
                    // 1k status icons (see k1_icons): the ones the X has not cleared yet
                    {
                        let _g = K1_DIS_FILE.lock().unwrap_or_else(|e| e.into_inner());
                        if self.k1_dis_dirty || self.k1_dis_chk.map_or(true, |t| t.elapsed() >= Duration::from_millis(1000)) {
                            self.k1_dis_chk = Some(std::time::Instant::now());
                            let (fts, fm) = k1_dis_read();
                            if self.k1_dis_dirty {
                                let ts = now_ms().max(fts + 1);
                                k1_dis_write(ts, &self.k1_dis);
                                self.k1_dis_ts = ts;
                                self.k1_dis_dirty = false;
                            } else if fts > self.k1_dis_ts {
                                self.k1_dis = fm;
                                self.k1_dis_ts = fts;
                            }
                        }
                    }
                    let shown: Vec<K1Icon> = self.k1_ic_memo.as_ref().map(|m| m.1.clone()).unwrap_or_default().into_iter().filter(|i| self.k1_dis.get(&format!("{}{}", i.kind, if i.high { 'h' } else { 'l' })) != Some(&i.t)).collect();
                    for i in &shown {
                        let (r, resp) = ui.allocate_exact_size(egui::vec2(k1_icon_w(i.kind), 24.0), egui::Sense::hover());
                        k1_icon_paint(ui.painter(), r, i.kind, i.high);
                        resp.on_hover_text(k1_icon_name(i));
                    }
                    if !shown.is_empty() {
                        let (r, resp) = ui.allocate_exact_size(egui::vec2(24.0, 22.0), egui::Sense::click());
                        let hov = resp.hovered();
                        ui.painter().rect_filled(r, 3.0, if hov { hexc(0xffffff, 0.08) } else { Color32::TRANSPARENT });
                        ui.painter().rect_stroke(r, 3.0, Stroke::new(1.0, rgb(0x1a3260)), egui::StrokeKind::Inside);
                        let (c, d) = (r.center(), 4.5f32);
                        let st = Stroke::new(1.6, if hov { Color32::WHITE } else { Color32::from_rgb(150, 165, 195) });
                        ui.painter().line_segment([Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)], st);
                        ui.painter().line_segment([Pos2::new(c.x - d, c.y + d), Pos2::new(c.x + d, c.y - d)], st);
                        if resp.on_hover_text("Clear these icons (new 1k swings show again)").clicked() {
                            for i in &shown {
                                self.k1_dis.insert(format!("{}{}", i.kind, if i.high { 'h' } else { 'l' }), i.t);
                            }
                            self.k1_dis_dirty = true;
                        }
                    }
                }
                if (self.sym == "NQ" || self.sym == "BTC") && (ui.selectable_label(!self.hide_nums, "#").clicked() || self.hk == Some('n')) {
                    self.hide_nums = !self.hide_nums;
                }
                if TRADE_SYMS.contains(&self.sym.as_str()) && self.shared.lock().unwrap().tp_up {
                    let on = self.tp.show;
                    let txt = egui::RichText::new("TRADE").strong().color(if on { Color32::from_rgb(4, 16, 24) } else { Color32::from_rgb(150, 165, 195) });
                    let resp = if on { ui.add(egui::Button::new(txt).fill(Color32::from_rgb(0, 230, 118))) } else { ui.selectable_label(false, txt) };
                    if resp.on_hover_text("Show / hide the trade panel").clicked() {
                        self.tp.show = !self.tp.show;
                    }
                    // panel hidden: keep the account in view beside the button
                    if !self.tp.show {
                        let (acct, fill, fg) = if self.tp.acct.is_empty() { ("no account", rgb(0xff4d4d), Color32::WHITE) } else { (self.tp.acct.as_str(), rgb(0x00d4d4), rgb(0x040d1a)) };
                        ui.add(egui::Button::new(egui::RichText::new(acct).strong().color(fg)).fill(fill).corner_radius(9.0).sense(egui::Sense::hover()));
                        let t = ct_text(ui, "", &contract_pick(&self.sym, &self.tp.ct), rgb(0x00d4d4));
                        ui.label(t); // the contract an order would go to
                        let atm = if self.tp.atm.is_empty() { "no ATM" } else if self.tp.atm == NO_ATM { "No ATM" } else { self.tp.atm.as_str() };
                        ui.label(egui::RichText::new(atm).color(rgb(0xaab9d7))); // and the ATM it would use
                    }
                }
                if self.shared.lock().unwrap().src == "NT" {
                    ui.colored_label(Color32::from_rgb(0, 230, 118), "NT live");
                }
                if changed {
                    self.reload();
                }
                if changed {
                    self.note.clear();
                }
                if self.shared.lock().unwrap().link_state == 2 {
                    ui.separator();
                    ui.colored_label(Color32::from_rgb(255, 191, 0), "futures: first chart isn't sharing NinjaTrader");
                }
                let st = self.shared.lock().unwrap().status.clone();
                let st = if st.is_empty() { self.note.clone() } else { st };
                if !st.is_empty() {
                    ui.separator();
                    ui.colored_label(Color32::from_rgb(255, 191, 0), st);
                }
                });
                });
                self.bar_x = out.state.offset().x;
                let max_x = (out.content_size.x - out.inner_rect.width()).max(0.0);
                self.bar_over = max_x > 2.0 || (over && out.content_size.x + 60.0 + ca_w > avail);
                if over && ui.small_button("›").clicked() {
                    self.bar_x = (self.bar_x + 300.0).min(max_x);
                }
                {
                    let now = std::time::Instant::now();
                    self.link_peers.retain(|_, t| now.duration_since(*t) < Duration::from_secs(6));
                    if self.link_g.is_some() || !self.link_peers.is_empty() {
                        ui.separator();
                        let col = self.link_g.map(|g| LINK_COLORS[g]).map(|(r, g, b)| Color32::from_rgb(r, g, b));
                        let txt = egui::RichText::new("LINK").color(col.unwrap_or(Color32::from_rgb(140, 150, 170)));
                        if ui.selectable_label(col.is_some(), txt).on_hover_text("Link charts: same colour shares the crosshair; the same timeframe also zooms and scrolls together").clicked() {
                            self.link_g = match self.link_g { None => Some(0), Some(g) if g + 1 < LINK_COLORS.len() => Some(g + 1), _ => None };
                            self.link_last = None;
                            self.link_xh = None;
                        }
                    }
                }
            });
        });

        let bg = BG;
        let grid_col = GRID;
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(bg)).show(ui, |ui| {
            let full = ui.available_rect_before_wrap();
            let src_nt = self.shared.lock().unwrap().src == "NT";
            if !self.has_token && !src_nt {
                ui.painter().text(
                    full.center(),
                    Align2::CENTER_CENTER,
                    "No OANDA token received.\nOpen this chart from the GPU button in EDGE (it passes your saved token).",
                    FontId::proportional(16.0),
                    AXIS_TXT,
                );
                return;
            }
            let (resp, painter) = ui.allocate_painter(full.size(), Sense::click_and_drag());
            let ppp = ctx.pixels_per_point();
            let snapc = |v: f32| ((v * ppp).floor() + 0.5) / ppp; // centre of a physical pixel: 1px lines stay crisp
            let hair = 1.0 / ppp;

            let (cs, ds, m5, hb, h4s, ver, stale) = {
                let s = self.shared.lock().unwrap();
                let stale = s.have != s.want; // a button was pressed and the loader has not answered yet
                (if stale { vec![] } else { s.main.clone() }, s.daily.clone(), s.m5.clone(), s.htf.clone(), s.h4.clone(), s.version, stale)
            };
            // ENTRY pane: 2m with INTRADAY on, and only when the feed actually sends volume
            let hid = self.hide_all;
            let entry_on = !hid && self.intraday && self.tf == "2m" && cs.iter().rev().take(200).any(|c| c.v > 0.0);
            // RSI pane: daily / weekly / 1k charts while the FVG button is on, 4h while its RSI button is on; it uses the same bottom pane as ENTRY. HIDE ALL closes both
            let rsi_on = !hid && ((matches!(self.tf.as_str(), "D" | "W" | "1k") && self.show_fvg) || (self.tf == "4h" && self.rsi4)) && cs.len() > 30;
            let pane_on = entry_on || rsi_on;
            let mut rsi_map: Option<(f32, f32, f64, f64)> = None; // the RSI pane's scale, for the crosshair tag
            let entry_h = if pane_on { ((full.height() - AXIS_H) * if rsi_on { 0.27 } else { 0.29 }).round() } else { 0.0 };
            let plot = Rect::from_min_max(full.min, Pos2::new(full.max.x - AXIS_W, full.max.y - AXIS_H - entry_h));
            let mut cs = cs;
            // The view is kept as a bar INDEX. When a different series is swapped in without a view reset (saved candles replaced by NinjaTrader's longer
            // history, the oldest bars trimmed...), that index points at another time: the chart jumped weeks back. Keep the right edge on the same TIME instead
            // (and on the newest bar when it was there). Plain one-bar appends are left alone.
            let ser_sig = (cs.len(), cs.first().map_or(0, |c| c.t), cs.last().map_or(0, |c| c.t));
            if let (Some((pn, pf, _pl, pri, prt)), true) = (self.anch, ver == self.seen_version && !cs.is_empty()) {
                if pn > 0 && (pf != ser_sig.1 || (ser_sig.0 as i64 - pn as i64).abs() > 3) {
                    if pri >= pn as f32 - 1.5 {
                        self.right_idx = (ser_sig.0 - 1) as f32 + (pri - (pn - 1) as f32); // was on the newest bar: stay there
                    } else {
                        let ps = TFS.iter().find(|t| t.0 == self.tf).map(|t| t.2).unwrap_or(300) as f64;
                        let (f, l, k) = (cs[0].t as f64, cs[cs.len() - 1].t as f64, cs.len());
                        self.right_idx = if prt <= f {
                            ((prt - f) / ps) as f32
                        } else if prt >= l {
                            ((k - 1) as f64 + (prt - l) / ps) as f32
                        } else {
                            let i = cs.partition_point(|c| (c.t as f64) <= prt).clamp(1, k - 1);
                            let (a, b) = (cs[i - 1].t as f64, cs[i].t as f64);
                            ((i - 1) as f64 + if b > a { (prt - a) / (b - a) } else { 0.0 }) as f32
                        };
                    }
                }
            }
            // BTC live price: the Coinbase websocket tick is laid over the polled candles (updates the last one, opens the next bar on time)
            if self.sym == "BTC" {
                let start = {
                    let mut s = self.shared.lock().unwrap();
                    let go = !s.btc_ws_started;
                    s.btc_ws_started = true;
                    go
                };
                if start {
                    let (sh, cx) = (self.shared.clone(), ui.ctx().clone());
                    std::thread::spawn(move || btc_ws(sh, cx));
                }
                if self.tf != "400R" && !cs.is_empty() {
                    let (tick, nt) = {
                        let s = self.shared.lock().unwrap();
                        (s.btc_tick, s.src == "NT")
                    };
                    let now_s = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                    let secs0 = TFS.iter().find(|t| t.0 == self.tf).map(|t| t.2).unwrap_or(300);
                    if let (Some((px, ts)), false) = (tick, nt) { // while NinjaTrader feeds BTC its own ticks drive the last bar (futures price, not spot)
                        let n0 = cs.len();
                        let l0 = cs[n0 - 1];
                        if now_s - ts < 120 && ts >= l0.t && ts - l0.t < secs0 * 4 {
                            while ts >= cs[cs.len() - 1].t + secs0 {
                                let l = cs[cs.len() - 1];
                                let t = l.t + secs0;
                                let k = cs.len() - 1;
                                cs[k].done = true;
                                cs.push(Candle { t, e: t + off(t), o: l.c, h: l.c, l: l.c, c: l.c, v: 0.0, done: false });
                            }
                            let k = cs.len() - 1;
                            cs[k].c = px;
                            cs[k].h = cs[k].h.max(px);
                            cs[k].l = cs[k].l.min(px);
                            let pushed = cs.len() - n0;
                            if pushed > 0 && self.right_idx >= n0 as f32 - 1.0 {
                                self.right_idx += pushed as f32; // at the live edge: keep following the newest bar
                            }
                        }
                    }
                }
            }
            // BTC: the EMA-50 lines need Coinbase bars of other timeframes - fetched in the background, refreshed every 5 minutes
            if self.sym == "BTC" {
                let go = {
                    let mut s = self.shared.lock().unwrap();
                    let due = !cs.is_empty() && !ds.is_empty() && !s.btc_ema_busy && s.btc_ema_at.map_or(true, |t| t.elapsed().as_secs() > 300); // after the chart itself has loaded: Coinbase paging is shared and the candles come first
                    if due { s.btc_ema_busy = true; }
                    due
                };
                if go {
                    let (sh, cx) = (self.shared.clone(), ui.ctx().clone());
                    std::thread::spawn(move || {
                        let publish = |m: &HashMap<String, Vec<Candle>>| {
                            sh.lock().unwrap().btc_ema = Arc::new(m.clone());
                            cx.request_repaint();
                        };
                        let mut m: HashMap<String, Vec<Candle>> = HashMap::new();
                        // lines show at once from the bars saved last time, then update as fresh bars arrive grain by grain
                        for sp in BTC_EMAS.iter() {
                            if !m.contains_key(sp.1) {
                                let c = cache_load("BTCEMA", sp.1);
                                if !c.is_empty() { m.insert(sp.1.to_string(), c); }
                            }
                        }
                        if !m.is_empty() { publish(&m); }
                        let mut done: Vec<&str> = vec![];
                        let mut ok = false;
                        for sp in BTC_EMAS.iter() {
                            if done.contains(&sp.1) { continue; }
                            done.push(sp.1);
                            let need = sp.2.min(cb_max_bars(sp.1));
                            let have = m.get(sp.1).cloned().unwrap_or_default();
                            if let Ok(v) = btc_ema_load(sp.1, need, &have) {
                                cache_save("BTCEMA", sp.1, &v);
                                m.insert(sp.1.to_string(), v);
                                ok = true;
                                publish(&m);
                            }
                        }
                        let mut s = sh.lock().unwrap();
                        // a failed fetch retries in ~30 s instead of waiting the full 5 minutes
                        s.btc_ema_at = Some(if ok { std::time::Instant::now() } else { std::time::Instant::now() - Duration::from_secs(270) });
                        s.btc_ema_busy = false;
                    });
                }
            }
            if self.tf == "1k" && self.sym == "NQ" {
                // also before the first bar is on screen: these start the loading (the same switches are set further down for the other charts)
                let mut s = self.shared.lock().unwrap();
                s.k1_want = true;
                s.k1_fast = !src_nt;
            }
            if cs.is_empty() {
                if stale { return; } // plain background for the instant a switch takes, no old candles and no flashing text
                let wait_nt = self.tf == "400R" && self.shared.lock().unwrap().src == "NT";
                painter.text(plot.center(), Align2::CENTER_CENTER, if wait_nt { "waiting for NinjaTrader 400R bars…" } else { "loading…" }, FontId::proportional(16.0), AXIS_TXT);
                return;
            }
            let n = cs.len();
            // INTRADAY mode opens close up on the latest candles, like the web chart (desktop counts), with a ~150px gap for the price tags
            let default_view = |tf: &str, intra: bool, sym: &str| -> (f32, f32) {
                if tf == "400R" {
                    // the web 400R chart's opening view: the last 60 bars plus 8 free slots on the right
                    return ((plot.width() / 68.0).clamp(3.0, 140.0), 9.0);
                }
                if tf == "1k" {
                    return ((plot.width() / 53.0).clamp(3.0, 140.0), 9.0); // the web 1k chart's opening view: the last 45 bars plus 8 free slots
                }
                if intra {
                    let base = match tf { "2m" => 54.0f32, "5m" => 43.0, "30m" => 30.0, "1h" => 32.0, _ => 0.0 }; // exactly the web chart's intraday counts
                    if base > 0.0 {
                        let bars = if sym == "BTC" { (base * 0.7).round() } else { base };
                        let sp = ((plot.width() - 150.0) / bars).clamp(3.0, 140.0);
                        return (sp, 150.0 / sp);
                    }
                }
                // same counts as the web chart on desktop (its bars-per-timeframe x 0.45; BTC x 0.7), ~58px kept free on the right
                let base = match tf { "2m" => 112.0f32, "5m" => 90.0, "30m" => 112.0, "1h" => 135.0, "4h" => 90.0, "8h" => 68.0, "D" => 68.0, "W" => 34.0, _ => 112.0 };
                let bars = if sym == "BTC" { (base * 0.7).round() } else { base };
                let sp = ((plot.width() - 58.0) / bars).clamp(3.0, 140.0);
                (sp, 58.0 / sp)
            };
            let psecs = TFS.iter().find(|t| t.0 == self.tf).map(|t| t.2).unwrap_or(300) as f64;
            // time <-> fractional bar index through this chart's own bars (extrapolated past both ends)
            let t_to_l = |t: f64| -> f64 {
                let (f, l) = (cs[0].t as f64, cs[n - 1].t as f64);
                if t <= f { return (t - f) / psecs; }
                if t >= l { return (n - 1) as f64 + (t - l) / psecs; }
                let i = cs.partition_point(|c| (c.t as f64) <= t).clamp(1, n - 1);
                let (a, b) = (cs[i - 1].t as f64, cs[i].t as f64);
                (i - 1) as f64 + if b > a { (t - a) / (b - a) } else { 0.0 }
            };
            let l_to_t = |l: f64| -> f64 {
                if l <= 0.0 { return cs[0].t as f64 + l * psecs; }
                if l >= (n - 1) as f64 { return cs[n - 1].t as f64 + (l - (n - 1) as f64) * psecs; }
                let i = l.floor() as usize;
                cs[i].t as f64 + (l - i as f64) * (cs[i + 1].t - cs[i].t) as f64
            };
            let mut apply_range = |app: &mut App, from: i64, to: i64| {
                let (lf, lt) = (t_to_l(from as f64), t_to_l(to as f64));
                if app.link_src != app.tf {
                    return; // another timeframe's time span would turn this chart into giant or crushed candles (crosshair stays shared)
                }
                if lt > lf + 0.5 {
                    app.zoom_t = None;
                    app.fling = 0.0;
                    app.spacing = ((plot.width() as f64 / (lt - lf)) as f32).clamp(3.0, 140.0);
                    app.right_idx = lt as f32;
                }
            };
            if ver != self.seen_version {
                self.seen_version = ver;
                self.manual = None;
                self.zoom_t = None;
                self.fling = 0.0;
                let (sp0, gap0) = default_view(&self.tf, self.intraday, &self.sym);
                self.spacing = sp0;
                self.right_idx = (n - 1) as f32 + gap0;
                if let (Some(_), Some((f, t))) = (self.link_g, self.link_last) {
                    apply_range(self, f, t); // reload / timeframe switch keeps the shared view
                }
            }
            // incoming link messages
            let mut got_range: Option<(i64, i64)> = None;
            while let Ok(line) = self.link_rx.try_recv() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                let id = v["id"].as_str().unwrap_or("").to_string();
                if id == self.link_id { continue; }
                match v["t"].as_str().unwrap_or("") {
                    "alive" => { self.link_peers.insert(id, std::time::Instant::now()); }
                    "bye" => { self.link_peers.remove(&id); }
                    t => {
                        if self.link_g.is_none() || v["g"].as_u64().map(|g| g as usize) != self.link_g { continue; }
                        match t {
                            "range" => {
                                let tf = v["tf"].as_str().unwrap_or("");
                                if tf != self.tf { continue; }
                                if let (Some(f), Some(to)) = (v["from"].as_i64(), v["to"].as_i64()) {
                                    got_range = Some((f, to));
                                    self.link_src = tf.to_string();
                                }
                            }
                            "xh" => {
                                if let Some(tm) = v["time"].as_i64() { self.link_xh = Some((tm, v["price"].as_f64().unwrap_or(f64::NAN), std::time::Instant::now())); } // no price: vertical line only
                                self.link_xh_rng = v["rng"].as_bool() == Some(true);
                            }
                            "xhc" => self.link_xh = None,
                            "xhoff" => {
                                self.xh_off = v["off"].as_bool() == Some(true);
                                self.link_xh = None;
                            }
                            "hello" => { self.link_sent = std::time::Instant::now() - Duration::from_secs(1); self.link_last = None; got_range = None; }
                            _ => {}
                        }
                    }
                }
            }
            if let Some((f, t)) = got_range {
                self.link_last = Some((f, t));
                apply_range(self, f, t);
            }
            if self.link_xh.map_or(false, |x| x.2.elapsed() > Duration::from_secs(2)) { self.link_xh = None; }
            {
                // heartbeat so the ⛓ button shows up when another chart window exists
                static LAST_ALIVE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
                let mut la = LAST_ALIVE.lock().unwrap();
                if la.map_or(true, |t| t.elapsed() > Duration::from_secs(2)) {
                    *la = Some(std::time::Instant::now());
                    let _ = self.link_tx.send(format!("{{\"id\":\"{}\",\"t\":\"alive\"}}", self.link_id));
                }
                ctx.request_repaint_after(Duration::from_secs(2));
            }
            let (pre_sp, pre_ri) = (self.spacing, self.right_idx);

            // ── interaction ──
            if resp.drag_started() {
                let o = ctx.input(|i| i.pointer.press_origin());
                let shift = ctx.input(|i| i.modifiers.shift);
                let on_ray = o.and_then(|p| self.ray_hit_geo(p, plot)).filter(|id| self.ray_sel.as_ref() == Some(id) && !self.ray_locked(id)); // an unselected or locked ray pans the chart
                self.drag_mode = if o.map_or(false, |p| p.x > plot.right()) { 2 } else if on_ray.is_some() { 4 } else if shift { 3 } else { 1 };
                self.ray_grab = match (&on_ray, o) {
                    (Some(id), Some(p)) => self.ray_geo.iter().find(|g| &g.0 == id).map_or(0.0, |g| p.x - g.1),
                    _ => 0.0,
                };
                self.ray_was = on_ray.as_ref().and_then(|id| self.ray_get(id));
                self.ray_drag = on_ray;
                self.meas = None;
                self.meas_w = 0.0;
                self.meas_p0 = if self.drag_mode == 3 { o } else { None };
                self.vdrag = 0.0;
                self.fling = 0.0;
                self.zoom_t = None;
            }
            // the measure stays on screen after you let go; a click or Esc clears it
            if resp.drag_stopped() {
                if self.drag_mode == 1 {
                    let v = ctx.input(|i| i.pointer.velocity().x);
                    let f = (-v / self.spacing).clamp(-600.0, 600.0);
                    self.fling = if f.abs() > 3.0 { f } else { 0.0 };
                }
                self.meas_p0 = None;
                if self.drag_mode == 3 {
                    self.drag_mode = 0;
                    if let Some((i0, p0, i1, p1)) = self.meas { if i0 == i1 && p0 == p1 { self.meas = None; } }
                }
            }
            // HIDE ALL box at the top of the price scale: a click only, so dragging the scale from there still works
            if resp.clicked() && ctx.input(|i| i.pointer.interact_pos()).map_or(false, |p| hide_box(plot).expand(3.0).contains(p)) {
                self.hide_set(!self.hide_all);
                ctx.request_repaint();
            }
            // click a ray to select it; click empty space or press Esc to unselect
            let mut ray_click = false;
            if resp.clicked() && self.meas.is_none() {
                if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                    let hit = self.ray_hit_geo(p, plot);
                    ray_click = hit.is_some() || self.ray_sel.is_some();
                    self.ray_sel = hit;
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.ray_sel = None;
            }
            if resp.clicked() && self.meas.is_none() && !ray_click {
                // a plain click on the chart hides / shows the crosshair lines (a double click flips twice = no change)
                if ctx.input(|i| i.pointer.interact_pos()).map_or(false, |p| p.x <= plot.right()) {
                    self.xh_off = !self.xh_off;
                    if let Some(g) = self.link_g {
                        let _ = self.link_tx.send(format!("{{\"id\":\"{}\",\"g\":{},\"t\":\"xhoff\",\"off\":{}}}", self.link_id, g, self.xh_off));
                    }
                }
            }
            if resp.clicked() || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.fling = 0.0;
                self.meas = None;
                self.meas_p0 = None;
            }
            if resp.dragged() && self.drag_mode == 1 {
                self.right_idx -= resp.drag_delta().x / self.spacing;
            }
            if resp.double_clicked() {
                let on_axis = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| p.x > plot.right());
                self.manual = None; // back to auto-fit
                self.zoom_t = None;
                self.fling = 0.0;
                if !on_axis {
                    let (sp0, gap0) = default_view(&self.tf, self.intraday, &self.sym);
                    self.spacing = sp0;
                    self.right_idx = (n - 1) as f32 + gap0;
                }
            }
            {
                let typing = (self.tkt.is_some() || self.ray_menu.is_some()) && ctx.egui_wants_keyboard_input(); // arrow keys move the caret in a text box
                let (mut l, mut r, sh) = ctx.input(|i| (!typing && i.key_pressed(egui::Key::ArrowLeft), !typing && i.key_pressed(egui::Key::ArrowRight), i.modifiers.shift));
                // a selected ray takes the arrows: Up/Down one tick, Left/Right one bar (extended rays let Left/Right pan)
                let (u, d, plain) = ctx.input(|i| (!typing && i.key_pressed(egui::Key::ArrowUp), !typing && i.key_pressed(egui::Key::ArrowDown), !i.modifiers.ctrl && !i.modifiers.alt));
                if plain && (l || r || u || d) && self.ray_drag.is_none() && !ctx.egui_wants_keyboard_input() {
                    let step = tick_size(&self.sym);
                    let sel = self.ray_sel.clone();
                    let was = sel.as_ref().and_then(|id| self.ray_get(id));
                    let mut moved: Option<String> = None;
                    if let Some(ray) = self.rays.map.get_mut(&self.sym).and_then(|list| list.iter_mut().find(|x| !x.lk && sel.as_deref() == Some(x.id.as_str()))) {
                        if u != d {
                            let mut v = ray_shown(ray, self.ray_cfd, self.ray_bas) + if u { step } else { -step };
                            if !self.ray_cfd {
                                v = (v / step).round() * step; // an off-tick ray lands on the tick grid with its first step
                            }
                            ray_set(ray, v, self.ray_cfd, self.ray_gn);
                            moved = Some(ray.id.clone());
                        }
                        if (l || r) && !ray.ext && cs.first().map_or(false, |c| c.t <= ray.t) {
                            // same bar the drawing uses: range bars are stamped at their close, time bars at their open
                            let ib = if self.tf == "400R" { cs.partition_point(|c| c.t < ray.t) } else { cs.partition_point(|c| c.t <= ray.t).saturating_sub(1) }.min(cs.len() - 1);
                            let at = cs[ib].t;
                            let next = if r { cs.get(cs.partition_point(|c| c.t <= at)) } else { cs.partition_point(|c| c.t < at).checked_sub(1).map(|j| &cs[j]) };
                            if let Some(c) = next {
                                let v = ray_shown(ray, self.ray_cfd, self.ray_bas);
                                let hg = if !self.ray_cfd && ray.gt == Some(ray.t) { ray.g } else { None };
                                ray.t = c.t;
                                ray_set(ray, v, self.ray_cfd, self.ray_gn);
                                if hg.is_some() {
                                    ray.g = hg;
                                    ray.gt = Some(ray.t);
                                }
                                moved = Some(ray.id.clone());
                            }
                            l = false;
                            r = false;
                        }
                    }
                    if let Some(id) = moved {
                        self.ray_touch(&id);
                        if let Some(w) = was {
                            self.ray_moved(w, true);
                        }
                    }
                }
                let k = if sh { 5.0 } else { 1.0 };
                if l {
                    self.right_idx -= k;
                }
                if r {
                    self.right_idx += k;
                }
            }
            if self.fling != 0.0 && !resp.dragged() {
                if self.fling.abs() > 0.5 {
                    let dt = ctx.input(|i| i.stable_dt).min(0.05);
                    self.right_idx += self.fling * dt;
                    self.fling *= (-dt * 3.5).exp();
                    ctx.request_repaint();
                } else {
                    self.fling = 0.0;
                }
            }
            let mut axis_scroll = 0.0f32;
            if resp.hovered() {
                // trackpad, like the web chart: swipe sideways pans, swipe up / down zooms, pinch zooms
                let (swipe, scroll, pinch) = ctx.input(|i| (i.smooth_scroll_delta.x, i.smooth_scroll_delta.y, i.zoom_delta()));
                if swipe != 0.0 {
                    self.fling = 0.0;
                    self.right_idx -= swipe * 2.0 / self.spacing; // x2: the web chart's pan speed
                }
                if pinch != 1.0 {
                    let anchor = ctx.input(|i| i.pointer.hover_pos()).map(|p| p.x.min(plot.right())).unwrap_or(plot.right());
                    self.fling = 0.0;
                    let cur = self.zoom_t.map_or(self.spacing, |t| t.0);
                    self.zoom_t = Some(((cur * pinch).clamp(3.0, 140.0), anchor));
                }
                let over_axis = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| p.x > plot.right());
                if scroll != 0.0 && over_axis {
                    axis_scroll = scroll;
                } else if scroll != 0.0 {
                    let anchor = ctx.input(|i| i.pointer.hover_pos()).map(|p| p.x).unwrap_or(plot.right());
                    self.fling = 0.0;
                    let cur = self.zoom_t.map_or(self.spacing, |t| t.0);
                    self.zoom_t = Some(((cur * (scroll * 0.0025).exp()).clamp(3.0, 140.0), anchor));
                }
            }
            // + / - keys: the web chart's zoom step, holding the newest bar in place (the middle of the chart when that bar is off screen)
            if matches!(self.hk, Some('+') | Some('-')) {
                let nx = plot.right() - (self.right_idx - (n - 1) as f32) * self.spacing;
                let anchor = if nx >= plot.left() && nx <= plot.right() { nx } else { plot.center().x };
                let cur = self.zoom_t.map_or(self.spacing, |t| t.0);
                self.fling = 0.0;
                self.zoom_t = Some(((if self.hk == Some('+') { cur / 0.7 } else { cur * 0.7 }).clamp(3.0, 140.0), anchor));
            }
            if let Some((tgt, anchor)) = self.zoom_t {
                let dt = ctx.input(|i| i.stable_dt).min(0.05);
                let k = 1.0 - (-dt * 22.0).exp();
                let idx_at = self.right_idx - (plot.right() - anchor) / self.spacing;
                let ns = self.spacing + (tgt - self.spacing) * k;
                self.spacing = if (tgt - ns).abs() < 0.02 { tgt } else { ns };
                self.right_idx = idx_at + (plot.right() - anchor) / self.spacing;
                if self.spacing == tgt {
                    self.zoom_t = None;
                } else {
                    ctx.request_repaint();
                }
            }
            self.right_idx = self.right_idx.clamp(2.0f32.min((n - 1) as f32), (n - 1) as f32 + (plot.width() / self.spacing - 2.0).max(RIGHT_GAP_BARS)); // keep at least ~2 bars on screen, like the web chart
            self.anch = Some((ser_sig.0, ser_sig.1, ser_sig.2, self.right_idx, l_to_t(self.right_idx as f64)));
            // a view change made HERE (drag, wheel, arrows, double-click) goes out to linked windows
            if let Some(g) = self.link_g {
                if (self.spacing - pre_sp).abs() > 1e-4 || (self.right_idx - pre_ri).abs() > 1e-4 {
                    if got_range.is_none() {
                        let (a, b) = (l_to_t((self.right_idx - plot.width() / self.spacing) as f64) as i64, l_to_t(self.right_idx as f64) as i64);
                        self.link_last = Some((a, b));
                        self.link_src = self.tf.to_string();
                        self.link_sent = std::time::Instant::now();
                        let _ = self.link_tx.send(format!("{{\"id\":\"{}\",\"g\":{},\"t\":\"range\",\"from\":{},\"to\":{},\"tf\":\"{}\"}}", self.link_id, g, a, b, self.link_src));
                    }
                }
            }
            let (sp, ri) = (self.spacing, self.right_idx);
            let x_of = move |i: f32| plot.right() - (ri - i) * sp;
            let first_vis = ((ri - (plot.width() / sp)).floor() as i64 - 1).max(0) as usize;
            let last_vis = ((ri).ceil() as i64 + 1).min(n as i64 - 1).max(0) as usize;

            // ── price range ──
            let vis = &cs[first_vis.min(n - 1)..=last_vis.max(first_vis).min(n - 1)];
            let mut lo = vis.iter().map(|c| c.l).fold(f64::MAX, f64::min);
            let mut hi = vis.iter().map(|c| c.h).fold(f64::MIN, f64::max);
            if !(lo.is_finite() && hi.is_finite()) || hi <= lo {
                lo = cs[n - 1].l - 1.0;
                hi = cs[n - 1].h + 1.0;
            }
            let pad = (hi - lo) * 0.08;
            lo -= pad;
            hi += pad;
            if let Some((ml, mh)) = self.manual {
                lo = ml;
                hi = mh;
            }
            // price scale: drag the axis (or wheel over it) to stretch the range, drag the chart vertically to shift it
            if resp.dragged() {
                let dy = resp.drag_delta().y;
                if self.drag_mode == 2 {
                    let c = (lo + hi) / 2.0;
                    let half = ((hi - lo) / 2.0 * (dy as f64 * 0.006).exp()).max(1e-6);
                    lo = c - half;
                    hi = c + half;
                    self.manual = Some((lo, hi));
                } else if self.drag_mode == 1 && self.manual.is_some() {
                    // price range already stretched (manual): dragging the chart body also moves price, like the web chart; auto-fit still only moves time
                    let k = (hi - lo) / plot.height() as f64;
                    lo += dy as f64 * k;
                    hi += dy as f64 * k;
                    self.manual = Some((lo, hi));
                }
            }
            if self.manual.is_some() {
                let c = (lo + hi) / 2.0;
                let half = ((hi - lo) / 2.0).clamp(1e-4, 1e7);
                lo = c - half;
                hi = c + half;
                self.manual = Some((lo, hi));
            }
            if axis_scroll != 0.0 {
                let c = (lo + hi) / 2.0;
                let half = ((hi - lo) / 2.0 * (-(axis_scroll as f64) * 0.0025).exp()).max(1e-6);
                lo = c - half;
                hi = c + half;
                self.manual = Some((lo, hi));
            }
            let y_of = move |p: f64| plot.bottom() - ((p - lo) / (hi - lo)) as f32 * plot.height();
            let p_of = move |y: f32| lo + ((plot.bottom() - y) / plot.height()) as f64 * (hi - lo);

            // ── grid + price axis ──
            let step = nice_step((hi - lo) / (plot.height() as f64 / 70.0).max(2.0));
            let mut p = (lo / step).ceil() * step;
            let axis_font = FontId::monospace(13.0);
            while p < hi {
                let y = snapc(y_of(p));
                painter.text(Pos2::new(plot.right() + 8.0, y), Align2::LEFT_CENTER, fmt_price(p, step), axis_font.clone(), AXIS_TXT);
                p += step;
            }
            // HIDE ALL box: above the scale's numbers (dimmed while on), below every price tag painted later
            painter.rect(hide_box(plot), 4.0, if hid { hexc(0x232c3a, 0.8) } else { Color32::TRANSPARENT }, Stroke::new(1.0, if hid { rgb(0xe8f0ff) } else { hexc(0x8a99b8, 0.5) }), egui::StrokeKind::Middle);

            // ── time axis ──
            let secs = TFS.iter().find(|t| t.0 == self.tf).map(|t| t.2).unwrap_or(300);
            let every = ((95.0 / sp).ceil() as usize).max(1);
            let mut i = (first_vis / every) * every;
            while i <= last_vis + every {
                if i < n {
                    let x = snapc(x_of(i as f32));
                    if x > plot.left() && x < plot.right() {
                        let d = et(cs[i].t);
                        let label = if secs >= 86400 {
                            format!("{} {}", d.format("%b"), d.day())
                        } else if d.hour() == 0 && d.minute() == 0 {
                            format!("{} {}", d.format("%a"), d.day())
                        } else {
                            d.format("%H:%M").to_string()
                        };
                        if pane_on {
                            painter.line_segment([Pos2::new(x, plot.bottom()), Pos2::new(x, plot.bottom() + entry_h)], Stroke::new(hair, GRID));
                        }
                        painter.text(Pos2::new(x, plot.bottom() + entry_h + 6.0), Align2::CENTER_TOP, label, axis_font.clone(), AXIS_TXT);
                    }
                }
                i += every;
            }
            painter.rect_stroke(plot, 0.0, Stroke::new(hair, grid_col), egui::StrokeKind::Inside);
            if pane_on && first_vis <= last_vis && last_vis < cs.len() {
                let r = Rect::from_min_max(Pos2::new(plot.left(), plot.bottom()), Pos2::new(plot.right(), plot.bottom() + entry_h));
                if rsi_on {
                    let hov = resp
                        .hover_pos()
                        .filter(|p| !self.xh_off && p.x >= plot.left() && p.x <= plot.right() && p.y >= plot.top() && p.y <= plot.bottom() + entry_h)
                        .map(|p| ((ri - (plot.right() - p.x) / sp).round() as i64).clamp(0, cs.len() as i64 - 1) as usize);
                    rsi_map = rsi_paint(&painter, r, &cs, first_vis, last_vis, &|i| x_of(i as f32), hair, AXIS_W, hov, self.px_seen.6.elapsed() > Duration::from_secs(600));
                } else {
                    entry_paint(&painter, r, &cs, first_vis, last_vis, &|i| x_of(i as f32), hair);
                }
                painter.rect_stroke(r, 0.0, Stroke::new(hair, Color32::from_rgb(0x2b, 0x4a, 0x86)), egui::StrokeKind::Inside);
            }
            let clip = painter.with_clip_rect(plot);
            // ray lines are painted into this slot later (see the rays block): right above the grid, so they sit BEHIND every level, line and candle (the web chart's bottom layer); their dots, handles, text and tags stay on top
            let ray_slot = clip.add(egui::Shape::Noop);
            let small = FontId::monospace(10.0);
            let tiny = FontId::monospace(9.0);
            clip.text(plot.center(), Align2::CENTER_CENTER, &self.sym, FontId::monospace(140.0), Color32::from_rgba_unmultiplied(255, 255, 255, 18));

            let align = align_for(&self.sym);
            let utc = self.sym == "BTC"; // BTC: UTC days / weeks / months, like the web chart
            let anchor = if utc { 0 } else { (24 - align) * 3600 };
            let tf = self.tf.as_str();
            let intraday = self.intraday;
            let is_1k = tf == "1k";
            let is_400 = tf == "400R";
            let is_range = is_400 || is_1k; // both follow price, on futures prices

            // ═════════ session lines: YEAR / MONTH / QUARTER / WEEK / ETH ═════════
            let mut marks: Vec<(usize, &str, u32)> = vec![];
            {
                let mut add = |i: usize, l: &'static str, c: u32, m: &mut Vec<(usize, &str, u32)>| {
                    if !m.iter().any(|x| x.0 == i) {
                        m.push((i, l, c));
                    }
                };
                let (mut yb, mut mb, mut qb) = (vec![], vec![], vec![]);
                if tf == "W" {
                    let wq = |e: i64| {
                        let (y, m, _) = ymd(e + anchor + 2 * 86400);
                        y * 4 + m / 3
                    };
                    for i in 1..n {
                        let (a, b) = (wq(gt(&cs[i], utc)), wq(gt(&cs[i - 1], utc)));
                        if a != b {
                            if a.div_euclid(4) != b.div_euclid(4) { yb.push(i) } else { qb.push(i) }
                        }
                    }
                } else {
                    for i in 1..n {
                        let (ya, ma, _) = ymd(gt(&cs[i], utc) + anchor);
                        let (yp, mp, _) = ymd(gt(&cs[i - 1], utc) + anchor);
                        if ma != mp || ya != yp {
                            if (tf == "D" || tf == "8h") && ya != yp {
                                yb.push(i)
                            } else if (tf == "D" || tf == "8h") && ma % 3 == 0 {
                                qb.push(i)
                            } else {
                                mb.push(i)
                            }
                        }
                    }
                }
                for &i in &yb { add(i, "YEAR", 0xe8f0ff, &mut marks); }
                for &i in &mb { add(i, "MONTH", 0xb06aff, &mut marks); }
                for &i in &qb { add(i, "QUARTER", 0xffc83d, &mut marks); }
                if tf != "D" && secs < 604800 {
                    for i in 1..n {
                        if cs[i].t - cs[i - 1].t > 2 * 86400 { add(i, "WEEK", 0x2ec4b6, &mut marks); }
                    }
                }
                // BTC never closes, so there is no weekend gap to break on: WEEK at Monday 00:00 UTC (the web chart's rule)
                if utc && tf != "D" && secs < 604800 {
                    for i in 1..n {
                        if key_of(Per::Week, cs[i].t, 0) != key_of(Per::Week, cs[i - 1].t, 0) { add(i, "WEEK", 0x2ec4b6, &mut marks); }
                    }
                }
                // optional (buttons): D gets a line at the start of each week, W at the start of each month (same colours as the lines above)
                if tf == "D" && self.show_wk_d {
                    for i in 1..n {
                        if key_of(Per::Week, gt(&cs[i], utc), anchor) != key_of(Per::Week, gt(&cs[i - 1], utc), anchor) { add(i, "WEEK", 0x2ec4b6, &mut marks); }
                    }
                }
                if tf == "W" && self.show_mo_w {
                    let mk = |e: i64| {
                        let (y, m, _) = ymd(e + anchor + 2 * 86400);
                        y * 12 + m
                    };
                    for i in 1..n {
                        if mk(gt(&cs[i], utc)) != mk(gt(&cs[i - 1], utc)) { add(i, "MONTH", 0xb06aff, &mut marks); }
                    }
                }
                if secs < 3600 && !utc && FUTURES.contains(&self.sym.as_str()) { // not BTC: its day starts at 00:00 UTC (DAY line), like the web
                    for i in 1..n {
                        let (tod, ptod) = (cs[i].e.rem_euclid(86400), cs[i - 1].e.rem_euclid(86400));
                        if tod >= 18 * 3600 && (ptod < 18 * 3600 || cs[i].e.div_euclid(86400) != cs[i - 1].e.div_euclid(86400)) {
                            add(i, "ETH", 0xffb020, &mut marks);
                        }
                    }
                }
                // BTC, 30m and below: a line at every UTC day start (00:00 UTC), weaker than the lines above
                if utc && secs <= 1800 {
                    for i in 1..n {
                        if cs[i].t.div_euclid(86400) != cs[i - 1].t.div_euclid(86400) { add(i, "DAY", 0x6c8ebf, &mut marks); }
                    }
                }
            }
            if is_1k {
                marks.clear(); // no separator lines on the 1k chart, like the web
            }
            // day groups (trading days; boundary = session anchor)
            let mut dg: Vec<(usize, usize, i64)> = vec![];
            if secs <= 1800 {
                for i in 0..n {
                    let dk = (gt(&cs[i], utc) + anchor).div_euclid(86400);
                    match dg.last_mut() {
                        Some(g) if g.2 == dk => g.1 = i,
                        _ => dg.push((i, i, dk)),
                    }
                }
            }
            let now_dk = dg.last().map(|g| g.2).unwrap_or(0);
            // 30m: shade completed Wednesdays
            if tf == "30m" {
                for g in dg.iter().filter(|g| weekday(g.2) == 3 && g.2 != now_dk) {
                    let (x0, x1) = (x_of(g.0 as f32), x_of(g.1 as f32) + sp);
                    if x1 < plot.left() || x0 > plot.right() {
                        continue;
                    }
                    let (bx0, bx1) = (x0.max(plot.left()), x1.min(plot.right()));
                    clip.rect_filled(Rect::from_min_max(Pos2::new(bx0, plot.top()), Pos2::new(bx1, plot.bottom())), 0.0, hexc(0xffb020, 0.05));
                    let w = x1 - x0;
                    let txt = if w >= 26.0 { "WED" } else if w >= 9.0 { "W" } else { "" };
                    if !txt.is_empty() {
                        clip.text(Pos2::new(bx0 + 4.0, plot.bottom() - 3.0), Align2::LEFT_BOTTOM, txt, tiny.clone(), hexc(0xffb020, 0.9));
                    }
                }
            }
            // top-of-plot label rows: the session labels (WEEK / MONTH ...), the FRD / FGD / INSIDE day labels and the YEST badge all share them, so nothing overlaps
            let mut rows: Vec<Vec<(f32, f32)>> = vec![];
            // Intraday: a boxed badge top-centre telling what YESTERDAY was (FRD / FGD / INSIDE), from the daily candle before the one holding the newest chart candle.
            // Uses UTC days for BTC. Skipped when the daily series is stale (no bar for the newest candle's day).
            let sig_ds = if intraday || secs <= 1800 { sig_days(&cs, &ds, anchor, utc, !is_range, now_ms() / 1000) } else { vec![] };
            let yest_badge: Option<(String, u32, f32)> = if intraday && n > 0 && sig_ds.len() >= 3 {
                let ds = &sig_ds;
                let cur_e = gt(&cs[n - 1], utc);
                let mut di = ds.len() - 1;
                while di > 0 && gt(&ds[di], utc) > cur_e {
                    di -= 1;
                }
                if di >= 2 && key_of(Per::Day, cur_e, anchor) == key_of(Per::Day, gt(&ds[di], utc), anchor) {
                    sig_class(&ds[di - 1], &ds[di - 2]).map(|r| {
                        let (l1, l2) = sig_parts(&r);
                        let txt = match l2 {
                            Some(t2) => match t2.0 {
                                "broke low" => format!("YEST:{} + low", l1.0),
                                "broke high" => format!("YEST:{} + high", l1.0),
                                o => format!("YEST:{} \u{b7} {}", l1.0, o),
                            },
                            None => format!("YEST:{}", l1.0),
                        };
                        let bw = text_w(&painter, &txt, &FontId::monospace(13.0)) + 14.0;
                        (txt, l1.1, bw)
                    })
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((_, _, bw)) = &yest_badge {
                let x0 = plot.center().x - *bw / 2.0; // reserve the top-centre (two rows): the top-left holds the buttons, the top-right the level tags
                rows.push(vec![(x0, x0 + *bw)]);
                rows.push(vec![(x0, x0 + *bw)]);
            }
            // vertical lines + labels
            {
                // the coming lines (faint) go in the empty space ahead of price; not on the 400R chart, whose bars follow price, not time
                let next = if is_range { vec![] } else { next_lines(&cs[n - 1], tf, secs, anchor, &self.sym, self.show_wk_d, self.show_mo_w) };
                let vis_marks: Vec<(f32, &str, u32, bool)> = marks
                    .iter()
                    .map(|m| (m.0 as f32, m.1, m.2, false))
                    .chain(next.iter().map(|m| ((n as i64 - 1 + m.0) as f32, m.1, m.2, true)))
                    .filter_map(|m| {
                        let x = snapc(x_of(m.0));
                        if x < plot.left() || x > plot.right() { None } else { Some((x, m.1, m.2, m.3)) }
                    })
                    .collect();
                for (x, l, c, nx) in &vis_marks {
                    dash_v(&clip, *x, plot.top(), plot.bottom(), 4.0, 4.0, Stroke::new(hair, hexc(*c, if *l == "ETH" { 0.3 } else if *nx { 0.45 } else { 0.6 })));
                }
                let obst: Vec<f32> = vis_marks.iter().filter(|m| m.1 != "ETH").map(|m| m.0).collect();
                for (x, l, c, nx) in vis_marks.iter().filter(|m| m.1 != "ETH") {
                    let mut pick: Option<(String, f32, f32)> = None;
                    for txt in [l.to_string(), l.chars().next().unwrap().to_string()] {
                        let lw = text_w(&painter, &txt, &tiny);
                        for (l0, l1) in [(x + 4.0, x + 4.0 + lw), (x - 4.0 - lw, x - 4.0)] {
                            if pick.is_some() || l0 < plot.left() || l1 > plot.right() {
                                continue;
                            }
                            if obst.iter().any(|ox| ox != x && *ox > l0 - 3.0 && *ox < l1 + 3.0) {
                                continue;
                            }
                            pick = Some((txt.clone(), l0, l1));
                        }
                    }
                    let (txt, l0, l1) = pick.unwrap_or_else(|| (l.chars().next().unwrap().to_string(), x + 4.0, x + 11.0));
                    let mut r = 0;
                    while rows.get(r).map_or(false, |row| row.iter().any(|s| l0 < s.1 + 3.0 && l1 > s.0 - 3.0)) {
                        r += 1;
                    }
                    if rows.len() <= r {
                        rows.push(vec![]);
                    }
                    rows[r].push((l0, l1));
                    clip.text(Pos2::new(l0, plot.top() + 2.0 + r as f32 * 12.0), Align2::LEFT_TOP, txt, tiny.clone(), hexc(*c, if *nx { 0.7 } else { 1.0 }));
                }
            }
            // Quarter numbers (W / D / 8h): 1 - 4 at the top centre of each quarter. Solid green = the quarter closed above its open, solid red = below, grey = equal.
            // The quarter still trading is hollow and follows the live price; it fills in at its last 17:00 ET close. Same rules as the web chart.
            if matches!(tf, "W" | "D" | "8h") && !intraday && n > 0 && !ds.is_empty() {
                let qk = |c: &Candle| quarter_of((gt(c, utc) + anchor + if tf == "W" { 2 * 86400 } else { 0 }).div_euclid(86400));
                let oc = quarter_oc(&ds, anchor, utc);
                let (now_q, last_q) = (quarter_now(now_ms() / 1000, utc), qk(&cs[n - 1]));
                let qf = FontId::monospace(22.0);
                // the O / H / L / C readout and the symbol line sit at the top left: a number that would land on them drops below
                let ow = text_w(&painter, "O 00000.00  H 00000.00  L 00000.00  C 00000.00  +000.00", &FontId::monospace(13.0));
                let tw = text_w(&painter, &format!("{} · {}", self.sym, self.tf), &FontId::proportional(13.0));
                while rows.len() < 4 {
                    rows.push(vec![]);
                }
                for (r, w) in [(0, ow), (1, ow), (2, tw), (3, tw)] {
                    rows[r].push((plot.left(), plot.left() + 10.0 + w));
                }
                let mut i1 = n;
                while i1 > 0 {
                    let q = qk(&cs[i1 - 1]);
                    let i0 = cs[..i1].partition_point(|c| qk(c) < q);
                    let (x0, x1) = (x_of(i0 as f32).max(plot.left()), (x_of((i1 - 1) as f32) + sp / 2.0).min(plot.right()));
                    i1 = i0;
                    if x1 < plot.left() {
                        break; // everything older is off screen too
                    }
                    let Some(&(qo, qc)) = oc.get(&q) else { continue };
                    let txt = (q.rem_euclid(4) + 1).to_string();
                    let w = text_w(&painter, &txt, &qf);
                    if x0 > plot.right() || (x1 - x0 < w + 8.0 && q != last_q) {
                        continue; // off screen or too squeezed to read
                    }
                    let lx = ((x0 + x1 - w) / 2.0).min(plot.right() - w - 2.0);
                    let mut sn = 0usize;
                    while (0..2).any(|k| rows.get(sn + k).map_or(false, |row| row.iter().any(|s| lx < s.1 + 3.0 && lx + w > s.0 - 3.0))) {
                        sn += 1;
                    }
                    for k in 0..2 {
                        while rows.len() <= sn + k {
                            rows.push(vec![]);
                        }
                        rows[sn + k].push((lx, lx + w));
                    }
                    let live = q >= now_q;
                    let c = if q == last_q && (live || tf != "W") { cs[n - 1].c } else { qc }; // weekly: the last bar of a finished quarter can reach into the next one
                    let col = rgb(if c > qo { 0x00e676 } else if c < qo { 0xff4444 } else { 0x8fa3c7 });
                    let p = Pos2::new(lx, plot.top() + 1.0 + sn as f32 * 12.0);
                    // egui has no outlined text: the digit is drawn one point out in every direction, then (hollow) its inside is painted in the background colour
                    for (dx, dy) in [(-1.0, -1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 0.0), (1.0, 0.0), (-1.0, 1.0), (0.0, 1.0), (1.0, 1.0)] {
                        clip.text(p + Vec2::new(dx, dy), Align2::LEFT_TOP, &txt, qf.clone(), col);
                    }
                    clip.text(p, Align2::LEFT_TOP, &txt, qf.clone(), if live { BG } else { col });
                }
            }
            // weekday names for the current week (<=30m)
            if secs <= 1800 && !dg.is_empty() {
                let wk0 = marks.iter().filter(|m| m.1 == "WEEK").map(|m| m.0).max().unwrap_or(0);
                for g in dg.iter().filter(|g| g.1 >= wk0) {
                    let name = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"][weekday(g.2) as usize];
                    if tf == "30m" && name == "WED" && g.2 != now_dk {
                        continue;
                    }
                    let (x0, x1) = (x_of(g.0 as f32), x_of(g.1 as f32));
                    if x1 < plot.left() || x0 > plot.right() || x1 - x0 < 26.0 {
                        continue;
                    }
                    clip.text(Pos2::new(x0.max(plot.left()) + 4.0, plot.bottom() - 3.0), Align2::LEFT_BOTTOM, name, tiny.clone(), hexc(0xffb020, 0.85));
                }
            }
            // 30m and lower (INTRADAY included): FRD / FGD / INSIDE at the top of every finished day (plain text, no tint). Line 1 = the day type, line 2 = "inside" / "broke low" / "broke high".
            // Built from the daily candles; a day still trading gets no label until its session has closed (17:00 ET by the clock, see sig_days).
            if matches!(tf, "2m" | "5m" | "30m") && !dg.is_empty() && sig_ds.len() >= 3 {
                let ds = &sig_ds;
                let mut by_key: HashMap<i64, SigDay> = HashMap::new();
                for i in 1..ds.len() {
                    if !ds[i].done {
                        continue;
                    }
                    if let Some(r) = sig_class(&ds[i], &ds[i - 1]) {
                        by_key.insert(key_of(Per::Day, gt(&ds[i], utc), anchor), r);
                    }
                }
                let f8 = FontId::monospace(11.0);
                let sigf = FontId::monospace(13.0);
                // the O / H / L / C readout and the symbol line sit at the top left: labels that would land on them drop below (space kept even while the readout is hidden, so labels do not jump)
                let ow = text_w(&painter, "O 00000.00  H 00000.00  L 00000.00  C 00000.00  +000.00", &sigf);
                let tw = text_w(&painter, &format!("{} · {}", self.sym, self.tf), &FontId::proportional(13.0));
                while rows.len() < 4 {
                    rows.push(vec![]);
                }
                for (r, w) in [(0, ow), (1, ow), (2, tw), (3, tw)] {
                    rows[r].push((plot.left(), plot.left() + 10.0 + w));
                }
                for g in dg.iter() {
                    let Some(r) = by_key.get(&g.2) else { continue };
                    let (l1, l2) = sig_parts(r);
                    let (x0, x1) = (x_of(g.0 as f32), x_of(g.1 as f32) + sp);
                    if x1 < plot.left() || x0 > plot.right() {
                        continue;
                    }
                    let lx = x0.max(plot.left()) + 4.0;
                    let span = x1 - lx;
                    let w1 = text_w(&painter, l1.0, &sigf);
                    if span < w1 {
                        continue; // too squeezed to read
                    }
                    let mut w2 = 0.0f32;
                    if let Some(t2) = l2 {
                        let w = text_w(&painter, t2.0, &f8);
                        if span >= w {
                            w2 = w;
                        }
                    }
                    let wmax = w1.max(w2);
                    let need = if w2 > 0.0 { 2 } else { 1 };
                    let mut sn = 0usize;
                    while (0..need).any(|k| rows.get(sn + k).map_or(false, |row| row.iter().any(|s| lx < s.1 + 3.0 && lx + wmax > s.0 - 3.0))) {
                        sn += 1;
                    }
                    for k in 0..need {
                        while rows.len() <= sn + k {
                            rows.push(vec![]);
                        }
                        rows[sn + k].push((lx, lx + wmax));
                    }
                    clip.text(Pos2::new(lx, plot.top() + 2.0 + sn as f32 * 12.0), Align2::LEFT_TOP, l1.0, sigf.clone(), rgb(l1.1));
                    if w2 > 0.0 {
                        if let Some(t2) = l2 {
                            clip.text(Pos2::new(lx, plot.top() + 2.0 + (sn + 1) as f32 * 12.0 + 2.0), Align2::LEFT_TOP, t2.0, f8.clone(), rgb(t2.1));
                        }
                    }
                }
            }

            // ═════════ RTH shading (<=30m) ═════════
            let weekday_of = |e: i64| weekday(e.div_euclid(86400));
            // <=30m: the regular trading session (9:30-16:00 ET) as a faint blue band, in place of the old 9:30 line
            if secs <= 1800 {
                let mut run: Option<usize> = None;
                let mut bands: Vec<(usize, usize)> = vec![];
                for i in first_vis..=last_vis.min(n - 1) {
                    let sod = cs[i].e.rem_euclid(86400);
                    let dk = (gt(&cs[i], utc) + anchor).div_euclid(86400);
                    let wed_done = tf == "30m" && weekday(dk) == 3 && dk != now_dk; // completed Wednesdays are amber: just a line at the open there
                    if wed_done && sod == 34200 {
                        dash_v(&clip, snapc(x_of(i as f32) - sp / 2.0), plot.top(), plot.bottom(), 2.0, 4.0, Stroke::new(hair, hexc(0x4aa3ff, 0.9)));
                    }
                    let rth = sod >= 34200 && sod < 57600 && !wed_done && !matches!(weekday_of(cs[i].e), 0 | 6);
                    match (rth, run) {
                        (true, None) => run = Some(i),
                        (false, Some(s0)) => {
                            bands.push((s0, i - 1));
                            run = None;
                        }
                        _ => {}
                    }
                }
                if let Some(s0) = run {
                    bands.push((s0, last_vis.min(n - 1)));
                }
                for (i0, i1) in bands {
                    let (x0, x1) = (x_of(i0 as f32) - sp / 2.0, x_of(i1 as f32) + sp / 2.0);
                    clip.rect_filled(Rect::from_min_max(Pos2::new(x0.max(plot.left()), plot.top()), Pos2::new(x1.min(plot.right()), plot.bottom())), 0.0, hexc(0x4aa3ff, 0.07));
                }
            }
            // 1h: every second trading day gets a faint band, with the weekday name and a dashed line at each day start
            if tf == "1h" {
                let mut days: Vec<(usize, usize, i64)> = vec![];
                for i in 0..n {
                    let dk = (gt(&cs[i], utc) + anchor).div_euclid(86400);
                    match days.last_mut() {
                        Some(g) if g.2 == dk => g.1 = i,
                        _ => days.push((i, i, dk)),
                    }
                }
                for (gi, g) in days.iter().enumerate() {
                    let (x0, x1) = (x_of(g.0 as f32) - sp / 2.0, x_of(g.1 as f32) + sp / 2.0);
                    if x1 < plot.left() || x0 > plot.right() {
                        continue;
                    }
                    if gi % 2 == 1 {
                        clip.rect_filled(Rect::from_min_max(Pos2::new(x0.max(plot.left()), plot.top()), Pos2::new(x1.min(plot.right()), plot.bottom())), 0.0, hexc(0x6b8cff, 0.07));
                    }
                    if gi > 0 && x0 > plot.left() {
                        dash_v(&clip, snapc(x0), plot.top(), plot.bottom(), 4.0, 4.0, Stroke::new(hair, hexc(0xffb020, 0.3)));
                    }
                    if x1 - x0 >= 26.0 {
                        let name = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"][weekday(g.2) as usize];
                        clip.text(Pos2::new(x0.max(plot.left()) + 4.0, plot.bottom() - 3.0), Align2::LEFT_BOTTOM, name, tiny.clone(), hexc(0xffb020, 0.85));
                    }
                }
            }

            // ═════════ HIDE ALL ═════════
            // From here on "clip" / "painter" are painters that draw nothing while HIDE ALL is on. The candles, the 400R timer, the last price, the YEST badge and the orders switch back to the real ones (clip_on / painter_on).
            // Anything new painted in between hides by itself; to keep something on screen, paint it with clip_on / painter_on.
            let (clip_on, painter_on) = (clip.clone(), painter.clone());
            let (mut clip_off, mut painter_off) = (clip.clone(), painter.clone());
            if hid {
                clip_off.set_invisible();
                painter_off.set_invisible();
            }
            let (clip, painter) = (clip_off.clone(), painter_off.clone());
            // ═════════ FVG (3-candle) ═════════
            if self.show_fvg {
                let (zones, done) = fvg(&cs);
                for z in &done {
                    let (x0, x1) = (x_of(z.i0 as f32), x_of(z.i1 as f32));
                    let (y1, y2) = (y_of(z.hi), y_of(z.lo));
                    if x1 < plot.left() || x0 > plot.right() {
                        continue;
                    }
                    let x0 = x0.max(plot.left());
                    clip.rect_filled(Rect::from_min_max(Pos2::new(x0, y1), Pos2::new(x1, y2)), 0.0, hexc(0xb4b2a9, 0.2));
                    let e = Stroke::new(hair, hexc(0xb4b2a9, 0.8));
                    clip.hline(x0..=x1, snapc(y1), e);
                    clip.hline(x0..=x1, snapc(y2), e);
                    clip.vline(snapc(x1), y1..=y2, e);
                }
                for z in &zones {
                    let x0 = x_of(z.i0 as f32);
                    if x0 > plot.right() {
                        continue;
                    }
                    let x0 = x0.max(plot.left());
                    let (y1, y2) = (y_of(z.hi), y_of(z.lo));
                    grad_rect(&clip, Rect::from_min_max(Pos2::new(x0, y1), Pos2::new(plot.right(), y2)), hexc(0xff2bd6, 0.30), hexc(0xff2bd6, 0.05), hexc(0xff2bd6, 0.05), hexc(0xff2bd6, 0.30));
                    let e = Stroke::new(hair, hexc(0xff2bd6, 0.8));
                    clip.hline(x0..=plot.right(), snapc(y1), e);
                    clip.hline(x0..=plot.right(), snapc(y2), e);
                }
            }

            // ═════════ HTF FVG (intraday mode) ═════════
            if intraday && self.show_htf && !hb.is_empty() {
                let tag = format!("{} FVG", HTFS[self.htf_i].0);
                let tfont = FontId::monospace(10.0);
                for z in htf_zones(&hb) {
                    let ci = cs.partition_point(|c| c.e < z.e0);
                    if ci >= n {
                        continue;
                    }
                    let x0 = if ci == 0 && z.e0 < cs[0].e { plot.left() } else { x_of(ci as f32) };
                    if x0 > plot.right() {
                        continue;
                    }
                    let x0 = x0.max(plot.left());
                    let (yt, yb) = (y_of(z.hi0), y_of(z.lo0));
                    grad_rect(&clip, Rect::from_min_max(Pos2::new(x0, yt), Pos2::new(plot.right(), yb)), hexc(0xc8a165, 0.30), hexc(0xc8a165, 0.05), hexc(0xc8a165, 0.05), hexc(0xc8a165, 0.30));
                    let (bt, bb, edge) = if z.up && z.hi < z.hi0 {
                        (Some(yt), Some(y_of(z.hi)), Some(y_of(z.hi)))
                    } else if !z.up && z.lo > z.lo0 {
                        (Some(y_of(z.lo)), Some(yb), Some(y_of(z.lo)))
                    } else {
                        (None, None, None)
                    };
                    if let (Some(bt), Some(bb)) = (bt, bb) {
                        clip.rect_filled(Rect::from_min_max(Pos2::new(x0, bt), Pos2::new(plot.right(), bb)), 0.0, hexc(0x8b9cff, 0.2));
                        if let Some(ed) = edge {
                            clip.hline(x0..=plot.right(), snapc(ed), Stroke::new(hair, hexc(0x8b9cff, 0.9)));
                        }
                    }
                    let o = Stroke::new(hair, hexc(0xc8a165, 0.85));
                    clip.hline(x0..=plot.right(), snapc(yt), o);
                    clip.hline(x0..=plot.right(), snapc(yb), o);
                    let tw = text_w(&painter, &tag, &tfont);
                    let tx = plot.right() - tw - 5.0;
                    let ty = (yt + yb) / 2.0;
                    if tx >= x0 + 4.0 && ty > plot.top() && ty < plot.bottom() {
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 3.0, ty - 7.0), Pos2::new(tx + tw + 3.0, ty + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ty), Align2::LEFT_CENTER, &tag, tfont.clone(), rgb(0xc8a165));
                    }
                }
            }

            // ═════════ OR: opening-range lines (first quarter of the year once complete, quarter, first month of the quarter, month, week), the OR button at the bottom left. Every chart except the 400R; same rules as the web chart ═════════
            // Highlight only on W (first month of the quarter, and YOR over the first quarter), D (month) and 30m (week, not in INTRADAY). Lines run from the first candle of the range to the right edge, behind the candles.
            if self.or_chk.map_or(true, |t| t.elapsed() >= Duration::from_millis(500)) {
                self.or_chk = Some(std::time::Instant::now());
                let _g = OR_FILE.lock().unwrap_or_else(|e| e.into_inner());
                let (ts, on) = or_read(); // pressed on the web, the phone or in another GPU window
                if ts > self.or_ts {
                    (self.or_ts, self.or_on) = (ts, on);
                }
                let _g4 = RSI4_FILE.lock().unwrap_or_else(|e| e.into_inner());
                let (ts, on) = rsi4_read(); // same for the 4h RSI button
                if ts > self.rsi4_ts || (ts == self.rsi4_ts && on != self.rsi4) {
                    (self.rsi4_ts, self.rsi4) = (ts, on);
                    ctx.request_repaint();
                }
            }
            let mut or_rng: [Option<OrRange>; 7] = if self.or_on && !is_range { or_ranges(&or_days(&cs, &ds, anchor, utc, tf == "W")) } else { [None; 7] };
            if tf == "W" {
                or_rng[OR_D] = None; // the first day of the month is not shown on the weekly chart
            }
            // first month of the quarter: QOR and MOR are the same week, so only the quarter line is drawn, tagged Q/MOR
            let or_same = matches!((or_rng[OR_Q], or_rng[OR_M]), (Some(q), Some(m)) if q.a == m.a);
            // the month starts on the first session of this week: MD and WOR are the same candle, so only the MD line is drawn, tagged MD/WOR (the 30m week highlight stays)
            let or_same_d = matches!((or_rng[OR_D], or_rng[OR_W]), (Some(d), Some(w)) if d.a == w.a);
            let or_hide = |k: usize| (or_same && k == OR_M) || (or_same_d && k == OR_W);
            let or_joint = |k: usize| (or_same && k == OR_Q) || (or_same_d && k == OR_D);
            let or_tag = |k: usize, j: usize| match k {
                OR_Q if or_same => ["Q/MORH", "Q/MORL"][j],
                OR_D if or_same_d => ["MD/WORH", "MD/WORL"][j],
                _ => OR_TAG[k][j],
            };
            {
                let dk = |c: &Candle| (gt(c, utc) + anchor).div_euclid(86400);
                let boxed = match tf {
                    "W" => Some(OR_F),
                    "D" => Some(OR_M),
                    "30m" if !intraday => Some(OR_W),
                    _ => None,
                };
                for k in [OR_Y, OR_F, OR_Q, OR_D, OR_M, OR_T, OR_W] {
                    let Some(o) = or_rng[k] else { continue };
                    let yw = if k == OR_Y && tf == "W" { Some(or_y_week(o.a)) } else { None };
                    let a = if let Some(w) = yw { w } else if tf == "W" { (o.a + 3).div_euclid(7) * 7 - 3 } else { o.a }; // weekly bars: the bar holding the first day
                    let i0 = cs.partition_point(|c| dk(c) < a);
                    let i1 = cs.partition_point(|c| dk(c) <= o.b); // one past the last bar of the range
                    if i0 >= n {
                        continue;
                    }
                    // weekly: the box starts at the QUARTER line, not in the split week before it
                    let ib = match or_rng[OR_Q] {
                        Some(q) if k == OR_F && tf == "W" => {
                            let iq = cs.partition_point(|c| dk(c) < (q.a + 3).div_euclid(7) * 7 - 3);
                            if iq > i0 && iq < i1 { iq } else { i0 } // the new quarter candle is already up but its first month is not: keep the old box whole
                        }
                        _ => i0,
                    };
                    if (boxed == Some(k) || yw.is_some()) && i1 > i0 {
                        let (bx0, bx1) = (x_of(ib as f32) - sp / 2.0, x_of((i1 - 1) as f32) + sp / 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(bx0, y_of(o.h)), Pos2::new(bx1, y_of(o.l))), 0.0, hexc(OR_COL[k], 0.22));
                    }
                    if k == OR_T && boxed == Some(OR_W) && i1 > i0 {
                        // 30m: a lighter fill on the part Tuesday added
                        if let Some(w) = or_rng[OR_W] {
                            let (bx0, bx1) = (x_of(i0 as f32) - sp / 2.0, x_of((i1 - 1) as f32) + sp / 2.0);
                            for (j, top, bot) in [(0, o.h, w.h), (1, w.l, o.l)] {
                                if or_side(&or_rng, OR_T, j) {
                                    clip.rect_filled(Rect::from_min_max(Pos2::new(bx0, y_of(top)), Pos2::new(bx1, y_of(bot))), 0.0, hexc(OR_COL[k], 0.12));
                                }
                            }
                        }
                    }
                    if or_hide(k) {
                        continue; // the highlight above stays
                    }
                    let x0 = if dk(&cs[0]) > a { plot.left() } else { x_of(i0 as f32).max(plot.left()) }; // began before the first loaded bar: from the left edge
                    if x0 >= plot.right() {
                        continue;
                    }
                    let st = Stroke::new(((if k == OR_D { 1.0 } else { 2.0 }) * ppp).round().max(1.0) / ppp, rgb(OR_COL[k]));
                    for (j, v) in [o.h, o.l].into_iter().enumerate() {
                        if !or_side(&or_rng, k, j) {
                            continue;
                        }
                        let y = (y_of(v) * ppp).round() / ppp;
                        if y > plot.top() && y < plot.bottom() {
                            if k == OR_F {
                                dash_h(&clip, x0, plot.right(), y, 12.0, 12.0, st);
                            } else if k == OR_D {
                                dash_h(&clip, x0, plot.right(), y, 6.0, 6.0, st);
                            } else if k == OR_T {
                                dash_h(&clip, x0, plot.right(), y, 8.0, 6.0, st);
                            } else {
                                clip.hline(x0..=plot.right(), y, st);
                            }
                        }
                    }
                }
            }

            // ═════════ previous-period levels ═════════
            let last = cs[n - 1];
            let lv_font = FontId::monospace(10.0);
            if intraday {
                let mut lv = intraday_levels(&ds, gt(&last, utc), anchor, utc);
                if self.show_piv_i {
                    lv.extend(intraday_pivots(&ds, &cs, gt(&last, utc), anchor, utc, secs <= 1800));
                    lv.sort_by(|a, b| b.rank.cmp(&a.rank)); // stable: highest timeframe first
                }
                // OR tags share these rows; w = 0: their lines are drawn by the OR block above
                for (k, rank) in [(OR_Y, 5), (OR_Q, 4), (OR_F, 4), (OR_M, 3), (OR_D, 3), (OR_W, 2), (OR_T, 2)] {
                    if or_hide(k) {
                        continue;
                    }
                    if let Some(o) = or_rng[k] {
                        for (j, v) in [o.h, o.l].into_iter().enumerate() {
                            if !or_side(&or_rng, k, j) {
                                continue;
                            }
                            lv.push(Lv { rank, k: or_tag(k, j).to_string(), price: v, col: OR_COL[k], piv: false, w: 0.0 });
                        }
                    }
                }
                for l in &lv {
                    if l.w <= 0.0 {
                        continue;
                    }
                    let y = y_of(l.price);
                    if y > plot.top() && y < plot.bottom() {
                        if l.piv {
                            clip.hline(plot.left()..=plot.right(), snapc(y), Stroke::new(hair * l.w, rgb(l.col)));
                        } else {
                            dash_h(&clip, plot.left(), plot.right(), snapc(y), 6.0, 6.0, Stroke::new(hair, rgb(l.col)));
                        }
                    }
                }
                // tags: same-height levels share a row, side by side at the right edge, highest timeframe leftmost
                let tagh = 14.0f32;
                let mut items: Vec<(f32, usize)> = lv
                    .iter()
                    .enumerate()
                    .filter_map(|(k, l)| {
                        let y = y_of(l.price);
                        if y < plot.top() + tagh / 2.0 || y > plot.bottom() - tagh / 2.0 { None } else { Some((y, k)) }
                    })
                    .collect();
                items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
                let mut rows: Vec<(f32, f32, Vec<usize>)> = vec![];
                for (y, k) in items {
                    if let Some(r) = rows.last_mut() {
                        if y - r.0 < tagh {
                            r.1 += y;
                            r.2.push(k);
                            continue;
                        }
                    }
                    rows.push((y, y, vec![k]));
                }
                let mut prev = -1e9f32;
                let plot_r = plot.right() - 4.0;
                for (_, sum, mut ks) in rows {
                    let mut y = sum / ks.len() as f32;
                    if y < prev + tagh {
                        y = prev + tagh;
                    }
                    prev = y;
                    ks.sort_by(|a, b| lv[*b].rank.cmp(&lv[*a].rank));
                    let ws: Vec<f32> = ks.iter().map(|k| text_w(&painter, &lv[*k].k, &lv_font) + 8.0).collect();
                    let total: f32 = ws.iter().sum::<f32>() + 2.0 * (ws.len() as f32 - 1.0);
                    let mut x = plot_r - total;
                    for (j, k) in ks.iter().enumerate() {
                        let r = Rect::from_min_size(Pos2::new(x, y - tagh / 2.0), Vec2::new(ws[j], tagh));
                        if lv[*k].piv {
                            // pivots: dark plate, coloured outline + text, so they read apart from the filled H / L / C pills
                            pill(&painter, r, rgb(0x040d1a), &lv[*k].k, rgb(lv[*k].col), lv_font.clone());
                            painter.rect_stroke(r, 4.0, Stroke::new(1.0, rgb(lv[*k].col)), egui::StrokeKind::Inside);
                        } else {
                            pill(&painter, r, rgb(lv[*k].col), &lv[*k].k, lum_text(lv[*k].col), lv_font.clone());
                        }
                        x += ws[j] + 2.0;
                    }
                }
            } else {
                // each group set: (period, tag prefix, [close, high, low] colours, line width x, tags [C, H, L], extra shift)
                let silver = (0xb8c4d9u32, 0x00b862u32, 0xff4444u32);
                let mut sets: Vec<(Per, &str, [u32; 3], f32, [&str; 3], i64)> = vec![];
                let std_cols = [silver.0, silver.1, silver.2];
                let alt_cols = [0x8a3ffc, 0xa3e635, 0xff7a59]; // violet close / lime high / coral low
                match tf {
                    "1k" => {} // no previous-period levels
                    "W" => {
                        sets.push((Per::Quarter, "PQ", std_cols, 1.0, ["PQC", "PQH", "PQL"], 2 * 86400));
                        if self.show_py {
                            sets.push((Per::Year, "PY", alt_cols, 2.0, ["PYC", "PYH", "PYL"], 2 * 86400));
                        }
                    }
                    "D" => {
                        sets.push((Per::Month, "PM", std_cols, 1.0, ["PMC", "PMH", "PML"], 0));
                        if self.show_pq {
                            sets.push((Per::Quarter, "PQ", alt_cols, 2.0, ["", "PQH", "PQL"], 0));
                        }
                    }
                    _ if secs >= 3600 => {
                        sets.push((Per::Week, "PW", std_cols, 1.0, ["PWC", "PWH", "PWL"], 0));
                        if tf == "8h" && self.show_pm {
                            sets.push((Per::Month, "PM", alt_cols, 2.0, ["", "PMH", "PML"], 0));
                        }
                    }
                    _ => {
                        sets.push((Per::Day, "PD", std_cols, 1.0, ["PDC", "PDH", "PDL"], 0));
                        if tf == "30m" && self.show_pw {
                            sets.push((Per::Week, "PW", std_cols, 2.0, ["", "PWH", "PWL"], 0));
                        }
                        if is_range {
                            sets.push((Per::Week, "PW", alt_cols, 1.0, ["PWC", "PWH", "PWL"], 0)); // the web 400R chart shows the previous week too: lime high / coral low / violet close, 1px like PD
                        }
                    }
                }
                for (per, _pre, cols, wmul, tags, extra) in sets {
                    // the 400R chart is on futures bars: its previous-day levels come from those bars (the daily series is the CFD, offset by the futures->CFD gap)
                    let rng_src: Vec<Candle>;
                    let src_d: &[Candle] = if is_range {
                        // the first period in the loaded history is only partly there: its high / low would be wrong, so it is left out (like the web chart)
                        let k0 = key_of(per, gt(&cs[0], utc) + extra, anchor);
                        let st = cs.partition_point(|c| key_of(per, gt(c, utc) + extra, anchor) <= k0);
                        rng_src = cs[st..].to_vec();
                        &rng_src
                    } else {
                        &ds
                    };
                    let gs = period_groups(&cs, src_d, per, anchor, extra, utc);
                    for (gi, g) in gs.iter().enumerate() {
                        let last_g = gi + 1 == gs.len();
                        let end = if last_g { g.i1 as f32 } else { gs[gi + 1].i0 as f32 };
                        let (x0, x1) = (x_of(g.i0 as f32), x_of(end));
                        if x1 < plot.left() || x0 > plot.right() {
                            continue;
                        }
                        for (v, col) in [(g.h, cols[1]), (g.l, cols[2]), (g.c, cols[0])] {
                            if !v.is_finite() {
                                continue;
                            }
                            let y = y_of(v);
                            if y > plot.top() && y < plot.bottom() {
                                dash_h(&clip, x0.max(plot.left()), x1.min(plot.right()), snapc(y), 6.0, 6.0, Stroke::new(hair * wmul, rgb(col)));
                            }
                        }
                        if last_g {
                            for (v, col, tag) in [(g.c, cols[0], tags[0]), (g.h, cols[1], tags[1]), (g.l, cols[2], tags[2])] {
                                if tag.is_empty() || !v.is_finite() || v <= lo || v >= hi {
                                    continue;
                                }
                                let y = y_of(v);
                                let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                                pill(&painter, r, rgb(col), &format!("{tag} {}", fmt_price(v, step)), lum_text(col), FontId::monospace(11.0));
                            }
                        }
                    }
                }
            }

            // ═════════ PIV: pivots of the CURRENT day (30m and lower) / month (D) / quarter (W) / week (4h, 1h), from the prior period's high / low / close ═════════
            // P = (H+L+C)/3, R1 = 2P-L, S1 = 2P-H, R2 = P+(H-L), S2 = P-(H-L), R3 = H+2(P-L), S3 = L-2(H-P).
            // Solid lines from the period's first bar out to the right edge (ahead of price). R3 / S3 join once R2 or S2 has traded this period, and stay.
            if self.show_piv && n > 0 && !is_range && !intraday && (matches!(tf, "D" | "W" | "4h" | "1h") || secs <= 1800) {
                let (per, pextra) = match tf {
                    "D" => (Per::Month, 0),
                    "W" => (Per::Quarter, 2 * 86400), // weekly bars: same quarter split as the PQ lines
                    _ if secs <= 1800 => (Per::Day, 0), // 30m and lower: today's pivots from the prior day's H / L / C
                    _ => (Per::Week, 0),
                };
                let gs = period_groups(&cs, &ds, per, anchor, pextra, utc);
                if let Some(g) = gs.last() {
                    if g.h.is_finite() && g.l.is_finite() && g.c.is_finite() && g.h > g.l {
                        let (ph, pl, pc) = (g.h, g.l, g.c);
                        let p = (ph + pl + pc) / 3.0;
                        let (r1, s1, r2, s2) = (2.0 * p - pl, 2.0 * p - ph, p + (ph - pl), p - (ph - pl));
                        let (r3, s3) = (ph + 2.0 * (p - pl), pl - 2.0 * (ph - p));
                        let hit = cs[g.i0..].iter().any(|c| c.h >= r2 || c.l <= s2);
                        let red = 0xff4444u32;
                        let grn = 0x00e676u32;
                        let mut pv: Vec<(&str, f64, u32, f32)> = vec![];
                        if hit {
                            pv.push(("R3", r3, red, 1.0));
                        }
                        pv.push(("R2", r2, red, 1.0));
                        pv.push(("R1", r1, red, 1.0));
                        pv.push(("P", p, 0xcc5500, 2.0)); // burnt orange: not one of the round-number colours
                        pv.push(("S1", s1, grn, 1.0));
                        pv.push(("S2", s2, grn, 1.0));
                        if hit {
                            pv.push(("S3", s3, grn, 1.0));
                        }
                        let x0 = x_of(g.i0 as f32).max(plot.left());
                        for (tag, v, col, wm) in pv {
                            if !v.is_finite() {
                                continue;
                            }
                            let y = y_of(v);
                            if x0 < plot.right() && y > plot.top() && y < plot.bottom() {
                                clip.hline(x0..=plot.right(), snapc(y), Stroke::new(hair * wm, rgb(col)));
                            }
                            if v > lo && v < hi {
                                let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                                pill(&painter, r, rgb(col), &format!("{tag} {}", fmt_price(v, step)), lum_text(col), FontId::monospace(11.0));
                            }
                        }
                    }
                }
            }

            // OR price tags (not in INTRADAY, where they sit in the level rows): pushed down when two would overlap
            if !intraday {
                let mut tags: Vec<(f64, usize, usize)> = vec![];
                for k in 0..OR_TAG.len() {
                    if or_hide(k) {
                        continue;
                    }
                    if let Some(o) = or_rng[k] {
                        tags.extend([(o.h, k, 0), (o.l, k, 1)].into_iter().filter(|t| or_side(&or_rng, k, t.2)));
                    }
                }
                tags.retain(|t| t.0 > lo && t.0 < hi);
                tags.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                let mut prev = f32::MIN;
                for (v, k, j) in tags {
                    let y = y_of(v).max(prev + 18.0);
                    prev = y;
                    let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                    pill(&painter, r, rgb(OR_COL[k]), &format!("{} {}", or_tag(k, j), fmt_price(v, step)), lum_text(OR_COL[k]), FontId::monospace(if or_joint(k) && fmt_price(v, step).len() > 7 { 9.0 } else if fmt_price(v, step).len() > 7 { 10.0 } else { 11.0 }));
                }
            }

            // ═════════ Asia / London high-low (intraday mode): only the current sessions; a line stops at the bar that touches it ═════════
            // Asia 20:00-02:00 ET, London 02:00-08:30 ET. A touched level ends with an X and loses its price tag; an untouched one runs to the right edge.
            // London only shows while it belongs to the current Asia cycle (a new Asia session at 20:00 clears both).
            if intraday && !utc && n > 0 {
                let e_now = cs[n - 1].e.max(m5.last().map_or(0, |b| b.e));
                let src: &[Candle] = if m5.len() > 50 { &m5 } else { &cs };
                let find = |m0: i64, mlen: i64| -> Option<(i64, i64, f64, f64)> { // start / length in minutes after 00:00 ET
                    let day = e_now.div_euclid(86400);
                    for k in 0..5i64 {
                        let st = (day - k) * 86400 + m0 * 60;
                        if st > e_now {
                            continue;
                        }
                        let en = st + mlen * 60;
                        let a = src.partition_point(|b| b.e < st);
                        let z = src.partition_point(|b| b.e < en);
                        if z > a {
                            let hh = src[a..z].iter().fold(f64::MIN, |m, b| m.max(b.h));
                            let ll = src[a..z].iter().fold(f64::MAX, |m, b| m.min(b.l));
                            return Some((st, en, hh, ll));
                        }
                    }
                    None
                };
                let asia = find(20 * 60, 6 * 60);
                let lon = find(2 * 60, 6 * 60 + 30).filter(|l| asia.map_or(true, |a| l.0 >= a.0));
                let mut tags: Vec<(f32, String, u32)> = vec![];
                for (pre, sess, col) in [("A", asia, 0x3d6bffu32), ("L", lon, 0xf472b6u32)] {
                    let Some((st, en, hh, ll)) = sess else { continue };
                    let i0 = cs.partition_point(|b| b.e < st);
                    if i0 >= n {
                        continue;
                    }
                    let forming = e_now < en; // still building: the line follows the live high / low and cannot be touched yet
                    let after = src.partition_point(|b| b.e < en);
                    let eod = en.div_euclid(86400) * 86400 + 17 * 3600; // an untouched level stops at 17:00 ET (end of day), not at the right edge
                    let expired = e_now >= eod;
                    for (is_hi, p) in [(true, hh), (false, ll)] {
                        // the touching bar is found in the finest data (5m), then mapped onto the chart bar that contains it
                        let hit = if forming {
                            None
                        } else {
                            (after..src.len()).take_while(|&j| src[j].e < eod).find(|&j| if is_hi { src[j].h >= p } else { src[j].l <= p }).map(|j| cs.partition_point(|b| b.e <= src[j].e).saturating_sub(1).max(i0))
                        };
                        let end = if hit.is_none() && expired { Some(cs.partition_point(|b| b.e < eod).saturating_sub(1).max(i0)) } else { None };
                        let y = y_of(p);
                        let xs = x_of(i0 as f32) - sp / 2.0;
                        let xe = hit.or(end).map_or(plot.right(), |i| x_of(i as f32));
                        if y > plot.top() && y < plot.bottom() && xe >= plot.left() && xs <= plot.right() {
                            let yl = snapc(y);
                            dash_h(&clip, xs.max(plot.left()), xe.min(plot.right()), yl, 6.0, 6.0, Stroke::new(hair, rgb(col)));
                            if xs >= plot.left() {
                                clip.circle_filled(Pos2::new(xs, yl), 2.5, rgb(col));
                            }
                            if hit.is_some() && xe <= plot.right() {
                                let st2 = Stroke::new(1.5, rgb(col));
                                clip.line_segment([Pos2::new(xe - 4.0, yl - 4.0), Pos2::new(xe + 4.0, yl + 4.0)], st2);
                                clip.line_segment([Pos2::new(xe - 4.0, yl + 4.0), Pos2::new(xe + 4.0, yl - 4.0)], st2);
                            }
                        }
                        if hit.is_none() && end.is_none() && y > plot.top() + 9.0 && y < plot.bottom() - 9.0 {
                            tags.push((y, format!("{}{}", pre, if is_hi { "H" } else { "L" }), col));
                        }
                    }
                }
                tags.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                let mut prev = f32::MIN;
                for (y, txt, col) in tags {
                    let y = if y < prev + 19.0 { prev + 19.0 } else { y };
                    prev = y;
                    let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                    pill(&painter, r, rgb(col), &txt, lum_text(col), FontId::monospace(11.0));
                }
            }

            // ═════════ BTC round numbers (the web chart's levels) ═════════
            // every 5000 amber (1w: 10000, 1m: 20000); 1h and lower add the 2500s in orange; intraday mode draws a line at every level
            // (solid 10000s) plus teal dotted 1250s. Outside intraday mode only the price-axis tags show.
            if self.sym == "BTC" && !self.hide_nums {
                let fine = secs <= 3600;
                let stp: f64 = if secs >= 2_592_000 { 20000.0 } else if secs >= 604_800 { 10000.0 } else if fine { if intraday { 1250.0 } else { 2500.0 } } else { 5000.0 };
                if (hi - lo) / stp < 160.0 {
                    let mut p = (lo / stp).ceil() * stp;
                    while p < hi {
                        if p > 0.0 {
                            let pi = p.round() as i64;
                            let mid = fine && pi % 2500 != 0;
                            let solid = fine && intraday && pi % 10000 == 0;
                            let colr: u32 = if mid { 0x22e5ff } else if fine && pi % 5000 != 0 { 0xff9f1a } else { 0xffbf00 };
                            let y = y_of(p);
                            if intraday {
                                let (yl, st) = (snapc(y), Stroke::new(if solid { 2.0 * hair } else { hair }, rgb(colr)));
                                if solid {
                                    clip.hline(plot.x_range(), yl, st);
                                } else if mid {
                                    dash_h(&clip, plot.left(), plot.right(), yl, 1.0, 3.0, st);
                                } else {
                                    dash_h(&clip, plot.left(), plot.right(), yl, 10.0, 4.0, st);
                                }
                            }
                            let ar = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                            pill(&painter, ar, rgb(colr), &fmt_price(p, step), rgb(0x040d1a), FontId::monospace(11.0));
                        }
                        p += stp;
                    }
                }
            }

            // ═════════ NQ round numbers ═════════
            // INTRADAY and 400R: every 250, switched by "#". The regular numbers (yellow, orange, dim) are on the other charts, also switched by "#"; in INTRADAY the yellow and orange ones show while "#" hides its own, and the dim ones are always on.
            if self.sym == "NQ" {
                if is_1k {
                    // every 1,250, price box only; the 2,500s outlined (same as the web 1k chart)
                    let mut p = (lo / 1250.0).ceil() * 1250.0;
                    while p < hi && !self.hide_nums {
                        let m = (p as i64).rem_euclid(1000);
                        let colr: u32 = if m == 0 { 0xffd24a } else if m == 500 { 0xff9f1a } else { 0x22e5ff };
                        let y = y_of(p);
                        if m == 0 {
                            clip.hline(plot.x_range(), snapc(y), Stroke::new(2.0 * hair, rgb(colr)));
                        } else {
                            let (on, gap) = if m == 500 { (10.0, 4.0) } else { (1.0, 3.0) };
                            dash_h(&clip, plot.left(), plot.right(), snapc(y), on, gap, Stroke::new(hair, rgb(colr)));
                        }
                        let ar = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                        if (p as i64) % 2500 == 0 {
                            painter.rect_filled(ar, 2.0, bg);
                            painter.rect_stroke(ar, 2.0, Stroke::new(hair.max(1.0), rgb(colr)), egui::StrokeKind::Inside);
                            painter.text(ar.center(), Align2::CENTER_CENTER, fmt_price(p, step), FontId::monospace(11.0), rgb(colr));
                        } else {
                            pill(&painter, ar, rgb(colr), &fmt_price(p, step), rgb(0x040d1a), FontId::monospace(11.0));
                        }
                        p += 1250.0;
                    }
                } else if (intraday || is_range) && !self.hide_nums {
                    let mut p = (lo / 250.0).ceil() * 250.0;
                    while p < hi {
                        let m = (p as i64).rem_euclid(1000);
                        let big = (m == 0) as i32;
                        let colr: u32 = if m == 0 { 0xffd24a } else if m == 500 { 0xff9f1a } else { 0x22e5ff };
                        let y = y_of(p);
                        let (yl, st) = (snapc(y), Stroke::new(if big == 1 { 2.0 * hair } else { hair }, rgb(colr)));
                        if m == 0 {
                            clip.hline(plot.x_range(), yl, st);
                        } else if m == 500 {
                            dash_h(&clip, plot.left(), plot.right(), yl, 10.0, 4.0, st);
                        } else {
                            dash_h(&clip, plot.left(), plot.right(), yl, 1.0, 3.0, st);
                        }
                        let title = if m < 100 { format!("0{m}") } else { m.to_string() };
                        let tw = text_w(&painter, &title, &lv_font) + 8.0;
                        let inv = (p as i64) % 1250 == 0; // the regular charts' numbers (25000 / 26250 / 27500 / 28750...): dark fill, coloured text + outline
                        let tr = Rect::from_min_size(Pos2::new(plot.right() - tw - 1.0, y - 8.0), Vec2::new(tw, 16.0));
                        let ar = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                        for (r, txt) in [(tr, title.clone()), (ar, fmt_price(p, step))] {
                            if inv {
                                painter.rect_filled(r, 2.0, bg);
                                painter.rect_stroke(r, 2.0, Stroke::new(hair.max(1.0), rgb(colr)), egui::StrokeKind::Inside);
                                painter.text(r.center(), Align2::CENTER_CENTER, txt, FontId::monospace(11.0), rgb(colr));
                            } else {
                                pill(&painter, r, rgb(colr), &txt, rgb(0x040d1a), FontId::monospace(11.0));
                            }
                        }
                        p += 250.0;
                    }
                } else if !is_range && secs <= 604800 && (intraday || !self.hide_nums) {
                    let mut p = (lo / 2500.0).ceil() * 2500.0;
                    while p < hi {
                        let y = y_of(p);
                        dash_h(&clip, plot.left(), plot.right(), snapc(y), 6.0, 6.0, Stroke::new(hair, rgb(0xffbf00)));
                        let ar = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                        pill(&painter, ar, rgb(0xffbf00), &fmt_price(p, step), rgb(0x040d1a), FontId::monospace(11.0));
                        p += 2500.0;
                    }
                    // Daily and lower: the middle of each 2500 gap (26250 / 28750 / 31250...) in orange, same line style
                    if secs <= 86400 {
                        let mut p = ((lo - 1250.0) / 2500.0).ceil() * 2500.0 + 1250.0;
                        while p < hi {
                            let y = y_of(p);
                            dash_h(&clip, plot.left(), plot.right(), snapc(y), 6.0, 6.0, Stroke::new(hair, rgb(0xff7a1a)));
                            let ar = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                            pill(&painter, ar, rgb(0xff7a1a), &fmt_price(p, step), rgb(0x040d1a), FontId::monospace(11.0));
                            p += 2500.0;
                        }
                    }
                }
                if !is_range && (intraday || !self.hide_nums) {
                    // 8h and lower: the middle between each yellow and orange line (26875 / 28125 / 29375...), dim orange, no price tag.
                    // Dotted here (the web chart uses dashes) because the yellow and orange lines on this chart are already dashed.
                    if secs <= 28800 {
                        let mut p = ((lo - 625.0) / 1250.0).ceil() * 1250.0 + 625.0;
                        while p < hi {
                            dash_h(&clip, plot.left(), plot.right(), snapc(y_of(p)), 1.0, 3.0, Stroke::new(hair, rgb(0xb05c24)));
                            p += 1250.0;
                        }
                    }
                }
            }

            // ═════════ NY open (intraday mode): latest 9:30 candle ═════════
            if intraday {
                let mut oi = None;
                for i in (0..n).rev() {
                    let sod = cs[i].e.rem_euclid(86400);
                    if matches!(weekday_of(cs[i].e), 0 | 6) {
                        continue;
                    }
                    if sod <= 34200 && sod + secs > 34200 {
                        oi = Some((i, sod));
                        break;
                    }
                }
                if let Some((oi, sod)) = oi {
                    let e930 = cs[oi].e - sod + 34200;
                    let px = if sod == 34200 {
                        Some(cs[oi].o)
                    } else {
                        let k = m5.partition_point(|b| b.e < e930);
                        m5.get(k).filter(|b| b.e == e930).map(|b| b.o)
                    };
                    let day_end = cs[oi].e - sod + 64800;
                    let mut ei = oi;
                    while ei + 1 < n && cs[ei + 1].e < day_end {
                        ei += 1;
                    }
                    let live = ei == n - 1 && cs[ei].e + secs <= day_end;
                    let x = x_of(oi as f32);
                    let x1 = if live { plot.right() } else { x_of(ei as f32) + sp };
                    if x >= plot.left() && x <= plot.right() {
                        dash_v(&clip, snapc(x), plot.top(), plot.bottom(), 2.0, 4.0, Stroke::new(hair, hexc(0x4aa3ff, 0.9)));
                    }
                    if let Some(px) = px {
                        let y = y_of(px);
                        if y > plot.top() && y < plot.bottom() && x <= plot.right() && x1 >= plot.left() {
                            dash_h(&clip, x.max(plot.left()), x1.min(plot.right()), snapc(y), 6.0, 4.0, Stroke::new(hair, hexc(0xe8f0ff, 0.9)));
                            clip.text(Pos2::new(x1.min(plot.right()) - 4.0, snapc(y) - 3.0), Align2::RIGHT_BOTTOM, "NY Open", small.clone(), hexc(0xe8f0ff, 0.9));
                        }
                    }
                }
            }

            // ═════════ 400R swings: big = solid lines (NinjaTrader Swing, strength 5), drawn behind the candles ═════════
            let swing_tk = tick_size(&self.sym) * 0.5;
            let (small_h, small_l) = if is_400 {
                let (_, _, ph, pl) = nt_swing(&cs, SMALL_SWING, swing_tk);
                (ph, pl)
            } else {
                (vec![], vec![])
            };
            // 250 pt swings (NQ only): comets always; with EXTEND on their lines stay bright and the ordinary ones fade
            let nq_250 = is_400 && self.sym == "NQ";
            let (stars_250, poss_250, kinds_250) = if nq_250 { nt_250(&cs, swing_tk) } else { (vec![], vec![], vec![]) };
            let mut ends_250: Vec<(f32, Color32, bool)> = vec![]; // running confirmed 250 lines: (y, colour, strength 5) for the planet rings
            if is_1k {
                for (a, b, v, col) in k1_swing_lines(&cs, self.swing_ext, swing_tk) {
                    let (y, x0, x1) = (y_of(v), x_of(a as f32), x_of(b as f32));
                    if y >= plot.top() && y <= plot.bottom() && x1 >= plot.left() && x0 <= plot.right() {
                        clip.hline(x0.max(plot.left())..=x1.min(plot.right()), snapc(y), Stroke::new(2.0, rgb(col)));
                    }
                }
            }
            if is_400 {
                let (hp, lp, ph, pl) = nt_swing(&cs, BIG_SWING, swing_tk);
                let (red, grn) = (rgb(0xff4444), UP_FILL);
                let mut segs: Vec<(usize, usize, f64, bool)> = vec![]; // (from bar, to bar, price, is high)
                if self.swing_ext {
                    // every confirmed swing runs on until a later bar hits its price (or to the right edge)
                    for &i in &ph {
                        let v = cs[i].h;
                        segs.push((i, (i + 1..n).find(|&j| cs[j].h >= v).unwrap_or(usize::MAX), v, true));
                    }
                    for &i in &pl {
                        let v = cs[i].l;
                        segs.push((i, (i + 1..n).find(|&j| cs[j].l <= v).unwrap_or(usize::MAX), v, false));
                    }
                } else {
                    for (a, b, v) in swing_runs(&hp) {
                        segs.push((a, if b + 1 >= n.saturating_sub(1) { usize::MAX } else { b }, v, true));
                    }
                    for (a, b, v) in swing_runs(&lp) {
                        segs.push((a, if b + 1 >= n.saturating_sub(1) { usize::MAX } else { b }, v, false));
                    }
                }
                for (a, b, v, is_high) in segs {
                    let y = y_of(v);
                    if y < plot.top() || y > plot.bottom() {
                        continue;
                    }
                    let x0 = x_of(a as f32);
                    let x1 = if b == usize::MAX { plot.right() } else { x_of(b as f32) };
                    if x1 < plot.left() || x0 > plot.right() {
                        continue;
                    }
                    let col = if is_high { red } else { grn };
                    clip.hline(x0.max(plot.left())..=x1.min(plot.right()), snapc(y), Stroke::new(2.0, col));
                }
            }
            if self.swing_ext {
                for (list, possible) in [(&stars_250, false), (&poss_250, true)] {
                    for (idx, &(i, is_high, v)) in list.iter().enumerate() {
                        let y = y_of(v);
                        if y < plot.top() || y > plot.bottom() {
                            continue;
                        }
                        let hit = (i + 1..n).find(|&j| if is_high { cs[j].h >= v } else { cs[j].l <= v });
                        let col = if is_high { rgb(0xff4444) } else { UP_FILL };
                        let x0 = x_of(i as f32);
                        let x1 = hit.map_or(plot.right(), |j| x_of(j as f32));
                        if x1 < plot.left() || x0 > plot.right() {
                            continue;
                        }
                        let (a, b) = (x0.max(plot.left()), x1.min(plot.right()));
                        clip.hline(a..=b, snapc(y), Stroke::new(2.0, col));
                        if !possible && hit.is_none() {
                            ends_250.push((snapc(y), col, kinds_250[idx] == 2));
                        }
                    }
                }
            }
            // swing dashes. Nova (2-4 bars behind) = light, one circle; Supernova (5+) = dark, two circles; thin dotted while forming (Nebula), dashed once formed.
            // Pressure (1 bar behind, formed only) = thick stub on the wick tip, then a dash-dot line.
            if is_400 {
                let strong = nt_early(&cs, swing_tk, 5);
                let weak = nt_early(&cs, swing_tk, 2);
                let temp = nt_temp(&cs, swing_tk);
                let press = nt_pressure(&cs, swing_tk);
                for is_high in [true, false] {
                    let pick = |t: (Option<usize>, Option<usize>)| if is_high { t.0 } else { t.1 };
                    let price = |i: usize| if is_high { cs[i].h } else { cs[i].l };
                    let light = if is_high { rgb(0xffaaaa) } else { rgb(0x96ffbe) };
                    let dark = if is_high { rgb(0xa33232) } else { rgb(0x0f8a4d) };
                    let mut dashes: Vec<(usize, bool, bool)> = vec![]; // (bar, forming, supernova)
                    if let Some(i) = pick(strong) {
                        dashes.push((i, false, true));
                    } else if let Some(i) = pick(weak) {
                        dashes.push((i, false, false));
                    }
                    if let Some(i) = pick(temp) {
                        let k = nt_behind(&cs, i, is_high, swing_tk);
                        if k >= 2 {
                            dashes.push((i, true, k >= 5));
                        }
                    }
                    for (i, forming, sup) in dashes {
                        let (x0, y) = (x_of(i as f32), y_of(price(i)));
                        if y < plot.top() || y > plot.bottom() || x0 > plot.right() {
                            continue;
                        }
                        let col = if sup { dark } else { light };
                        let (on, off, w) = if forming { (2.0, 4.0, 1.0) } else { (6.0, 4.0, 2.0) };
                        dash_h(&clip, x0.max(plot.left()), plot.right(), snapc(y), on, off, Stroke::new(w, col));
                        clip.circle_stroke(Pos2::new(x0, snapc(y)), 3.0, Stroke::new(1.2, col));
                        if sup {
                            clip.circle_stroke(Pos2::new(x0, snapc(y)), 7.0, Stroke::new(1.2, col));
                        }
                    }
                    if let Some(i) = pick(press) {
                        let (x0, y) = (x_of(i as f32), y_of(price(i)));
                        if y >= plot.top() && y <= plot.bottom() && x0 <= plot.right() {
                            let tail = if is_high { rgb(0xc27095) } else { rgb(0x12a594) };
                            let mut x = (x0 + 34.0).max(plot.left());
                            while x < plot.right() {
                                // dash-dot: 8 on, 3 off, 2 on, 3 off
                                clip.hline(x..=(x + 8.0).min(plot.right()), snapc(y), Stroke::new(2.0, tail));
                                if x + 11.0 < plot.right() {
                                    clip.hline(x + 11.0..=(x + 13.0).min(plot.right()), snapc(y), Stroke::new(2.0, tail));
                                }
                                x += 16.0;
                            }
                            if x0 + 34.0 > plot.left() {
                                clip.hline((x0 - 4.0).max(plot.left())..=(x0 + 34.0).min(plot.right()), snapc(y), Stroke::new(3.5, light));
                            }
                        }
                    }
                }
            }
            // ═════════ candles (all drawn on whole physical pixels) ═════════
            let clip = clip_on.clone(); // stays with HIDE ALL
            let wick_px = ((WICK_PTS * ppp).round() as i32).max(1);
            let bw = {
                let w = ((sp * BODY_RATIO * ppp).floor() as i32).max(1);
                if wick_px % 2 != w % 2 { w + 1 } else { w } // body and wick share a parity so the wick is centred
            };
            let px = |v: i32| v as f32 / ppp;
            let rect_px = |l: i32, t: i32, r: i32, b: i32| Rect::from_min_max(Pos2::new(px(l), px(t)), Pos2::new(px(r), px(b)));
            for i in first_vis..=last_vis.min(n - 1) {
                let c = cs[i];
                let up = c.c >= c.o;
                let (fill, line) = if up { (UP_FILL, UP_LINE) } else { (DN_FILL, DN_LINE) };
                let wick_col = fill;
                let cx = (x_of(i as f32) * ppp).round() as i32;
                let (top, bot) = {
                    let a = (y_of(c.o.max(c.c)) * ppp).round() as i32;
                    let b = (y_of(c.o.min(c.c)) * ppp).round() as i32;
                    (a, b.max(a + 1))
                };
                let (hh, ll) = ((y_of(c.h) * ppp).round() as i32, (y_of(c.l) * ppp).round() as i32);
                let wl = cx - wick_px / 2;
                clip.rect_filled(rect_px(wl, hh, wl + wick_px, ll.max(hh + 1)), 0.0, wick_col);
                let left = cx - bw / 2;
                let right = left + bw;
                let body_h = bot - top;
                if bw <= 2 * wick_px + 1 || body_h <= 2 * wick_px + 1 {
                    clip.rect_filled(rect_px(left, top, right, bot), 0.0, fill);
                } else {
                    clip.rect_filled(rect_px(left, top, right, bot), 0.0, line);
                    clip.rect_filled(rect_px(left + wick_px, top + wick_px, right - wick_px, bot - wick_px), 0.0, fill);
                }
            }

            let clip = clip_off.clone();
            // ═════════ first candle of every 4H / 8H bar (1h and lower): corner brackets round the whole candle. Grey = a new 4H, lime = a new 8H (a 4H start too, only the lime ones are drawn) ═════════
            // Same candles as the web chart's boxes: buckets of the 4h / 8h charts (futures from 18:00 ET, BTC from 00:00 UTC); if the exact candle is missing, the first one traded in that 4H.
            if !is_range && secs <= 3600 {
                let d4 = sp * (14400 / secs) as f32; // from one 4H start to the next: zoomed far out they would run together, so the 4H ones go first, then the 8H
                for i in first_vis..=last_vis.min(n - 1) {
                    let Some(e8) = h4_start(&cs, i, align) else { continue };
                    if d4 * 2.0 < 9.0 || (!e8 && d4 < 9.0) {
                        continue;
                    }
                    let c = cs[i];
                    let lw = ((if e8 { 2.0 } else { 1.0 } * ppp).round() as i32).max(1);
                    let pad = (2.0 * ppp).round() as i32 + lw;
                    let cx = (x_of(i as f32) * ppp).round() as i32;
                    let (l, r) = (cx - bw / 2 - pad, cx - bw / 2 + bw + pad);
                    let (mut t, mut b) = ((y_of(c.h) * ppp).round() as i32 - pad, (y_of(c.l) * ppp).round() as i32 + pad);
                    let min_h = (12.0 * ppp).round() as i32;
                    if b - t < min_h {
                        t = (t + b - min_h) / 2;
                        b = t + min_h;
                    }
                    let leg = ((r - l) as f32 * 0.3).round().clamp(3.0 * ppp, 7.0 * ppp) as i32; // arm length of a corner
                    let col = rgb(if e8 { 0xd7ff5f } else { 0xa8b3c7 });
                    for (y0, y1, v0, v1) in [(t, t + lw, t, t + leg), (b - lw, b, b - leg, b)] {
                        clip.rect_filled(rect_px(l, y0, l + leg, y1), 0.0, col);
                        clip.rect_filled(rect_px(r - leg, y0, r, y1), 0.0, col);
                        clip.rect_filled(rect_px(l, v0, l + lw, v1), 0.0, col);
                        clip.rect_filled(rect_px(r - lw, v0, r, v1), 0.0, col);
                    }
                    // the OPEN side of the body in the same colour (bottom of a green candle, top of a red one): 2px, never past the body
                    let top = (y_of(c.o.max(c.c)) * ppp).round() as i32;
                    let bot = ((y_of(c.o.min(c.c)) * ppp).round() as i32).max(top + 1);
                    let eh = ((2.0 * ppp).round() as i32).clamp(1, bot - top);
                    let (e0, e1) = if c.c >= c.o { (bot - eh, bot) } else { (top, top + eh) };
                    clip.rect_filled(rect_px(cx - bw / 2, e0, cx - bw / 2 + bw, e1), 0.0, col);
                }
            }

            // small swings (strength 2): a star past the wick. Ringed = 5+ bars behind and still holding; glow = it became a Horizon (strength 5)
            if is_1k {
                // strength 5: the galaxy above the high / below the low, once 5 bars have closed after it
                let (_, _, ph, pl) = nt_swing(&cs, BIG_SWING, swing_tk);
                for (list, is_high) in [(&ph, true), (&pl, false)] {
                    for &i in list.iter() {
                        let p = Pos2::new(x_of(i as f32), if is_high { y_of(cs[i].h) - 13.5 } else { y_of(cs[i].l) + 13.5 });
                        if plot.expand(14.0).contains(p) {
                            vortex(&clip, p, 11.0);
                        }
                    }
                }
            }
            if is_400 {
                let (_, _, big_h, big_l) = nt_swing(&cs, BIG_SWING, swing_tk);
                for (list, big, is_high, col, dy) in [(&small_h, &big_h, true, 0xff2a2au32, -11.0f32), (&small_l, &big_l, false, 0x1fe05a, 11.0)] {
                    for &i in list {
                        let p = Pos2::new(x_of(i as f32), y_of(if is_high { cs[i].h } else { cs[i].l }) + dy);
                        let has_comet = stars_250.iter().chain(poss_250.iter()).any(|&(j, h, _)| j == i && h == is_high);
                        if has_comet || !plot.expand(16.0).contains(p) {
                            continue;
                        }
                        match nt_star_kind(&cs, i, is_high, big.binary_search(&i).is_ok(), swing_tk) {
                            2 => {
                                clip.circle_filled(p, 15.0, hexc(col, 0.18));
                                clip.circle_filled(p, 10.0, hexc(col, 0.3));
                                star_shape(&clip, p, 8.0, rgb(col));
                            }
                            kind => {
                                star_shape(&clip, p, 6.0, rgb(col));
                                if kind == 1 {
                                    clip.circle_stroke(p, 10.0, Stroke::new(1.5, rgb(col)));
                                }
                            }
                        }
                    }
                }
            }

            // planet ring at the right end of each running 250 pt line (stepped left when levels sit close together)
            ends_250.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (mut prev_y, mut slot) = (f32::MIN, 0u32);
            for &(y, col, gold) in &ends_250 {
                slot = if y - prev_y < 20.0 { slot + 1 } else { 0 };
                prev_y = y;
                let c = Pos2::new(plot.right() - 16.0 - slot as f32 * 28.0, y);
                clip.circle_filled(c, 8.0, BG);
                star_shape(&clip, c, if gold { 7.5 } else { 6.0 }, if gold { rgb(0xffc400) } else { col });
                let (s, co) = (-0.35f32).sin_cos();
                let ring: Vec<Pos2> = (0..32)
                    .map(|k| {
                        let t = k as f32 / 32.0 * std::f32::consts::TAU;
                        let (ex, ey) = (12.0 * t.cos(), 4.2 * t.sin());
                        Pos2::new(c.x + ex * co - ey * s, c.y + ex * s + ey * co)
                    })
                    .collect();
                clip.add(egui::Shape::closed_line(ring, Stroke::new(1.6, col)));
            }
            for (list, possible) in [(&stars_250, false), (&poss_250, true)] {
                for (idx, &(i, is_high, v)) in list.iter().enumerate() {
                    let p = Pos2::new(x_of(i as f32), y_of(v) + if is_high { -18.0 } else { 18.0 });
                    if plot.expand(70.0).contains(p) {
                        comet_250(&clip, p, is_high, possible, if possible { 0 } else { kinds_250[idx] });
                    }
                }
            }

            let mut ema_tag_ys: Vec<f32> = vec![]; // tag rows already used by the intraday EMA tags (the daily EMA tags step clear of them)
            // The MAs of NQ's 2m - 1h charts: INTRADAY shows the full set on all of them; the MA button shows D 14 / D 31, 4h 21 and the 1k lines, the 5m 20 / 5m 50 only on the 5m chart and the 2m 14 only on 2m.
            let ma_set = self.sym == "NQ" && !is_range && (intraday || (self.show_ma && INTRA_TFS.contains(&tf)));
            // 1kH / 1kM / 1kL on NQ's timeframe charts: INTRADAY and the MA button on 2m - 1h, the VWAP button on 8h / D, the FVG button on W, the RSI button on 4h
            let k1_tf = self.sym == "NQ" && !is_range && (ma_set || ((tf == "D" || tf == "8h") && self.show_vwap_d) || (tf == "W" && self.show_fvg) || (tf == "4h" && self.rsi4));
            {
                let mut s = self.shared.lock().unwrap();
                s.k1_want = ma_set || k1_tf || (is_range && self.sym == "NQ");
                s.k1_fast = is_1k && !src_nt;
            }
            // ═════════ 5m EMA 20 / 50 (NQ, intraday mode; the MA button on the 5m chart) ═════════
            if ma_set && (intraday || tf == "5m") && m5.len() > 50 {
                for (len, tag, col, tcol, dashed) in [(20usize, "5m 20", 0x1d4ed8u32, 0x3b6fe0u32, false), (50, "5m 50", 0xce4b05, 0xee6a1f, true)] {
                    let pts = ema_points(&cs, &m5, len, secs);
                    let line: Vec<Pos2> = pts
                        .iter()
                        .filter(|(i, _)| *i + 1 >= first_vis && *i <= last_vis + 1)
                        .map(|(i, v)| Pos2::new(x_of(*i as f32), y_of(*v)))
                        .collect();
                    if line.len() >= 2 {
                        let st = Stroke::new(2.0, rgb(col));
                        if !dashed {
                            fill_under(&clip, &line, col, plot.bottom());
                        }
                        if dashed {
                            dashed_by_x(&clip, &line, x_of(0.0), 6.0, 4.0, st);
                        } else {
                            clip.add(egui::Shape::line(line.clone(), st));
                        }
                    }
                    if let Some((li, lvv)) = pts.last() {
                        let (lx, ly) = (x_of(*li as f32), y_of(*lvv));
                        if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                            let tw = text_w(&painter, tag, &small);
                            let mut tx = lx + 6.0;
                            if tx + tw > plot.right() - 2.0 {
                                tx = (plot.right() - tw - 2.0).max(plot.left() + 2.0);
                            }
                            clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                            clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), rgb(tcol));
                            ema_tag_ys.push(ly);
                        }
                    }
                }
            }

            // ═════════ 2m EMA 14 (NQ, intraday mode or the MA button, 2m chart only) ═════════
            if ma_set && tf == "2m" && cs.len() > EMA_FAST {
                let closes: Vec<f64> = cs.iter().map(|c| c.c).collect();
                let em = ema_of(&closes, EMA_FAST);
                let line: Vec<Pos2> = (first_vis.saturating_sub(1)..=(last_vis + 1).min(cs.len() - 1))
                    .filter_map(|i| em[i].map(|v| Pos2::new(x_of(i as f32), y_of(v))))
                    .collect();
                if line.len() >= 2 {
                    clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(0xffb020))));
                }
                if let Some(Some(v)) = em.last() {
                    let (lx, ly) = (x_of((cs.len() - 1) as f32), y_of(*v));
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tag = "2m 14";
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), rgb(0xffb020));
                        ema_tag_ys.push(ly);
                    }
                }
            }

            // ═════════ Daily EMA 14 (purple) + 31 (red) on the intraday chart (NQ): the daily chart's lines, smooth, ending on the live daily EMA ═════════
            if ma_set && !ds.is_empty() {
                let mut dtags: Vec<(f32, Color32, &str)> = vec![];
                for (len, col, tag) in [(D_EMA_FAST, 0xa855f7u32, "D 14"), (D_EMA_SLOW, 0xff3b3bu32, "D 31")] {
                    let pts = d_ema_pts(&cs, &ds, len, secs);
                    let line: Vec<Pos2> = pts
                        .iter()
                        .filter(|(i, _)| *i + 1 >= first_vis && *i <= last_vis + 1)
                        .map(|(i, v)| Pos2::new(x_of(*i as f32), y_of(*v)))
                        .collect();
                    if line.len() >= 2 {
                        clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(col))));
                    }
                    if let Some((_, v)) = pts.last() {
                        dtags.push((y_of(*v), rgb(col), tag));
                    }
                }
                dtags.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                for t in dtags.iter_mut() {
                    while ema_tag_ys.iter().any(|y| (y - t.0).abs() < 15.0) {
                        t.0 += 15.0; // step down until the row is free
                    }
                    ema_tag_ys.push(t.0);
                }
                let lx = x_of((cs.len() - 1) as f32);
                for (ly, col, tag) in dtags {
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), col);
                    }
                }
            }

            // ═════════ 4h 21 EMA (hot pink) on the 2m - 1h charts (INTRADAY or the MA button): the 4h chart's line, smooth, ending on the live 4h EMA ═════════
            if ma_set && !h4s.is_empty() {
                let pts = h4_ema_pts(&cs, &h4s, secs);
                let line: Vec<Pos2> = pts.iter().filter(|(i, _)| *i + 1 >= first_vis && *i <= last_vis + 1).map(|(i, v)| Pos2::new(x_of(*i as f32), y_of(*v))).collect();
                if line.len() >= 2 {
                    clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(0xff4fa3))));
                }
                if let Some((_, v)) = pts.last() {
                    let (lx, mut ly) = (x_of((cs.len() - 1) as f32), y_of(*v));
                    while ema_tag_ys.iter().any(|y| (y - ly).abs() < 15.0) {
                        ly += 15.0; // step down until the row is free
                    }
                    ema_tag_ys.push(ly);
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tag = "4h 21";
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), rgb(0xff4fa3));
                    }
                }
            }

            // ═════════ 1k 13 / 1k 50 (NQ: always on the 400R chart; INTRADAY or the MA button on 2m - 1h): like the web 400R chart, a dashed price line from the newest bar forward and a coloured price box on the axis ═════════
            // Futures prices. On CFD candles the stored futures -> CFD gap (the one the rays use, CFD minus futures) is added; none stored yet = not drawn. On NinjaTrader's futures candles no gap.
            // The 400R chart is always on futures bars, so no gap there, and its lines move with the live price.
            if (ma_set || (is_range && self.sym == "NQ")) && !cs.is_empty() {
                let k1 = {
                    let s = self.shared.lock().unwrap();
                    if is_1k { Some((k1_ema(&cs, 13.0), k1_ema(&cs, 50.0))).map(|(a, b)| (a[n - 1], b[n - 1])).map(|(a, b)| ((a * 4.0).round() / 4.0, (b * 4.0).round() / 4.0)) } else if is_range { s.k1f.map(|f| f.at(cs[cs.len() - 1].c)).or(s.k1e) } else { s.k1e }
                };
                let shift: Option<f64> = if src_nt || is_range { Some(0.0) } else { self.rays.bas.get(&self.sym).map(|o| o.0) };
                if let (Some((a, b)), Some(g)) = (k1, shift) {
                    let lx = x_of((cs.len() - 1) as f32).max(plot.left());
                    let lav = rgb(0xc4b5fd);
                    let mut sp: Vec<(f64, u32, u32, Color32)> = vec![(a + g, 0xffffff, if is_1k { 0xffffff } else { 0xc4b5fd }, Color32::BLACK), (b + g, 0x7e22ce, 0x7e22ce, Color32::WHITE)];
                    sp.sort_by(|p, q| p.0.partial_cmp(&q.0).unwrap_or(std::cmp::Ordering::Equal));
                    let y_max = plot.bottom() - if is_range && !(is_1k && pane_on) { 35.0 } else { 9.0 }; // 400R: above the bar timer strip, like the web
                    let mut ys: Vec<f32> = sp.iter().map(|x| y_of(x.0).clamp(plot.top() + 9.0, y_max)).collect();
                    if ys.len() == 2 && ys[0] - ys[1] < 19.0 {
                        if ys[1] + 19.0 <= y_max {
                            ys[0] = ys[1] + 19.0;
                        } else {
                            ys[1] = ys[0] - 19.0;
                        }
                    }
                    if is_1k {
                        // the 1k scale is so tight that these often land on the live price tag (24 high): step to their own side of it, the lower EMA first
                        let ly = y_of(cs[n - 1].c).clamp(plot.top() + 12.0, plot.bottom() - 12.0);
                        for q in 0..ys.len() {
                            let up = sp[q].0 >= cs[n - 1].c;
                            if (ys[q] - ly).abs() < 21.5 {
                                ys[q] = if up { ly - 21.5 } else { ly + 21.5 };
                            }
                        }
                        if ys.len() == 2 && ys[0] - ys[1] < 19.0 {
                            if sp[0].0 >= cs[n - 1].c { ys[1] = ys[0] - 19.0 } else { ys[0] = ys[1] + 19.0 } // both above: the upper one goes up, both below: the lower one goes down
                        }
                    }
                    for (q, (price, boxc, linec, txtc)) in sp.iter().enumerate() {
                        let y = y_of(*price);
                        if y >= plot.top() && y <= plot.bottom() {
                            dashed_by_x(&clip, &[Pos2::new(lx, y), Pos2::new(plot.right(), y)], x_of(0.0), 4.0, 4.0, Stroke::new(1.0, rgb(*linec)));
                        }
                        let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, ys[q] - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                        pill(&painter, r, rgb(*boxc), &fmt_price(*price, step), *txtc, FontId::monospace(11.0));
                        if is_1k {
                            continue; // its own chart: no "1k" tag
                        }
                        let tr = Rect::from_min_size(Pos2::new(plot.right() - 36.0, ys[q] - 8.5), Vec2::new(34.0, 17.0));
                        painter.rect_filled(tr, 0.0, hexc(0x040d1a, 1.0));
                        painter.rect_stroke(tr, 0.0, Stroke::new(1.0, lav), egui::StrokeKind::Inside);
                        painter.text(tr.center(), Align2::CENTER_CENTER, "1k", small.clone(), lav);
                    }
                }
            }

            // ═════════ VWAP (NQ, the MA button or INTRADAY's VWAP button): weekly with +/-2 std bands, session with +/-1 std bands, current week / session only. Same lines as the web chart. ═════════
            if ma_set && (!intraday || self.show_vwap) && !cs.is_empty() {
                let mut vtags: Vec<(f32, Color32, &str)> = vec![];
                let lx = x_of((cs.len() - 1) as f32);
                // (period key, std multiple, [upper, middle, lower] line colours, tag colours, tags, dotted bands)
                let sets: [(fn(i64) -> i64, f64, [u32; 3], [u32; 3], [&str; 3], bool); 2] = [
                    (vwap_week_key, 2.0, [0x801922, 0x8a8f98, 0x1b5e20], [0xc94b57, 0xb4b9c2, 0x3f9a49], ["W +2", "W VWAP", "W -2"], false),
                    (vwap_session_key, 1.0, [0xffffff, 0xffffff, 0xffffff], [0xffffff, 0xffffff, 0xffffff], ["S +1", "S VWAP", "S -1"], true),
                ];
                for (key, mult, lc, tc, tags, dotted) in sets.iter() {
                    let (s0, vals) = vwap_period(&cs, *key);
                    if vals.len() < 2 {
                        continue;
                    }
                    for line_i in [0usize, 2, 1] {
                        // the bands first, the VWAP itself on top
                        let off = match line_i {
                            0 => *mult,
                            2 => -*mult,
                            _ => 0.0,
                        };
                        let lo = first_vis.saturating_sub(1).max(s0);
                        let hi = (last_vis + 1).min(cs.len() - 1);
                        let pos: Vec<Pos2> = if lo <= hi {
                            (lo..=hi)
                                .filter_map(|i| {
                                    let (m, sd) = vals[i - s0];
                                    if m.is_nan() { None } else { Some(Pos2::new(x_of(i as f32), y_of(m + off * sd))) }
                                })
                                .collect()
                        } else {
                            vec![]
                        };
                        if pos.len() >= 2 {
                            let st = Stroke::new(1.0, rgb(lc[line_i]));
                            if *dotted && line_i != 1 {
                                dashed_by_x(&clip, &pos, x_of(0.0), 3.0, 3.0, st);
                            } else {
                                clip.add(egui::Shape::line(pos, st));
                            }
                        }
                        if let Some(&(m, sd)) = vals.last() {
                            if !m.is_nan() {
                                vtags.push((y_of(m + off * sd), rgb(tc[line_i]), tags[line_i]));
                            }
                        }
                    }
                }
                vtags.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                for t in vtags.iter_mut() {
                    while ema_tag_ys.iter().any(|y| (y - t.0).abs() < 15.0) {
                        t.0 += 15.0; // step down until the row is free
                    }
                    ema_tag_ys.push(t.0);
                }
                for (ly, col, tag) in vtags {
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), col);
                    }
                }
            }

            // ═════════ Daily: monthly VWAP (VWAP button). Weekly: quarterly VWAP (with the RSI = FVG button). 8h: monthly, quarterly and weekly (VWAP button). Any symbol with volume. ═════════
            // +/-2 std bands (W / 8h quarterly also +/-1 white dotted), current month / quarter only. The anchor follows the MONTH / QUARTER separator lines (same grouping as above).
            let has_vol = cs.iter().rev().take(30).any(|c| c.v > 0.0);
            self.shared.lock().unwrap().vol_seen = has_vol;
            // ═════════ Daily chart: EMA 14 (blue) + EMA 31 (red) of the daily closes, shown with the VWAP button (V). No volume = no VWAP button: they stay on the FVG button ═════════
            let mut d_tags: Vec<(f32, Color32, &str)> = vec![]; // placed by the monthly VWAP below, together with its own tags
            if tf == "D" && (if has_vol { self.show_vwap_d } else { self.show_fvg }) && !is_range && cs.len() > D_EMA_SLOW {
                let closes: Vec<f64> = cs.iter().map(|c| c.c).collect();
                let mut tags: Vec<(f32, Color32, &str)> = vec![];
                for (len, col, tag) in [(D_EMA_FAST, 0x2f80ffu32, "D 14"), (D_EMA_SLOW, 0xff3b3bu32, "D 31")] {
                    let em = ema_of(&closes, len);
                    let line: Vec<Pos2> = (first_vis.saturating_sub(1)..=(last_vis + 1).min(cs.len() - 1))
                        .filter_map(|i| em[i].map(|v| Pos2::new(x_of(i as f32), y_of(v))))
                        .collect();
                    if line.len() >= 2 {
                        clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(col))));
                    }
                    if let Some(Some(v)) = em.last() {
                        tags.push((y_of(*v), rgb(col), tag));
                    }
                }
                if has_vol {
                    d_tags = std::mem::take(&mut tags);
                }
                // the two lines often sit close together: keep their tags from covering each other
                if tags.len() == 2 && (tags[0].0 - tags[1].0).abs() < 14.0 {
                    let mid = (tags[0].0 + tags[1].0) / 2.0;
                    let sg = if tags[0].0 <= tags[1].0 { -1.0 } else { 1.0 };
                    tags[0].0 = mid + sg * 8.0;
                    tags[1].0 = mid - sg * 8.0;
                }
                let lx = x_of((cs.len() - 1) as f32);
                for (ly, col, tag) in tags {
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), col);
                    }
                }
            }

            if has_vol && !is_range && (((tf == "D" || tf == "8h") && self.show_vwap_d && !intraday) || (tf == "W" && rsi_on)) {
                // (period: 0 month / 1 quarter / 2 week (8h only, blue), mid colour, mid tag colour, dotted +/-2, white +/-1)
                let mut sets: Vec<(u8, u32, u32, bool, bool)> = vec![];
                if tf == "D" {
                    sets.push((0, 0x8a8f98, 0xb4b9c2, false, false));
                } else if tf == "W" {
                    sets.push((1, 0x8a8f98, 0xb4b9c2, false, true));
                } else {
                    sets.push((0, 0x00e5ff, 0x00e5ff, false, false));
                    sets.push((1, 0x8a8f98, 0xb4b9c2, true, true));
                    sets.push((2, 0x2f7bff, 0x2f7bff, true, false));
                }
                let lx = x_of((cs.len() - 1) as f32);
                let mut vtags: Vec<(f32, Color32, String)> = vec![];
                for (period, midc, midtc, dot2, one) in sets {
                    let key = |c: &Candle| -> i64 {
                        if tf == "W" {
                            let (y, m, _) = ymd(gt(c, utc) + anchor + 2 * 86400);
                            y * 4 + m / 3
                        } else if period == 2 {
                            // weekly (8h chart): Sunday 18:00 ET anchor, same as the intraday weekly VWAP (BTC: UTC weeks)
                            ((gt(c, utc) + anchor).div_euclid(86400) - 4).div_euclid(7)
                        } else {
                            let (y, m, _) = ymd(gt(c, utc) + anchor);
                            if period == 1 { y * 4 + m / 3 } else { y * 12 + m }
                        }
                    };
                    let (s0, vals) = vwap_period_by(&cs, &key);
                    if vals.len() < 2 {
                        continue;
                    }
                    let p = match period { 1 => "Q", 2 => "W", _ => "M" };
                    // the weekly bands are blue (the monthly / quarterly ones red / green)
                    let (up_lc, up_tc, lo_lc, lo_tc) = if period == 2 { (0x2f7bff, 0x5b95ff, 0x2f7bff, 0x5b95ff) } else { (0x801922, 0xc94b57, 0x1b5e20, 0x3f9a49) };
                    let mut rows: Vec<(f64, u32, u32, String, bool)> = vec![
                        (2.0, up_lc, up_tc, format!("{p} +2"), dot2),
                        (-2.0, lo_lc, lo_tc, format!("{p} -2"), dot2),
                        (0.0, midc, midtc, format!("{p} VWAP"), false),
                    ];
                    if one {
                        rows.push((1.0, 0xffffff, 0xffffff, format!("{p} +1"), true));
                        rows.push((-1.0, 0xffffff, 0xffffff, format!("{p} -1"), true));
                    }
                    for (off, lc, tc, tag, dotted) in rows {
                        let lo = first_vis.saturating_sub(1).max(s0);
                        let hi = (last_vis + 1).min(cs.len() - 1);
                        let pos: Vec<Pos2> = if lo <= hi {
                            (lo..=hi)
                                .filter_map(|i| {
                                    let (m, sd) = vals[i - s0];
                                    if m.is_nan() { None } else { Some(Pos2::new(x_of(i as f32), y_of(m + off * sd))) }
                                })
                                .collect()
                        } else {
                            vec![]
                        };
                        if pos.len() >= 2 {
                            if dotted {
                                dashed_by_x(&clip, &pos, x_of(0.0), 3.0, 3.0, Stroke::new(1.0, rgb(lc)));
                            } else {
                                clip.add(egui::Shape::line(pos, Stroke::new(1.0, rgb(lc))));
                            }
                        }
                        if let Some(&(m, sd)) = vals.last() {
                            if !m.is_nan() {
                                vtags.push((y_of(m + off * sd), rgb(tc), tag));
                            }
                        }
                    }
                }
                if tf == "D" {
                    vtags.extend(d_tags.drain(..).map(|(y, col, tag)| (y, col, tag.to_string()))); // D 14 / D 31
                    vtags.retain(|t| t.0 >= plot.top() + 8.0 && t.0 <= plot.bottom() - 8.0);
                }
                vtags.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                if tf == "D" {
                    // same spacing as the web chart: 15 px apart in price order, moved back up if the stack runs past the bottom
                    for q in 1..vtags.len() {
                        vtags[q].0 = vtags[q].0.max(vtags[q - 1].0 + 15.0);
                    }
                    let mut lim = plot.bottom() - 8.0;
                    for t in vtags.iter_mut().rev() {
                        t.0 = t.0.min(lim);
                        lim = t.0 - 15.0;
                    }
                } else {
                    for t in vtags.iter_mut() {
                        while ema_tag_ys.iter().any(|y| (y - t.0).abs() < 15.0) {
                            t.0 += 15.0; // step down until the row is free
                        }
                        ema_tag_ys.push(t.0);
                    }
                }
                ema_tag_ys.extend(vtags.iter().map(|t| t.0)); // the 1kH / 1kM / 1kL marks keep clear of these
                for (ly, col, tag) in vtags {
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tw = text_w(&painter, &tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, &tag, small.clone(), col);
                    }
                }
            }

            // ═════════ 4h chart: EMA 21 (hot pink) of the 4h closes, shown with the RSI button, like the web chart. One smooth point per candle, no steps. ═════════
            if tf == "4h" && rsi_on && !is_range && cs.len() > 21 {
                let closes: Vec<f64> = cs.iter().map(|c| c.c).collect();
                let em = ema_of(&closes, 21);
                let line: Vec<Pos2> = (first_vis.saturating_sub(1)..=(last_vis + 1).min(cs.len() - 1)).filter_map(|i| em[i].map(|v| Pos2::new(x_of(i as f32), y_of(v)))).collect();
                if line.len() >= 2 {
                    clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(0xff4fa3))));
                }
                if let Some(Some(v)) = em.last() {
                    let (lx, ly) = (x_of((cs.len() - 1) as f32), y_of(*v));
                    if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                        let tag = "4h 21";
                        let tw = text_w(&painter, tag, &small);
                        let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                        clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                        clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), rgb(0xff4fa3));
                    }
                }
            }

            // ═════════ BTC: EMA 50 of 5m / 1h / 1d / 1w / 8h and the 5m EMA 200 (the web chart's lines) ═════════
            if self.sym == "BTC" && !is_range {
                let ema_src = self.shared.lock().unwrap().btc_ema.clone();
                let (up, dn) = (0x22c55eu32, 0xef4444u32);
                let (mut top_n, mut bot_n) = (0, 0);
                let now_t = cs[n - 1].t;
                let last_px = cs[n - 1].c;
                for (tag, g, _cnt, len, colr, dir, dash, w) in BTC_EMAS.iter() {
                    let Some(src) = ema_src.get(*g) else { continue };
                    let per = gran_secs(g);
                    let mut b = src.clone();
                    if let Some(l) = b.last_mut() {
                        if l.t + per > now_t { l.c = last_px; } // the open bar follows the live price
                    }
                    let pts = btc_ema_pts(&b, *len, &cs, secs, per);
                    if pts.len() < 2 {
                        continue;
                    }
                    let pos: Vec<Pos2> = pts.iter().map(|&(i, v)| Pos2::new(x_of(i as f32), y_of(v))).collect();
                    if *dir {
                        let mut seg = up;
                        for k in 1..pts.len() {
                            if pts[k].1 != pts[k - 1].1 { seg = if pts[k].1 < pts[k - 1].1 { dn } else { up }; }
                            dash_seg(&clip, pos[k - 1], pos[k], Stroke::new(*w, rgb(seg)), *dash);
                        }
                    } else if *dash {
                        dashed_by_x(&clip, &pos, x_of(0.0), 6.0, 4.0, Stroke::new(*w, rgb(*colr)));
                    } else {
                        clip.add(egui::Shape::line(pos.clone(), Stroke::new(*w, rgb(*colr))));
                    }
                    let (li, lv) = *pts.last().unwrap();
                    let mut col = *colr;
                    if *dir {
                        let mut pj = pts.len() - 2;
                        while pj > 0 && pts[pj].1 == lv { pj -= 1; }
                        col = if lv < pts[pj].1 { dn } else { up };
                    }
                    let (lx, mut ly) = (x_of(li as f32), y_of(lv));
                    if per > secs && ly >= plot.top() && ly <= plot.bottom() {
                        dash_h(&clip, plot.left(), plot.right(), ly, 2.0, 3.0, Stroke::new(hair, hexc(col, 0.55)));
                    }
                    let mut txt = tag.to_string();
                    if ly < plot.top() + 8.0 {
                        ly = plot.top() + 8.0 + 14.0 * top_n as f32;
                        top_n += 1;
                        txt = format!("↑{tag}");
                    } else if ly > plot.bottom() - 8.0 {
                        ly = plot.bottom() - 8.0 - 14.0 * bot_n as f32;
                        bot_n += 1;
                        txt = format!("↓{tag}");
                    }
                    let tw = text_w(&painter, &txt, &small);
                    let mut tx = lx + 6.0;
                    if tx + tw > plot.right() - 2.0 {
                        tx = (plot.right() - tw - 2.0).max(plot.left() + 2.0);
                    }
                    clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                    clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, &txt, small.clone(), rgb(col));
                }
            }

            // ═════════ 400R: the 1k status icons are worked out here (shown in the toolbar next frame), only redone when a bar is added or the forming bar moves ═════════
            if is_400 && n > 1 {
                let key = (n, cs[0].t, cs[n - 1].t, cs[n - 1].h.to_bits(), cs[n - 1].l.to_bits(), cs[n - 1].c.to_bits());
                if self.k1_ic_memo.as_ref().map_or(true, |m| m.0 != key) {
                    self.k1_ic_memo = Some((key, k1_icons(&cs)));
                }
            }
            // ═════════ previous 1k candle high / mid / low (lavender): the 400R chart (its 1k button, under the EMAs) and NQ's timeframe charts (k1_tf) ═════════
            // Futures prices: on CFD candles the session gap (the one all NQ rays use) is added (none stored yet = not drawn), none on futures candles.
            let mut k1_lines: Option<(f64, f64, usize, f64)> = None; // high, low, candle where the forming 1k bar opened, gap
            if k1_tf && n > 0 {
                let l = self.shared.lock().unwrap().k1l;
                let gap: Option<f64> = if src_nt { Some(0.0) } else { self.rays.bas.get(RAY_SES).or_else(|| self.rays.bas.get(&self.sym)).map(|o| o.0) };
                if let (Some((h, l, e)), Some(g)) = (l, gap) {
                    k1_lines = Some((h, l, cs.partition_point(|c| c.e <= e).saturating_sub(1), g));
                }
            }
            if is_400 && self.k1_lv && n > 1 {
                let key = (n, cs[0].t, cs[n - 1].t, cs[n - 1].h.to_bits(), cs[n - 1].l.to_bits(), cs[n - 1].c.to_bits());
                if self.k1_memo.as_ref().map_or(true, |m| m.0 != key) {
                    self.k1_memo = Some((key, k1_levels(&cs)));
                }
                k1_lines = self.k1_memo.as_ref().and_then(|m| m.1).map(|(h, l, i)| (h, l, i, 0.0));
            }
            {
                if let Some((kh, kl, ks, kg)) = k1_lines {
                    let lav = rgb(0xc4b5fd);
                    let x0 = x_of(ks as f32).max(plot.left());
                    for (v, letter, pat) in [(kh, "H", &[9.0f32, 3.0, 2.0, 3.0][..]), ((((kh + kl) / 2.0) * 4.0).round() / 4.0, "M", &[2.0f32, 4.0][..]), (kl, "L", &[9.0f32, 3.0, 2.0, 3.0][..])] {
                        let y = y_of(v + kg).round() + 0.5;
                        if y < plot.top() - 24.0 || y > plot.bottom() + 24.0 || x0 >= plot.right() {
                            continue;
                        }
                        let tag_l = x_of((n - 1) as f32) + 4.0;
                        if !is_range && tag_l + 50.0 < plot.right() && ema_tag_ys.iter().any(|t| (t - y).abs() < 8.0) {
                            // the line stops at an MA / VWAP tag and goes on after it
                            if tag_l > x0 {
                                dash_pattern(&clip, x0, tag_l, y, pat, Stroke::new(1.5, lav));
                            }
                            dash_pattern(&clip, (tag_l + 50.0).max(x0), plot.right(), y, pat, Stroke::new(1.5, lav));
                        } else {
                            dash_pattern(&clip, x0, plot.right(), y, pat, Stroke::new(1.5, lav));
                        }
                        let right = plot.right() - 78.0; // no room between the start of the line and the price tags: no label
                        // timeframe charts: when an MA / VWAP tag (they sit just right of the newest candle) is in the way, the mark goes below the line, else to the start of the line
                        let tag_x = x_of((n - 1) as f32) + 4.0;
                        let free = |lx: f32, my: f32| is_range || tag_x > lx + 33.0 || tag_x + 58.0 < lx || !ema_tag_ys.iter().any(|t| (t - my).abs() < 18.0);
                        let spots = [(right, y - 12.0), (right, y + 13.0), (x0 + 3.0, y - 12.0), (x0 + 3.0, y + 13.0)];
                        if right >= x0 {
                            let (lx, my) = spots.into_iter().find(|p| p.0 <= right && free(p.0, p.1)).unwrap_or(spots[0]);
                            vortex(&clip, Pos2::new(lx + 11.0, my), 10.0);
                            clip.text(Pos2::new(lx + 24.0, my), Align2::LEFT_CENTER, letter, FontId::monospace(13.0), lav);
                        }
                    }
                }
            }

            // ═════════ range chart: 28 / 50 EMA of the bar closes (28 orange, 50 green; the 14 is only used for the T / M / B trend) ═════════
            if is_1k {
                // 13 white, 50 purple, drawn from the first bar
                for (len, col) in [(13.0, 0xffffffu32), (50.0, 0x7e22ce)] {
                    let em = k1_ema(&cs, len);
                    let line: Vec<Pos2> = (first_vis.saturating_sub(1)..=(last_vis + 1).min(n - 1)).map(|i| Pos2::new(x_of(i as f32), y_of(em[i]))).collect();
                    if line.len() >= 2 {
                        clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(col))));
                    }
                }
            }
            if is_400 {
                let closes: Vec<f64> = cs.iter().map(|c| c.c).collect();
                for (len, col) in [(EMA_MID, 0xffb020u32), (EMA_SLOW, 0x00ff55)] {
                    let em = ema_of(&closes, len);
                    let line: Vec<Pos2> = (first_vis.saturating_sub(1)..=(last_vis + 1).min(n - 1))
                        .filter_map(|i| em[i].map(|v| Pos2::new(x_of(i as f32), y_of(v))))
                        .collect();
                    if line.len() >= 2 {
                        clip.add(egui::Shape::line(line, Stroke::new(2.0, rgb(col))));
                    }
                    if let Some(Some(v)) = em.last().filter(|_| len == EMA_SLOW) {
                        let (lx, ly) = (x_of((n - 1) as f32), y_of(*v));
                        if ly >= plot.top() + 8.0 && ly <= plot.bottom() - 8.0 {
                            let tag = "💸💲💰🛫";
                            let tw = text_w(&painter, tag, &small);
                            let tx = (lx + 6.0).min(plot.right() - tw - 2.0).max(plot.left() + 2.0);
                            clip.rect_filled(Rect::from_min_max(Pos2::new(tx - 2.0, ly - 7.0), Pos2::new(tx + tw + 2.0, ly + 7.0)), 0.0, hexc(0x040d1a, 0.75));
                            clip.text(Pos2::new(tx, ly), Align2::LEFT_CENTER, tag, small.clone(), rgb(col));
                        }
                    }
                }
                // EMA 8: colour follows the candles crossing it (blue while the bar closes above the EMA 8, dark red below)
                {
                    let e8 = ema_of(&closes, 8);
                    let (g8, r8) = (0x2f80ffu32, 0xc42222u32);
                    let lo = first_vis.saturating_sub(1).max(1);
                    let hi = (last_vis + 1).min(n - 1);
                    for i in lo..=hi {
                        if let (Some(a), Some(b)) = (e8[i - 1], e8[i]) {
                            let col = if cs[i].c >= b { g8 } else { r8 };
                            clip.line_segment([Pos2::new(x_of((i - 1) as f32), y_of(a)), Pos2::new(x_of(i as f32), y_of(b))], Stroke::new(2.0, rgb(col)));
                        }
                    }
                }
                // M / T signals: arrow on the trigger bar (T indigo, M purple), bright when with the 50 EMA trend or an against-trend M with both clues (+ gold dot), dim otherwise;
                // stop lines (dashed, same colour): bright = newest bright T and newest bright M, out to the bar that hit its stop (to the newest bar while open), until the next bright one;
                // dim = newest dim T and newest dim M (a new dim one of the same type replaces it), faded line out to the bar that hit its stop (to the newest bar while open)
                // Any B removes the T / M lines pointing the other way. B line: reversal B only (opposite to the B before), at the far end of its candle, out to the
                // bar that hit it, until the next reversal B; while unhit an opposite bright T / M removes it
                {
                    let sigs = nt_signals(&cs, &ema_of(&closes, EMA_FAST), &ema_of(&closes, EMA_SLOW), swing_tk);
                    let fnt = FontId::monospace(11.0);
                    let brks = nt_breaks(&cs, &ema_of(&closes, EMA_FAST), &ema_of(&closes, EMA_SLOW), swing_tk);
                    let newest = [(true, false), (false, false), (true, true), (false, true)]; // (T?, bright?), dim first so bright draws on top
                    let newest = newest.into_iter().filter_map(|(is_t, br)| sigs.iter().rev().find(|g| g.is_t == is_t && g.br == br));
                    for g in newest.filter(|g| !brks.iter().any(|b| b.d == -g.d && b.i > g.i)) {
                        if n - 1 > g.i {
                            let y = y_of(g.stop);
                            let (xa, xb) = (x_of(g.i as f32).max(plot.left()), x_of(g.end as f32).min(plot.right()));
                            if y >= plot.top() && y <= plot.bottom() && xb > xa {
                                let base = if g.is_t { 0x5a4bffu32 } else { 0xc878ffu32 };
                                dash_h(&clip, xa, xb, y, 6.0, 4.0, Stroke::new(1.0, if g.br { rgb(base) } else { hexc(base, 0.3) }));
                            }
                        }
                    }
                    if let Some(w) = brks.windows(2).rev().find(|w| w[0].d != w[1].d) {
                        let b = &w[1];
                        let long = b.d > 0;
                        let stop = if long { cs[b.i].l - 0.25 } else { cs[b.i].h + 0.25 };
                        let hit = (b.i + 1..n).find(|&j| if long { cs[j].l <= stop } else { cs[j].h >= stop });
                        let dropped = sigs.iter().any(|g| g.br && g.d == -b.d && g.i > b.i && hit.map_or(true, |h| g.i < h));
                        if n - 1 > b.i && !dropped {
                            let y = y_of(stop);
                            let (xa, xb) = (x_of(b.i as f32).max(plot.left()), x_of(hit.unwrap_or(n - 1) as f32).min(plot.right()));
                            if y >= plot.top() && y <= plot.bottom() && xb > xa {
                                dash_h(&clip, xa, xb, y, 6.0, 4.0, Stroke::new(1.0, if b.br { rgb(0xffffff) } else { hexc(0xffffff, 0.3) }));
                            }
                        }
                    }
                    for g in &sigs {
                        if g.i < first_vis || g.i > last_vis.min(n - 1) {
                            continue;
                        }
                        let base = if g.is_t { 0x5a4bffu32 } else { 0xc878ffu32 };
                        let col = if g.br { rgb(base) } else { hexc(base, 0.3) };
                        let x = x_of(g.i as f32);
                        let long = g.d > 0;
                        let (y0, s) = if long { (y_of(cs[g.i].l) + 4.0, 1.0f32) } else { (y_of(cs[g.i].h) - 4.0, -1.0f32) };
                        // arrow: tip at y0 pointing at the bar, head 9 px, stem 8 px
                        clip.add(egui::Shape::convex_polygon(vec![Pos2::new(x, y0), Pos2::new(x - 5.5, y0 + 9.0 * s), Pos2::new(x + 5.5, y0 + 9.0 * s)], col, Stroke::NONE));
                        clip.rect_filled(Rect::from_two_pos(Pos2::new(x - 2.0, y0 + 9.0 * s), Pos2::new(x + 2.0, y0 + 17.0 * s)), 0.0, col);
                        clip.text(Pos2::new(x, y0 + 27.0 * s), Align2::CENTER_CENTER, if g.is_t { "T" } else { "M" }, fnt.clone(), col);
                        if g.cl {
                            clip.circle_filled(Pos2::new(x, y0 + 40.0 * s), 3.5, rgb(0xffd24a)); // gold dot = against-trend M with both clues
                        }
                    }
                    // B signals (white): bright with the 14/50 trend, faded against it; stop line drawn above
                    // (pushed one slot further out when an M or T arrow is already on the same bar)
                    for g in &brks {
                        if g.i < first_vis || g.i > last_vis.min(n - 1) {
                            continue;
                        }
                        let col = if g.br { rgb(0xffffff) } else { hexc(0xffffff, 0.3) };
                        let x = x_of(g.i as f32);
                        let long = g.d > 0;
                        let (y0, s) = if long { (y_of(cs[g.i].l) + 4.0, 1.0f32) } else { (y_of(cs[g.i].h) - 4.0, -1.0f32) };
                        let shift = if sigs.iter().any(|m| m.i == g.i && (m.d > 0) == long) { 46.0 } else { 0.0 };
                        let y0 = y0 + shift * s;
                        clip.add(egui::Shape::convex_polygon(vec![Pos2::new(x, y0), Pos2::new(x - 5.5, y0 + 9.0 * s), Pos2::new(x + 5.5, y0 + 9.0 * s)], col, Stroke::NONE));
                        clip.rect_filled(Rect::from_two_pos(Pos2::new(x - 2.0, y0 + 9.0 * s), Pos2::new(x + 2.0, y0 + 17.0 * s)), 0.0, col);
                        clip.text(Pos2::new(x, y0 + 27.0 * s), Align2::CENTER_CENTER, "B", fnt.clone(), col);
                    }
                }
            }

            // market closed (holiday / weekend / maintenance): no 5m bar has started for 10+ minutes, so the bar timers stop
            let mkt_closed = {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let l = &cs[n - 1];
                if self.px_seen.0 == self.sym && self.px_seen.1 != self.tf {
                    // timeframe switch on the same symbol: the price clock carries over, so the live RSI dot / bar timers stay on at once
                    self.px_seen = (self.sym.clone(), self.tf.clone(), n, l.c, l.h, l.l, self.px_seen.6);
                } else if self.px_seen.0 != self.sym || self.px_seen.1 != self.tf {
                    // just switched symbol: stale until the price actually moves
                    let old = std::time::Instant::now().checked_sub(Duration::from_secs(660)).unwrap_or_else(std::time::Instant::now);
                    self.px_seen = (self.sym.clone(), self.tf.clone(), n, l.c, l.h, l.l, old);
                } else if (self.px_seen.3, self.px_seen.4, self.px_seen.5) != (l.c, l.h, l.l) || (self.px_seen.2 != n) {
                    self.px_seen = (self.sym.clone(), self.tf.clone(), n, l.c, l.h, l.l, std::time::Instant::now());
                }
                m5.last().map_or(false, |b| now - b.t > 600) || self.px_seen.6.elapsed() > Duration::from_secs(600)
            };
            let (clip, painter) = (clip_on.clone(), painter_on.clone()); // stays with HIDE ALL: timer, last price, YEST badge
            // ═════════ 400R: how long the forming bar has been open (hh:mm:ss), bottom right ═════════
            if is_1k {
                self.k1_meter(&painter, plot, entry_h, &cs[n - 1]);
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            }
            if is_400 && !mkt_closed && !cs.is_empty() {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let d = (now - cs[cs.len() - 1].t).max(0);
                let txt = format!("{:02}:{:02}:{:02}", d / 3600, (d % 3600) / 60, d % 60);
                let big = FontId::monospace(14.0);
                let tw = text_w(&painter, &txt, &big);
                let (rx, by) = (plot.right() - 8.0, plot.bottom() - 8.0);
                // how much of the 400-tick range the forming bar has filled: a fill bar and percent (left of the timer)
                let done_t = (((cs[cs.len() - 1].h - cs[cs.len() - 1].l) / tick_size(&self.sym)).round()).clamp(0.0, RANGE_TICKS) as i32;
                let pct = (done_t as f64 / RANGE_TICKS * 100.0).round() as i32;
                let small13 = FontId::monospace(13.0);
                let t_pct = format!("{}%", pct);
                let (w_pct, bar_w, gap) = (text_w(&painter, &t_pct, &small13), 90.0, 8.0);
                let sep_w = 1.0;
                let total = bar_w + gap + w_pct + gap + sep_w + gap + tw;
                let lx = rx - total;
                clip.rect_filled(Rect::from_min_max(Pos2::new(lx - 6.0, by - 19.0), Pos2::new(rx + 4.0, by + 3.0)), 0.0, hexc(0x040d1a, 0.75));
                let cy = by - 8.0;
                let mut x = lx;
                let bar = Rect::from_min_size(Pos2::new(x, cy - 4.0), Vec2::new(bar_w, 8.0));
                clip.rect_filled(bar, 0.0, rgb(0x12233a));
                clip.rect_filled(Rect::from_min_size(bar.min, Vec2::new(bar_w * (done_t as f32 / RANGE_TICKS as f32), 8.0)), 0.0, rgb(0x3b82f6));
                // white tick = price inside the bar: left end of the blue is the bar's low, right end its high (same as the web chart)
                let lb = &cs[cs.len() - 1];
                let used = bar_w * (done_t as f32 / RANGE_TICKS as f32);
                let at = (bar_w * ((lb.c - lb.l) / tick_size(&self.sym) / RANGE_TICKS) as f32).clamp(0.0, used);
                clip.rect_filled(Rect::from_min_size(Pos2::new(bar.left() + (at - 1.0).clamp(0.0, bar_w - 2.0), cy - 7.0), Vec2::new(2.0, 14.0)), 0.0, Color32::WHITE);
                x += bar_w + gap;
                clip.text(Pos2::new(x, cy), Align2::LEFT_CENTER, t_pct, small13, rgb(0x00e676));
                x += w_pct + gap;
                clip.line_segment([Pos2::new(x, by - 15.0), Pos2::new(x, by - 1.0)], Stroke::new(1.0, rgb(0x2a3d57)));
                clip.text(Pos2::new(rx, by), Align2::RIGHT_BOTTOM, txt, big, rgb(0x00e5ff));
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            }

            // ═════════ last price ═════════
            let ly = snapc(y_of(last.c));
            let lcol = if last.c >= last.o { UP_FILL } else { DN_FILL };
            if ly > plot.top() && ly < plot.bottom() {
                dash_h(&clip, plot.left(), plot.right(), ly, 2.0, 3.0, Stroke::new(hair, lcol));
            }
            // price tag with the bar countdown underneath (as on the web chart)
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
            let remain = (last.t + secs - now).max(0);
            let cd = if secs > 86400 {
                format!("{}d:{}h", remain / 86400, (remain % 86400) / 3600)
            } else if secs >= 14400 {
                format!("{:02}:{:02}:{:02}", remain / 3600, (remain % 3600) / 60, remain % 60)
            } else {
                format!("{}:{:02}", remain / 60, remain % 60)
            };
            let tag_h = if is_range || mkt_closed { 24.0 } else { 40.0 };
            let ly_c = ly.clamp(plot.top() + tag_h / 2.0, plot.bottom() - tag_h / 2.0);
            let tcol = if last.c >= last.o { rgb(0x00b862) } else { rgb(0xff4444) };
            let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, ly_c - tag_h / 2.0), Vec2::new(AXIS_W - 4.0, tag_h));
            tag_box(&painter, r, tcol);
            grad_rect(&painter, r.shrink(1.5), Color32::from_white_alpha(46), Color32::from_white_alpha(46), Color32::from_white_alpha(0), Color32::from_white_alpha(0));
            painter.text(Pos2::new(r.center().x, if is_range || mkt_closed { r.center().y } else { r.top() + 11.0 }), Align2::CENTER_CENTER, fmt_price(last.c, step), FontId::monospace(13.0), Color32::WHITE);
            if !is_range && !mkt_closed {
                let cr = Rect::from_center_size(Pos2::new(r.center().x, r.bottom() - 11.0), Vec2::new(text_w(&painter, &cd, &FontId::monospace(13.0)) + 8.0, 16.0));
                tag_box(&painter, cr, hexc(0x040d1a, 0.9));
                painter.text(cr.center(), Align2::CENTER_CENTER, cd, FontId::monospace(13.0), rgb(0x2ec4b6));
            }

            // ═════════ INTRADAY: the YEST badge, painted here so it sits on top of the candles and lines ═════════
            if let Some((txt, col, bw)) = &yest_badge {
                let r = Rect::from_min_size(Pos2::new(plot.center().x - *bw / 2.0, plot.top() + 2.0), Vec2::new(*bw, 21.0));
                clip.rect_filled(r, 0.0, BG); // solid: nothing shows through
                clip.rect_filled(r, 0.0, hexc(*col, 0.09));
                clip.rect_stroke(r, 0.0, Stroke::new(1.0, rgb(*col)), egui::StrokeKind::Inside);
                // YEST: white, the day type in its own colour
                let (head, tail) = txt.split_at("YEST:".len());
                clip.text(Pos2::new(r.left() + 7.0, r.top() + 3.5), Align2::LEFT_TOP, head, FontId::monospace(13.0), Color32::WHITE);
                let hw = text_w(&painter, head, &FontId::monospace(13.0));
                // FRD / FGD "inside": the INSIDE blue, same as the day labels
                let (day, ins) = tail.split_at(tail.find("inside").unwrap_or(tail.len()));
                clip.text(Pos2::new(r.left() + 7.0 + hw, r.top() + 3.5), Align2::LEFT_TOP, day, FontId::monospace(13.0), rgb(*col));
                if !ins.is_empty() {
                    let dw = text_w(&painter, day, &FontId::monospace(13.0));
                    clip.text(Pos2::new(r.left() + 7.0 + hw + dw, r.top() + 3.5), Align2::LEFT_TOP, ins, FontId::monospace(13.0), rgb(SIG_BLU));
                }
            }

            let (clip, painter) = (clip_off.clone(), painter_off.clone());
            // ═════════ horizontal rays ═════════
            self.rays_poll();
            let rtk = if self.sym == "BTC" { 0.01 } else { tick_size(&self.sym) };
            let rsnap = |p: f64| (p / rtk).round() * rtk;
            let mut ray_eat = false;
            // rays live on futures prices. On a CFD chart add the futures->CFD gap measured on the same closed minute (gap_poll), so a ray stays where it was
            // put. Until one has been measured, take it once from the latest prices.
            let ray_cfd = !(src_nt || is_range); // the 400R chart is always on futures bars (NinjaTrader's or Supabase's), whatever feed the other charts use
            let ses: Option<f64> = if self.sym == "NQ" { self.rays.bas.get(RAY_SES).map(|o| o.0) } else { None };
            RAY_SES_ON.store(ses.is_some(), Ordering::Relaxed);
            let ray_bas: f64 = if let Some(g) = ses {
                g
            } else if let Some(o) = self.rays.bas.get(&self.sym) {
                o.0
            } else if !ray_cfd {
                0.0
            } else {
                let live = {
                    let s = self.shared.lock().unwrap();
                    if s.force_cfd && s.nt_conns.get(&self.sym).copied().unwrap_or(0) > 0 { s.nt.get(&self.sym).and_then(|v| v.last()).map(|b| last.c - b.c) } else { None }
                };
                if let Some(b) = live {
                    self.rays.bas.insert(self.sym.clone(), (b, now_ms(), "nt".to_string()));
                    self.rays_save();
                }
                live.unwrap_or(0.0)
            };
            self.ray_bas = ray_bas;
            self.ray_gn = if ray_cfd {
                ray_bas
            } else {
                let live = self.shared.lock().unwrap().cfd_last.get(&self.sym).copied().filter(|x| now_ms() - x.1 < 20_000).map(|x| x.0 - last.c);
                live.filter(|g| ses.is_none() && g.is_finite() && g.abs() < 2000.0).unwrap_or(ray_bas)
            };
            let ray_gn = self.ray_gn;
            self.ray_cfd = ray_cfd;
            if cs.len() > 0 && resp.secondary_clicked() {
                if let Some(pp) = resp.interact_pointer_pos().filter(|p| plot.contains(*p)) {
                    let can_enter_r = src_nt && TRADE_SYMS.contains(&self.sym.as_str()) && self.shared.lock().unwrap().tp_up;
                    if let Some(id) = self.ray_hit_geo(pp, plot) {
                        self.ray_sel = Some(id.clone());
                        let txt = self.rays.map.get(&self.sym).and_then(|l| l.iter().find(|r| r.id == id)).map(|r| r.txt.clone()).unwrap_or_default();
                        self.ray_menu = Some(RayMenu { id, pos: pp + Vec2::new(8.0, 6.0), txt, px: String::new(), px0: String::new(), p0: None, armed: false });
                        self.ray_add = None;
                        self.tkt = None;
                        ray_eat = true;
                    } else if !can_enter_r {
                        let idx = (ri - (plot.right() - pp.x) / sp).round().clamp(0.0, (cs.len() - 1) as f32) as usize;
                        self.ray_add = Some(RayAdd { pos: pp + Vec2::new(8.0, 6.0), px: rsnap(p_of(pp.y)), t: cs[idx].t });
                        self.ray_menu = None;
                        ray_eat = true;
                    }
                }
            }
            if self.drag_mode == 4 {
                if resp.dragged() {
                    if let (Some(id), Some(pp)) = (self.ray_drag.clone(), ctx.input(|i| i.pointer.latest_pos())) {
                        let np = rsnap(p_of(pp.y.clamp(plot.top() + 2.0, plot.bottom() - 2.0)));
                        let nx = pp.x - self.ray_grab; // sideways: the start point follows the pointer (a ray that extends left has none)
                        let ni = (ri - (plot.right() - nx) / sp).round().clamp(0.0, (cs.len() - 1) as f32) as usize;
                        if let Some(r) = self.rays.map.get_mut(&self.sym).and_then(|l| l.iter_mut().find(|r| r.id == id)) {
                            if !r.ext && cs.len() > 0 {
                                r.t = cs[ni].t;
                            }
                            ray_set(r, np, ray_cfd, ray_gn);
                        }
                        ctx.request_repaint();
                    }
                }
                if resp.drag_stopped() {
                    if let Some(id) = self.ray_drag.take() {
                        self.ray_touch(&id);
                        if let Some(w) = self.ray_was.take() {
                            self.ray_moved(w, false);
                        }
                    }
                    self.drag_mode = 0;
                }
            }
            {
                let hov: Option<String> = if self.drag_mode == 4 {
                    self.ray_drag.clone()
                } else {
                    resp.hover_pos().filter(|p| plot.contains(*p) && ctx.layer_id_at(*p).map_or(true, |l| l.order == egui::Order::Background)).and_then(|p| self.ray_hit_geo(p, plot))
                };
                if hov.is_some() {
                    ctx.set_cursor_icon(if hov == self.ray_sel && !hov.as_deref().map_or(false, |id| self.ray_locked(id)) { egui::CursorIcon::ResizeVertical } else { egui::CursorIcon::PointingHand });
                }
                let mut geo: Vec<(String, f32, f32)> = Vec::new();
                let mut ray_lines: Vec<egui::Shape> = Vec::new();
                for r in self.rays.map.get(&self.sym).map(|l| l.as_slice()).unwrap_or(&[]) {
                    let price = ray_shown(r, ray_cfd, ray_bas);
                    let y = y_of(price);
                    if !(y >= plot.top() - 1.0 && y <= plot.bottom() + 1.0) {
                        continue;
                    }
                    // time bars are stamped with their OPEN time, range bars with the time they CLOSED: the bar holding time t is the last one opened by t / the first one closing at or after t
                    let ib = if self.tf == "400R" { cs.partition_point(|c| c.t < r.t) } else { cs.partition_point(|c| c.t <= r.t).saturating_sub(1) };
                    let x_start = if r.ext || (!is_400 && cs.partition_point(|c| c.t <= r.t) == 0) { plot.left() } else { x_of(ib.min(cs.len() - 1) as f32) };
                    if x_start > plot.right() {
                        continue;
                    }
                    let xs = x_start.max(plot.left());
                    let col = ray_col(&r.col);
                    let st = Stroke::new(r.w as f32 + if hov.as_deref() == Some(r.id.as_str()) { 1.0 } else { 0.0 }, col);
                    let ys = snapc(y);
                    let sel = self.ray_sel.as_deref() == Some(r.id.as_str());
                    // the line itself goes into ray_lines (drawn behind the candles); dashes laid out exactly like dash_h
                    match r.dash.as_str() {
                        d @ ("7 5" | "2 4") => {
                            let (on, offl) = if d == "7 5" { (7.0f32, 5.0f32) } else { (2.0f32, 4.0f32) };
                            let mut x = xs;
                            while x < plot.right() {
                                ray_lines.push(egui::Shape::line_segment([Pos2::new(x, ys), Pos2::new((x + on).min(plot.right()), ys)], st));
                                x += on + offl;
                            }
                        }
                        _ => ray_lines.push(egui::Shape::line_segment([Pos2::new(xs, ys), Pos2::new(plot.right(), ys)], st)),
                    }
                    if !r.ext && x_start >= plot.left() {
                        clip.circle_filled(Pos2::new(x_start, ys), 4.0, BG);
                        clip.circle_stroke(Pos2::new(x_start, ys), 4.0, Stroke::new(2.0, col));
                    }
                    if sel {
                        // handles in the ray's own colour: start dot and a grip in the middle
                        if !r.ext && x_start >= plot.left() {
                            clip.circle_filled(Pos2::new(x_start, ys), 6.0, BG);
                            clip.circle_stroke(Pos2::new(x_start, ys), 6.0, Stroke::new(2.0, col));
                        }
                        if plot.right() - xs >= 56.0 {
                            let gx = (xs + plot.right()) * 0.5;
                            if r.lk {
                                // padlock in place of the grip
                                clip.circle_filled(Pos2::new(gx, ys), 11.0, BG);
                                clip.circle_stroke(Pos2::new(gx, ys), 11.0, Stroke::new(2.0, col));
                                padlock(&clip, Pos2::new(gx, ys), col, true);
                            } else {
                                clip.rect_filled(Rect::from_center_size(Pos2::new(gx, ys), Vec2::new(38.0, 16.0)), 8.0, col);
                                clip.rect_filled(Rect::from_center_size(Pos2::new(gx, ys), Vec2::new(34.0, 12.0)), 6.0, BG);
                                for d in [-6.0f32, 0.0, 6.0] {
                                    clip.vline(gx + d, (ys - 4.0)..=(ys + 4.0), Stroke::new(1.5, col));
                                }
                            }
                        }
                    }
                    if !r.txt.is_empty() {
                        clip.text(if r.ta == "c" { Pos2::new((xs + plot.right()) * 0.5, ys - if sel { 12.0 } else { 6.0 }) } else { Pos2::new(plot.right() - 10.0, ys - if sel { 12.0 } else { 6.0 }) }, if r.ta == "c" { Align2::CENTER_BOTTOM } else { Align2::RIGHT_BOTTOM }, &r.txt, FontId::proportional(13.0), col);
                    }
                    let tag = Rect::from_min_size(Pos2::new(plot.right() + 2.0, ys - 9.0), Vec2::new(AXIS_W - 4.0, 18.0));
                    // BZ / Z / 1K colours: price tag only while the ray is clicked
                    if sel || !RAY_TPL.iter().any(|t| t.1 == r.col) {
                        painter.rect_filled(tag, 2.0, col);
                        painter.text(tag.center(), Align2::CENTER_CENTER, fmt_price(price, step), FontId::monospace(12.0), if r.col == "#00804a" || r.col == "#c62828" || r.col == "#056656" { Color32::WHITE } else { BG });
                    }
                    geo.push((r.id.clone(), xs, ys));
                }
                self.ray_geo = if hid { Vec::new() } else { geo }; // hidden: nothing to grab
                clip.set(ray_slot, egui::Shape::Vec(ray_lines));
            }
            self.ray_menu_ui(&ctx);
            self.ray_toast_ui(&ctx);
            self.ray_add_ui(&ctx);

            let (clip, painter) = (clip_on.clone(), painter_on.clone()); // stays with HIDE ALL: orders and everything after them
            // ═════════ live orders from NinjaTrader (EdgeFeed /orders), on the futures prices of the NT candles ═════════
            // Labels sit on the left. Drag a label up or down to move the real order; the blue entry chip sits right beside them (never over the stop)
            // and its X closes the trade at market and cancels the stop and target. A waiting entry order is tan with its own X (cancels just that order).
            // With two accounts in the same symbol every label carries its account name.
            // On the CFD chart the orders still come from NinjaTrader (futures prices): shift them by the futures->CFD difference
            // (CFD last price minus NinjaTrader's last price) so they sit where they belong on the CFD candles.
            let cfd_basis: Option<f64> = if src_nt || is_range {
                Some(0.0) // the 400R chart is on futures prices (NinjaTrader's or Supabase's): no gap to add, even while the data source reads OANDA
            } else {
                let s = self.shared.lock().unwrap();
                if s.force_cfd && s.nt_conns.get(&self.sym).copied().unwrap_or(0) > 0 {
                    s.nt.get(&self.sym).and_then(|v| v.last()).map(|b| last.c - b.c)
                } else {
                    None
                }
            };
            if let Some(bas) = cfd_basis {
                let (mut orders, mut ents) = {
                    let s = self.shared.lock().unwrap();
                    (s.orders.clone(), s.entries.clone())
                };
                if bas != 0.0 {
                    for o in orders.iter_mut() {
                        o.px += bas;
                        if let Some(v) = o.val.as_mut() {
                            v.0 += bas;
                        }
                    }
                    for e in ents.iter_mut() {
                        e.0 += bas;
                    }
                }
                let oqf = FontId::monospace(15.0);
                let tk = tick_size(&self.sym);
                // chart price -> the futures price NinjaTrader understands (back-shifted, on a tick)
                let fpx = |p: f64| ((p - bas) / tk).round() * tk;
                let now_i = std::time::Instant::now();
                // a move waiting for NinjaTrader: keep the line where you dropped it until NinjaTrader shows it there (or says no)
                if let Some((pid, ppx, t0)) = self.ord_pend.clone() {
                    let cur = orders.iter().find(|o| o.id == pid).map(|o| o.px);
                    if cur.map_or(false, |c| (c - ppx).abs() < tk * 0.5) {
                        self.ord_pend = None;
                        self.ord_pend_grp.clear();
                    } else if t0.elapsed() > Duration::from_secs(4) {
                        self.ord_pend = None;
                        self.ord_pend_grp.clear();
                        if cur.is_some() {
                            self.shared.lock().unwrap().toast = Some(("NinjaTrader did not accept that move".to_string(), false, now_i));
                        }
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(250));
                    }
                }
                // account names show only when more than one account has something on this symbol
                let mut accts: Vec<String> = vec![];
                for o in &orders {
                    if !accts.contains(&o.acct) {
                        accts.push(o.acct.clone());
                    }
                }
                for e in &ents {
                    if !accts.contains(&e.4) {
                        accts.push(e.4.clone());
                    }
                }
                let multi = accts.len() > 1;
                // contract names show only when more than one contract (NQ and NNQ) has something on this symbol
                let mut insts: Vec<String> = vec![];
                for o in &orders { if !o.inst.is_empty() && !insts.contains(&o.inst) { insts.push(o.inst.clone()); } }
                for e in &ents { if !e.5.is_empty() && !insts.contains(&e.5) { insts.push(e.5.clone()); } }
                let multi_i = insts.len() > 1;
                // hotkeys: Alt+C close the trade, Alt+R reverse it, Alt+E stop to entry +10, Alt+1 / Alt+2 stop to entry +20 / +40, Ctrl+E stop to exact break even, Alt+F flatten the account(s)
                if !ctx.egui_wants_keyboard_input() && (!orders.is_empty() || !ents.is_empty()) {
                    let (kc, ke, kf, kr, kx) = ctx.input(|i| (i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::C), i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::E), i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::F), i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::R), i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(egui::Key::E)));
                    let (k1, k2) = ctx.input(|i| (i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::Num1), i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::Num2))); // Alt+1 / Alt+2: stop to entry +20 / +40 pts
                    let pc = self.tp_cmd_now.take(); // B/Even, Reverse, Flat clicked in the TRADE panel
                    let (kc, ke, kf, kr) = (kc || pc == Some(b'c'), ke || pc == Some(b'e'), kf || pc == Some(b'f'), kr || pc == Some(b'r'));
                    if (kc || ke || kf || kr || kx || k1 || k2) && self.close_sent.map_or(true, |t| t.elapsed() > Duration::from_millis(1500)) {
                        self.close_sent = Some(now_i);
                        if kc {
                            self.shared.lock().unwrap().toast = Some(("Closing trade…".to_string(), true, now_i));
                            for e in &ents {
                                send_cmd(self.shared.clone(), ctx.clone(), format!("/close?acct={}&sym={}", urlenc(&e.4), urlenc(if e.5.is_empty() { self.sym.as_str() } else { e.5.as_str() })));
                            }
                        } else if kr {
                            self.shared.lock().unwrap().toast = Some(("Reversing…".to_string(), true, now_i));
                            for e in &ents {
                                send_cmd(self.shared.clone(), ctx.clone(), format!("/reverse?acct={}&sym={}", urlenc(&e.4), urlenc(if e.5.is_empty() { self.sym.as_str() } else { e.5.as_str() })));
                            }
                        } else if kf {
                            self.shared.lock().unwrap().toast = Some(("Flat…".to_string(), true, now_i));
                            for a in &accts {
                                send_cmd(self.shared.clone(), ctx.clone(), format!("/flat?acct={}", urlenc(a)));
                            }
                        } else {
                            let (mut n, mut bad) = (0, 0);
                            let off = if kx { 0.0 } else if k1 { 20.0 } else if k2 { 40.0 } else { BE_PTS }; // Ctrl+E: stop exactly at your entry
                            for o in orders.iter().filter(|o| !o.entry && o.is_stop) {
                                let Some((avg, kk)) = o.val else { continue };
                                let bp = if kk > 0.0 { avg + off } else { avg - off };
                                let wrong = if kk > 0.0 { bp >= last.c } else { bp <= last.c };
                                if wrong {
                                    bad += 1;
                                    continue;
                                }
                                n += 1;
                                self.ord_pend = Some((o.id.clone(), bp, now_i));
                                send_cmd(self.shared.clone(), ctx.clone(), format!("/move?id={}&px={}", urlenc(&o.id), fpx(bp)));
                            }
                            let msg: String = if n > 0 { if kx { "Stop to exact break even".to_string() } else { format!("Stop to entry +{} pts", off) } } else if bad > 0 { if kx { "Break even: price isn't past your entry yet".to_string() } else { format!("Break even: price isn't {} pts past your entry yet", off) } } else { "No stop to move".to_string() };
                            self.shared.lock().unwrap().toast = Some((msg.to_string(), n > 0, now_i));
                        }
                    }
                }
                let pre_of = |a: &str, i: &str| -> String { let mut p = String::new(); if multi { p.push_str(a); p.push(' '); } if multi_i { p.push_str(i); p.push(' '); } p };
                let pre_max: String = pre_of(accts.iter().max_by_key(|x| x.len()).map(|x| x.as_str()).unwrap_or(""), insts.iter().max_by_key(|x| x.len()).map(|x| x.as_str()).unwrap_or(""));
                // the price each order is drawn at: under the pointer while dragging, the dropped price while waiting, else NinjaTrader's
                let mut views: Vec<(usize, f64)> = vec![];
                for (i, o) in orders.iter().enumerate() {
                    let mut px = o.px;
                    if let Some(d) = self.ord_drag.as_ref().filter(|d| d.0 == o.id || self.ord_grp.contains(&o.id)) {
                        px = d.2;
                    } else if let Some(p) = self.ord_pend.as_ref().filter(|p| p.0 == o.id || self.ord_pend_grp.contains(&o.id)) {
                        px = p.1;
                    }
                    views.push((i, px));
                }
                let any_pend = orders.iter().any(|o| o.entry);
                let label_of = |is_stop: bool, usd: f64, pre: &str| format!("{}{}   {}${:.2}", pre, if is_stop { "STOP" } else { "TARGET" }, if usd >= 0.0 { "+" } else { "-" }, usd.abs());
                // PAIRS: with 2+ contracts each stop / target gets contract numbers. NinjaTrader's feed carries no OCO link, so contracts are paired by tightness:
                // per account + contract the tightest stop goes with the nearest target, next with next ... (an order of qty 2 covers two numbers).
                // cons[id] = (stop order, target order, number shown). Numbers are worked out from the real order prices, so they never reshuffle while you drag.
                let mut cons: Vec<(Option<usize>, Option<usize>, u32)> = vec![];
                let mut pnum: Vec<Vec<usize>> = vec![vec![]; orders.len()];
                {
                    let mut gkeys: Vec<(String, String)> = vec![];
                    for o in orders.iter().filter(|o| !o.entry && o.val.is_some()) {
                        let k = (o.acct.clone(), o.inst.clone());
                        if !gkeys.contains(&k) {
                            gkeys.push(k);
                        }
                    }
                    for (ga, gi) in &gkeys {
                        let mut st: Vec<(usize, f64)> = vec![];
                        let mut tg: Vec<(usize, f64)> = vec![];
                        for (i, o) in orders.iter().enumerate() {
                            if o.entry || &o.acct != ga || &o.inst != gi {
                                continue;
                            }
                            let Some((avg, kk)) = o.val else { continue };
                            if o.is_stop { st.push((i, (avg - o.px) * kk)); } else { tg.push((i, (o.px - avg) * kk)); }
                        }
                        st.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                        tg.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                        let qn = |i: usize| orders[i].qty.round().clamp(1.0, 20.0) as usize;
                        // real pairs: EdgeFeed gives a stop and its own target the same OCO id. Used only when every exit order here has one and no id repeats a side;
                        // otherwise the pairs are guessed by tightness (tightest stop with nearest target ...)
                        let mut br: Vec<(String, Option<usize>, Option<usize>, f64)> = vec![];
                        let mut real = !st.is_empty() || !tg.is_empty();
                        for (i, d) in st.iter().map(|x| (x.0, x.1, true)).chain(tg.iter().map(|x| (x.0, x.1, false))).map(|(i, d, is_s)| ((i, is_s), d)).map(|((i, is_s), d)| (i, (d, is_s))) {
                            let (d, is_s) = d;
                            let key = orders[i].oco.clone();
                            if key.is_empty() {
                                real = false;
                                break;
                            }
                            let pos = br.iter().position(|b| b.0 == key);
                            let k = match pos { Some(k) => k, None => { br.push((key, None, None, f64::MAX)); br.len() - 1 } };
                            let slot = if is_s { &mut br[k].1 } else { &mut br[k].2 };
                            if slot.is_some() {
                                real = false;
                                break;
                            }
                            *slot = Some(i);
                            if is_s || br[k].1.is_none() { br[k].3 = br[k].3.min(if is_s { d } else { f64::MAX / 2.0 + d }); }
                        }
                        let (se, te): (Vec<Option<usize>>, Vec<Option<usize>>) = if real {
                            br.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
                            let (mut se, mut te) = (vec![], vec![]);
                            for b in &br {
                                let (sq, tq) = (b.1.map_or(0, |i| qn(i)), b.2.map_or(0, |i| qn(i)));
                                for k in 0..sq.max(tq) {
                                    se.push(if k < sq { b.1 } else { None });
                                    te.push(if k < tq { b.2 } else { None });
                                }
                            }
                            (se, te)
                        } else {
                            let expand = |v: &Vec<(usize, f64)>| -> Vec<Option<usize>> { v.iter().flat_map(|(i, _)| std::iter::repeat(Some(*i)).take(qn(*i))).collect() };
                            (expand(&st), expand(&tg))
                        };
                        let n = se.len().max(te.len());
                        if n < 2 {
                            continue;
                        }
                        for k in 0..n {
                            let id = cons.len();
                            let (s, t) = (se.get(k).copied().flatten(), te.get(k).copied().flatten());
                            cons.push((s, t, k as u32 + 1));
                            if let Some(i) = s { pnum[i].push(id); }
                            if let Some(i) = t { pnum[i].push(id); }
                        }
                    }
                }
                // Stops (or targets) of one account / contract at the same price share ONE label: every contract's circle on it, the dollars added up.
                // Drag its body = all of them move; drag one circle = only that contract's order moves (the label then splits). grp_of[lead] = the orders in it.
                let mut grp_of: Vec<Vec<usize>> = vec![vec![]; orders.len()];
                let mut hidden: Vec<bool> = vec![false; orders.len()];
                for i in 0..orders.len() {
                    let o = &orders[i];
                    if hidden[i] || o.entry || o.val.is_none() {
                        continue;
                    }
                    let mut g = vec![i];
                    for j in (i + 1)..orders.len() {
                        let q = &orders[j];
                        if hidden[j] || q.entry || q.val.is_none() || q.acct != o.acct || q.inst != o.inst || q.is_stop != o.is_stop || (self.ord_drag.is_some() && q.id == self.ord_owner) {
                            continue;
                        }
                        if (views[j].1 - views[i].1).abs() < tk * 0.5 {
                            g.push(j);
                            hidden[j] = true;
                        }
                    }
                    grp_of[i] = g;
                }
                // contract circles shown on each visible label (all members' contracts, in number order)
                let circ: Vec<Vec<usize>> = (0..orders.len())
                    .map(|i| {
                        let mut v: Vec<usize> = vec![];
                        if !hidden[i] {
                            for m in &grp_of[i] {
                                v.extend(pnum[*m].iter().copied());
                            }
                            v.sort_by_key(|id| cons[*id].2);
                            v.dedup();
                        }
                        v
                    })
                    .collect();
                let nmax = circ.iter().map(|v| v.len()).max().unwrap_or(0).min(10);
                // fixed width so the entry chip beside the labels does not jiggle while dollars change
                let mut lw = text_w(&painter, &format!("{}TARGET   +$9999.00", pre_max), &oqf) + 52.0 + if nmax > 0 { nmax as f32 * 20.0 + 6.0 } else { 0.0 };
                if any_pend {
                    lw = lw.max(text_w(&painter, &format!("{}BUY LMT 9   waiting to fill", pre_max), &oqf) + 36.0);
                }
                // label heights: pushed apart so nothing overlaps (not while a drag is in progress, so the dragged label stays under the pointer)
                let mut ly: Vec<f32> = views.iter().map(|v| y_of(v.1)).collect();
                let mut cy: Vec<f32> = ents.iter().map(|e| y_of(e.0)).collect();
                if self.ord_drag.is_none() {
                    // labels hidden inside a merged one take no room
                    let vis: Vec<usize> = (0..ly.len()).filter(|i| !hidden[*i]).collect();
                    let mut sub: Vec<f32> = vis.iter().map(|i| ly[*i]).collect();
                    spread_y(&mut sub);
                    for (n, i) in vis.iter().enumerate() {
                        ly[*i] = sub[n];
                    }
                    spread_y(&mut cy);
                }
                // PAIRS hover: pointer on a box lights every contract in it, on one number lights just that one; dragging a box keeps its contracts lit
                let badge_cx = |lr: Rect, n: usize, j: usize| -> f32 { lr.right() - 30.0 - (n - j) as f32 * 20.0 + 10.0 };
                let mut focus: Vec<usize> = vec![];
                if !cons.is_empty() {
                    if let Some(d) = self.ord_drag.as_ref() {
                        for (i, o) in orders.iter().enumerate() {
                            if o.id == d.0 || self.ord_grp.contains(&o.id) {
                                focus.extend(pnum[i].iter().copied());
                            }
                        }
                    } else if let Some(pp) = ctx.input(|i| i.pointer.hover_pos()) {
                        for k in 0..views.len() {
                            if circ[k].is_empty() {
                                continue;
                            }
                            let lr = Rect::from_min_size(Pos2::new(plot.left() + 12.0, ly[k] - 12.0), Vec2::new(lw, 24.0));
                            if !lr.contains(pp) {
                                continue;
                            }
                            focus = circ[k].clone();
                            let n = circ[k].len().min(10);
                            for j in 0..n {
                                if (pp.x - badge_cx(lr, n, j)).abs() <= 10.0 {
                                    focus = vec![circ[k][j]];
                                }
                            }
                            break;
                        }
                    }
                }
                // zone between each lit contract's stop and target (red at the stop end, green at the target end)
                for c in &focus {
                    if let (Some(si), Some(ti)) = (cons[*c].0, cons[*c].1) {
                        let (y1, y2) = (y_of(views[si].1), y_of(views[ti].1));
                        let (top, bot) = (y1.min(y2).clamp(plot.top(), plot.bottom()), y1.max(y2).clamp(plot.top(), plot.bottom()));
                        if bot - top < 1.0 {
                            continue;
                        }
                        let (cs, ct) = (Color32::from_rgba_unmultiplied(229, 57, 53, 40), Color32::from_rgba_unmultiplied(0, 200, 83, 40));
                        let (ctop, cbot) = if y1 < y2 { (cs, ct) } else { (ct, cs) };
                        grad_rect(&clip, Rect::from_min_max(Pos2::new(plot.left(), top), Pos2::new(plot.right(), bot)), ctop, ctop, cbot, cbot);
                    }
                }
                // entry lines: your average price, with the open profit / loss at the last price (like NinjaTrader's own)
                for (i, (avg, dir, qty, pv, acct, inst)) in ents.iter().enumerate() {
                    let ey = y_of(*avg);
                    if ey < plot.top() || ey > plot.bottom() {
                        continue;
                    }
                    let upl = (last.c - avg) * dir * pv * qty;
                    let etxt = format!("{}{} {}   {}${:.2}", pre_of(acct, inst), if *dir > 0.0 { "LONG" } else { "SHORT" }, qty, if upl >= 0.0 { "+" } else { "-" }, upl.abs());
                    let ecol = rgb(0x4da3ff);
                    dash_h(&clip, plot.left(), plot.right(), snapc(ey), 3.0, 3.0, Stroke::new(hair.max(1.0), ecol));
                    let etw = text_w(&painter, &etxt, &oqf) + 26.0;
                    let ecol_txt = if upl >= 0.0 { rgb(0x5cf59a) } else { rgb(0xff8a8a) };
                    let ex = plot.left() + 12.0 + if views.is_empty() { 0.0 } else { lw + 10.0 + if any_pend { 30.0 } else { 0.0 } };
                    let er = Rect::from_min_size(Pos2::new(ex, cy[i] - 12.0), Vec2::new(etw, 24.0));
                    order_tag(&clip, er, ecol, &etxt, ecol_txt, oqf.clone());
                    // X: close this account's trade in one click (market close + cancel stop and target)
                    // reverse: close this trade and open the same size the other way (market), no new stop or target
                    let rr = Rect::from_min_size(Pos2::new(er.right() + 4.0, cy[i] - 12.0), Vec2::new(26.0, 24.0));
                    let rrsp = ui.interact(rr, egui::Id::new(("ordr", acct.as_str())), Sense::click());
                    let rhot = rrsp.hovered();
                    clip.rect_filled(rr, 4.0, if rhot { rgb(0x4a3410) } else { rgb(0x0a1424) });
                    clip.rect_stroke(rr, 4.0, Stroke::new(1.5, rgb(0xffb15c)), egui::StrokeKind::Inside);
                    let rc = rr.center();
                    let rs = Stroke::new(2.0, Color32::WHITE);
                    clip.line_segment([rc + Vec2::new(-4.0, 5.0), rc + Vec2::new(-4.0, -5.0)], rs);
                    clip.line_segment([rc + Vec2::new(-7.0, -2.0), rc + Vec2::new(-4.0, -5.0)], rs);
                    clip.line_segment([rc + Vec2::new(-1.0, -2.0), rc + Vec2::new(-4.0, -5.0)], rs);
                    clip.line_segment([rc + Vec2::new(4.0, -5.0), rc + Vec2::new(4.0, 5.0)], rs);
                    clip.line_segment([rc + Vec2::new(1.0, 2.0), rc + Vec2::new(4.0, 5.0)], rs);
                    clip.line_segment([rc + Vec2::new(7.0, 2.0), rc + Vec2::new(4.0, 5.0)], rs);
                    if rhot {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        let tip = format!("Reverse: close {}, go {} {}", if *dir > 0.0 { "long" } else { "short" }, if *dir > 0.0 { "short" } else { "long" }, qty);
                        let tr = Rect::from_min_size(Pos2::new(rr.left(), rr.top() - 30.0), Vec2::new(text_w(&painter, &tip, &oqf) + 20.0, 24.0));
                        order_tag(&clip, tr, rgb(0xff8c00), &tip, rgb(0xffb15c), oqf.clone());
                    }
                    if rrsp.clicked() && self.rev_sent.map_or(true, |t| t.elapsed() > Duration::from_secs(3)) {
                        self.rev_sent = Some(now_i);
                        self.shared.lock().unwrap().toast = Some(("Reversing…".to_string(), true, now_i));
                        send_cmd(self.shared.clone(), ctx.clone(), format!("/reverse?acct={}&sym={}", urlenc(acct), urlenc(if inst.is_empty() { self.sym.as_str() } else { inst.as_str() })));
                    }
                    let xr = Rect::from_min_size(Pos2::new(er.right() + 34.0, cy[i] - 12.0), Vec2::new(26.0, 24.0));
                    let xrsp = ui.interact(xr, egui::Id::new(("ordx", acct.as_str())), Sense::click());
                    let hot = xrsp.hovered();
                    clip.rect_filled(xr, 4.0, if hot { rgb(0x4a1c24) } else { rgb(0x0a1424) });
                    clip.rect_stroke(xr, 4.0, Stroke::new(1.5, rgb(0xff8a8a)), egui::StrokeKind::Inside);
                    let xc = xr.center();
                    let xs = Stroke::new(2.0, Color32::WHITE);
                    clip.line_segment([xc + Vec2::new(-5.0, -5.0), xc + Vec2::new(5.0, 5.0)], xs);
                    clip.line_segment([xc + Vec2::new(5.0, -5.0), xc + Vec2::new(-5.0, 5.0)], xs);
                    if hot {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if xrsp.clicked() && self.close_sent.map_or(true, |t| t.elapsed() > Duration::from_secs(3)) {
                        self.close_sent = Some(now_i);
                        self.shared.lock().unwrap().toast = Some(("Closing trade…".to_string(), true, now_i));
                        send_cmd(self.shared.clone(), ctx.clone(), format!("/close?acct={}&sym={}", urlenc(acct), urlenc(if inst.is_empty() { self.sym.as_str() } else { inst.as_str() })));
                    }
                    order_tag(&painter, Rect::from_min_size(Pos2::new(plot.right() + 2.0, ey - 12.0), Vec2::new(AXIS_W - 4.0, 24.0)), ecol, &fmt_price(*avg, step), Color32::WHITE, FontId::monospace(13.0));
                }
                for (k, (oi, px)) in views.iter().enumerate() {
                    let o = &orders[*oi];
                    if hidden[*oi] {
                        continue; // drawn inside the merged label of its lead
                    }
                    let oy = y_of(*px);
                    if oy < plot.top() || oy > plot.bottom() {
                        continue;
                    }
                    let tan = 0xc9985a_u32;
                    let stop_profit = o.is_stop && !o.entry && o.val.map_or(false, |(avg, kk)| (*px - avg) * kk >= 0.0); // stop past your entry = locked-in profit
                    let ocol: u32 = if o.entry { tan } else if o.is_stop && !stop_profit { 0xff4d4d } else { 0x2ee67a };
                    let otxt: u32 = if o.is_stop && !stop_profit { 0xff8a8a } else { 0x5cf59a };
                    let busy = self.ord_drag.as_ref().map_or(false, |d| d.0 == o.id || self.ord_grp.contains(&o.id));
                    if busy {
                        // faint line where the order still is, until you let go
                        let oy0 = y_of(o.px);
                        dash_h(&clip, plot.left(), plot.right(), snapc(oy0), 2.0, 5.0, Stroke::new(hair.max(1.0), rgb(ocol).gamma_multiply(0.4)));
                    }
                    if o.entry {
                        dash_h(&clip, plot.left(), plot.right(), snapc(oy), 2.0, 5.0, Stroke::new(if busy { 2.0 } else { hair.max(1.0) }, rgb(ocol)));
                    } else {
                        dash_h(&clip, plot.left(), plot.right(), snapc(oy), 6.0, 4.0, Stroke::new(if busy { 2.0 } else { hair.max(1.0) }, rgb(ocol)));
                    }
                    let orr = Rect::from_min_size(Pos2::new(plot.right() + 2.0, oy - 12.0), Vec2::new(AXIS_W - 4.0, 24.0));
                    order_tag(&painter, orr, rgb(ocol), &fmt_price(*px, step), Color32::WHITE, FontId::monospace(13.0));
                    let lr = Rect::from_min_size(Pos2::new(plot.left() + 12.0, ly[k] - 12.0), Vec2::new(lw, 24.0));
                    let pre = pre_of(&o.acct, &o.inst);
                    let mut drawn = false;
                    if o.entry {
                        // a waiting entry order: BUY LMT 1  waiting to fill
                        let t1 = format!("{}{} {} {}", pre, if o.buy { "BUY" } else { "SELL" }, if o.is_stop { "STP" } else { "LMT" }, o.qty);
                        order_tag(&clip, lr, rgb(tan), &t1, Color32::WHITE, oqf.clone());
                        let gap = text_w(&painter, &t1, &oqf) + text_w(&painter, "   ", &oqf);
                        clip.text(Pos2::new(lr.left() + 14.0 + gap, lr.center().y), Align2::LEFT_CENTER, "waiting to fill", oqf.clone(), rgb(0xebcb9c));
                        drawn = true;
                        // X: cancel just this order
                        let cr = Rect::from_min_size(Pos2::new(lr.right() + 4.0, lr.top()), Vec2::new(26.0, 24.0));
                        let crsp = ui.interact(cr, egui::Id::new(("ordc", o.id.as_str())), Sense::click());
                        let hot = crsp.hovered();
                        clip.rect_filled(cr, 4.0, if hot { rgb(0x4a1c24) } else { rgb(0x0a1424) });
                        clip.rect_stroke(cr, 4.0, Stroke::new(1.5, rgb(0xff8a8a)), egui::StrokeKind::Inside);
                        let cc = cr.center();
                        let cs = Stroke::new(2.0, Color32::WHITE);
                        clip.line_segment([cc + Vec2::new(-5.0, -5.0), cc + Vec2::new(5.0, 5.0)], cs);
                        clip.line_segment([cc + Vec2::new(5.0, -5.0), cc + Vec2::new(-5.0, 5.0)], cs);
                        if hot {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if crsp.clicked() {
                            self.shared.lock().unwrap().toast = Some(("Cancelling order…".to_string(), true, now_i));
                            send_cmd(self.shared.clone(), ctx.clone(), format!("/cancel?id={}", urlenc(&o.id)));
                        }
                    } else if let Some((avg, kk)) = o.val {
                        // what this order is worth in dollars (position average to this level x contracts)
                        let mut usd_sum = (*px - avg) * kk;
                        if grp_of[*oi].len() > 1 {
                            usd_sum = grp_of[*oi].iter().map(|m| orders[*m].val.map_or(0.0, |(a, q)| (views[*m].1 - a) * q)).sum::<f64>();
                        }
                        let txt = label_of(o.is_stop, usd_sum, &pre);
                        order_tag(&clip, lr, rgb(ocol), &txt, rgb(otxt), oqf.clone());
                        // three-line grip: "drag me"
                        let gx = lr.right() - 24.0;
                        for i in 0..3 {
                            let gy = lr.center().y - 5.0 + i as f32 * 5.0;
                            clip.line_segment([Pos2::new(gx, gy), Pos2::new(gx + 16.0, gy)], Stroke::new(1.5, if busy { Color32::WHITE } else { rgb(0x888780) }));
                        }
                        // contract numbers (white circles) this order covers
                        let bn = circ[*oi].len().min(10);
                        for j in 0..bn {
                            let id = circ[*oi][j];
                            let c = Pos2::new(badge_cx(lr, bn, j), lr.center().y);
                            let lit = focus.contains(&id);
                            clip.circle(c, 8.0, if lit { Color32::WHITE } else { rgb(0x0a1424) }, Stroke::new(1.5, Color32::WHITE));
                            clip.text(c, Align2::CENTER_CENTER, cons[id].2.to_string(), FontId::monospace(11.0), if lit { rgb(0x0a1424) } else { Color32::WHITE });
                        }
                        drawn = true;
                    }
                    if drawn {
                        let rsp = ui.interact(lr, egui::Id::new(("ordl", o.id.as_str())), Sense::click_and_drag());
                        if rsp.hovered() || rsp.dragged() {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        }
                        if rsp.drag_started() {
                            // pressed on one contract's circle = move just that contract's order; anywhere else on the label = every order merged into it
                            let n = circ[*oi].len().min(10);
                            let press = ctx.input(|i| i.pointer.press_origin().or(i.pointer.latest_pos()));
                            let mut pick: Option<usize> = None;
                            if let Some(po) = press {
                                if grp_of[*oi].len() > 1 && lr.contains(po) {
                                    for j in 0..n {
                                        if (po.x - badge_cx(lr, n, j)).abs() <= 10.0 && (po.y - lr.center().y).abs() <= 10.0 {
                                            pick = Some(circ[*oi][j]);
                                        }
                                    }
                                }
                            }
                            let mut ids: Vec<String> = grp_of[*oi].iter().map(|m| orders[*m].id.clone()).collect();
                            if let Some(c) = pick {
                                if let Some(m) = grp_of[*oi].iter().find(|m| pnum[**m].contains(&c)) {
                                    ids = vec![orders[*m].id.clone()];
                                }
                            }
                            if ids.is_empty() {
                                ids.push(o.id.clone());
                            }
                            self.ord_drag = Some((ids[0].clone(), o.is_stop, *px));
                            self.ord_grp = ids[1..].to_vec();
                            self.ord_owner = o.id.clone();
                            self.ord_pend = None;
                            self.ord_pend_grp.clear();
                        }
                        if rsp.dragged() {
                            if let Some(pp) = ctx.input(|i| i.pointer.latest_pos()) {
                                let y = pp.y.clamp(plot.top() + 2.0, plot.bottom() - 2.0);
                                let np = ((p_of(y) / tk).round() * tk).max(tk);
                                let mine = self.ord_owner == o.id;
                                if let Some(d) = self.ord_drag.as_mut() {
                                    if mine {
                                        d.2 = np;
                                    }
                                }
                                ctx.request_repaint();
                            }
                        }
                        if rsp.drag_stopped() {
                            if self.ord_owner == o.id {
                                if let Some(d) = self.ord_drag.take() {
                                    let grp = std::mem::take(&mut self.ord_grp);
                                    if (d.2 - o.px).abs() >= tk * 0.5 {
                                        // a stop must stay on the losing side of the market and a target on the winning side (a waiting buy limit below, buy stop above ...),
                                        // or NinjaTrader would reject it
                                        let bad = if o.entry {
                                            if o.buy { if o.is_stop { d.2 <= last.c } else { d.2 >= last.c } } else if o.is_stop { d.2 >= last.c } else { d.2 <= last.c }
                                        } else {
                                            let long = o.val.map_or(true, |(_, kk)| kk > 0.0);
                                            if o.is_stop { if long { d.2 >= last.c } else { d.2 <= last.c } } else if long { d.2 <= last.c } else { d.2 >= last.c }
                                        };
                                        if bad {
                                            self.shared.lock().unwrap().toast = Some((format!("{} can't go there - it is on the wrong side of the market", if o.entry { "Entry order" } else if o.is_stop { "Stop" } else { "Target" }), false, now_i));
                                        } else {
                                            self.ord_pend = Some((d.0.clone(), d.2, now_i));
                                            self.ord_pend_grp = grp.clone();
                                            for id in std::iter::once(&d.0).chain(grp.iter()) {
                                                send_cmd(self.shared.clone(), ctx.clone(), format!("/move?id={}&px={}", urlenc(id), fpx(d.2)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // ═════════ new orders from the chart ═════════
                // A: a "+" rides the crosshair at the right end of the plot; click it to open the ticket at that price.
                // B: right-click anywhere in the plot opens the same ticket as a small menu.
                // The ticket only offers what NinjaTrader accepts at that price: above the last price Sell limit / Buy stop, below it Buy limit / Sell stop.
                // Account, contract, quantity and ATM come from the TRADE panel. Placed orders show as the waiting entry lines above (drag to move, X to cancel).
                let can_enter = src_nt && TRADE_SYMS.contains(&self.sym.as_str()) && self.shared.lock().unwrap().tp_up;
                if !can_enter {
                    self.tkt = None;
                }
                if can_enter {
                    let ptr = ctx.input(|i| i.pointer.hover_pos());
                    let idle = self.ord_drag.is_none() && !resp.dragged();
                    let snap_px = |y: f32| ((p_of(y) / tk).round() * tk).max(tk);
                    if self.tkt.is_none() && idle {
                        // only over the chart itself: not under the TRADE panel or another floating window
                        if let Some(pp) = ptr.filter(|p| plot.contains(*p) && ctx.layer_id_at(*p).map_or(true, |l| l.order == egui::Order::Background)) {
                            let br = Rect::from_center_size(Pos2::new(plot.right() - 24.0, snapc(pp.y)), Vec2::splat(22.0));
                            let bsp = ui.interact(br, egui::Id::new("tkt_plus"), Sense::click());
                            let hot = bsp.hovered() || br.contains(pp);
                            clip.rect_filled(br, 4.0, if hot { rgb(0x1a3260) } else { rgb(0x0a1424) });
                            clip.rect_stroke(br, 4.0, Stroke::new(1.5, rgb(0xe8f0ff)), egui::StrokeKind::Inside);
                            let bc = br.center();
                            clip.line_segment([bc + Vec2::new(-5.0, 0.0), bc + Vec2::new(5.0, 0.0)], Stroke::new(2.0, Color32::WHITE));
                            clip.line_segment([bc + Vec2::new(0.0, -5.0), bc + Vec2::new(0.0, 5.0)], Stroke::new(2.0, Color32::WHITE));
                            if hot {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if bsp.clicked() {
                                let px = snap_px(bc.y);
                                self.tkt = Some(Tkt { px, text: fmt_price(px, tk), pos: Pos2::new(plot.right() - 270.0, bc.y), x: bc.x, compact: false, fresh: true });
                            } else if resp.secondary_clicked() && !ray_eat {
                                let px = snap_px(pp.y);
                                self.tkt = Some(Tkt { px, text: fmt_price(px, tk), pos: pp + Vec2::new(10.0, 6.0), x: pp.x, compact: true, fresh: false });
                            }
                        }
                    }
                    if let Some(mut t) = self.tkt.take() {
                        let ty = y_of(t.px);
                        if ty >= plot.top() && ty <= plot.bottom() {
                            dash_h(&clip, plot.left(), plot.right(), snapc(ty), 4.0, 4.0, Stroke::new(hair.max(1.0), rgb(0xe8f0ff)));
                            order_tag(&painter, Rect::from_min_size(Pos2::new(plot.right() + 2.0, ty - 12.0), Vec2::new(AXIS_W - 4.0, 24.0)), rgb(0xe8f0ff), &fmt_price(t.px, step), Color32::WHITE, FontId::monospace(13.0));
                        }
                        let grey = rgb(0x96a5c3);
                        let foot = format!("{} · {} × {} · {}", if self.tp.acct.is_empty() { "no account" } else { self.tp.acct.as_str() }, contract_pick(&self.sym, &self.tp.ct), self.tp.qty.clamp(1, 100), if self.tp.atm.is_empty() { "no ATM chosen".to_string() } else if self.tp.atm == NO_ATM { "no ATM".to_string() } else { format!("ATM {}", self.tp.atm) });
                        let pos = Pos2::new(t.pos.x.clamp(plot.left() + 4.0, (plot.right() - 250.0).max(plot.left() + 4.0)), t.pos.y.clamp(plot.top() + 4.0, (plot.bottom() - 190.0).max(plot.top() + 4.0)));
                        let mut keep = true;
                        let mut fire: Option<(bool, bool)> = None;
                        let mut ray_pick = false;
                        let frame = egui::Frame::new().fill(rgb(0x0a1424)).stroke(Stroke::new(1.0, rgb(0x2a3a58))).corner_radius(8.0).inner_margin(egui::Margin::same(10));
                        let area = egui::Area::new(egui::Id::new("tkt_area")).order(egui::Order::Foreground).fixed_pos(pos).show(&ctx, |u| {
                            frame.show(u, |u| {
                                u.set_width(236.0);
                                if t.compact {
                                    u.label(egui::RichText::new(format!("{}   {:+.2} pts", fmt_price(t.px, tk), t.px - last.c)).monospace().size(14.0).color(Color32::WHITE));
                                } else {
                                    u.horizontal(|u| {
                                        u.label(egui::RichText::new("Price").monospace().color(grey));
                                        let r = u.add(egui::TextEdit::singleline(&mut t.text).desired_width(96.0).font(FontId::monospace(14.0)));
                                        if t.fresh {
                                            r.request_focus();
                                            t.fresh = false;
                                        }
                                        if r.changed() {
                                            if let Ok(v) = t.text.trim().replace(',', "").parse::<f64>() {
                                                if v > 0.0 {
                                                    t.px = (v / tk).round() * tk;
                                                }
                                            }
                                        }
                                        u.label(egui::RichText::new(format!("{:+.2} pts", t.px - last.c)).monospace().size(12.0).color(grey));
                                    });
                                }
                                u.add_space(6.0);
                                let d = t.px - last.c;
                                let opts: Vec<(&str, bool, bool)> = if d > tk * 0.5 {
                                    vec![("Sell limit", false, false), ("Buy stop", true, true)]
                                } else if d < -tk * 0.5 {
                                    vec![("Buy limit", true, false), ("Sell stop", false, true)]
                                } else {
                                    vec![]
                                };
                                if opts.is_empty() {
                                    u.label(egui::RichText::new("That is the last price. Pick a price above or below.").size(13.0).color(rgb(0xff8a8a)));
                                }
                                for (name, buy, stop) in opts {
                                    let acc = if buy { rgb(0x00e676) } else { rgb(0xff4444) };
                                    let b = egui::Button::new(egui::RichText::new(name).monospace().size(14.0).color(Color32::WHITE)).fill(rgb(0x0a1424)).stroke(Stroke::new(1.5, acc)).min_size(Vec2::new(u.available_width(), 30.0));
                                    if u.add(b).clicked() {
                                        fire = Some((buy, stop));
                                    }
                                }
                                if t.compact {
                                    let b = egui::Button::new(egui::RichText::new("Add horizontal ray").monospace().size(14.0).color(Color32::WHITE)).fill(rgb(0x0a1424)).stroke(Stroke::new(1.5, rgb(0x22d3ee))).min_size(Vec2::new(u.available_width(), 30.0));
                                    if u.add(b).clicked() {
                                        ray_pick = true;
                                    }
                                }
                                u.add_space(2.0);
                                u.label(egui::RichText::new(&foot).monospace().size(11.0).color(grey));
                            });
                        });
                        let over_tkt = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.response.rect.contains(p));
                        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || (ctx.input(|i| i.pointer.any_pressed()) && !over_tkt) {
                            keep = false;
                        }
                        if let Some((buy, stop)) = fire {
                            self.ticket_place(&ctx, buy, stop, t.px, last.c);
                            keep = false;
                        }
                        if ray_pick && cs.len() > 0 {
                            let idx = (ri - (plot.right() - t.x) / sp).round().clamp(0.0, (cs.len() - 1) as f32) as usize;
                            self.ray_new(cs[idx].t, t.px);
                            keep = false;
                        }
                        if keep {
                            self.tkt = Some(t);
                        }
                        ctx.request_repaint();
                    }
                }
            }
            // short messages from the order buttons (refusals, "closing")
            {
                let t = self.shared.lock().unwrap().toast.clone();
                if let Some((msg, ok, t0)) = t {
                    if t0.elapsed() < Duration::from_secs(4) {
                        let f = FontId::monospace(15.0);
                        let tw = text_w(&painter, &msg, &f) + 28.0;
                        let r = Rect::from_center_size(Pos2::new(plot.center().x, plot.top() + 36.0), Vec2::new(tw, 32.0));
                        order_tag(&painter, r, if ok { rgb(0x2ee67a) } else { rgb(0xff4d4d) }, &msg, Color32::WHITE, f);
                        ctx.request_repaint_after(Duration::from_millis(400));
                    } else {
                        self.shared.lock().unwrap().toast = None;
                    }
                }
            }

            // ═════════ measure tool (shift + drag): points, ticks, dollars, bars, time ═════════
            if self.drag_mode == 3 && resp.dragged() {
                if let Some(cur) = ctx.input(|i| i.pointer.latest_pos()) {
                    let cur = Pos2::new(cur.x.clamp(plot.left(), plot.right()), cur.y.clamp(plot.top(), plot.bottom()));
                    let idx_of = |x: f32| ri - (plot.right() - x) / sp;
                    let tk0 = if self.sym == "BTC" { 0.01 } else { tick_size(&self.sym) }; // spot BTC measures on cents (web chart)
                    let snap = |p: f64| (p / tk0).round() * tk0; // like TradingView, measure from tick to tick
                    if self.meas.is_none() {
                        if let Some(p0) = self.meas_p0 {
                            self.meas = Some((idx_of(p0.x).round(), snap(p_of(p0.y)), idx_of(p0.x).round(), snap(p_of(p0.y))));
                        }
                    }
                    if let Some(m) = self.meas.as_mut() {
                        m.2 = idx_of(cur.x).round();
                        m.3 = snap(p_of(cur.y));
                    }
                }
            }
            if let Some((i0, p0, i1, p1)) = self.meas {
                let up = p1 >= p0;
                let col = if up { Color32::from_rgb(41, 121, 255) } else { Color32::from_rgb(242, 54, 69) };
                let (x0, x1) = (x_of(i0), x_of(i1));
                let (y0, y1) = (y_of(p0), y_of(p1));
                let rect = Rect::from_min_max(Pos2::new(x0.min(x1), y0.min(y1)), Pos2::new(x0.max(x1), y0.max(y1)));
                painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 55));
                painter.rect_stroke(rect, 0.0, Stroke::new(1.0, col), egui::StrokeKind::Inside);
                let c = rect.center();
                painter.line_segment([Pos2::new(rect.left(), c.y), Pos2::new(rect.right(), c.y)], Stroke::new(1.0, col));
                painter.line_segment([Pos2::new(c.x, rect.top()), Pos2::new(c.x, rect.bottom())], Stroke::new(1.0, col));
                let hx = if x1 >= x0 { rect.right() } else { rect.left() };
                let hs = if x1 >= x0 { -7.0 } else { 7.0 };
                painter.add(egui::Shape::convex_polygon(vec![Pos2::new(hx, c.y), Pos2::new(hx + hs, c.y - 4.0), Pos2::new(hx + hs, c.y + 4.0)], col, Stroke::NONE));
                let (vy, vs) = if up { (rect.top(), 7.0) } else { (rect.bottom(), -7.0) };
                painter.add(egui::Shape::convex_polygon(vec![Pos2::new(c.x, vy), Pos2::new(c.x - 4.0, vy + vs), Pos2::new(c.x + 4.0, vy + vs)], col, Stroke::NONE));

                // label
                let pts = p1 - p0;
                let tk = tick_size(&self.sym);
                let dec = if tk >= 0.01 { 2 } else { 4 };
                let sign = if pts >= 0.0 { "+" } else { "-" };
                let money = |v: f64| -> String {
                    let a = v.abs();
                    let body = if a >= 10.0 { format!("{:.0}", a) } else { format!("{:.2}", a) };
                    let mut out = String::new();
                    let (int, frac) = match body.split_once('.') { Some((i, f)) => (i.to_string(), format!(".{f}")), None => (body.clone(), String::new()) };
                    for (k, ch) in int.chars().enumerate() {
                        if k > 0 && (int.len() - k) % 3 == 0 { out.push(','); }
                        out.push(ch);
                    }
                    format!("{}${}{}", if v < 0.0 { "-" } else { "" }, out, frac)
                };
                let mut lines: Vec<String> = vec![format!("{sign}{:.dec$}  ·  {:.0} ticks", pts.abs(), (pts.abs() / tk).round())];
                let pv: Option<f64> = match self.sym.as_str() { "ES" => Some(50.0), "NQ" => Some(20.0), "CL" => Some(1000.0), "GC" => Some(100.0), "NG" => Some(10000.0), _ => None };
                if let Some(pv) = pv {
                    let ex: &[(&str, f64)] = match self.sym.as_str() {
                        "ES" => &[("MES", 5.0), ("NES", 0.5)],
                        "NQ" => &[("MNQ", 2.0), ("NNQ", 0.2)],
                        "CL" => &[("QM", 500.0), ("MCL", 100.0)],
                        "GC" => &[("MGC", 10.0), ("1OZ", 1.0)],
                        "NG" => &[("QG", 2500.0), ("MNG", 1000.0)],
                        _ => &[],
                    };
                    lines.push(format!("{} (1 {})", money(pts * pv), self.sym));
                    if !ex.is_empty() {
                        lines.push(ex.iter().map(|(n, v)| format!("{} ({})", money(pts * v), n)).collect::<Vec<_>>().join("  ·  "));
                    }
                }
                let nb = ((i1 - i0).abs().round() as i64).max(0);
                let secs_d = (l_to_t(i1 as f64) - l_to_t(i0 as f64)).abs() as i64;
                let dur = if secs_d >= 86400 { format!("{}d {}h", secs_d / 86400, (secs_d % 86400) / 3600) } else if secs_d >= 3600 { format!("{}h {:02}m", secs_d / 3600, (secs_d % 3600) / 60) } else { format!("{}m", secs_d / 60) };
                lines.push(format!("{nb} bars  ·  {dur}"));
                let w0 = lines.iter().map(|t| painter.layout_no_wrap(t.clone(), FontId::monospace(13.0), Color32::WHITE).size().x).fold(0.0f32, f32::max) + 22.0;
                if w0 > self.meas_w { self.meas_w = w0; }
                let w = self.meas_w; // only ever grows while measuring, so the box doesn't resize under the cursor
                let h = lines.len() as f32 * 19.0 + 10.0;
                let lx = (c.x - w / 2.0).clamp(plot.left() + 2.0, (plot.right() - w - 2.0).max(plot.left() + 2.0));
                let mut ly = rect.top() - h - 8.0; // always above the box (no flip when dragging past the start point)
                if ly < plot.top() + 2.0 { ly = rect.bottom() + 8.0; }
                if ly + h > plot.bottom() - 2.0 { ly = (plot.bottom() - h - 2.0).max(plot.top() + 2.0); }
                tag_box(&painter, Rect::from_min_size(Pos2::new(lx, ly), Vec2::new(w, h)), col);
                for (k, t) in lines.iter().enumerate() {
                    painter.text(Pos2::new(lx + 11.0, ly + 5.0 + k as f32 * 19.0), Align2::LEFT_TOP, t, FontId::monospace(13.0), Color32::WHITE);
                }
            }
            // ═════════ OR button: bottom left of the chart, one switch for every chart (shared with the web chart and the phone) ═════════
            if !is_range {
                let br = Rect::from_min_size(Pos2::new(plot.left() + 8.0, plot.bottom() - 18.0 - 28.0), Vec2::new(34.0, 28.0));
                let bsp = if hid { None } else { Some(ui.interact(br, egui::Id::new("or_btn"), Sense::click()).on_hover_text("Opening ranges: year (first quarter), quarter, first month of the quarter, month, week")) }; // HIDE ALL: no button, the O key still works
                if bsp.as_ref().map_or(false, |b| b.clicked()) || self.hk == Some('o') {
                    let _g = OR_FILE.lock().unwrap_or_else(|e| e.into_inner());
                    self.or_on = !self.or_on;
                    self.or_ts = now_ms().max(self.or_ts + 1).max(or_read().0 + 1);
                    or_write(self.or_ts, self.or_on);
                    ctx.request_repaint();
                }
                if let Some(bsp) = &bsp {
                    if bsp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let col = if self.or_on { rgb(0xe2e8f0) } else { rgb(0xc9a84c) };
                    painter.rect_filled(br, 3.0, if self.or_on { rgb(0x1a2432) } else { hexc(0x040d1a, 0.85) });
                    painter.rect_stroke(br, 3.0, Stroke::new(1.0, if self.or_on || bsp.hovered() { rgb(0xe2e8f0) } else { rgb(0x1e3d73) }), egui::StrokeKind::Inside);
                    painter.text(br.center(), Align2::CENTER_CENTER, "OR", FontId::monospace(12.0), col);
                }
            }
            // ═════════ linked crosshair (other window's pointer) ═════════
            let xh_area = Rect::from_min_max(plot.min, Pos2::new(plot.right(), plot.bottom() + entry_h)); // price plot + ENTRY pane
            let hovering = resp.hover_pos().map_or(false, |p| xh_area.contains(p));
            if let Some(g) = self.link_g {
                if hovering && !self.xh_off {
                    if let Some(pos) = resp.hover_pos() {
                        let l = (ri - (plot.right() - pos.x) / sp) as f64;
                        let tm = if !is_range {
                            l_to_t(l) as i64
                        } else if l > (n - 1) as f64 + 0.5 {
                            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) // right of the newest range bar is "now", not 5 minutes a slot
                        } else {
                            cs[l.round().max(0.0) as usize].t // the candle under the pointer
                        };
                        let price = if pos.y <= plot.bottom() { p_of(pos.y).to_string() } else { "null".into() }; // the ENTRY pane has no price
                        let _ = self.link_tx.send(format!("{{\"id\":\"{}\",\"g\":{},\"t\":\"xh\",\"time\":{},\"price\":{},\"rng\":{}}}", self.link_id, g, tm, price, is_range));
                        self.link_xh = None;
                        self.link_xh_sent = true;
                    }
                } else if self.link_xh_sent {
                    self.link_xh_sent = false;
                    let _ = self.link_tx.send(format!("{{\"id\":\"{}\",\"g\":{},\"t\":\"xhc\"}}", self.link_id, g));
                }
            }
            if !hovering && !self.xh_off {
                if let Some((tm, pr, _)) = self.link_xh {
                    let mut l = t_to_l(tm as f64);
                    if is_1k || self.link_xh_rng != is_range {
                        l = l.floor().min((n - 1) as f64); // 400R <-> timeframe: sit on the candle that was trading then (the newest one covers everything up to now)
                    }
                    let x = snapc(x_of(l as f32));
                    let y = snapc(y_of(pr));
                    let col = Stroke::new(hair, Color32::from_rgb(120, 140, 175));
                    if x >= plot.left() && x <= plot.right() {
                        painter.add(egui::Shape::dashed_line(&[Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom() + entry_h)], col, 4.0, 4.0));
                    }
                    if y >= plot.top() && y <= plot.bottom() {
                        painter.add(egui::Shape::dashed_line(&[Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)], col, 4.0, 4.0));
                        let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, y - 10.0), Vec2::new(AXIS_W - 4.0, 20.0));
                        tag_box(&painter, r, Color32::from_rgb(60, 72, 96));
                        painter.text(r.center(), Align2::CENTER_CENTER, fmt_price(pr, step), FontId::monospace(13.0), Color32::WHITE);
                    }
                }
            }
            // ═════════ crosshair + readout ═════════
            let hov_now = resp.hover_pos().filter(|p| xh_area.contains(*p));
            if hov_now.is_some() {
                self.xh_last = hov_now;
            }
            let fa = ctx.animate_bool_with_time(egui::Id::new("xh_fade"), hov_now.is_some() && !self.xh_off, 0.12); // crosshair fades in / out
            if let Some(pos) = hov_now.or(if fa > 0.0 { self.xh_last } else { None }) {
                let idx = ((ri - (plot.right() - pos.x) / sp).round() as i64).clamp(0, n as i64 - 1) as usize;
                let c = cs[idx];
                if fa > 0.0 {
                    let wh = Color32::WHITE.gamma_multiply(fa);
                    let tagc = Color32::from_rgb(60, 72, 96).gamma_multiply(fa);
                    let dash = |a: Pos2, b: Pos2| {
                        painter.add(egui::Shape::dashed_line(&[a, b], Stroke::new(hair, Color32::from_rgb(120, 140, 175).gamma_multiply(fa)), 4.0, 4.0));
                    };
                    dash(Pos2::new(plot.left(), snapc(pos.y)), Pos2::new(plot.right(), snapc(pos.y)));
                    dash(Pos2::new(snapc(pos.x), plot.top()), Pos2::new(snapc(pos.x), plot.bottom() + entry_h));
                    if pos.y <= plot.bottom() { // no price tag over the indicator
                        let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, pos.y - 10.0), Vec2::new(AXIS_W - 4.0, 20.0));
                        tag_box(&painter, r, tagc);
                        painter.text(r.center(), Align2::CENTER_CENTER, fmt_price(p_of(pos.y), step), FontId::monospace(13.0), wh);
                    } else if let Some((rt, rh, rlo, rhi)) = rsi_map { // over the RSI pane: the RSI value at the pointer
                        let v = (rhi - ((pos.y - rt) / rh) as f64 * (rhi - rlo)).clamp(0.0, 100.0);
                        let r = Rect::from_min_size(Pos2::new(plot.right() + 2.0, pos.y - 10.0), Vec2::new(AXIS_W - 4.0, 20.0));
                        tag_box(&painter, r, tagc);
                        painter.text(r.center(), Align2::CENTER_CENTER, format!("{:.2}", v), FontId::monospace(13.0), wh);
                    }
                    let d = et(c.t);
                    let tl = if secs >= 86400 && !is_1k { d.format("%a %d %b %Y").to_string() } else { d.format("%a %d %b %Y  %H:%M").to_string() };
                    let tw = 150.0;
                    let r = Rect::from_min_size(Pos2::new((pos.x - tw / 2.0).clamp(plot.left(), plot.right() - tw), plot.bottom() + entry_h + 3.0), Vec2::new(tw, 20.0));
                    tag_box(&painter, r, tagc);
                    painter.text(r.center(), Align2::CENTER_CENTER, tl, FontId::monospace(12.0), wh);
                }
                // the O/H/L/C readout stays even with the crosshair lines hidden
                let ra = if self.xh_off { 1.0 } else { fa };
                let chg = c.c - c.o;
                painter.text(
                    Pos2::new(plot.left() + 10.0, plot.top() + 8.0),
                    Align2::LEFT_TOP,
                    format!("O {:.2}  H {:.2}  L {:.2}  C {:.2}  {:+.2}", c.o, c.h, c.l, c.c, chg),
                    FontId::monospace(13.0),
                    (if chg >= 0.0 { UP_FILL } else { DN_FILL }).gamma_multiply(ra),
                );
            }
            painter.text(
                Pos2::new(plot.left() + 10.0, plot.top() + 28.0),
                Align2::LEFT_TOP,
                if is_1k { format!("{} · 1k (1000 pts)", self.sym) } else if is_range { let nrc = self.shared.lock().unwrap().nt_r.get(&self.sym).map_or(0, |v| v.len()); if nrc >= 2 { format!("{} · {}-tick range ({} pts)", self.sym, RANGE_TICKS, RANGE_TICKS * tick_size(&self.sym)) } else { format!("{} · {}-tick range ({} pts){}", self.sym, RANGE_TICKS, RANGE_TICKS * tick_size(&self.sym), if self.shared.lock().unwrap().src == "NT" { " · waiting for NinjaTrader 400R bars" } else { "" }) } } else { format!("{} · {}", self.sym, self.tf) },
                FontId::proportional(13.0),
                Color32::from_rgb(120, 140, 175),
            );
            // 4H / 8H close: amber glow round the whole chart (price scale, bottom lane and time row too) for the last 5 minutes, a cyan flash at the close, then the pop-up for 8 s
            {
                let ca = self.ca_now();
                let glow = |a: f32, col: u32, depth: f32| {
                    // the fade: rings joined into one smooth mesh, so the corners have no steps
                    let mut m = egui::Mesh::default();
                    for i in 0..=8u32 {
                        let (r, f) = (full.shrink(1.0 + i as f32 * depth), 1.0 - i as f32 / 8.0);
                        for p in [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()] {
                            m.colored_vertex(p, hexc(col, a * 0.22 * f * f));
                        }
                        if i > 0 {
                            for k in 0..4u32 {
                                let (o, q, n) = ((i - 1) * 4, i * 4, (k + 1) % 4);
                                m.add_triangle(o + k, o + n, q + k);
                                m.add_triangle(o + n, q + n, q + k);
                            }
                        }
                    }
                    painter.add(egui::Shape::mesh(m));
                    painter.rect_stroke(full.shrink(1.0), 4.0, Stroke::new(2.0, hexc(col, a)), egui::StrokeKind::Inside);
                };
                if ca.0 == 3 {
                    let ts = (now_ms() % 2000) as f32 / 1000.0; // 2 s breathing
                    glow(0.15 + 0.7 * (0.5 - 0.5 * (ts * std::f32::consts::PI).cos()), 0xffab00, 4.0);
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                if let Some(t0) = self.ca_flash {
                    let e = t0.elapsed().as_secs_f32();
                    if e < 2.1 {
                        let p = (e % 0.7) / 0.7;
                        glow(if p < 0.35 { p / 0.35 } else { (1.0 - p) / 0.65 }, 0x00d4d4, 9.0);
                        ctx.request_repaint();
                    } else {
                        self.ca_flash = None;
                    }
                }
                if let Some((parts, t0)) = self.ca_toast.clone() {
                    let e = t0.elapsed().as_secs_f32();
                    if e < 8.0 && !parts.is_empty() {
                        // as in the mockup: clock icon, title line, then each candle's colour and the time
                        let (f1, f2) = (FontId::proportional(14.0), FontId::proportional(12.0));
                        let w1 = text_w(&painter, &parts[0].0, &f1);
                        let w2: f32 = parts[1..].iter().map(|p| text_w(&painter, &p.0, &f2)).sum();
                        let busy = self.shared.lock().unwrap().toast.as_ref().map_or(false, |t| t.2.elapsed() < Duration::from_secs(4)); // an order message is up: sit below it
                        let r = Rect::from_min_size(Pos2::ZERO, Vec2::new((w1.max(w2) + 14.0 + 34.0 + 12.0 + 40.0).min(plot.width() - 16.0), 58.0));
                        let r = r.translate(Vec2::new(plot.center().x - r.width() / 2.0, plot.top() + if busy { 62.0 } else { 12.0 }));
                        painter.rect_filled(r, 14.0, hexc(0x09142a, 0.96));
                        painter.rect_stroke(r, 14.0, Stroke::new(1.0, hexc(0xffffff, 0.09)), egui::StrokeKind::Inside);
                        let cyan = rgb(0x22d3ee);
                        let ic = Rect::from_min_size(Pos2::new(r.left() + 14.0, r.center().y - 17.0), Vec2::new(34.0, 34.0));
                        painter.rect_filled(ic, 10.0, hexc(0x22d3ee, 0.15));
                        let c = ic.center();
                        painter.circle_stroke(c, 7.5, Stroke::new(1.8, cyan));
                        painter.line_segment([c, Pos2::new(c.x, c.y - 4.5)], Stroke::new(1.8, cyan));
                        painter.line_segment([c, Pos2::new(c.x + 3.0, c.y + 2.0)], Stroke::new(1.8, cyan));
                        let x0 = ic.right() + 12.0;
                        painter.text(Pos2::new(x0, r.top() + 11.0), Align2::LEFT_TOP, &parts[0].0, FontId::new(14.0, egui::FontFamily::Proportional), Color32::WHITE);
                        let mut x = x0;
                        for (t, c) in &parts[1..] {
                            painter.text(Pos2::new(x, r.top() + 31.0), Align2::LEFT_TOP, t, f2.clone(), rgb(*c));
                            x += text_w(&painter, t, &f2);
                        }
                        let xr = Pos2::new(r.right() - 18.0, r.center().y);
                        let xs = Stroke::new(1.4, hexc(0xe8f0ff, 0.5));
                        painter.line_segment([xr + Vec2::new(-4.0, -4.0), xr + Vec2::new(4.0, 4.0)], xs);
                        painter.line_segment([xr + Vec2::new(-4.0, 4.0), xr + Vec2::new(4.0, -4.0)], xs);
                        painter.rect_filled(Rect::from_min_size(Pos2::new(r.left() + 8.0, r.bottom() - 3.0), Vec2::new((r.width() - 16.0) * (1.0 - e / 8.0), 3.0)), 1.5, cyan);
                        ctx.request_repaint_after(Duration::from_millis(100));
                    } else {
                        self.ca_toast = None;
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        });
        if self.tp_cmd_now.take().is_some() {
            self.shared.lock().unwrap().toast = Some(("No open trade here".to_string(), false, std::time::Instant::now()));
        }
        self.trade_panel(&ctx);
        self.trade_persist(&ctx);
    }
}

/// Windows 11: paints the window's own title bar (DWM caption colour). Older Windows ignores it and keeps the normal bar.
#[cfg(windows)]
fn set_title_green(frame: &eframe::Frame, green: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const u32, size: u32) -> i32;
    }
    let Ok(h) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(w) = h.as_raw() else { return };
    let hwnd = w.hwnd.get();
    // COLORREF is 0x00BBGGRR; 0xFFFFFFFF puts the default back
    let (cap, txt): (u32, u32) = if green { (0x0062_B800, 0x000F_2104) } else { (0xFFFF_FFFF, 0xFFFF_FFFF) };
    unsafe {
        DwmSetWindowAttribute(hwnd, 35, &cap, 4); // DWMWA_CAPTION_COLOR
        DwmSetWindowAttribute(hwnd, 36, &txt, 4); // DWMWA_TEXT_COLOR
    }
}
#[cfg(not(windows))]
fn set_title_green(_frame: &eframe::Frame, _green: bool) {}

// ───────── window fit (Windows) ─────────
// A Windows window has ~8px (x display scale) of INVISIBLE resize border on the left, right and bottom. A window placed with --pos lands that far inside where it was
// asked for (the strip beside it shows whatever is behind), can open taller than the screen, and a maximized window can leave the frame colour showing at the sides.
// fit_window measures the real visible frame (DWM extended frame bounds) against the monitor work area and moves / sizes the window so the VISIBLE frame is where it should be.
static WINFIX_POS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); // the window was started with --pos
static WINFIX_START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); // the one-time --pos correction has been done
static WINFIX_ZOOM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static WINFIX_TRIES: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0); // corrections tried in the current state (max 3, so it can never fight the system)
static WINFIX_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

#[cfg(windows)]
fn fit_window(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::Ordering::Relaxed;
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rc {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
    }
    #[repr(C)]
    struct MonInfo {
        cb: u32,
        monitor: Rc,
        work: Rc,
        flags: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowRect(h: isize, r: *mut Rc) -> i32;
        fn IsZoomed(h: isize) -> i32;
        fn IsIconic(h: isize) -> i32;
        fn MonitorFromWindow(h: isize, flags: u32) -> isize;
        fn GetMonitorInfoW(m: isize, mi: *mut MonInfo) -> i32;
        fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    }
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(h: isize, attr: u32, v: *mut Rc, size: u32) -> i32;
    }
    let Ok(h) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(w) = h.as_raw() else { return };
    let hwnd = w.hwnd.get();
    let t0 = *WINFIX_T0.get_or_init(std::time::Instant::now);
    unsafe {
        if IsIconic(hwnd) != 0 {
            return;
        }
        let zoomed = IsZoomed(hwnd) != 0;
        if WINFIX_ZOOM.swap(zoomed, Relaxed) != zoomed {
            WINFIX_TRIES.store(0, Relaxed); // maximized / restored: a fresh state, fresh tries
        }
        let (mut rect, mut vis) = (Rc::default(), Rc::default());
        if GetWindowRect(hwnd, &mut rect) == 0 || DwmGetWindowAttribute(hwnd, 9, &mut vis, 16) != 0 {
            return; // 9 = DWMWA_EXTENDED_FRAME_BOUNDS (the visible frame, without the invisible border)
        }
        let mut mi = MonInfo { cb: std::mem::size_of::<MonInfo>() as u32, monitor: Rc::default(), work: Rc::default(), flags: 0 };
        if GetMonitorInfoW(MonitorFromWindow(hwnd, 2), &mut mi) == 0 {
            return; // 2 = MONITOR_DEFAULTTONEAREST
        }
        let wa = mi.work;
        // invisible border thickness on each side
        let (bl, bt, br, bb) = (vis.l - rect.l, vis.t - rect.t, rect.r - vis.r, rect.b - vis.b);
        if bl < 0 || bt < 0 || br < 0 || bb < 0 || bl > 40 || br > 40 || bb > 40 || bt > 40 {
            return; // not a normal frame: leave it alone
        }
        // where the VISIBLE frame should be
        let (l, t, r, b);
        if zoomed {
            (l, t, r, b) = (wa.l, wa.t, wa.r, wa.b);
        } else if t0.elapsed() < Duration::from_secs(4) {
            // just opened: the requested --pos is where the visible frame should start (the window rect was placed there, so the frame sits bl / bt inside it)
            let (x0, y0) = if WINFIX_POS.load(Relaxed) && !WINFIX_START.swap(true, Relaxed) { (rect.l, rect.t) } else { (vis.l, vis.t) };
            let wd = (vis.r - vis.l).min(wa.r - wa.l);
            let ht = (vis.b - vis.t).min(wa.b - wa.t); // never taller / wider than the screen
            let x = x0.clamp(wa.l, (wa.r - wd).max(wa.l));
            let y = y0.clamp(wa.t, (wa.b - ht).max(wa.t));
            (l, t, r, b) = (x, y, x + wd, y + ht);
        } else {
            return; // later on the window is the user's: never move it
        }
        let want = Rc { l: l - bl, t: t - bt, r: r + br, b: b + bb };
        let near = |a: i32, c: i32| (a - c).abs() <= 1;
        if near(want.l, rect.l) && near(want.t, rect.t) && near(want.r, rect.r) && near(want.b, rect.b) {
            return;
        }
        if WINFIX_TRIES.fetch_add(1, Relaxed) >= 3 {
            return;
        }
        // SWP_NOZORDER | SWP_NOACTIVATE
        SetWindowPos(hwnd, 0, want.l, want.t, want.r - want.l, want.b - want.t, 0x0004 | 0x0010);
    }
}
#[cfg(not(windows))]
fn fit_window(_frame: &eframe::Frame) {}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let get = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let sym = canon_sym(&get("--sym").unwrap_or_else(|| "NQ".into()));
    let asked = sym.clone();
    let sym = if SYMS.iter().any(|s| s.0 == sym) { sym } else { "NQ".to_string() };
    let note = if asked != sym { format!("{asked} isn't in the GPU chart yet - showing {sym}") } else { String::new() };
    let tf = canon_tf(&get("--tf").unwrap_or_else(|| "5m".into()));
    let tf = if (tf == "400R" || tf == "1k") && sym != "NQ" { "5m".to_string() } else { tf }; // 400R and 1k are NQ only
    let tok = std::env::var("EDGE_OANDA_TOKEN").unwrap_or_default();
    let base = std::env::var("EDGE_OANDA_BASE").unwrap_or_else(|_| "https://api-fxpractice.oanda.com".into());
    // --pos x,y and --size w,h (logical points) place the window beside the EDGE window; both optional
    let pair = |k: &str| -> Option<(f32, f32)> {
        let v = get(k)?;
        let (a, b) = v.split_once(',')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    };
    let (w, h) = pair("--size").map(|(w, h)| (w.clamp(500.0, 4000.0), (h - 32.0).clamp(350.0, 3000.0))).unwrap_or((1300.0, 850.0));
    let mut vb = egui::ViewportBuilder::default().with_title(format!("{sym} {tf} — Matrix")).with_inner_size([w, h]).with_min_inner_size([500.0, 350.0]);
    vb = vb.with_icon(egui::IconData { rgba: include_bytes!("../icon_rgba.bin").to_vec(), width: 64, height: 64 });
    if let Some((x, y)) = pair("--pos") {
        WINFIX_POS.store(true, std::sync::atomic::Ordering::Relaxed);
        vb = vb.with_position([x, y]);
    }
    let lg = get("--link").and_then(|v| v.parse::<usize>().ok()).filter(|g| *g < LINK_COLORS.len());
    let opts = eframe::NativeOptions { viewport: vb, multisampling: 4, ..Default::default() };
    eframe::run_native("EDGE Matrix", opts, Box::new(move |cc| Ok(Box::new({ let mut a = App::new(cc, sym, tf, base, tok); a.note = note.clone(); a.intraday = args.iter().any(|x| x == "--intraday"); a.link_g = lg; a }))))
}