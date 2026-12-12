//! Updater for the portable folder: asks GitHub for the latest release, downloads its zip, checks
//! the zip against the published SHA-256, unpacks it and swaps the app's own files. It never
//! touches data/, downloads/, clips/ or any file it does not ship, never asks for more rights, and
//! runs nothing but the app's own new exe.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

pub const REPO: &str = "vignesh1410-tech/torrent-queue-player";
pub const RELEASES_PAGE: &str = "https://github.com/vignesh1410-tech/torrent-queue-player/releases";
const API: &str = "https://api.github.com";
/// Hosts a release file may come from. GitHub answers a download with a redirect to one of its
/// file hosts.
const HOSTS: &[&str] = &["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
/// What an update may replace in the app folder. Nothing else is written.
pub const ITEMS: &[&str] = &["TorrentQueuePlayer.exe", "mpv", "shaders", "LICENSES.txt", "CHANGELOG.txt", "icon.ico"];
const EXE: &str = "TorrentQueuePlayer.exe";
const OLD_EXE: &str = "TorrentQueuePlayer.old.exe";
const MAX_ZIP: u64 = 600 * 1024 * 1024;

/// The version this exe compares releases with. The scripted self-test can name a lower one.
pub fn current() -> String {
    let test = std::env::var_os("TQP_SELFTEST").is_some() && std::env::var_os("TQP_TEST_BG").is_some();
    std::env::var("TQP_UPDATE_AS").ok().filter(|v| test && version(v).is_some()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// Where the release list is read from. The test address is taken only in the scripted self-test.
#[derive(Clone, Debug)]
pub struct Source {
    api: String,
    /// Set in the self-test: the only origin files may come from.
    test_origin: Option<String>,
}

impl Source {
    pub fn from_env() -> Source {
        let test = std::env::var_os("TQP_SELFTEST").is_some() && std::env::var_os("TQP_TEST_BG").is_some();
        match std::env::var("TQP_UPDATE_API").ok().filter(|u| test && u.starts_with("http://127.0.0.1:")) {
            Some(u) => Source { api: u.trim_end_matches('/').to_string(), test_origin: Some(u.trim_end_matches('/').to_string()) },
            None => Source { api: API.to_string(), test_origin: None },
        }
    }

    pub fn is_test(&self) -> bool {
        self.test_origin.is_some()
    }

    /// Whether a file may be fetched from this address.
    pub fn url_ok(&self, url: &str) -> bool {
        match &self.test_origin {
            Some(origin) => url.starts_with(&format!("{origin}/")),
            None => host_ok(url),
        }
    }
}

/// https, and one of GitHub's hosts for release files.
pub fn host_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // no user part, no port
    HOSTS.iter().any(|h| authority.eq_ignore_ascii_case(h))
}

/// "v1.4.0" or "1.4.0" -> (1, 4, 0). Versions with a suffix (pre-releases) give None.
pub fn version(text: &str) -> Option<(u64, u64, u64)> {
    let mut it = text.trim().trim_start_matches('v').split('.');
    let v = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    it.next().is_none().then_some(v)
}

pub fn newer(current: &str, other: &str) -> bool {
    matches!((version(current), version(other)), (Some(a), Some(b)) if b > a)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Release {
    pub version: String,
    pub zip_url: String,
    /// None: the release has no SHA-256 file, so the updater does not install it.
    pub sha_url: Option<String>,
}

/// Reads the answer of "releases/latest". Ok(None): nothing newer than `current`.
pub fn pick(json: &Value, current: &str, src: &Source) -> Result<Option<Release>, String> {
    if json["draft"].as_bool().unwrap_or(false) || json["prerelease"].as_bool().unwrap_or(false) {
        return Ok(None);
    }
    let tag = json["tag_name"].as_str().ok_or("the answer names no release")?;
    let Some((a, b, c)) = version(tag) else { return Ok(None) };
    let ver = format!("{a}.{b}.{c}");
    if !newer(current, &ver) {
        return Ok(None);
    }
    let zip_name = format!("TorrentQueuePlayer-{ver}-win64.zip");
    let asset = |name: &str| {
        json["assets"].as_array().into_iter().flatten().find(|x| x["name"].as_str() == Some(name)).and_then(|x| x["browser_download_url"].as_str()).filter(|u| src.url_ok(u)).map(str::to_string)
    };
    let sha_url = asset(&format!("{zip_name}.sha256"));
    match asset(&zip_name) {
        Some(zip_url) => Ok(Some(Release { version: ver, zip_url, sha_url })),
        // a release without the zip: nothing to install, the page still shows it
        None => Ok(Some(Release { version: ver, zip_url: String::new(), sha_url: None })),
    }
}

fn client(src: &Source, timeout_secs: u64) -> Result<reqwest::Client, String> {
    let rule = src.clone();
    reqwest::Client::builder()
        .user_agent(concat!("TorrentQueuePlayer/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .https_only(!src.is_test())
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 5 || !rule.url_ok(attempt.url().as_str()) {
                attempt.error("redirect to an address that is not allowed")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|e| e.to_string())
}

/// One request to the release list.
pub async fn check(src: &Source, current: &str) -> Result<Option<Release>, String> {
    let url = format!("{}/repos/{REPO}/releases/latest", src.api);
    let r = client(src, 20)?.get(&url).header("Accept", "application/vnd.github+json").send().await.map_err(|e| format!("no answer from GitHub ({e})"))?;
    if !r.status().is_success() {
        return Err(format!("GitHub answered {}", r.status().as_u16()));
    }
    let body = r.bytes().await.map_err(|e| e.to_string())?;
    let json: Value = serde_json::from_slice(&body).map_err(|_| "the answer could not be read".to_string())?;
    pick(&json, current, src)
}

/// Downloads the zip into `dir`, checks it against the release's SHA-256 file and unpacks it to
/// `dir/new`. `progress` gets short texts. On any error the downloaded files are deleted.
pub async fn fetch(src: &Source, rel: &Release, dir: &Path, progress: impl Fn(String)) -> Result<PathBuf, String> {
    let res = fetch_inner(src, rel, dir, &progress).await;
    if res.is_err() {
        let _ = std::fs::remove_dir_all(dir);
    }
    res
}

async fn fetch_inner(src: &Source, rel: &Release, dir: &Path, progress: &impl Fn(String)) -> Result<PathBuf, String> {
    let sha_url = rel.sha_url.as_deref().ok_or("this release has no SHA-256 file")?;
    if !src.url_ok(&rel.zip_url) || !src.url_ok(sha_url) {
        return Err("the release files are not on GitHub".into());
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("the update folder could not be made ({e})"))?;
    let http = client(src, 3600)?;
    let r = http.get(sha_url).send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("GitHub answered {} for the SHA-256 file", r.status().as_u16()));
    }
    let expected = String::from_utf8_lossy(&r.bytes().await.map_err(|e| e.to_string())?).to_string();

    let zip = dir.join("update.zip");
    let mut r = http.get(&rel.zip_url).send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("GitHub answered {} for the zip", r.status().as_u16()));
    }
    let total = r.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&zip).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let (mut got, mut shown) = (0u64, u64::MAX);
    while let Some(chunk) = r.chunk().await.map_err(|e| format!("the download stopped ({e})"))? {
        got += chunk.len() as u64;
        if got > MAX_ZIP {
            return Err("the zip is larger than 600 MB".into());
        }
        hash.update(&chunk);
        file.write_all(&chunk).map_err(|e| format!("the zip could not be written ({e})"))?;
        if got / 1_048_576 != shown {
            shown = got / 1_048_576;
            progress(if total > 0 { format!("Downloading: {} of {} MB", shown, total / 1_048_576) } else { format!("Downloading: {shown} MB") });
        }
    }
    drop(file);
    progress("Checking the download".into());
    if !hash_matches(&hash.hex(), &expected) {
        return Err("the downloaded zip does not match its SHA-256. It was deleted".into());
    }
    progress("Unpacking".into());
    let new = dir.join("new");
    let (zip2, new2) = (zip.clone(), new.clone());
    tokio::task::spawn_blocking(move || unpack(&zip2, &new2)).await.map_err(|e| e.to_string())??;
    let _ = std::fs::remove_file(&zip);
    if !new.join(EXE).is_file() || !new.join("mpv").join("mpv.exe").is_file() {
        return Err("the zip does not hold the app and mpv".into());
    }
    Ok(new)
}

