#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{webview::NewWindowResponse, Manager, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_window_state::StateFlags;

static CHILD_COUNT: AtomicUsize = AtomicUsize::new(0);
/// GPU chart processes started by this app; they are closed when the main EDGE window closes.
static CHARTS: Mutex<Vec<std::process::Child>> = Mutex::new(Vec::new());

fn close_native_charts() {
    if let Ok(mut v) = CHARTS.lock() {
        for c in v.iter_mut() {
            let _ = c.kill();
        }
        v.clear();
    }
}
/// NinjaTrader (EdgeFeed) connections on 127.0.0.1:7880 — while at least one is open, NinjaTrader counts as "up".
static NT_CONNS: AtomicUsize = AtomicUsize::new(0);
/// Recently received closed trades (JSON lines). Re-sent for a short while so a trade that arrives while the page is still
/// loading is not lost; the page ignores repeats by trade id.
static NT_RECENT: Mutex<Vec<(Instant, String)>> = Mutex::new(Vec::new());

/// Make a received line safe inside a single-quoted JS string.
fn js_quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\'' => o.push_str("\\'"),
            c if (c as u32) < 32 || c == '\u{2028}' || c == '\u{2029}' => {}
            c => o.push(c),
        }
    }
    o
}

fn push_to_page(app: &tauri::AppHandle, js: String) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.eval(js);
    }
}

fn trade_js(line: &str) -> String {
    format!(
        "try{{(window.__edgeNtQ=window.__edgeNtQ||[]).push(JSON.parse('{}').trade);window.edgeNtTrade&&window.edgeNtTrade();}}catch(e){{}}",
        js_quote(line)
    )
}

/// Auto-import link: EdgeFeed (inside NinjaTrader) connects here, sends a heartbeat and each closed trade.
/// The page learns "NinjaTrader is up" every 2 s and receives trades through window.__edgeNtQ.
fn nt_link(app: tauri::AppHandle) {
    let port: u16 = std::env::var("EDGE_TRADE_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(7880);
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return };
    {
        let app = app.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let up = NT_CONNS.load(Ordering::SeqCst) > 0;
            let mut js = format!("window.edgeNtPing&&window.edgeNtPing({});", up);
            if let Ok(mut v) = NT_RECENT.lock() {
                v.retain(|(t, _)| t.elapsed() < Duration::from_secs(45));
                for (_, l) in v.iter() {
                    js.push_str(&trade_js(l));
                }
            }
            push_to_page(&app, js);
        });
    }
    for st in listener.incoming().flatten() {
        NT_CONNS.fetch_add(1, Ordering::SeqCst);
        let app = app.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(st).lines().map_while(Result::ok) {
                if line.len() > 8192 || !line.starts_with("{\"trade\":") {
                    continue;
                }
                if let Ok(mut v) = NT_RECENT.lock() {
                    v.push((Instant::now(), line.clone()));
                    if v.len() > 50 {
                        v.remove(0);
                    }
                }
                push_to_page(&app, trade_js(&line));
            }
            NT_CONNS.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Is NinjaTrader running (whether or not EdgeFeed has connected)?
#[cfg(windows)]
fn nt_running() -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq NinjaTrader.exe", "/NH"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_or(false, |o| String::from_utf8_lossy(&o.stdout).contains("NinjaTrader.exe"))
}
#[cfg(not(windows))]
fn nt_running() -> bool {
    false
}

/// Is a GPU chart started by this app still running?
fn gpu_running() -> bool {
    CHARTS.lock().map_or(false, |mut v| v.iter_mut().any(|c| matches!(c.try_wait(), Ok(None))))
}

