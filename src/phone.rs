//! Watch on a phone in the same network. The app serves a small web page with a video player and
//! the playlist. The phone plays in the browser: the bundled mpv turns the episode into H.264 and
//! AAC on the fly (phone browsers do not play AC3 sound or Matroska subtitles), with the
//! subtitles drawn into the picture. The page reports its position every few seconds, so the PC
//! knows where the phone stopped, and an episode that ends on the phone counts as watched.
//!
//! The address stays the same: the app answers multicast DNS for a fixed name (`tqp.local`), and
//! the port and the secret part of the path never change. When the phone cannot use the name, the
//! address with the PC's IP works as well.
//!
//! Off until the user turns it on. Every address carries a random token, and only addresses of a
//! home network (private, link-local, loopback) are served. Nothing in Windows is changed: no
//! firewall rule, no port forward.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use crate::stream::{self, Registry};
use crate::types::{Cmd, EpId, EpState, EpView, Settings, View, lang_codes};

/// Port of the phone page. Background tests use another one, so that they never meet a copy of
/// the app that the user runs.
pub fn port() -> u16 {
    if test_bg() { 42431 } else { 42421 }
}

/// The fixed name of this computer on the home network.
pub fn name() -> &'static str {
    if test_bg() { "tqp-test.local" } else { "tqp.local" }
}

fn test_bg() -> bool {
    std::env::var_os("TQP_TEST_BG").is_some()
}

pub struct Phone {
    pub view: Arc<Mutex<View>>,
    pub reg: Registry,
    pub token: String,
    pub send: Box<dyn Fn(Cmd) + Send + Sync>,
    /// mpv, which turns episodes into a stream the phone can play.
    pub mpv: Option<PathBuf>,
    /// Port of the local torrent stream server, the input of mpv for torrent episodes.
    pub stream_port: u16,
    /// Lengths that mpv found while it converted.
    pub durs: Mutex<HashMap<EpId, f64>>,
    /// Number of the newest conversion: an older one stops, so one phone runs one mpv.
    pub conv: AtomicU64,
}

/// Listens on every adapter. The task ends when it is aborted.
pub async fn serve(port: u16, ph: Arc<Phone>) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    Ok(tokio::spawn(async move {
        loop {
            let Ok((sock, peer)) = listener.accept().await else { continue };
            if !is_home_network(peer.ip()) {
                continue; // dropped: closes the connection
            }
            let ph = ph.clone();
            tokio::spawn(async move {
                let _ = handle(sock, ph).await;
            });
        }
    }))
}

/// Addresses the page answers: private ranges, link-local and this computer.
pub fn is_home_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_home_network(IpAddr::V4(v4));
            }
            let first = a.segments()[0];
            a.is_loopback() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
    }
}

/// Address of this computer in the home network: the one the default route uses.
/// Connecting a UDP socket only picks the route; nothing is sent.
pub fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.168.0.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

fn lan_v4() -> Option<Ipv4Addr> {
    match lan_ip()? {
        IpAddr::V4(a) => Some(a),
        IpAddr::V6(_) => None,
    }
}

async fn reply(sock: &mut TcpStream, status: &str, kind: &str, body: &[u8], extra: &str) -> anyhow::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    Ok(())
}

async fn reply_json(sock: &mut TcpStream, v: &Value) -> anyhow::Result<()> {
    reply(sock, "200 OK", "application/json", v.to_string().as_bytes(), "").await
}

/// A number from the query string, e.g. `t` in `pos/1/2?t=61.5`.
fn query_num(path: &str, key: &str) -> Option<f64> {
    let q = path.split_once('?')?.1;
    q.split('&').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('=')?.parse::<f64>().ok()).filter(|x| x.is_finite() && *x >= 0.0)
}

