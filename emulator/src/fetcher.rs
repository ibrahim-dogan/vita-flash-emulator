//! Background network work for Explore, on two threads of its own so a slow
//! connection never stalls the UI or the library's worker: one for small
//! requests (the catalog, a game's file list and first few KB, cover art) and
//! one for the download in progress.

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::catalog::{self, Entry, Item, Probe};
use crate::net::{self, NetError, Request};
use crate::swfinfo::{self, Image};
use crate::thumbs::{self, ThumbKind};

/// Bytes read for a game's header info.
const PROBE_BYTES: u64 = 16 * 1024;
/// Small jobs beyond this many are dropped, oldest first, so fast scrolling
/// doesn't leave a long queue behind.
const MAX_QUEUED: usize = 24;

pub enum Job {
    Catalog,
    /// Header info and cover art for a game not probed before.
    Probe { slug: String },
    /// Cover art already on the memory card.
    LoadCover { slug: String },
}

pub enum Done {
    CatalogProgress(u64),
    Catalog(Result<Vec<Entry>, String>),
    Probe { slug: String, probe: Probe, cover: Option<Image> },
    Cover { slug: String, cover: Option<Image> },
    Progress { slug: String, done: u64, total: Option<u64> },
    Downloaded { slug: String, result: Result<PathBuf, String> },
}

struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    wake: Condvar,
}

struct DownloadJob {
    slug: String,
    dest: PathBuf,
}

pub struct Fetcher {
    small: Arc<Queue>,
    download: Arc<(Mutex<Option<DownloadJob>>, Condvar)>,
    cancel: Arc<AtomicBool>,
    results: Receiver<Done>,
}

impl Fetcher {
    pub fn spawn() -> Self {
        let (tx, results) = channel();
        let small = Arc::new(Queue { jobs: Mutex::new(VecDeque::new()), wake: Condvar::new() });
        let download = Arc::new((Mutex::new(None), Condvar::new()));
        let cancel = Arc::new(AtomicBool::new(false));

        let (q, t) = (small.clone(), tx.clone());
        std::thread::Builder::new()
            .name("rufflevita-net".into())
            .stack_size(256 * 1024)
            .spawn(move || small_loop(q, t))
            .expect("couldn't spawn network thread");
        let (d, c) = (download.clone(), cancel.clone());
        std::thread::Builder::new()
            .name("rufflevita-download".into())
            .stack_size(256 * 1024)
            .spawn(move || download_loop(d, c, tx))
            .expect("couldn't spawn download thread");
        Fetcher { small, download, cancel, results }
    }

    /// Queues a small job; the newest runs first. Duplicates are dropped.
    pub fn submit(&self, job: Job) {
        let mut q = self.small.jobs.lock().unwrap();
        let key = |j: &Job| match j {
            Job::Catalog => String::from("\0catalog"),
            Job::Probe { slug } | Job::LoadCover { slug } => slug.clone(),
        };
        let k = key(&job);
        q.retain(|j| key(j) != k);
        q.push_front(job);
        q.truncate(MAX_QUEUED);
        self.small.wake.notify_one();
    }

    pub fn download(&self, slug: String, dest: PathBuf) {
        self.cancel.store(false, Ordering::Relaxed);
        let (lock, wake) = &*self.download;
        *lock.lock().unwrap() = Some(DownloadJob { slug, dest });
        wake.notify_one();
    }