/// Tells the page every 5 s how long NinjaTrader and the GPU chart have been running (-1 = closed), so its error log
/// only reports them while they are open.
fn proc_watch(app: tauri::AppHandle) {
    let (mut nt, mut gpu): (Option<Instant>, Option<Instant>) = (None, None);
    let secs = |t: Option<Instant>| t.map_or(-1, |t| t.elapsed().as_secs() as i64);
    loop {
        nt = if nt_running() { nt.or_else(|| Some(Instant::now())) } else { None };
        gpu = if gpu_running() { gpu.or_else(|| Some(Instant::now())) } else { None };
        push_to_page(&app, format!("window.__edgeProc={{nt:{},gpu:{}}};", secs(nt), secs(gpu)));
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Where the NinjaTrader "NQ Bar History" indicator writes its export. EDGE_NT_EXPORT overrides the path.
fn nt_export_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("EDGE_NT_EXPORT") {
        return Some(std::path::PathBuf::from(p));
    }
    let p = std::path::PathBuf::from(std::env::var("USERPROFILE").ok()?)
        .join("Documents")
        .join("NinjaTrader 8")
        .join("edge_bars_export.csv");
    p.exists().then_some(p)
}

/// Days since 1970-01-01 for a calendar date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// NQ expires on the third Friday of Mar/Jun/Sep/Dec and the volume moves to the next contract about a week earlier.
/// The window runs from 14 days before expiry to 5 days after it. `today` is days since 1970-01-01.
fn in_roll_window(today: i64) -> bool {
    let y0 = 1970 + today / 365;
    for y in (y0 - 1)..=(y0 + 1) {
        for m in [3, 6, 9, 12] {
            let first = days_from_civil(y, m, 1);
            let weekday = (first + 4).rem_euclid(7); // 0 = Sunday (1970-01-01 was a Thursday)
            let expiry = first + (5 - weekday).rem_euclid(7) + 14; // third Friday
            if today >= expiry - 14 && today <= expiry + 5 {
                return true;
            }
        }
    }
    false
}

/// Hands the exported 400R bar file to the page (window.edgeNtBars) around a contract roll. The page decides whether to
/// import. Outside the roll window this only looks at the date once an hour. Inside it, it checks the file every 30 s,
/// sends it when it is new, repeats that for the first 2 minutes (a page that is still loading gets it), then every
/// 10 minutes. Same one-way push as the trade link: no command for the web page to call, no file access for it.
fn nt_bars_watch(app: tauri::AppHandle) {
    let mut pushed_mtime: Option<std::time::SystemTime> = None;
    let mut pushed_at: Option<Instant> = None;
    let mut changed_at = Instant::now();
    let mut window_since: Option<Instant> = None; // when the current roll window was first seen
    let mut missing_told = false;
    loop {
        let now = std::time::SystemTime::now();
        let today = now.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64 / 86400).unwrap_or(0);
        if !in_roll_window(today) {
            pushed_mtime = None;
            pushed_at = None;
            window_since = None;
            missing_told = false;
            std::thread::sleep(Duration::from_secs(3600));
            continue;
        }
        let since = *window_since.get_or_insert_with(Instant::now);
        'work: {
            let found = nt_export_path().and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m)));
            let Some((path, meta)) = found else {
                // no file during a roll window: tell the page once, after it has had time to load
                if !missing_told && since.elapsed() > Duration::from_secs(40) {
                    push_to_page(&app, "try{window.edgeNtMissing&&window.edgeNtMissing();}catch(e){}".to_string());
                    missing_told = true;
                }
                break 'work;
            };
            let Ok(mtime) = meta.modified() else { break 'work };
            // only read a file that has been still for 5 s (the exporter may still be writing it)
            let still = now.duration_since(mtime).map_or(false, |d| d >= Duration::from_secs(5));
            if !still || meta.len() > 8_000_000 {
                break 'work;
            }
            let new_file = pushed_mtime != Some(mtime);
            if new_file {
                changed_at = Instant::now();
            }
            let gap = if changed_at.elapsed() < Duration::from_secs(120) { Duration::from_secs(25) } else { Duration::from_secs(600) };
            if !(new_file || pushed_at.map_or(true, |t| t.elapsed() >= gap)) {
                break 'work;
            }
            let Ok(csv) = std::fs::read_to_string(&path) else { break 'work };
            if !csv.starts_with("unix,open,high,low,close,done") {
                break 'work;
            }
            let ms = mtime.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let lit = serde_json::to_string(&csv).unwrap_or_default();
            push_to_page(&app, format!("try{{window.edgeNtBars&&window.edgeNtBars({},{});}}catch(e){{}}", lit, ms));
            pushed_at = Some(Instant::now());
            pushed_mtime = Some(mtime);
        }
        std::thread::sleep(Duration::from_secs(30));
    }
}

