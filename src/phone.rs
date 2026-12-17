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
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\
         <meta name=theme-color content=\"#141417\"><title>Torrent Queue Player</title><style>{CSS}</style></head><body>{BODY}\
         <script type=application/json id=data>{data}</script><script>{JS}</script></body></html>"
    )
}

const BODY: &str = r#"<div id=stage><video id=v playsinline preload=none></video>
<div id=cover><div class=tag id=clabel></div><h2 id=cname>Nothing to watch</h2><p class=muted id=cwhere>Add episodes on the PC.</p>
<button class=big id=cgo hidden>Continue</button></div>
<div id=wait hidden>Starting&hellip;</div>
<div id=bar hidden><button id=bplay>&#10074;&#10074;</button><button id=bback>-10</button>
<input id=seek type=range min=0 max=1 step=1 value=0><span id=time>0:00</span><button id=bfwd>+10</button>
<button id=bnext title="Watched, next episode">&#9197;</button><button id=bfull title="Full screen">&#9974;</button></div></div>
<p id=msg class=muted></p>
<div class=row><a id=done href=#>Watched, next one</a><a id=vlc href=#>Open in VLC</a></div>
<p id=fixed class=muted></p>
<h3>Playlist</h3><ul id=list></ul>
<p class=muted>The PC stops when the phone plays, and the phone's place is saved on the PC every few seconds: back on the PC, the episode goes on from there.</p>"#;

const CSS: &str = "[hidden]{display:none!important}body{font:16px system-ui,sans-serif;background:#141417;color:#e8e8ea;margin:0;padding:12px}\
h2{font-size:18px;margin:4px 0;word-break:break-word}\
h3{font-size:13px;color:#9a9aa2;text-transform:uppercase;letter-spacing:1px;margin:22px 0 6px}\
#stage{position:relative;background:#000;border-radius:12px;overflow:hidden;min-height:190px}\
#stage:fullscreen{border-radius:0}video{display:block;width:100%;max-height:100vh;background:#000}\
#cover{position:absolute;inset:0;padding:16px;background:#1f1f24;display:flex;flex-direction:column;justify-content:center}\
#wait{position:absolute;top:10px;left:12px;color:#fff;background:#0008;padding:4px 10px;border-radius:8px;font-size:14px}\
#bar{position:absolute;left:0;right:0;bottom:0;display:flex;align-items:center;gap:6px;padding:8px;background:linear-gradient(#0000,#000c);transition:opacity .3s}\
#bar.off{opacity:0;pointer-events:none}#bar button{background:#ffffff22;color:#fff;border:0;border-radius:8px;height:36px;min-width:40px;font-size:14px}\
#seek{flex:1;min-width:40px;accent-color:#ff8a1f}#time{color:#fff;font-size:12px;white-space:nowrap}\
.tag{color:#ff9a3c;font-weight:600}.muted{color:#9a9aa2;font-size:14px}\
.big{width:100%;padding:15px;font-size:17px;border:0;border-radius:12px;background:#ff8a1f;color:#111;font-weight:600;margin-top:8px}\
.row{display:flex;justify-content:space-between;margin:10px 2px}a{color:#ffb066}\
ul{list-style:none;padding:0;margin:0}li{display:flex;align-items:center;gap:12px;padding:9px 0;border-bottom:1px solid #26262c}\
li button{width:42px;height:42px;border-radius:21px;border:0;background:#2a2a31;color:#e8e8ea;font-size:15px;flex:none}\
li span{display:flex;flex-direction:column;word-break:break-word}li small{color:#9a9aa2}li.gone{opacity:.45}li.cur button{background:#ff8a1f;color:#111}";

const JS: &str = r#"const D=JSON.parse(document.getElementById('data').textContent),$=i=>document.getElementById(i),v=$('v');
let cur=D.cur,base=0,dur=0,busy=false,hideT=0;
const fmt=s=>{s=Math.max(0,Math.floor(s||0));const h=Math.floor(s/3600),m=Math.floor(s/60)%60,x=String(s%60).padStart(2,'0');return h?h+':'+String(m).padStart(2,'0')+':'+x:m+':'+x};
const now=()=>base+(v.currentTime||0),msg=t=>$('msg').textContent=t||'';
function vlc(){if(!cur)return;$('vlc').href='intent://'+location.host+'/'+D.token+'/v/'+cur.s+'/'+cur.f+'#Intent;scheme=http;type=video/*;package=org.videolan.vlc;l.position='+Math.floor((cur.p||0)*1000)+';S.title='+encodeURIComponent(cur.n)+';end'}
function cover(e){$('clabel').textContent=e.l;$('cname').textContent=e.n;
 $('cwhere').textContent=e.pc?'Playing on the PC at '+fmt(e.p):e.p>5?'Stopped at '+fmt(e.p):'Not started';
 const b=$('cgo');b.hidden=false;b.textContent=e.p>5?'Continue from '+fmt(e.p):'Play';b.onclick=()=>start(e);vlc()}