/// The published hash is 64 hex characters; anything around them is ignored.
pub fn hash_matches(actual_hex: &str, published: &str) -> bool {
    let p = published.trim().split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit()) && p == actual_hex.to_ascii_lowercase()
}

/// Where an entry of the zip goes, relative to the app folder. None: the entry is refused
/// (absolute path, drive letter, "..", outside the top folder TorrentQueuePlayer/, or not one of
/// the items an update may replace).
pub fn safe_entry(name: &str) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    if name.starts_with('/') || name.contains(':') || name.contains('\0') {
        return None;
    }
    let mut parts = name.split('/').filter(|p| !p.is_empty());
    if parts.next()? != "TorrentQueuePlayer" {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() || rest.iter().any(|p| *p == ".." || *p == "." || p.ends_with(' ') || p.ends_with('.')) {
        return None;
    }
    if !ITEMS.contains(&rest[0]) {
        return None;
    }
    let path: PathBuf = rest.iter().collect();
    path.components().all(|c| matches!(c, Component::Normal(_))).then_some(path)
}

fn le(b: &[u8], at: usize, n: usize) -> u64 {
    b[at..at + n].iter().rev().fold(0u64, |a, x| (a << 8) | *x as u64)
}

/// Unpacks a zip (stored or deflate entries, no zip64, no encryption) into `dest`. Every entry
/// must pass `safe_entry`; one that does not fails the whole update.
pub fn unpack(zip: &Path, dest: &Path) -> Result<(), String> {
    let bad = |what: &str| format!("the zip could not be read ({what})");
    let mut f = std::fs::File::open(zip).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    // end of central directory: in the last 64 KiB
    let tail_len = len.min(65_557);
    let mut tail = vec![0u8; tail_len as usize];
    f.seek(SeekFrom::Start(len - tail_len)).map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let eocd = (0..tail.len().saturating_sub(21)).rev().find(|i| tail[*i..*i + 4] == [0x50, 0x4B, 0x05, 0x06]).ok_or_else(|| bad("no directory"))?;
    let (count, dir_size, dir_at) = (le(&tail, eocd + 10, 2), le(&tail, eocd + 12, 4), le(&tail, eocd + 16, 4));
    if count == 0xFFFF || dir_at == 0xFFFF_FFFF || dir_at + dir_size > len {
        return Err(bad("format not supported"));
    }
    let mut dir = vec![0u8; dir_size as usize];
    f.seek(SeekFrom::Start(dir_at)).map_err(|e| e.to_string())?;
    f.read_exact(&mut dir).map_err(|e| e.to_string())?;
    let mut at = 0usize;
    for _ in 0..count {
        if at + 46 > dir.len() || dir[at..at + 4] != [0x50, 0x4B, 0x01, 0x02] {
            return Err(bad("directory entry"));
        }
        let (flags, method, crc) = (le(&dir, at + 8, 2), le(&dir, at + 10, 2), le(&dir, at + 16, 4) as u32);
        let (packed, size) = (le(&dir, at + 20, 4), le(&dir, at + 24, 4));
        let (n, m, k) = (le(&dir, at + 28, 2) as usize, le(&dir, at + 30, 2) as usize, le(&dir, at + 32, 2) as usize);
        let local = le(&dir, at + 42, 4);
        if at + 46 + n > dir.len() {
            return Err(bad("directory entry"));
        }
        let name = String::from_utf8_lossy(&dir[at + 46..at + 46 + n]).to_string();
        at += 46 + n + m + k;
        if flags & 1 != 0 || packed == 0xFFFF_FFFF || size == 0xFFFF_FFFF {
            return Err(bad("format not supported"));
        }
        let is_dir = name.ends_with('/') || name.ends_with('\\');
        if is_dir && name.replace('\\', "/").trim_end_matches('/') == "TorrentQueuePlayer" {
            continue;
        }
        let rel = safe_entry(&name).ok_or_else(|| format!("the zip holds a file outside the app's own files: {name}"))?;
        let out = dest.join(&rel);
        if is_dir {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut head = [0u8; 30];
        f.seek(SeekFrom::Start(local)).map_err(|e| e.to_string())?;
        f.read_exact(&mut head).map_err(|e| e.to_string())?;
        if head[..4] != [0x50, 0x4B, 0x03, 0x04] {
            return Err(bad("file header"));
        }
        let data_at = local + 30 + le(&head, 26, 2) + le(&head, 28, 2);
        if data_at + packed > len {
            return Err(bad("file data"));
        }
        f.seek(SeekFrom::Start(data_at)).map_err(|e| e.to_string())?;
        let raw = (&mut f).take(packed);
        let mut reader: Box<dyn Read + '_> = match method {
            0 => Box::new(raw),
            8 => Box::new(flate2::read::DeflateDecoder::new(raw)),
            _ => return Err(bad("compression not supported")),
        };
        let mut file = std::fs::File::create(&out).map_err(|e| format!("{} could not be written ({e})", rel.display()))?;
        let mut check = flate2::Crc::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut written = 0u64;
        loop {
            let got = reader.read(&mut buf).map_err(|_| bad("damaged data"))?;
            if got == 0 {
                break;
            }
            written += got as u64;
            if written > size {
                return Err(bad("damaged data"));
            }
            check.update(&buf[..got]);
            file.write_all(&buf[..got]).map_err(|e| e.to_string())?;
        }
        if written != size || check.sum() != crc {
            return Err(bad("damaged data"));
        }
    }
    Ok(())
}