const DESKTOP_FLAG: &str = "window.__EDGE_DESKTOP = true; window.__EDGE_TB = true;";

/// External link windows have no EDGE title bar (the site's page is not ours), so draw a floating close button.
/// It lives in a closed shadow root so the site's CSS cannot touch it. Clicking it navigates to a dummy host that
/// `on_navigation` below catches and turns into a window close.
const LINK_X: &str = r##"(function(){if(window.top!==window)return;function add(){if(document.getElementById('__edge_x_host'))return;var h=document.createElement('div');h.id='__edge_x_host';h.style.cssText='position:fixed;top:8px;right:8px;z-index:2147483647';var s=h.attachShadow({mode:'closed'});s.innerHTML='<button title="Close" style="all:initial;width:30px;height:30px;display:flex;align-items:center;justify-content:center;background:rgba(20,20,20,.85);color:#fff;border:1px solid rgba(255,255,255,.35);border-radius:50%;font:16px/1 sans-serif;cursor:pointer;box-shadow:0 2px 8px rgba(0,0,0,.5)">\u2715</button>';s.firstChild.onclick=function(){location.href='https://edge-close.invalid/';};(document.body||document.documentElement).appendChild(h);}if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',add);else add();})();"##;

/// Only letters/digits, so nothing odd can reach the child's command line.
fn clean(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect()
}