    pub fn cancel_download(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn poll(&self) -> Vec<Done> {
        self.results.try_iter().collect()
    }
}

fn small_loop(queue: Arc<Queue>, tx: Sender<Done>) {
    loop {
        let job = {
            let mut q = queue.jobs.lock().unwrap();
            loop {
                if let Some(j) = q.pop_front() {
                    break j;
                }
                q = queue.wake.wait(q).unwrap();
            }
        };
        let done = match job {
            Job::Catalog => Done::Catalog(fetch_catalog(&tx)),
            Job::Probe { slug } => {
                let (probe, cover) = probe(&slug);
                Done::Probe { slug, probe, cover }
            }
            Job::LoadCover { slug } => {
                let cover = thumbs::read(&cover_path(&slug)).map(|(img, _)| img);
                Done::Cover { slug, cover }
            }
        };
        if tx.send(done).is_err() {
            return;
        }
    }
}

/// The catalog is under a megabyte and an item's file list a few KB; more
/// than this is not what we asked for.
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_ITEM_BYTES: usize = 1024 * 1024;

fn fetch_catalog(tx: &Sender<Done>) -> Result<Vec<Entry>, String> {
    let mut body = Vec::new();
    let mut last = Instant::now();
    net::get(&Request::get(catalog::catalog_url()), |_, chunk| {
        if body.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err(NetError::Other(format!("The catalog from {} is larger than expected.", catalog::SOURCE_HOST)));
        }
        body.extend_from_slice(chunk);
        if last.elapsed() > Duration::from_millis(150) {
            last = Instant::now();
            let _ = tx.send(Done::CatalogProgress(body.len() as u64));
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let entries = catalog::parse_catalog(&body)?;
    if entries.is_empty() {
        return Err("The catalog didn't list any games.".into());
    }
    // We have a catalog from the archive: what an older RuffleVita saved
    // from the previous source can go.
    catalog::remove_old_source();
    Ok(entries)
}

pub fn cover_path(slug: &str) -> PathBuf {
    catalog::covers_dir().join(format!("{slug}.fvt"))
}

/// Asks the archive which servers hold a game and what its file is called.
/// Asked again for every look and download: items move between servers.
fn find_item(slug: &str, cancel: Option<&AtomicBool>) -> Result<Item, NetError> {
    let url = catalog::item_url(slug);
    let mut req = Request::get(&url);
    req.cancel = cancel;
    let mut body = Vec::new();
    net::get(&req, |_, chunk| {
        if body.len() + chunk.len() > MAX_ITEM_BYTES {
            return Err(NetError::Other("This entry has too many files to look through.".into()));
        }
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    catalog::parse_item(&body, slug).map_err(NetError::Other)
}

/// Whether trying again later could work: nothing was wrong with the game.
fn passing(e: &NetError) -> bool {
    matches!(e, NetError::Offline(_) | NetError::Timeout | NetError::Status(429 | 500..=599))
}

fn probe(slug: &str) -> (Probe, Option<Image>) {
    let mut p = Probe::default();
    let item = match find_item(slug, None) {
        Ok(item) => item,
        Err(e) => {
            tracing::warn!("Couldn't look at {slug}: {e}");
            p.passing = passing(&e);
            p.info = Some(Err(e.to_string()));
            return (p, None);
        }
    };
    p.total = item.size;
    p.files = item.files;

    // The first few KB, from the first server that answers.
    let mut failure = None;
    for url in item.urls() {
        let mut req = Request::get(&url);
        req.range = Some((0, PROBE_BYTES - 1));
        let mut bytes = Vec::new();
        let mut total = None;
        let result = net::get(&req, |head, chunk| {
            total = head.total;
            bytes.extend_from_slice(chunk);
            // A server that ignores the range sends the whole file: stop early.
            if bytes.len() as u64 >= PROBE_BYTES { Err(NetError::Cancelled) } else { Ok(()) }
        });
        match result {
            Ok(_) | Err(NetError::Cancelled) => {
                p.total = total.or(p.total);
                p.info = Some(swfinfo::read_info_from(&bytes[..]));
                failure = None;
                break;
            }
            Err(e) => {
                tracing::warn!("Couldn't look at {slug} on {url}: {e}");
                failure = Some(e);
            }
        }
    }
    if let Some(e) = failure {
        p.passing = passing(&e);
        p.info = Some(Err(e.to_string()));
    }

    let cover = match net::get_bytes(&Request::get(&catalog::cover_url(slug))) {
        Ok(jpeg) => decode_jpeg(&jpeg),
        Err(e) => {
            // An item without a picture redirects to a placeholder.
            tracing::warn!("Couldn't fetch the cover of {slug}: {e}");
            p.passing |= passing(&e);
            None
        }
    };
    if let Some(img) = &cover {
        let _ = std::fs::create_dir_all(catalog::covers_dir());
        p.has_cover = thumbs::write(&cover_path(slug), img, ThumbKind::Extracted).is_ok();
    }
    (p, cover)
}

fn decode_jpeg(data: &[u8]) -> Option<Image> {
    let mut d = jpeg_decoder::Decoder::new(data);
    let pixels = d.decode().ok()?;
    let info = d.info()?;
    let (w, h) = (info.width as u32, info.height as u32);
    let rgba: Vec<u8> = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => pixels.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        jpeg_decoder::PixelFormat::L8 => pixels.iter().flat_map(|&l| [l, l, l, 255]).collect(),
        _ => return None,
    };
    (rgba.len() == (w * h * 4) as usize).then_some(Image { w, h, rgba })
}

fn download_loop(slot: Arc<(Mutex<Option<DownloadJob>>, Condvar)>, cancel: Arc<AtomicBool>, tx: Sender<Done>) {
    loop {
        let job = {
            let (lock, wake) = &*slot;
            let mut j = lock.lock().unwrap();
            loop {
                if let Some(job) = j.take() {
                    break job;
                }
                j = wake.wait(j).unwrap();
            }
        };
        let result = download(&job, &cancel, &tx);
        if tx.send(Done::Downloaded { slug: job.slug, result }).is_err() {
            return;
        }
    }
}

fn download(job: &DownloadJob, cancel: &AtomicBool, tx: &Sender<Done>) -> Result<PathBuf, String> {
    let item = find_item(&job.slug, Some(cancel)).map_err(|e| e.to_string())?;
    download_item(&item.urls(), item.size, job, cancel, tx)
}

/// Tries each server in turn; what the last one said is what the user sees.
fn download_item(
    urls: &[String],
    size: Option<u64>,
    job: &DownloadJob,
    cancel: &AtomicBool,
    tx: &Sender<Done>,
) -> Result<PathBuf, String> {
    let part = job.dest.with_extension("swf.part");
    let mut failure = String::new();
    for url in urls {
        if cancel.load(Ordering::Relaxed) {
            return Err(NetError::Cancelled.to_string());
        }
        match download_from(url, &part, job, size, cancel, tx) {
            Ok(done) => {
                std::fs::rename(&part, &job.dest).map_err(|e| format!("Couldn't save the game: {e}"))?;
                tracing::info!("Downloaded {} from {url} ({done} bytes)", job.slug);
                return Ok(job.dest.clone());
            }
            Err((e, again)) => {
                let _ = std::fs::remove_file(&part);
                if !again {
                    return Err(e);
                }
                tracing::warn!("Couldn't download {} from {url}: {e}", job.slug);
                failure = e;
            }
        }
    }
    Err(failure)
}

/// Downloads `url` into `part`. An error comes with whether another server
/// is worth trying: not after a cancel or when the memory card is the
/// problem.
fn download_from(
    url: &str,
    part: &std::path::Path,
    job: &DownloadJob,
    size: Option<u64>,
    cancel: &AtomicBool,
    tx: &Sender<Done>,
) -> Result<u64, (String, bool)> {
    let mut file =
        std::fs::File::create(part).map_err(|e| (format!("Couldn't write to the memory card: {e}"), false))?;
    let mut req = Request::get(url);
    req.cancel = Some(cancel);
    let mut done = 0u64;
    let mut card_failed = false;
    let mut last = Instant::now();
    let result = net::get(&req, |head, chunk| {
        file.write_all(chunk).map_err(|e| {
            card_failed = true;
            NetError::Other(format!("Couldn't write to the memory card: {e}"))
        })?;
        done += chunk.len() as u64;
        if last.elapsed() > Duration::from_millis(100) {
            last = Instant::now();
            let _ = tx.send(Done::Progress { slug: job.slug.clone(), done, total: head.length.or(size) });
        }
        Ok(())
    });
    drop(file);
    match result {
        Ok(head) if head.length.is_none_or(|n| n == done) => Ok(done),
        Ok(_) => Err(("The download stopped early. Try again.".into(), true)),
        Err(NetError::Cancelled) => Err((NetError::Cancelled.to_string(), false)),
        Err(e) => Err((e.to_string(), !card_failed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// A server on this machine that gives every request the same reply;
    /// returns its address and how many requests it has had.
    fn serve(reply: &'static [u8]) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/game.swf", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                h.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(reply);
            }
        });
        (url, hits)
    }

    const GONE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    const TO_HTTPS: &[u8] = b"HTTP/1.1 302 Found\r\nLocation: https://dn720000.ca.archive.org/game.swf\r\nContent-Length: 0\r\n\r\n";
    const GAME: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nFWS\x08 a game";
    const CUT_SHORT: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nFWS\x08";

    fn job(name: &str) -> DownloadJob {
        let dir = std::env::temp_dir().join(format!("rufflevita-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        DownloadJob { slug: name.to_owned(), dest: dir.join(format!("{name}.swf")) }
    }

    fn part(job: &DownloadJob) -> PathBuf {
        job.dest.with_extension("swf.part")
    }

    #[test]
    fn download_moves_on_to_the_next_server() {
        let (gone, gone_hits) = serve(GONE);
        let (https, https_hits) = serve(TO_HTTPS);
        let (short, short_hits) = serve(CUT_SHORT);
        let (good, good_hits) = serve(GAME);
        let (unused, unused_hits) = serve(GAME);
        let (tx, _rx) = channel();
        let job = job("next-server");
        let cancel = AtomicBool::new(false);
        let saved = download_item(&[gone, https, short, good, unused], Some(11), &job, &cancel, &tx).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"FWS\x08 a game");
        assert!(!part(&job).exists());
        let hits = |h: &AtomicUsize| h.load(Ordering::SeqCst);
        assert_eq!((hits(&gone_hits), hits(&https_hits), hits(&short_hits), hits(&good_hits), hits(&unused_hits)), (1, 1, 1, 1, 0));
        let _ = std::fs::remove_file(saved);
    }

    #[test]
    fn download_reports_the_last_server_when_all_fail() {
        let (https, _) = serve(TO_HTTPS);
        let (gone, _) = serve(GONE);
        let (tx, _rx) = channel();
        let job = job("all-fail");
        let err = download_item(&[https, gone], None, &job, &AtomicBool::new(false), &tx).unwrap_err();
        assert_eq!(err, NetError::Status(404).to_string());
        assert!(!job.dest.exists() && !part(&job).exists());
    }

    #[test]
    fn a_cancelled_download_tries_no_other_server() {
        let (good, good_hits) = serve(GAME);
        let (other, other_hits) = serve(GAME);
        let (tx, _rx) = channel();
        let job = job("cancelled");
        // Cancelled while the first server is sending.
        let cancel = AtomicBool::new(true);
        let err = download_from(&good, &part(&job), &job, None, &cancel, &tx).unwrap_err();
        assert_eq!(err, (NetError::Cancelled.to_string(), false));
        // Cancelled before a server is asked.
        let err = download_item(&[good, other], None, &job, &cancel, &tx).unwrap_err();
        assert_eq!(err, NetError::Cancelled.to_string());
        assert_eq!((good_hits.load(Ordering::SeqCst), other_hits.load(Ordering::SeqCst)), (1, 0));
        assert!(!job.dest.exists());
        let _ = std::fs::remove_file(part(&job));
    }
}