fn files_under(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let here = root.join(rel);
    if here.is_file() {
        out.push(rel.to_path_buf());
    } else if let Ok(entries) = std::fs::read_dir(&here) {
        for e in entries.flatten() {
            files_under(root, &rel.join(e.file_name()), out);
        }
    }
}

fn old_name(path: &Path) -> PathBuf {
    if path.file_name().is_some_and(|n| n == EXE) && path.parent().is_some_and(|p| p.as_os_str().is_empty()) {
        return PathBuf::from(OLD_EXE);
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    path.with_file_name(name)
}

/// Whether files can be written in the app folder.
pub fn writable(app: &Path) -> bool {
    let probe = app.join(format!("tqp-write-test-{}.tmp", std::process::id()));
    let ok = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Puts the unpacked files of `new` over the app folder. Each file that is replaced is first
/// renamed to "<name>.old" (the running exe to TorrentQueuePlayer.old.exe, which Windows allows).
/// When a step fails, every step done so far is undone and the old version stays.
/// `running` is the exe of this process.
pub fn swap(app: &Path, new: &Path, running: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    for item in ITEMS {
        files_under(new, Path::new(item), &mut files);
    }
    // (file written in the app folder, the file it replaced and where that one went)
    let mut done: Vec<(PathBuf, Option<(PathBuf, PathBuf)>)> = Vec::new();
    let mut step = |rel: &PathBuf| -> Result<(), String> {
        let dest = app.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{} ({e})", rel.display()))?;
        }
        let mut kept = None;
        // this process may run under another file name: that file is the one to move away
        let current = if rel.as_os_str() == EXE && running.parent() == Some(app) && running.is_file() { running.to_path_buf() } else { dest.clone() };
        if current.exists() {
            let old = app.join(old_name(rel));
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&current, &old).map_err(|e| format!("{} could not be replaced ({e})", rel.display()))?;
            kept = Some((current, old));
        }
        done.push((dest.clone(), kept));
        std::fs::copy(new.join(rel), &dest).map(|_| ()).map_err(|e| format!("{} could not be written ({e})", rel.display()))
    };
    let result = files.iter().try_for_each(&mut step);
    match result {
        Ok(()) => {
            // the old files go, except the exe that still runs (the new exe deletes it at its start)
            for (_, old) in done.iter().filter_map(|d| d.1.as_ref()) {
                if old.file_name().is_none_or(|n| n != OLD_EXE) {
                    let _ = std::fs::remove_file(old);
                }
            }
            Ok(())
        }
        Err(e) => {
            for (path, kept) in done.iter().rev() {
                let _ = std::fs::remove_file(path);
                if let Some((current, old)) = kept {
                    let _ = std::fs::rename(old, current);
                }
            }
            Err(e)
        }
    }
}