/// The GPU chart button opens ?native=chart&sym=..&tf=..#t=<token>. Start edge-chart.exe (next to this exe),
/// hand it the saved OANDA token through its environment, and report whether it started.
/// The token only travels inside this app: the URL is never navigated to, and the fragment is never sent anywhere.
fn launch_native_chart(app: &tauri::AppHandle, url: &Url) -> bool {
    let (mut sym, mut tf) = ("NQ".to_string(), "5m".to_string());
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "sym" => sym = clean(&v),
            "tf" => tf = clean(&v),
            _ => {}
        }
    }
    let tok = url.fragment().and_then(|f| f.strip_prefix("t=")).unwrap_or("").to_string();
    let exe = match std::env::current_exe() {
        Ok(p) => p.with_file_name("edge-chart.exe"),
        Err(_) => return false,
    };
    if !exe.exists() {
        return false;
    }
    // open the GPU chart right next to the EDGE window: same top, same height, same width, on its right side
    let mut geo: Vec<String> = vec![];
    if let Some(w) = app.get_webview_window("main") {
        if let (Ok(p), Ok(sz), Ok(sf)) = (w.outer_position(), w.outer_size(), w.scale_factor()) {
            let sf = if sf > 0.0 { sf } else { 1.0 };
            let (mut x, y) = ((p.x as f64 + sz.width as f64) / sf, p.y as f64 / sf);
            let (cw, ch) = (sz.width as f64 / sf, sz.height as f64 / sf);
            // no room to the right of EDGE on this monitor: tuck the chart against the monitor's right edge instead
            if let Ok(Some(m)) = w.current_monitor() {
                let right = (m.position().x as f64 + m.size().width as f64) / sf;
                if x + cw > right {
                    x = (right - cw).max(0.0);
                }
            }
            geo = vec!["--pos".into(), format!("{:.0},{:.0}", x, y), "--size".into(), format!("{:.0},{:.0}", cw, ch)];
        }
    }
    match std::process::Command::new(exe)
        .args(["--sym", &sym, "--tf", &tf])
        .args(&geo)
        .env("EDGE_OANDA_TOKEN", tok)
        .spawn()
    {
        Ok(child) => {
            if let Ok(mut v) = CHARTS.lock() {
                v.push(child);
            }
            true
        }
        Err(_) => false,
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // never restore the old "native title bar on" setting
                .with_state_flags(StateFlags::all() - StateFlags::DECORATIONS)
                .build(),
        )
        // closing the main EDGE window closes every child window and exits
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::Destroyed = event {
                    close_native_charts();
                    window.app_handle().exit(0);
                }
            }
        })
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            // check for a newer signed release on startup; if there is one, install it and restart
            {
                let h = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    use tauri_plugin_updater::UpdaterExt;
                    if let Ok(updater) = h.updater() {
                        if let Ok(Some(update)) = updater.check().await {
                            if let Ok(bytes) = update.download(|_, _| {}, || {}).await {
                                close_native_charts(); // edge-chart.exe must not be running while it is replaced
                                let _ = update.install(bytes);
                            }
                        }
                    }
                });
            }
            {
                let h = app.handle().clone();
                std::thread::spawn(move || nt_link(h));
            }
            {
                let h = app.handle().clone();
                std::thread::spawn(move || nt_bars_watch(h));
            }
            {
                let h = app.handle().clone();
                std::thread::spawn(move || proc_watch(h));
            }
            let cfg = app.config().app.windows[0].clone();
            WebviewWindowBuilder::from_config(app.handle(), &cfg)?
                .initialization_script(DESKTOP_FLAG)
                // target="_blank", window.open(), Detach and New chart open in their own EDGE window
                .on_new_window(move |url, _features| {
                    let h = handle.clone();
                    let mut url = url;
                    // GPU chart button: start the native chart program. If it isn't installed next to this exe,
                    // fall back to the normal web chart window so the button is never dead.
                    if url.query().map_or(false, |q| q.contains("native=chart")) {
                        if launch_native_chart(&h, &url) {
                            return NewWindowResponse::Deny;
                        }
                        let q = url.query().unwrap_or("").replace("native=chart", "detached=1&tab=chart");
                        url.set_query(Some(&q));
                        url.set_fragment(None);
                    }
                    let (title, w, ht, is_link) = match url.query() {
                        Some(q) if q.contains("detached=1") && q.contains("tab=news") => {
                            ("EDGE — News", 760.0, 920.0, false)
                        }
                        Some(q) if q.contains("detached=1") && q.contains("tab=chart") => {
                            ("EDGE — Chart", 1300.0, 850.0, false)
                        }
                        _ => ("EDGE — Link", 1200.0, 850.0, true),
                    };
                    std::thread::spawn(move || {
                        let n = CHILD_COUNT.fetch_add(1, Ordering::SeqCst);
                        // Unique label every time: the window-state plugin remembers position by label, so a reused "child-0"
                        // could reopen off-screen (e.g. where the TV used to be) and look like it never opened.
                        let stamp = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        let label = format!("child-{n}-{stamp}");
                        let mut b = WebviewWindowBuilder::new(&h, label.clone(), WebviewUrl::External(url))
                            .title(title)
                            .decorations(false)
                            .inner_size(w, ht)
                            .initialization_script(DESKTOP_FLAG);
                        if is_link {
                            let (h2, l2) = (h.clone(), label.clone());
                            b = b.initialization_script(LINK_X).on_navigation(move |u| {
                                if u.host_str() == Some("edge-close.invalid") {
                                    if let Some(win) = h2.get_webview_window(&l2) {
                                        let _ = win.destroy();
                                    }
                                    return false;
                                }
                                true
                            });
                        }
                        let _ = b.build();
                    });
                    NewWindowResponse::Deny
                })
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running EDGE");
}