async fn handle(mut sock: TcpStream, ph: Arc<Phone>) -> anyhow::Result<()> {
    let _ = sock.set_nodelay(true);
    let Some(req) = stream::read_request(&mut sock).await? else { return Ok(()) };
    let path = req.path.split('?').next().unwrap_or("");
    let base = format!("/{}", ph.token);
    let rest = match path.strip_prefix(&base) {
        Some("") => {
            // the page needs the slash: its links are relative
            return reply(&mut sock, "301 Moved Permanently", "text/plain", b"", &format!("Location: {base}/\r\n")).await;
        }
        Some(r) if r.starts_with('/') => &r[1..],
        _ => return reply(&mut sock, "404 Not Found", "text/plain", b"Not found", "").await,
    };
    let parts: Vec<&str> = rest.split('/').collect();
    let id: Option<EpId> = (|| Some((parts.get(1)?.parse().ok()?, parts.get(2)?.parse().ok()?)))();
    let ep = |id: EpId| ph.view.lock().unwrap().episodes.iter().find(|e| e.id == id).cloned();
    match (parts[0], id) {
        ("", _) => {
            let html = page(&ph.view.lock().unwrap(), &ph.token, &ph.durs.lock().unwrap());
            reply(&mut sock, "200 OK", "text/html; charset=utf-8", html.as_bytes(), "").await
        }
        // links of earlier versions
        ("continue", _) => reply(&mut sock, "302 Found", "text/plain", b"", &format!("Location: {base}/\r\n")).await,
        // the page on the IP address asks whether the fixed name works on this phone
        ("ping", _) => reply(&mut sock, "200 OK", "text/plain", b"ok", "Access-Control-Allow-Origin: *\r\n").await,
        ("t", Some(id)) => {
            let Some(e) = ep(id) else { return reply(&mut sock, "404 Not Found", "text/plain", b"No such episode", "").await };
            transcode(&mut sock, &ph, &e, query_num(&req.path, "start").unwrap_or(0.0)).await
        }
        // the file as it is, with ranges: for VLC and other players
        ("v", Some(id)) => {
            let Some(e) = ep(id) else { return reply(&mut sock, "404 Not Found", "text/plain", b"No such episode", "").await };
            let kind = content_type(&e.name);
            if e.local {
                let file = tokio::fs::File::open(&e.path).await?;
                let size = file.metadata().await?.len();
                stream::send_range(&mut sock, &req, file, size, kind).await
            } else {
                let torrent = ph.reg.lock().unwrap().get(&id.0).cloned();
                let Some(torrent) = torrent else { return reply(&mut sock, "503 Service Unavailable", "text/plain", b"The torrent is loading", "").await };
                let st = torrent.stream(id.1).await?;
                let size = st.len();
                stream::send_range(&mut sock, &req, st, size, kind).await
            }
        }
        // the phone takes an episode: the PC stops, and the phone starts where the PC was
        ("go", Some(id)) => {
            let (pos, dur) = {
                let v = ph.view.lock().unwrap();
                (position(&v, id), length(&v, id, &ph.durs.lock().unwrap()))
            };
            (ph.send)(Cmd::Phone(id));
            reply_json(&mut sock, &json!({ "pos": pos, "dur": dur })).await
        }
        // where the phone is; also sent when the page closes
        ("pos", Some(id)) => {
            let dur = length(&ph.view.lock().unwrap(), id, &ph.durs.lock().unwrap());
            if let Some(t) = query_num(&req.path, "t") {
                (ph.send)(Cmd::PhonePos(id, t, dur, false));
            }
            reply_json(&mut sock, &json!({ "dur": dur })).await
        }
        // the episode ended on the phone: it is watched, and the next one follows
        ("end", Some(id)) => {
            let (dur, next) = {
                let v = ph.view.lock().unwrap();
                let durs = ph.durs.lock().unwrap();
                (length(&v, id, &durs), next_after(&v, id).map(|e| ep_json(&v, e, &durs)))
            };
            (ph.send)(Cmd::PhonePos(id, dur, dur, true));
            reply_json(&mut sock, &json!({ "next": next })).await
        }
        // "Watched, next one"
        ("done", Some(id)) => {
            (ph.send)(Cmd::Skip(id));
            reply(&mut sock, "303 See Other", "text/plain", b"", &format!("Location: {base}/\r\n")).await
        }
        _ => reply(&mut sock, "404 Not Found", "text/plain", b"Not found", "").await,
    }
}

/// mpv options that turn an episode into fragmented MP4 (H.264 and AAC) on its standard output,
/// from `start` seconds on. The output starts at time 0.
pub fn transcode_args(s: &Settings, start: f64) -> Vec<String> {
    let mut a: Vec<String> = [
        "--no-config",
        "--quiet",
        "--term-playing-msg=TQPDUR=${=duration}",
        "--load-scripts=no",
        "--osc=no",
        "--ytdl=no",
        "--input-terminal=no",
        "--audio-display=no",
        "--o=-",
        "--of=mp4",
        "--ofopts=movflags=+frag_keyframe+empty_moov+default_base_moof",
        "--ovc=libx264",
        "--ovcopts=preset=veryfast,crf=23,g=48",
        // at most 720 lines, 8-bit: what every phone decodes in hardware
        "--vf=lavfi=[scale=-2:'min(720,ih)',format=yuv420p]",
        "--oac=aac",
        "--oacopts=b=160k",
        "--audio-channels=stereo",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    let alang = lang_codes(&s.audio_lang);
    if !alang.is_empty() {
        a.push(format!("--alang={}", alang.join(",")));
    }
    let slang = lang_codes(&s.sub_lang);
    if !slang.is_empty() {
        a.push(format!("--slang={}", slang.join(",")));
    }
    // subtitles are drawn into the picture
    a.push(if s.sub_visible { "--sid=auto" } else { "--sid=no" }.into());
    if start > 0.5 {
        a.push(format!("--start={start:.1}"));
    }
    a
}

/// Sends the episode as it converts. No length and no ranges: to seek, the page asks again with
/// another start.
async fn transcode(sock: &mut TcpStream, ph: &Arc<Phone>, e: &EpView, start: f64) -> anyhow::Result<()> {
    let Some(mpv) = ph.mpv.clone() else { return reply(sock, "503 Service Unavailable", "text/plain", b"mpv is missing", "").await };
    let input = if e.local { e.path.clone() } else { format!("http://127.0.0.1:{}/s/{}/{}", ph.stream_port, e.id.0, e.id.1) };
    let settings = ph.view.lock().unwrap().settings.clone();
    let mut cmd = tokio::process::Command::new(mpv);
    cmd.args(transcode_args(&settings, start))
        .arg("--")
        .arg(&input)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // no console window
    let mut child = cmd.spawn()?;
    let me = ph.conv.fetch_add(1, Ordering::SeqCst) + 1;
    // mpv prints the length once it plays; the rest of its output is read and dropped
    if let Some(mut err) = child.stderr.take() {
        let ph = ph.clone();
        let id = e.id;
        tokio::spawn(async move {
            let (mut seen, mut found, mut buf) = (String::new(), false, [0u8; 4096]);
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if found || seen.len() > 64 * 1024 {
                    continue;
                }
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                let line = seen.split("TQPDUR=").nth(1).and_then(|r| r.split_once(['\r', '\n'])).map(|(d, _)| d.trim().to_string());
                if let Some(d) = line {
                    found = true;
                    if let Ok(d) = d.parse::<f64>() {
                        if d > 0.0 {
                            ph.durs.lock().unwrap().insert(id, d);
                        }
                    }
                }
            }
        });
    }
    let Some(mut out) = child.stdout.take() else { return Ok(()) };
    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n").await?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if ph.conv.load(Ordering::SeqCst) != me {
            break; // the phone asked for another start or another episode
        }
        let n = match tokio::time::timeout(Duration::from_secs(180), out.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => break,
        };
        if sock.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    let _ = child.kill().await;
    Ok(())
}

