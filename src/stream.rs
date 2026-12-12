//! Minimal local HTTP range server: mpv reads episodes through it while
//! librqbit downloads the pieces mpv asks for first.
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, Mutex};

use librqbit::ManagedTorrent;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub type Registry = Arc<Mutex<HashMap<usize, Arc<ManagedTorrent>>>>;

pub async fn serve(reg: Registry) -> anyhow::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            if let Ok((sock, _)) = listener.accept().await {
                let reg = reg.clone();
                tokio::spawn(async move {
                    let _ = handle(sock, reg).await;
                });
            }
        }
    });
    Ok(port)
}

async fn handle(mut sock: TcpStream, reg: Registry) -> anyhow::Result<()> {
    let _ = sock.set_nodelay(true);
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut tmp).await?;
        if n == 0 || buf.len() > 16 * 1024 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("");
    let range = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.trim().to_string());

    let mut parts = path.trim_start_matches("/s/").split('/');
    let ids = (
        parts.next().and_then(|x| x.parse::<usize>().ok()),
        parts.next().and_then(|x| x.parse::<usize>().ok()),
    );
    let torrent = match ids {
        (Some(s), Some(_)) if path.starts_with("/s/") => reg.lock().unwrap().get(&s).cloned(),
        _ => None,
    };
    let (Some(torrent), Some(file_id)) = (torrent, ids.1) else {
        sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    };

    let mut stream = torrent.stream(file_id).await?;
    let size = stream.len();
    let (mut start, mut end, mut partial) = (0u64, size.saturating_sub(1), false);
    if let Some(r) = range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
        if let Some((a, b)) = r.split_once('-') {
            partial = true;
            if let Ok(a) = a.trim().parse::<u64>() {
                start = a;
                if let Ok(b) = b.trim().parse::<u64>() {
                    end = b.min(end);
                }
            } else if let Ok(suffix) = b.trim().parse::<u64>() {
                start = size.saturating_sub(suffix);
            }
        }
    }
    if size == 0 || start > end {
        let h = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        sock.write_all(h.as_bytes()).await?;
        return Ok(());
    }
    let len = end - start + 1;
    let mut h = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nConnection: close\r\n",
        if partial { "206 Partial Content" } else { "200 OK" }
    );
    if partial {
        h += &format!("Content-Range: bytes {start}-{end}/{size}\r\n");
    }
    h += "\r\n";
    sock.write_all(h.as_bytes()).await?;
    if method.eq_ignore_ascii_case("HEAD") {
        return Ok(());
    }
    stream.seek(SeekFrom::Start(start)).await?;
    let mut limited = stream.take(len);
    tokio::io::copy(&mut limited, &mut sock).await?;
    Ok(())
}