function list(){const ul=$('list');ul.textContent='';for(const e of D.eps){const li=document.createElement('li');
 li.className=(e.w?'gone ':'')+(cur&&e.s==cur.s&&e.f==cur.f?'cur':'');const b=document.createElement('button');b.textContent='\u25B6';
 const sp=document.createElement('span'),t=document.createElement('b'),sm=document.createElement('small');t.textContent=(e.l?e.l+'  ':'')+e.n;
 sm.textContent=[e.st,e.p>5&&!e.w?'at '+fmt(e.p):''].filter(Boolean).join(', ');sp.append(t,sm);li.append(b,sp);li.onclick=()=>start(e);ul.append(li)}}
async function start(e){cur=e;$('cover').hidden=true;$('bar').hidden=false;$('wait').hidden=false;msg('');list();vlc();full();
 let p=e.p;try{const j=await(await fetch('go/'+e.s+'/'+e.f)).json();p=j.pos;dur=j.dur||e.d||0}catch(x){dur=e.d||0}
 load(Math.max(0,p-3))}
function load(at){if(dur)at=Math.min(at,Math.max(0,dur-5));base=at;busy=true;$('wait').hidden=false;
 v.src='t/'+cur.s+'/'+cur.f+'?start='+at.toFixed(1);v.play().catch(()=>{});ui()}
function report(beacon){if(!cur||busy||now()<1)return;cur.p=now();const u='pos/'+cur.s+'/'+cur.f+'?t='+now().toFixed(1);
 if(beacon){navigator.sendBeacon(u)}else fetch(u).then(r=>r.json()).then(j=>{if(j.dur)dur=j.dur}).catch(()=>{})}
function ui(){const s=$('seek');s.max=Math.max(1,Math.floor(dur||now()+1));if(!s.dragging)s.value=Math.floor(now());
 $('time').textContent=fmt(now())+(dur?' / '+fmt(dur):'');$('bplay').innerHTML=v.paused?'&#9654;':'&#10074;&#10074;'}
function full(){const st=$('stage');if(document.fullscreenElement||!st.requestFullscreen)return;
 st.requestFullscreen().then(()=>screen.orientation&&screen.orientation.lock&&screen.orientation.lock('landscape')).catch(()=>{})}
function poke(){const b=$('bar');b.classList.remove('off');clearTimeout(hideT);if(!v.paused&&document.fullscreenElement)hideT=setTimeout(()=>b.classList.add('off'),3000)}
v.onplaying=()=>{busy=false;$('wait').hidden=true;poke()};v.onwaiting=()=>{$('wait').hidden=false};
v.ontimeupdate=ui;v.onpause=()=>{report();ui();poke()};v.onplay=()=>{ui();poke()};
v.onerror=()=>{if(!v.getAttribute('src'))return;busy=false;$('wait').hidden=true;msg('This episode does not play here. Try "Open in VLC".')};
v.onended=async()=>{if(dur&&now()<dur-20){msg('The stream stopped. Going on from '+fmt(now())+'.');load(now());return}
 const e=cur;cur=null;let j={};try{j=await(await fetch('end/'+e.s+'/'+e.f)).json()}catch(x){}
 if(j.next){D.eps.forEach(x=>{if(x.s==e.s&&x.f==e.f)x.w=true});cur=j.next;dur=j.next.d||0;list();vlc();msg('');
  try{await fetch('go/'+cur.s+'/'+cur.f)}catch(x){}load(Math.max(0,cur.p-3))}else{msg('That was the last episode.')}};
$('stage').onclick=e=>{if(e.target==v)poke()};
$('bplay').onclick=()=>{v.paused?v.play():v.pause()};
$('bback').onclick=()=>{report();load(Math.max(0,now()-10))};$('bfwd').onclick=()=>{report();load(now()+10)};
$('bfull').onclick=()=>document.fullscreenElement?document.exitFullscreen():full();
const done=()=>{if(cur){v.pause();busy=true;location.href='done/'+cur.s+'/'+cur.f}};
$('bnext').onclick=done;$('done').onclick=e=>{e.preventDefault();done()};
const sk=$('seek');sk.oninput=()=>{sk.dragging=true;$('time').textContent=fmt(sk.value)+(dur?' / '+fmt(dur):'')};
sk.onchange=()=>{sk.dragging=false;report();load(+sk.value)};
setInterval(()=>{if(!v.paused)report()},5000);
document.addEventListener('visibilitychange',()=>{if(document.hidden)report(true)});addEventListener('pagehide',()=>report(true));
if(cur){cover(cur)}list();
const fx=$('fixed'),fixedUrl='http://'+D.name+':'+D.port+'/'+D.token+'/';
if(location.hostname==D.name){fx.textContent='This is the fixed link. Bookmark it, or add it to the home screen.'}
else{fx.textContent='Bookmark this page. It needs the PC to keep its address in the network.';
 const ac=new AbortController();setTimeout(()=>ac.abort(),2500);
 fetch(fixedUrl+'ping',{signal:ac.signal}).then(r=>{if(r.ok&&$('bar').hidden)location.replace(fixedUrl)}).catch(()=>{})}"#;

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