/// At start: removes what an update left behind (the old exe, "*.old" inside the items an update
/// replaces, and data/update). Nothing else is looked at.
pub fn clean(app: &Path, data: &Path) {
    let old = app.join(OLD_EXE);
    if old.exists() && std::fs::remove_file(&old).is_err() {
        // the old version may still be closing: its file can be deleted once it is gone
        std::thread::spawn(move || {
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if std::fs::remove_file(&old).is_ok() || !old.exists() {
                    break;
                }
            }
        });
    }
    let _ = std::fs::remove_dir_all(data.join("update"));
    fn sweep(dir: &Path) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                sweep(&p);
            } else if p.extension().is_some_and(|x| x == "old") {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    for item in ["mpv", "shaders"] {
        sweep(&app.join(item));
    }
    for item in ["LICENSES.txt.old", "CHANGELOG.txt.old", "icon.ico.old"] {
        let _ = std::fs::remove_file(app.join(item));
    }
}

/// SHA-256 (FIPS 180-4).
pub struct Sha256 {
    h: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    pub fn new() -> Sha256 {
        Sha256 { h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19], buf: Vec::new(), len: 0 }
    }

    fn block(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = self.h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            self.h[i] = self.h[i].wrapping_add(v[i]);
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.len += data.len() as u64;
        self.buf.extend_from_slice(data);
        let whole = self.buf.len() / 64 * 64;
        let buf = std::mem::take(&mut self.buf);
        for b in buf[..whole].chunks(64) {
            self.block(b);
        }
        self.buf = buf[whole..].to_vec();
    }

    pub fn hex(mut self) -> String {
        let bits = self.len * 8;
        let mut tail = std::mem::take(&mut self.buf);
        tail.push(0x80);
        while tail.len() % 64 != 56 {
            tail.push(0);
        }
        tail.extend_from_slice(&bits.to_be_bytes());
        for b in tail.chunks(64) {
            self.block(b);
        }
        self.h.iter().map(|x| format!("{x:08x}")).collect()
    }
}

