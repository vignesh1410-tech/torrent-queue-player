//! Watch on a phone in the same network. The app serves one small web page and the episodes
//! themselves on the home network. The page lists the playlist; "Continue on phone" stops the
//! episode on the PC and opens it in VLC on the phone at the same position (an Android intent link),
//! "Watched" marks an episode watched so that the next one is up.
//!
//! Off until the user turns it on. Every address carries a random token, and only addresses of a
//! home network (private, link-local, loopback) are served. Nothing in Windows is changed: no
//! firewall rule, no port forward.
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use crate::stream::{self, Registry};
use crate::types::{Cmd, EpId, EpState, EpView, View};

/// Port of the phone page. Background tests use another one, so that they never meet a copy of
/// the app that the user runs.
pub fn port() -> u16 {
    if std::env::var_os("TQP_TEST_BG").is_some() { 42431 } else { 42421 }
}

pub struct Phone {
    pub view: Arc<Mutex<View>>,
    pub reg: Registry,
    pub token: String,
    pub send: Box<dyn Fn(Cmd) + Send + Sync>,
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

async fn reply(sock: &mut TcpStream, status: &str, kind: &str, body: &[u8], extra: &str) -> anyhow::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    Ok(())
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
    match (parts[0], id) {
        ("", _) => {
            let html = page(&ph.view.lock().unwrap(), req.host.as_deref().unwrap_or(""), &ph.token);
            reply(&mut sock, "200 OK", "text/html; charset=utf-8", html.as_bytes(), "").await
        }
        ("v", Some(id)) => {
            let ep = ph.view.lock().unwrap().episodes.iter().find(|e| e.id == id).cloned();
            let Some(ep) = ep else { return reply(&mut sock, "404 Not Found", "text/plain", b"No such episode", "").await };
            let kind = content_type(&ep.name);
            if ep.local {
                let file = tokio::fs::File::open(&ep.path).await?;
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
        ("go", Some(id)) => {
            let pos = position(&ph.view.lock().unwrap(), id);
            (ph.send)(Cmd::Phone(id));
            reply(&mut sock, "200 OK", "application/json", format!("{{\"pos\":{pos:.1}}}").as_bytes(), "").await
        }
        ("continue", _) => {
            // the one link to bookmark: whatever was watching last goes on, on the phone
            let (html, id) = {
                let v = ph.view.lock().unwrap();
                match current(&v) {
                    Some(e) => (resume_page(&v, e, req.host.as_deref().unwrap_or(""), &ph.token), Some(e.id)),
                    None => (page(&v, req.host.as_deref().unwrap_or(""), &ph.token), None),
                }
            };
            if let Some(id) = id {
                (ph.send)(Cmd::Phone(id));
            }
            reply(&mut sock, "200 OK", "text/html; charset=utf-8", html.as_bytes(), "").await
        }
        ("done", Some(id)) => {
            (ph.send)(Cmd::Skip(id));
            reply(&mut sock, "303 See Other", "text/plain", b"", &format!("Location: {base}/\r\n")).await
        }
        _ => reply(&mut sock, "404 Not Found", "text/plain", b"Not found", "").await,
    }
}

/// Where the phone starts: the PC's position when the episode plays there, else the saved one.
pub fn position(v: &View, id: EpId) -> f64 {
    if v.playing == Some(id) && v.pos > 0.0 {
        return v.pos;
    }
    v.episodes.iter().find(|e| e.id == id).map(|e| e.resume).unwrap_or(0.0)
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

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// Percent-encoding for a value inside an Android intent link.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Android link that opens the episode in a video player at `__POS__` milliseconds (filled in
/// by the page). `vlc`: VLC itself (the Play Store page when it is missing); else Android asks
/// which app.
pub fn intent(host: &str, token: &str, id: EpId, title: &str, vlc: bool) -> String {
    let pkg = if vlc { "package=org.videolan.vlc;" } else { "" };
    format!("intent://{host}/{token}/v/{}/{}#Intent;scheme=http;type=video/*;{pkg}l.position=__POS__;S.title={};end", id.0, id.1, enc(title))
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn label(e: &EpView) -> String {
    match (e.season, e.number) {
        (Some(s), Some(n)) if s > 0 => format!("S{s} E{n}"),
        (_, Some(n)) => format!("E{n}"),
        _ => String::new(),
    }
}

/// The episode to continue: the one that plays on the PC, else the first one not watched.
pub fn current(v: &View) -> Option<&EpView> {
    v.playing
        .and_then(|p| v.episodes.iter().find(|e| e.id == p))
        .or_else(|| v.episodes.iter().find(|e| !matches!(e.state, EpState::Watched | EpState::Skipped)))
}

/// The whole page, drawn on the server: no data API, no script beyond the hand-off.
pub fn page(v: &View, host: &str, token: &str) -> String {
    let mut body = String::new();
    let cur = current(v);
    if let Some(e) = cur {
        let pos = position(v, e.id);
        let where_ = if v.playing == Some(e.id) { format!("Playing on the PC at {}", clock(pos)) } else if pos > 0.0 { format!("Stopped at {}", clock(pos)) } else { "Not started".to_string() };
        body += &format!(
            "<section class=now><div class=tag>{}</div><h2>{}</h2><p class=muted>{}</p>\
             <button class=big onclick=\"go('go/{}/{}','{}')\">Continue on phone</button>\
             <div class=row><a href=# onclick=\"go('go/{}/{}','{}');return false\">Other player</a>\
             <a href=\"done/{}/{}\">Watched, next one</a></div></section>",
            esc(&label(e)),
            esc(&e.name),
            esc(&where_),
            e.id.0, e.id.1, esc(&intent(host, token, e.id, &e.name, true)),
            e.id.0, e.id.1, esc(&intent(host, token, e.id, &e.name, false)),
            e.id.0, e.id.1,
        );
    } else {
        body += "<section class=now><h2>Nothing to watch</h2><p class=muted>Add episodes on the PC.</p></section>";
    }
    // the playlist around the current episode: a few before it, the next ones after it
    let at = cur.and_then(|c| v.episodes.iter().position(|e| e.id == c.id)).unwrap_or(0);
    let from = at.saturating_sub(3);
    body += "<h3>Playlist</h3><ul>";
    for e in v.episodes.iter().skip(from).take(40) {
        let gone = matches!(e.state, EpState::Watched | EpState::Skipped);
        let state = match e.state {
            EpState::Watched => "watched",
            EpState::Skipped => "filler",
            EpState::Playing | EpState::Streaming => "on the PC",
            EpState::Ready => "ready",
            EpState::Downloading => "downloading",
            _ => "",
        };
        body += &format!(
            "<li class=\"{}\"><button onclick=\"go('go/{}/{}','{}')\">&#9654;</button><span><b>{}</b> {}<small>{}</small></span></li>",
            if gone { "gone" } else { "" },
            e.id.0, e.id.1, esc(&intent(host, token, e.id, &e.name, true)),
            esc(&label(e)),
            esc(&e.name),
            state,
        );
    }
    body += "</ul><p class=muted>Bookmark <a href=\"continue\">this link</a> or add it to the home screen: \
             it always opens what you watched last, at the same place.</p><p class=muted>Videos open in VLC, which plays every file type and its subtitles. \
             <a href=\"https://play.google.com/store/apps/details?id=org.videolan.vlc\">Get VLC</a>. \
             Your place in the episode stays on the phone: when you go back to the PC, it starts where the PC stopped.</p>";
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>Torrent Queue Player</title><style>{CSS}</style></head><body><h1>Torrent Queue Player</h1>{body}\
         <script>{JS}</script></body></html>"
    )
}

/// Page of the "continue" link: opens the episode in VLC at once, with a button in case the
/// browser wants a tap first.
pub fn resume_page(v: &View, e: &EpView, host: &str, token: &str) -> String {
    let ms = (position(v, e.id) * 1000.0) as u64;
    let link = intent(host, token, e.id, &e.name, true).replace("__POS__", &ms.to_string());
    let body = format!(
        "<section class=now><div class=tag>{}</div><h2>{}</h2><p class=muted>From {}</p>\
         <a class=big href=\"{}\">Open in VLC</a><div class=row><a href=\"./\">Playlist</a></div></section>",
        esc(&label(e)),
        esc(&e.name),
        clock(ms as f64 / 1000.0),
        esc(&link),
    );
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>Continue watching</title><style>{CSS}</style></head><body><h1>Torrent Queue Player</h1>{body}\
         <script>location.href={};</script></body></html>",
        serde_json::to_string(&link).unwrap_or_default().replace("</", "<\\/")
    )
}

const CSS: &str = "body{font:16px system-ui,sans-serif;background:#141417;color:#e8e8ea;margin:0;padding:16px}\
h1{font-size:15px;color:#9a9aa2;font-weight:500;margin:0 0 12px}h2{font-size:19px;margin:4px 0;word-break:break-word}\
h3{font-size:13px;color:#9a9aa2;text-transform:uppercase;letter-spacing:1px;margin:24px 0 8px}\
.now{background:#1f1f24;border-radius:14px;padding:16px}.tag{color:#ff9a3c;font-weight:600}.muted{color:#9a9aa2;font-size:14px}\
.big{display:block;box-sizing:border-box;text-align:center;text-decoration:none;width:100%;padding:16px;font-size:17px;border:0;border-radius:12px;background:#ff8a1f;color:#111;font-weight:600;margin-top:8px}\
.row{display:flex;justify-content:space-between;margin-top:14px}a{color:#ffb066}\
ul{list-style:none;padding:0;margin:0}li{display:flex;align-items:center;gap:12px;padding:10px 0;border-bottom:1px solid #26262c}\
li button{width:44px;height:44px;border-radius:22px;border:0;background:#2a2a31;color:#e8e8ea;font-size:16px;flex:none}\
li span{display:flex;flex-direction:column;word-break:break-word}li small{color:#9a9aa2}li.gone{opacity:.45}";

const JS: &str = "async function go(u,i){let p=0;try{const r=await fetch(u);const j=await r.json();p=Math.floor(j.pos*1000)}catch(e){}\
location.href=i.replace('__POS__',p)}setTimeout(()=>{if(!document.hidden)location.reload()},30000);";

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
    fn intent_opens_vlc_at_the_position() {
        let i = intent("192.168.1.5:42421", "abc", (2, 7), "Ep 5 & more.mkv", true);
        assert_eq!(i, "intent://192.168.1.5:42421/abc/v/2/7#Intent;scheme=http;type=video/*;package=org.videolan.vlc;l.position=__POS__;S.title=Ep%205%20%26%20more.mkv;end");
        assert!(!intent("h", "t", (1, 1), "x", false).contains("package="));
    }

    #[test]
    fn continue_link_opens_vlc_at_the_saved_place() {
        let e = EpView { id: (3, 4), state: EpState::Ready, name: "A</script>.mkv".into(), resume: 61.5, ..Default::default() };
        let v = View { episodes: vec![e.clone()], ..Default::default() };
        let html = resume_page(&v, &e, "pc:42421", "tok");
        assert!(html.contains("intent://pc:42421/tok/v/3/4#Intent;") && html.contains("l.position=61500;"));
        // the name cannot end the script early
        assert!(!html.contains("A</script>"));
    }

    #[test]
    fn page_escapes_names_and_starts_at_the_current_episode() {
        let ep = |file: usize, state: EpState, name: &str| EpView { id: (1, file), state, name: name.into(), number: Some(file as u32), ..Default::default() };
        let v = View {
            episodes: vec![ep(1, EpState::Watched, "One"), ep(2, EpState::Ready, "<b>Two</b>"), ep(3, EpState::Queued, "Three")],
            ..Default::default()
        };
        assert_eq!(current(&v).map(|e| e.id), Some((1, 2)));
        let html = page(&v, "h:1", "tok");
        assert!(html.contains("&lt;b&gt;Two&lt;/b&gt;") && !html.contains("<b>Two</b>"));
        assert!(html.contains("go/1/2") && html.contains("done/1/2"));
    }
}