/// Where the phone starts: the PC's position when the episode plays there, else the saved one.
pub fn position(v: &View, id: EpId) -> f64 {
    if v.playing == Some(id) && v.pos > 0.0 {
        return v.pos;
    }
    v.episodes.iter().find(|e| e.id == id).map(|e| e.resume).unwrap_or(0.0)
}

fn length(v: &View, id: EpId, durs: &HashMap<EpId, f64>) -> f64 {
    if v.playing == Some(id) && v.duration > 0.0 {
        return v.duration;
    }
    let known = v.episodes.iter().find(|e| e.id == id).map(|e| e.dur).filter(|d| *d > 0.0);
    known.or_else(|| durs.get(&id).copied()).unwrap_or(0.0)
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

fn label(e: &EpView) -> String {
    match (e.season, e.number) {
        (Some(s), Some(n)) if s > 0 => format!("S{s} E{n}"),
        (_, Some(n)) => format!("E{n}"),
        _ => String::new(),
    }
}

fn gone(e: &EpView) -> bool {
    matches!(e.state, EpState::Watched | EpState::Skipped)
}

/// The episode to continue: the one that plays on the PC, else the first one not watched.
pub fn current(v: &View) -> Option<&EpView> {
    v.playing.and_then(|p| v.episodes.iter().find(|e| e.id == p)).or_else(|| v.episodes.iter().find(|e| !gone(e)))
}

/// The episode after `id` in the playlist that is not watched yet.
pub fn next_after(v: &View, id: EpId) -> Option<&EpView> {
    let at = v.episodes.iter().position(|e| e.id == id)?;
    v.episodes.iter().skip(at + 1).find(|e| !gone(e))
}

fn ep_json(v: &View, e: &EpView, durs: &HashMap<EpId, f64>) -> Value {
    let state = match e.state {
        EpState::Watched => "watched",
        EpState::Skipped => "filler",
        EpState::Playing | EpState::Streaming => "on the PC",
        EpState::Ready => "ready",
        EpState::Downloading => "downloading",
        _ => "",
    };
    json!({
        "s": e.id.0, "f": e.id.1, "n": e.name, "l": label(e), "p": position(v, e.id),
        "d": length(v, e.id, durs), "w": gone(e), "st": state, "pc": v.playing == Some(e.id),
    })
}

/// The whole page. Its data sits in a JSON block; the script draws the list and runs the player.
pub fn page(v: &View, token: &str, durs: &HashMap<EpId, f64>) -> String {
    let cur = current(v);
    let at = cur.and_then(|c| v.episodes.iter().position(|e| e.id == c.id)).unwrap_or(0);
    let eps: Vec<Value> = v.episodes.iter().skip(at.saturating_sub(3)).take(43).map(|e| ep_json(v, e, durs)).collect();
    let data = json!({
        "cur": cur.map(|e| ep_json(v, e, durs)),
        "eps": eps,
        "name": name(),
        "port": port(),
        "token": token,
    });
    // inside <script>: "<" is escaped so that no text can end the block
    let data = data.to_string().replace('<', "\\u003c");
    // the accent the user picked in the app, made light enough for the dark page
    let pal = crate::theme::palette(false, crate::theme::parse_hex(&v.settings.accent));
    let hex = |c: [u8; 4]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
    let (acc, on_acc) = (hex(pal.accent.to_array()), hex(pal.on_accent.to_array()));
    format!(
        "<!doctype html><html lang=en style=\"--acc:{acc};--on-acc:{on_acc}\"><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\
         <meta name=theme-color content=\"#0b0c10\"><meta name=color-scheme content=dark>\
         <title>Torrent Queue Player</title><style>{CSS}</style></head><body>{ICONS}{BODY}\
         <script type=application/json id=data>{data}</script><script>{JS}</script></body></html>"
    )
}

/// Icons drawn once and used by reference.
const ICONS: &str = r##"<svg width=0 height=0 style="position:absolute" aria-hidden=true>
<symbol id=i-play viewBox="0 0 24 24"><path d="M8 5.2v13.6c0 .8.9 1.3 1.6.8l10.3-6.8a1 1 0 0 0 0-1.6L9.6 4.4C8.9 3.9 8 4.4 8 5.2z"/></symbol>
<symbol id=i-pause viewBox="0 0 24 24"><rect x=6 y=4.5 width=4 height=15 rx=1.2 /><rect x=14 y=4.5 width=4 height=15 rx=1.2 /></symbol>
<symbol id=i-back viewBox="0 0 24 24"><path d="M12 4.5V2L7.5 5.5 12 9V6.5a6.5 6.5 0 1 1-6.5 6.5h-2A8.5 8.5 0 1 0 12 4.5z"/></symbol>
<symbol id=i-fwd viewBox="0 0 24 24"><path d="M12 4.5V2l4.5 3.5L12 9V6.5a6.5 6.5 0 1 0 6.5 6.5h2A8.5 8.5 0 1 1 12 4.5z"/></symbol>
<symbol id=i-next viewBox="0 0 24 24"><path d="M6 6.4v11.2c0 .8.9 1.2 1.5.8l8-5.6a1 1 0 0 0 0-1.6l-8-5.6C6.9 5.2 6 5.6 6 6.4zM17 5.5h2v13h-2z"/></symbol>
<symbol id=i-full viewBox="0 0 24 24"><path d="M4 9V4h5v2H6v3zm11-5h5v5h-2V6h-3zM6 15v3h3v2H4v-5zm12 0h2v5h-5v-2h3z"/></symbol>
<symbol id=i-unfull viewBox="0 0 24 24"><path d="M9 4v5H4V7h3V4zm6 0h2v3h3v2h-5zM4 15h5v5H7v-3H4zm11 0h5v2h-3v3h-2z"/></symbol>
<symbol id=i-check viewBox="0 0 24 24"><path d="M9.5 16.2 5.3 12l-1.4 1.4 5.6 5.6 12-12-1.4-1.4z"/></symbol>
<symbol id=i-out viewBox="0 0 24 24"><path d="M14 4h6v6h-2V7.4l-7.3 7.3-1.4-1.4L16.6 6H14zM5 6h6v2H6v10h10v-5h2v7H4V6z"/></symbol>
</svg>"##;

const BODY: &str = r##"<header class=top><span class=mark>Torrent Queue Player</span><span class=chip id=fixed hidden></span></header>
<main>
<section class=player aria-label="Player">
<div id=stage>
<video id=v playsinline preload=none></video>
<button id=cbig class=bigplay aria-label="Play" hidden><svg><use href="#i-play"/></svg></button>
<div id=wait class=spin hidden role=status aria-label="Starting"></div>
<div id=bar hidden>
<div class=mid><button id=bback class=ib aria-label="Back 10 seconds"><svg><use href="#i-back"/></svg><i>10</i></button>
<button id=bplay class="ib lg" aria-label="Pause"><svg><use id=uplay href="#i-pause"/></svg></button>
<button id=bfwd class=ib aria-label="Forward 10 seconds"><svg><use href="#i-fwd"/></svg><i>10</i></button></div>
<div class=low><span id=time class=num>0:00</span><input id=seek type=range min=0 max=1 step=1 value=0 aria-label="Position">
<span id=total class=num></span><button id=bnext class=ib aria-label="Watched, next episode"><svg><use href="#i-next"/></svg></button>
<button id=bfull class=ib aria-label="Full screen"><svg><use id=ufull href="#i-full"/></svg></button></div>
</div>
</div>
<div class=now>
<p class=tag id=clabel></p>
<h1 id=cname>Nothing to watch yet</h1>
<p class=meta id=cwhere>Add episodes on the PC, then pull down to refresh.</p>
<div class=prog id=cprog hidden><span id=cbarfill></span></div>
<button class="btn primary" id=cgo hidden><svg><use href="#i-play"/></svg><span id=cgotext>Play</span></button>
<p id=msg class=meta role=status></p>
<div class=pair><button class="btn tonal" id=done hidden><svg><use href="#i-check"/></svg>Mark watched</button>
<a class="btn tonal" id=vlc href=# hidden><svg><use href="#i-out"/></svg>Open in VLC</a></div>
</div>
</section>
<section class=queue aria-labelledby=qh>
<h2 id=qh>Playlist <span id=qcount class=meta></span></h2>
<ul id=list></ul>
<p class=foot>The PC stops when the phone plays. Your place is saved on the PC every few seconds, so the PC goes on from where the phone stopped.</p>
</section>
</main>"##;

const CSS: &str = r##"[hidden]{display:none!important}
:root{--bg:#0b0c10;--card:#13151b;--hi:#1b1e26;--line:#24262e;--ink:#e8eaf0;--muted:#a0a5b4;--r:14px;
--ease:cubic-bezier(.2,.8,.2,1);--enter:cubic-bezier(.22,1,.36,1);--sans:system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;
--mono:ui-monospace,"Roboto Mono","SF Mono",Menlo,monospace}
*{box-sizing:border-box}html{background:var(--bg);color:var(--ink);-webkit-tap-highlight-color:transparent}
body{margin:0 auto;max-width:720px;font:400 16px/1.5 var(--sans);padding:0 16px calc(24px + env(safe-area-inset-bottom))}
button,a{font:inherit;color:inherit}svg{width:24px;height:24px;fill:currentColor;flex:none}
.top{display:flex;align-items:center;justify-content:space-between;gap:12px;min-height:56px}
.mark{font-weight:600;font-size:15px;letter-spacing:-.01em}
.chip{font:500 12px/1 var(--mono);color:var(--muted);border:1px solid var(--line);border-radius:999px;padding:7px 10px;white-space:nowrap}
.chip.ok{color:var(--ink)}.chip.ok:before{content:"";display:inline-block;width:6px;height:6px;border-radius:3px;background:#3ccf7a;margin-right:7px;vertical-align:1px}
#stage{position:relative;aspect-ratio:16/9;background:#000;border-radius:var(--r);overflow:hidden;touch-action:manipulation}
#stage:fullscreen{border-radius:0;aspect-ratio:auto}
video{position:absolute;inset:0;width:100%;height:100%;background:#000}
.bigplay{position:absolute;left:50%;top:50%;width:72px;height:72px;margin:-36px 0 0 -36px;border:0;border-radius:50%;background:var(--acc);color:var(--on-acc);display:grid;place-items:center;cursor:pointer;
box-shadow:0 8px 28px #0008;transition:transform 150ms var(--ease)}.bigplay svg{width:32px;height:32px;margin-left:3px}
#stage.fresh{background:radial-gradient(120% 90% at 50% 40%,var(--hi),#000)}
.spin{position:absolute;left:50%;top:50%;width:40px;height:40px;margin:-20px 0 0 -20px;border-radius:50%;border:3px solid #ffffff33;border-top-color:var(--acc);animation:spin .8s linear infinite}
@keyframes spin{to{transform:rotate(1turn)}}
#bar{position:absolute;inset:0;display:flex;flex-direction:column;justify-content:flex-end;background:linear-gradient(#0000 45%,#000b);transition:opacity 200ms var(--ease)}
#bar.off{opacity:0;pointer-events:none}
.mid{position:absolute;left:0;right:0;top:50%;transform:translateY(-50%);display:flex;justify-content:center;align-items:center;gap:28px}
.low{display:flex;align-items:center;gap:6px;padding:4px 6px 6px 12px}
.ib{position:relative;width:44px;height:44px;border:0;border-radius:50%;background:transparent;color:#fff;display:grid;place-items:center;cursor:pointer;transition:transform 150ms var(--ease),background 150ms var(--ease)}
.ib.lg{width:60px;height:60px;background:#0007}.ib.lg svg{width:30px;height:30px}
.ib i{position:absolute;font:600 9px/1 var(--sans);font-style:normal;top:50%;left:50%;transform:translate(-50%,-20%)}
.num{font:500 12px/1 var(--mono);color:#fff;font-variant-numeric:tabular-nums;white-space:nowrap}
#seek{flex:1;min-width:40px;height:44px;margin:0 4px;background:none;-webkit-appearance:none;appearance:none;--p:0%}
#seek::-webkit-slider-runnable-track{height:4px;border-radius:2px;background:linear-gradient(90deg,var(--acc) var(--p),#ffffff40 var(--p))}
#seek::-moz-range-track{height:4px;border-radius:2px;background:linear-gradient(90deg,var(--acc) var(--p),#ffffff40 var(--p))}
#seek::-webkit-slider-thumb{-webkit-appearance:none;width:16px;height:16px;margin-top:-6px;border-radius:50%;background:#fff;border:0}
#seek::-moz-range-thumb{width:16px;height:16px;border-radius:50%;background:#fff;border:0}
.now{padding:18px 2px 4px}
.tag{margin:0;font:500 13px/1 var(--mono);color:var(--acc);letter-spacing:.02em}
h1{margin:8px 0 4px;font-size:22px;line-height:1.2;font-weight:600;letter-spacing:-.02em;word-break:break-word}
.meta{margin:0;color:var(--muted);font-size:14px}#msg:empty{display:none}#msg{margin-top:10px}
.prog{height:4px;border-radius:2px;background:var(--line);overflow:hidden;margin:14px 0 2px}.prog span{display:block;height:100%;background:var(--acc);border-radius:2px}
.btn{display:flex;align-items:center;justify-content:center;gap:8px;min-height:48px;padding:0 18px;border:1px solid transparent;border-radius:12px;text-decoration:none;font-weight:500;font-size:15px;cursor:pointer;
transition:transform 150ms var(--ease),background 150ms var(--ease),border-color 150ms var(--ease)}
.btn svg{width:20px;height:20px}
.primary{width:100%;margin-top:16px;background:var(--acc);color:var(--on-acc);font-weight:600;font-size:16px;min-height:54px}
.tonal{background:var(--card);border-color:var(--line);color:var(--ink);flex:1;font-size:14px}
.pair{display:flex;gap:10px;margin-top:10px}
h2{margin:30px 2px 10px;font-size:15px;font-weight:600;letter-spacing:-.01em}h2 .meta{font-weight:400;margin-left:6px}
ul{list-style:none;margin:0;padding:0;border-top:1px solid var(--line)}
li{position:relative;display:flex;align-items:center;gap:14px;padding:12px 6px;border-bottom:1px solid var(--line);cursor:pointer;border-radius:10px;transition:background 150ms var(--ease)}
li .ib{flex:none;background:var(--hi);color:var(--ink);width:44px;height:44px}li .ib svg{width:20px;height:20px}
li.cur .ib{background:var(--acc);color:var(--on-acc)}li.cur:before{content:"";position:absolute;left:-10px;top:14px;bottom:14px;width:3px;border-radius:2px;background:var(--acc)}
li .t{min-width:0;flex:1}li b{display:block;font-weight:500;font-size:15px;line-height:1.3;word-break:break-word}
li .l{font:500 12px/1 var(--mono);color:var(--muted);margin-right:6px}li small{display:block;color:var(--muted);font-size:13px;margin-top:3px}
li .rp{height:3px;border-radius:2px;background:var(--line);margin-top:8px;overflow:hidden}li .rp span{display:block;height:100%;background:var(--acc)}
li.gone b,li.gone .l{color:var(--muted)}li.gone .ib{background:transparent;border:1px solid var(--line);color:var(--muted)}
.foot{color:var(--muted);font-size:13px;margin:18px 2px 0}
@media (hover:hover) and (pointer:fine){.btn:hover{transform:translateY(-1px)}.primary:hover{background:color-mix(in srgb,var(--acc) 86%,var(--ink))}
.tonal:hover{background:var(--hi);border-color:#3a3d48}li:hover{background:var(--card)}.ib:hover{background:#ffffff1f}.bigplay:hover{transform:scale(1.04)}}
.btn:active{transform:translateY(1px) scale(.985);transition-duration:90ms}.ib:active{transform:scale(.92)}.bigplay:active{transform:scale(.96)}li:active{background:var(--card)}
:focus-visible{outline:2px solid var(--acc);outline-offset:2px}
@media (prefers-reduced-motion:no-preference){.player{animation:enter 700ms var(--enter) both}.queue{animation:enter 700ms 120ms var(--enter) both}}
@keyframes enter{from{opacity:0;transform:translateY(12px)}}"##;

const JS: &str = r##"const D=JSON.parse(document.getElementById('data').textContent),$=i=>document.getElementById(i),v=$('v');
let cur=D.cur,base=0,dur=0,busy=false,hideT=0,started=false;
const fmt=s=>{s=Math.max(0,Math.floor(s||0));const h=Math.floor(s/3600),m=Math.floor(s/60)%60,x=String(s%60).padStart(2,'0');return h?h+':'+String(m).padStart(2,'0')+':'+x:m+':'+x};
const now=()=>base+(v.currentTime||0),msg=t=>$('msg').textContent=t||'';
const ico=n=>{const s=document.createElementNS('http://www.w3.org/2000/svg','svg'),u=document.createElementNS('http://www.w3.org/2000/svg','use');u.setAttribute('href','#i-'+n);s.append(u);return s};
function vlc(){const a=$('vlc');if(!cur){a.hidden=true;return}a.hidden=false;
 a.href='intent://'+location.host+'/'+D.token+'/v/'+cur.s+'/'+cur.f+'#Intent;scheme=http;type=video/*;package=org.videolan.vlc;l.position='+Math.floor((cur.p||0)*1000)+';S.title='+encodeURIComponent(cur.n)+';end'}
function head(e){$('clabel').textContent=e.l||'Episode';$('cname').textContent=e.n;const d=e.d||dur;
 $('cwhere').textContent=e.pc?'Playing on the PC at '+fmt(e.p)+(d?' of '+fmt(d):''):e.p>5?'Stopped at '+fmt(e.p)+(d?' of '+fmt(d):''):d?fmt(d)+' long, not started':'Not started';
 $('cprog').hidden=!(e.p>5&&d);if(d)$('cbarfill').style.width=Math.min(100,e.p/d*100)+'%';$('done').hidden=false;vlc()}
function cover(e){head(e);const b=$('cgo');b.hidden=false;$('cgotext').textContent=e.p>5?'Continue from '+fmt(e.p):'Play';b.onclick=()=>start(e);
 $('cbig').hidden=false;$('cbig').onclick=()=>start(e);$('stage').classList.add('fresh')}
function list(){const ul=$('list');ul.textContent='';const left=D.eps.filter(e=>!e.w).length;$('qcount').textContent=left+' to watch';
 for(const e of D.eps){const li=document.createElement('li'),isCur=cur&&e.s==cur.s&&e.f==cur.f;li.className=(e.w?'gone ':'')+(isCur?'cur':'');
 const b=document.createElement('button');b.className='ib';b.setAttribute('aria-label','Play '+e.n);b.append(ico(e.w?'check':'play'));
 const t=document.createElement('div');t.className='t';const n=document.createElement('b');if(e.l){const l=document.createElement('span');l.className='l';l.textContent=e.l;n.append(l)}
 n.append(e.n);const sm=document.createElement('small');sm.textContent=isCur&&started?'on the phone':[e.st,e.p>5&&!e.w?'stopped at '+fmt(e.p):''].filter(Boolean).join(', ')||'\u00a0';t.append(n,sm);
 if(e.p>5&&e.d&&!e.w){const r=document.createElement('div');r.className='rp';const f=document.createElement('span');f.style.width=Math.min(100,e.p/e.d*100)+'%';r.append(f);t.append(r)}
 li.append(b,t);li.onclick=()=>start(e);ul.append(li)}}
async function start(e){cur=e;started=true;$('cbig').hidden=true;$('cgo').hidden=true;$('cprog').hidden=true;$('stage').classList.remove('fresh');
 $('bar').hidden=false;$('wait').hidden=false;msg('');head(e);list();full();
 let p=e.p;try{const j=await(await fetch('go/'+e.s+'/'+e.f)).json();p=j.pos;dur=j.dur||e.d||0}catch(x){dur=e.d||0}
 load(Math.max(0,p-3))}
function load(at){if(dur)at=Math.min(at,Math.max(0,dur-5));base=at;busy=true;$('wait').hidden=false;
 v.src='t/'+cur.s+'/'+cur.f+'?start='+at.toFixed(1);v.play().catch(()=>{});ui()}
function report(beacon){if(!cur||busy||now()<1)return;cur.p=now();const u='pos/'+cur.s+'/'+cur.f+'?t='+now().toFixed(1);
 if(beacon){navigator.sendBeacon(u)}else fetch(u).then(r=>r.json()).then(j=>{if(j.dur)dur=j.dur}).catch(()=>{})}
function ui(){const s=$('seek'),mx=Math.max(1,Math.floor(dur||now()+1));s.max=mx;if(!s.dragging)s.value=Math.floor(now());
 s.style.setProperty('--p',(s.value/mx*100)+'%');$('time').textContent=fmt(s.dragging?+s.value:now());$('total').textContent=dur?fmt(dur):'';
 $('uplay').setAttribute('href',v.paused?'#i-play':'#i-pause');$('bplay').setAttribute('aria-label',v.paused?'Play':'Pause');
 const fs=!!document.fullscreenElement;$('ufull').setAttribute('href',fs?'#i-unfull':'#i-full');$('bfull').setAttribute('aria-label',fs?'Leave full screen':'Full screen')}
function full(){const st=$('stage');if(document.fullscreenElement||!st.requestFullscreen)return;
 st.requestFullscreen().then(()=>screen.orientation&&screen.orientation.lock&&screen.orientation.lock('landscape')).catch(()=>{})}
function poke(){const b=$('bar');b.classList.remove('off');clearTimeout(hideT);if(!v.paused)hideT=setTimeout(()=>b.classList.add('off'),3000)}
v.onplaying=()=>{busy=false;$('wait').hidden=true;poke()};v.onwaiting=()=>{$('wait').hidden=false};
v.ontimeupdate=ui;v.onpause=()=>{report();ui();poke()};v.onplay=()=>{ui();poke()};
v.onerror=()=>{if(!v.getAttribute('src'))return;busy=false;$('wait').hidden=true;msg('This episode does not play here. Try Open in VLC.')};
v.onended=async()=>{if(dur&&now()<dur-20){msg('The stream stopped. Going on from '+fmt(now())+'.');load(now());return}
 const e=cur;cur=null;let j={};try{j=await(await fetch('end/'+e.s+'/'+e.f)).json()}catch(x){}
 if(j.next){D.eps.forEach(x=>{if(x.s==e.s&&x.f==e.f)x.w=true});cur=j.next;dur=j.next.d||0;head(cur);list();msg('');
  try{await fetch('go/'+cur.s+'/'+cur.f)}catch(x){}load(Math.max(0,cur.p-3))}else{msg('That was the last episode.')}};
let tapT=0;$('stage').addEventListener('click',e=>{if(!started||e.target.closest('button,input'))return;
 const r=$('stage').getBoundingClientRect(),x=e.clientX-r.left;
 if(Date.now()-tapT<300){clearTimeout(hideT);report();load(Math.max(0,now()+(x<r.width/2?-10:10)));tapT=0;return}
 tapT=Date.now();const b=$('bar');if(b.classList.contains('off'))poke();else if(!v.paused)b.classList.add('off')});
$('bplay').onclick=()=>{v.paused?v.play():v.pause()};
$('bback').onclick=()=>{report();load(Math.max(0,now()-10))};$('bfwd').onclick=()=>{report();load(now()+10)};
$('bfull').onclick=()=>document.fullscreenElement?document.exitFullscreen():full();
document.addEventListener('fullscreenchange',ui);
const done=()=>{if(cur){v.pause();busy=true;location.href='done/'+cur.s+'/'+cur.f}};
$('bnext').onclick=done;$('done').onclick=done;
const sk=$('seek');sk.oninput=()=>{sk.dragging=true;clearTimeout(hideT);ui()};
sk.onchange=()=>{sk.dragging=false;report();load(+sk.value)};
setInterval(()=>{if(!v.paused)report()},5000);
document.addEventListener('visibilitychange',()=>{if(document.hidden)report(true)});addEventListener('pagehide',()=>report(true));
if(cur){cover(cur)}list();
const fx=$('fixed'),fixedUrl='http://'+D.name+':'+D.port+'/'+D.token+'/';fx.hidden=false;
if(location.hostname==D.name){fx.textContent='Fixed link';fx.classList.add('ok');fx.title='This link never changes. Bookmark it, or add it to the home screen.'}
else{fx.textContent='Bookmark this page';fx.title='This link holds the PC\'s address in the network.';
 const ac=new AbortController();setTimeout(()=>ac.abort(),2500);
 fetch(fixedUrl+'ping',{signal:ac.signal}).then(r=>{if(r.ok&&!started)location.replace(fixedUrl)}).catch(()=>{})}"##;

// ---------------------------------------------------------------------------------------------
// Multicast DNS: the phone asks "who is tqp.local?" and this computer answers with its address.

const MDNS: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// Answers multicast DNS questions for `name` with this computer's address, on port 5353
/// shared with Windows' own responder. The task ends when it is aborted.
pub fn mdns(name: &'static str) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 5353)).into())?;
    let lan = lan_v4();
    let mut joined = false;
    for iface in lan.into_iter().chain([Ipv4Addr::UNSPECIFIED]) {
        joined |= s.join_multicast_v4(&MDNS, &iface).is_ok();
    }
    if !joined {
        return Err(std::io::Error::other("could not join the multicast DNS group"));
    }
    if let Some(ip) = lan {
        let _ = s.set_multicast_if_v4(&ip);
    }
    let _ = s.set_multicast_ttl_v4(255);
    let _ = s.set_multicast_loop_v4(true);
    s.set_nonblocking(true)?;
    let sock = UdpSocket::from_std(s.into())?;
    Ok(tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else { continue };
            let Some(ip) = lan_v4() else { continue };
            // a query from another port than 5353 is a one-shot query: the answer goes back to it
            let legacy = from.port() != 5353;
            let Some((answer, unicast)) = mdns_reply(&buf[..n], name, ip, legacy) else { continue };
            let to = if legacy || unicast { from } else { SocketAddr::V4(SocketAddrV4::new(MDNS, 5353)) };
            let _ = sock.send_to(&answer, to).await;
        }
    }))
}

/// Reads a name at `at` (labels, or a pointer to them); returns it and where the record goes on.
fn dns_name(p: &[u8], mut at: usize) -> Option<(String, usize)> {
    let (mut out, mut end, mut jumps) = (String::new(), None, 0);
    loop {
        let len = *p.get(at)? as usize;
        if len & 0xc0 == 0xc0 {
            let to = ((len & 0x3f) << 8) | *p.get(at + 1)? as usize;
            end.get_or_insert(at + 2);
            jumps += 1;
            if jumps > 10 {
                return None;
            }
            at = to;
            continue;
        }
        if len == 0 {
            return Some((out, end.unwrap_or(at + 1)));
        }
        let label = p.get(at + 1..at + 1 + len)?;
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(label));
        at += 1 + len;
    }
}

/// The answer to a multicast DNS query for `name`: its IPv4 address, or a record that says it
/// has no IPv6 address (so that the phone does not wait for one). Also returns whether the query
/// asked for a unicast answer. `legacy`: one-shot query, answered like plain DNS.
pub fn mdns_reply(q: &[u8], name: &str, ip: Ipv4Addr, legacy: bool) -> Option<(Vec<u8>, bool)> {
    if q.len() < 12 || q[2] & 0x80 != 0 {
        return None; // too short, or an answer of someone else
    }
    let count = u16::from_be_bytes([q[4], q[5]]);
    let (mut at, mut want_a, mut want_none, mut unicast) = (12, false, false, false);
    for _ in 0..count {
        let (qname, next) = dns_name(q, at)?;
        let kind = u16::from_be_bytes([*q.get(next)?, *q.get(next + 1)?]);
        let class = u16::from_be_bytes([*q.get(next + 2)?, *q.get(next + 3)?]);
        at = next + 4;
        if qname.eq_ignore_ascii_case(name) && class & 0x7fff == 1 {
            unicast |= class & 0x8000 != 0;
            match kind {
                1 | 255 => want_a = true,
                28 => want_none = true,
                _ => {}
            }
        }
    }
    if !want_a && !want_none {
        return None;
    }
    let mut r = Vec::with_capacity(64);
    r.extend_from_slice(if legacy { &q[0..2] } else { &[0, 0] });
    r.extend_from_slice(&[0x84, 0x00, 0, legacy as u8, 0, 1, 0, 0, 0, 0]);
    let put_name = |r: &mut Vec<u8>| {
        for label in name.split('.') {
            r.push(label.len() as u8);
            r.extend_from_slice(label.as_bytes());
        }
        r.push(0);
    };
    if legacy {
        put_name(&mut r);
        r.extend_from_slice(&[0, if want_a { 1 } else { 28 }, 0, 1]);
    }
    // one-shot answers: no cache-flush bit, short life
    let (class, ttl): (u16, u32) = if legacy { (1, 10) } else { (0x8001, 120) };
    put_name(&mut r);
    if want_a {
        r.extend_from_slice(&1u16.to_be_bytes());
        r.extend_from_slice(&class.to_be_bytes());
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&4u16.to_be_bytes());
        r.extend_from_slice(&ip.octets());
    } else {
        // NSEC: this name has only an A record. The next name is a pointer to the name at 12.
        r.extend_from_slice(&47u16.to_be_bytes());
        r.extend_from_slice(&class.to_be_bytes());
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&5u16.to_be_bytes());
        r.extend_from_slice(&[0xc0, 0x0c, 0x00, 0x01, 0x40]);
    }
    Some((r, unicast))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_home_network_is_served() {
        for ok in ["192.168.1.20", "10.0.0.5", "172.20.1.1", "169.254.3.3", "127.0.0.1", "::1", "fe80::1", "fd00::5", "::ffff:192.168.1.9"] {
            assert!(is_home_network(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "100.64.1.1", "172.32.0.1", "2001:db8::1", "::ffff:1.1.1.1"] {
            assert!(!is_home_network(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn page_data_cannot_end_the_script_and_starts_at_the_current_episode() {
        let ep = |file: usize, state: EpState, name: &str| EpView { id: (1, file), state, name: name.into(), number: Some(file as u32), ..Default::default() };
        let v = View {
            episodes: vec![ep(1, EpState::Watched, "One"), ep(2, EpState::Ready, "</script><b>Two"), ep(3, EpState::Queued, "Three")],
            ..Default::default()
        };
        assert_eq!(current(&v).map(|e| e.id), Some((1, 2)));
        assert_eq!(next_after(&v, (1, 2)).map(|e| e.id), Some((1, 3)));
        let html = page(&v, "tok", &HashMap::new());
        assert!(!html.contains("</script><b>") && html.contains("\\u003c/script>\\u003cb>Two"));
    }

    #[test]
    fn transcode_starts_at_the_position_with_the_chosen_languages() {
        let s = Settings { audio_lang: "Japanese".into(), sub_lang: "English".into(), sub_visible: true, ..Default::default() };
        let a = transcode_args(&s, 61.25);
        for want in ["--o=-", "--oac=aac", "--ovc=libx264", "--alang=jpn,ja,japanese", "--slang=eng,en,english", "--sid=auto", "--start=61.2"] {
            assert!(a.iter().any(|x| x == want), "{want} in {a:?}");
        }
        assert!(!transcode_args(&Settings { sub_visible: false, ..s }, 0.0).iter().any(|x| x.starts_with("--start") || x == "--sid=auto"));
    }

    #[test]
    fn query_numbers() {
        assert_eq!(query_num("/x/pos/1/2?t=61.5", "t"), Some(61.5));
        assert_eq!(query_num("/x/t/1/2?a=1&start=30", "start"), Some(30.0));
        assert_eq!(query_num("/x/t/1/2?start=-4", "start"), None);
        assert_eq!(query_num("/x/t/1/2?start=NaN", "start"), None);
        assert_eq!(query_num("/x/t/1/2", "start"), None);
    }

    fn query(name: &str, kind: u16, class: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&kind.to_be_bytes());
        q.extend_from_slice(&class.to_be_bytes());
        q
    }

    #[test]
    fn mdns_answers_the_name_only() {
        let ip = Ipv4Addr::new(192, 168, 1, 10);
        let (r, unicast) = mdns_reply(&query("TQP.local", 1, 1), "tqp.local", ip, false).unwrap();
        assert!(!unicast && r[0..2] == [0, 0] && r[2] == 0x84 && r[7] == 1);
        assert!(r.ends_with(&[0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 10]));
        // one-shot query: same id, the question repeated, no cache-flush bit
        let (r, _) = mdns_reply(&query("tqp.local", 1, 0x8001), "tqp.local", ip, true).unwrap();
        assert!(r[0..2] == [0x12, 0x34] && r[5] == 1 && r.ends_with(&[0, 1, 0, 1, 0, 0, 0, 10, 0, 4, 192, 168, 1, 10]));
        assert!(mdns_reply(&query("tqp.local", 1, 0x8001), "tqp.local", ip, false).unwrap().1);
        // no IPv6 address: a NSEC record
        let (r, _) = mdns_reply(&query("tqp.local", 28, 1), "tqp.local", ip, false).unwrap();
        assert!(r.ends_with(&[0, 47, 0x80, 1, 0, 0, 0, 120, 0, 5, 0xc0, 0x0c, 0, 1, 0x40]));
        assert!(mdns_reply(&query("other.local", 1, 1), "tqp.local", ip, false).is_none());
        let mut answer = query("tqp.local", 1, 1);
        answer[2] = 0x84;
        assert!(mdns_reply(&answer, "tqp.local", ip, false).is_none());
        assert!(mdns_reply(&[0xc0; 20], "tqp.local", ip, false).is_none());
    }
}