/// SHA-256 over every file under `dir` (names and bytes), leaving out `skip`: to show that a
/// folder is the same before and after an update.
pub fn tree_hash(dir: &Path, skip: &[&str]) -> String {
    let mut files = Vec::new();
    files_under(dir, Path::new(""), &mut files);
    files.sort();
    let mut h = Sha256::new();
    for rel in files {
        let name = rel.to_string_lossy().replace('\\', "/");
        if skip.iter().any(|s| name == *s || name.starts_with(&format!("{s}/"))) {
            continue;
        }
        h.update(name.as_bytes());
        h.update(&std::fs::read(dir.join(&rel)).unwrap_or_default());
    }
    h.hex()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn real() -> Source {
        Source { api: API.to_string(), test_origin: None }
    }

    #[test]
    fn version_compare() {
        assert!(newer("1.4.0", "1.4.1") && newer("1.4.9", "1.10.0") && newer("1.9.9", "v2.0.0"));
        assert!(!newer("1.4.0", "1.4.0") && !newer("1.5.0", "1.4.9") && !newer("1.4.0", "1.5.0-beta") && !newer("1.4.0", "latest"));
        assert_eq!(version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(version("1.2"), None);
    }

    #[test]
    fn asset_selection() {
        let base = "https://github.com/vignesh1410-tech/torrent-queue-player/releases/download/v1.9.0";
        let zip = "TorrentQueuePlayer-1.9.0-win64.zip";
        let rel = |assets: Value, extra: Value| {
            let mut j = json!({ "tag_name": "v1.9.0", "draft": false, "prerelease": false, "assets": assets });
            for (k, v) in extra.as_object().into_iter().flatten() {
                j[k] = v.clone();
            }
            j
        };
        let both = json!([
            { "name": "Source code.zip", "browser_download_url": format!("{base}/src.zip") },
            { "name": zip, "browser_download_url": format!("{base}/{zip}") },
            { "name": format!("{zip}.sha256"), "browser_download_url": format!("{base}/{zip}.sha256") }
        ]);
        let got = pick(&rel(both.clone(), json!({})), "1.8.0", &real()).unwrap().unwrap();
        assert_eq!(got, Release { version: "1.9.0".into(), zip_url: format!("{base}/{zip}"), sha_url: Some(format!("{base}/{zip}.sha256")) });
        // not newer, draft, pre-release: nothing
        assert_eq!(pick(&rel(both.clone(), json!({})), "1.9.0", &real()).unwrap(), None);
        assert_eq!(pick(&rel(both.clone(), json!({ "draft": true })), "1.8.0", &real()).unwrap(), None);
        assert_eq!(pick(&rel(both.clone(), json!({ "prerelease": true })), "1.8.0", &real()).unwrap(), None);
        // no SHA-256 file: known, but not installable
        let only_zip = json!([{ "name": zip, "browser_download_url": format!("{base}/{zip}") }]);
        assert_eq!(pick(&rel(only_zip, json!({})), "1.8.0", &real()).unwrap().unwrap().sha_url, None);
        // a file on another host is not taken
        let elsewhere = json!([
            { "name": zip, "browser_download_url": format!("https://example.org/{zip}") },
            { "name": format!("{zip}.sha256"), "browser_download_url": format!("{base}/{zip}.sha256") }
        ]);
        assert_eq!(pick(&rel(elsewhere, json!({})), "1.8.0", &real()).unwrap().unwrap().zip_url, "");
        assert!(pick(&json!({ "message": "Not Found" }), "1.8.0", &real()).is_err());
    }

    #[test]
    fn host_allow_list() {
        assert!(host_ok("https://github.com/a/b/releases/download/v1/x.zip"));
        assert!(host_ok("https://objects.githubusercontent.com/x") && host_ok("https://release-assets.githubusercontent.com/x?sig=1"));
        for bad in [
            "http://github.com/x",
            "https://github.com.example.org/x",
            "https://example.org/github.com/x",
            "https://github.com@example.org/x",
            "https://github.com:8443/x",
            "https://raw.githubusercontent.com/x",
            "ftp://github.com/x",
            "",
        ] {
            assert!(!host_ok(bad), "{bad}");
        }
        // the test address counts only for a source made for the self-test
        assert!(!real().url_ok("http://127.0.0.1:8000/x.zip"));
        let test = Source { api: "http://127.0.0.1:8000".into(), test_origin: Some("http://127.0.0.1:8000".into()) };
        assert!(test.url_ok("http://127.0.0.1:8000/x.zip") && !test.url_ok("http://127.0.0.1:80001/x.zip") && !test.url_ok("https://github.com/x"));
    }

    #[test]
    fn zip_slip_is_refused() {
        assert_eq!(safe_entry("TorrentQueuePlayer/TorrentQueuePlayer.exe"), Some(PathBuf::from("TorrentQueuePlayer.exe")));
        assert_eq!(safe_entry("TorrentQueuePlayer\\mpv\\mpv.exe"), Some(PathBuf::from("mpv").join("mpv.exe")));
        for bad in [
            "TorrentQueuePlayer/../evil.exe",
            "TorrentQueuePlayer/mpv/../../evil.exe",
            "../TorrentQueuePlayer/mpv/mpv.exe",
            "/TorrentQueuePlayer/mpv/mpv.exe",
            "C:/Windows/evil.exe",
            "TorrentQueuePlayer/C:/evil.exe",
            "\\\\server\\share\\evil.exe",
            "evil.exe",
            "TorrentQueuePlayer/data/settings.json",
            "TorrentQueuePlayer/downloads/x.mkv",
            "TorrentQueuePlayer/clips/x.mkv",
            "TorrentQueuePlayer/other.exe",
            "TorrentQueuePlayer/mpv/./x",
            "TorrentQueuePlayer/mpv/x. ",
            "TorrentQueuePlayer",
        ] {
            assert_eq!(safe_entry(bad), None, "{bad}");
        }
    }

    #[test]
    fn hash_and_mismatch() {
        assert_eq!(Sha256::new().hex(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        let mut h = Sha256::new();
        h.update(b"abc");
        let abc = h.hex();
        assert_eq!(abc, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // more than one block, fed in pieces
        let mut h = Sha256::new();
        for part in [&b"abcdbcdecdefdefgefghfghighij"[..], &b"hijkijkljklmklmnlmnomnopnopq"[..]] {
            h.update(part);
        }
        assert_eq!(h.hex(), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert!(hash_matches(&abc, &abc) && hash_matches(&abc, &format!("{}\n", abc.to_uppercase())) && hash_matches(&abc, &format!("{abc}  x.zip")));
        assert!(!hash_matches(&abc, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
        assert!(!hash_matches(&abc, "") && !hash_matches(&abc, &abc[..63]));
    }

    #[test]
    fn swap_replaces_only_its_items_and_rolls_back() {
        let root = std::env::temp_dir().join(format!("tqp-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (app, new) = (root.join("app"), root.join("new"));
        let put = |p: PathBuf, text: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put(app.join(EXE), "old exe");
        put(app.join("mpv").join("mpv.exe"), "old mpv");
        put(app.join("data").join("settings.json"), "mine");
        put(app.join("notes.txt"), "mine");
        put(new.join(EXE), "new exe");
        put(new.join("mpv").join("mpv.exe"), "new mpv");
        put(new.join("shaders").join("a.glsl"), "new shader");
        put(new.join("data").join("settings.json"), "must not be copied");
        swap(&app, &new, &app.join(EXE)).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        assert_eq!(read(app.join(EXE)), "new exe");
        assert_eq!(read(app.join(OLD_EXE)), "old exe");
        assert_eq!(read(app.join("mpv").join("mpv.exe")), "new mpv");
        assert!(!app.join("mpv").join("mpv.exe.old").exists());
        assert_eq!(read(app.join("shaders").join("a.glsl")), "new shader");
        assert_eq!(read(app.join("data").join("settings.json")), "mine");
        assert_eq!(read(app.join("notes.txt")), "mine");
        clean(&app, &app.join("data"));
        assert!(!app.join(OLD_EXE).exists() && app.join("notes.txt").exists());

        // a copy that fails part-way: everything goes back
        put(app.join(EXE), "v1 exe");
        put(app.join("mpv").join("mpv.exe"), "v1 mpv");
        put(app.join("icon.ico"), "v1 icon");
        put(new.join("icon.ico"), "new icon");
        // the last file cannot be moved away: a folder sits where its old copy has to go
        put(app.join("icon.ico.old").join("x"), "in the way");
        assert!(swap(&app, &new, &app.join(EXE)).is_err());
        assert_eq!(read(app.join(EXE)), "v1 exe");
        assert_eq!(read(app.join("mpv").join("mpv.exe")), "v1 mpv");
        assert_eq!(read(app.join("icon.ico")), "v1 icon");
        assert!(!app.join(OLD_EXE).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
