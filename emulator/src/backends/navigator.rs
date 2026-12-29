//! Local-file navigator: lets games load sibling files (external SWFs, XML,
//! sounds) from the folder they live in. Vita paths like `ux0:data/...`
//! aren't Unix paths, so URLs are mapped to paths by hand rather than via
//! `Url::to_file_path`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use encoding_rs::Encoding;
use indexmap::IndexMap;
use ruffle_core::backend::navigator::{
    ErrorResponse, NavigationMethod, NavigatorBackend, NullExecutor, NullSpawner, OwnedFuture,
    Request, SuccessResponse,
};
use ruffle_core::loader::Error;
use ruffle_core::socket::{ConnectionState, SocketAction, SocketHandle};
use url::{ParseError, Url};

/// `file:///` URL for a local path, e.g. `ux0:data/FlashGames/a.swf` ->
/// `file:///ux0:data/FlashGames/a.swf`.
pub fn path_to_url(path: &Path) -> String {
    // `set_path` keeps `%XX` as it is, so a `%` in a file name needs escaping.
    let s = path.to_string_lossy().replace('\\', "/").replace('%', "%25");
    let s = s.trim_start_matches('/');
    let mut url = Url::parse("file:///").unwrap();
    url.set_path(s);
    url.to_string()
}

fn url_to_path(url: &Url) -> Option<PathBuf> {
    if url.scheme() != "file" {
        return None;
    }
    let decoded = percent_decode(url.path());
    #[cfg(target_os = "vita")]
    let p = decoded.trim_start_matches('/').to_owned();
    #[cfg(not(target_os = "vita"))]
    let p = if cfg!(windows) { decoded.trim_start_matches('/').to_owned() } else { decoded };
    Some(PathBuf::from(p))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// File names the game asked for but that aren't on the memory card.
pub type MissingFiles = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// Requests to the web, which always fail here, but not at once: games expect
/// an answer to take longer than loading the rest of their own file. Learn to
/// Fly 2 goes to its second frame when the answer comes, and stood still for
/// good when that frame wasn't loaded yet.
#[derive(Clone, Default)]
pub struct WebRequests(std::sync::Arc<std::sync::Mutex<Vec<(u32, Sender<()>)>>>);

impl WebRequests {
    /// How many ticks a request takes once the game is loaded, and at most.
    const TICKS: u32 = 10;
    const MOST_TICKS: u32 = 900;

    /// A tick passed; lets the requests that waited long enough fail.
    pub fn tick(&self, game_loaded: bool) {
        self.0.lock().unwrap().retain_mut(|(ticks, _)| {
            *ticks += 1;
            *ticks < if game_loaded { Self::TICKS } else { Self::MOST_TICKS }
        });
    }

    /// Ends when the request made now should fail.
    fn wait(&self) -> Receiver<()> {
        let (sender, receiver) = async_channel::bounded(1);
        self.0.lock().unwrap().push((0, sender));
        receiver
    }
}

pub struct LocalNavigator {
    spawner: NullSpawner,
    base_url: Url,
    /// Folder of the root movie.
    base_dir: Option<PathBuf>,
    missing: MissingFiles,
    web: WebRequests,
}

impl LocalNavigator {
    /// `movie_url` is the root movie's URL; relative loads resolve against it.
    pub fn new(executor: &NullExecutor, movie_url: &str, missing: MissingFiles, web: WebRequests) -> Self {
        let base_url = Url::parse(movie_url).unwrap_or_else(|_| Url::parse("file:///").unwrap());
        let base_dir = url_to_path(&base_url).and_then(|p| p.parent().map(Path::to_path_buf));
        Self { spawner: executor.spawner(), base_url, base_dir, missing, web }
    }

    /// Where a URL lives locally. Web URLs (portal loaders fetching the real
    /// game from their long-dead servers) map into the game's own folder,
    /// first by path, then by bare file name.
    fn local_path(&self, url: &Url) -> Option<PathBuf> {
        if url.scheme() == "file" {
            return url_to_path(url);
        }
        let dir = self.base_dir.as_ref()?;
        let rel = percent_decode(url.path().trim_start_matches('/'));
        let by_path = dir.join(&rel);
        if by_path.is_file() {
            return Some(by_path);
        }
        let name = rel.rsplit('/').next().filter(|n| !n.is_empty())?;
        Some(dir.join(name))
    }
}

/// Whether an address names no file: in a browser, `?id=1` is the page the
/// game is on. Here it would be the game itself, and Cartoon Network's games,
/// whose visitor counter asks for just that, opened again on top of themselves.
fn means_the_page(url: &str) -> bool {
    let url = url.trim();
    url.is_empty() || url.starts_with(['?', '#'])
}

/// Portal APIs (Kongregate, MindJolt) that many games load at startup and
/// then call without checking that they arrived. A small stand-in built from
/// `assets/stubs` (see the comment there) keeps them going.
static PORTAL_API_STUB: &[u8] = include_bytes!("../../assets/stubs/portal_api.swf");

/// Super Mario Bros. Crossover won't start without the settings file it
/// downloads from Exploding Rabbit, whose server is gone. This is the copy
/// the Wayback Machine kept (2017-05-20).
static SMBC_DATA: &[u8] = include_bytes!("../../assets/stubs/smbc_data.txt.gz");

/// The stand-in for a URL that loads a known online API, if there is one.
fn api_stub(url: &Url) -> Option<&'static [u8]> {
    let host = url.host_str()?.to_ascii_lowercase();
    let file = url.path().rsplit('/').next()?.to_ascii_lowercase();
    let portal = host.ends_with("kongregate.com") || host.ends_with("mindjolt.com");
    if portal && file.starts_with("api_as3") && file.ends_with(".swf") {
        return Some(PORTAL_API_STUB);
    }
    let smbc = host == "data.explodingrabbit.com" && url.path() == "/super-mario-bros-crossover/data.txt.gz";
    smbc.then_some(SMBC_DATA)
}

/// A response served from memory.
struct StaticResponse {
    url: String,
    body: Option<&'static [u8]>,
}

impl SuccessResponse for StaticResponse {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.url)
    }

    fn body(self: Box<Self>) -> OwnedFuture<Vec<u8>, Error> {
        let body = self.body.unwrap_or_default().to_vec();
        Box::pin(async move { Ok(body) })
    }

    fn text_encoding(&self) -> Option<&'static Encoding> {
        None
    }

    fn status(&self) -> u16 {
        0
    }

    fn redirected(&self) -> bool {
        false
    }

    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, Error> {
        let chunk = self.body.take().map(<[u8]>::to_vec);
        Box::pin(async move { Ok(chunk) })
    }

    fn expected_length(&self) -> Result<Option<u64>, Error> {
        Ok(self.body.map(|b| b.len() as u64))
    }
}

struct LocalResponse {
    url: String,
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl SuccessResponse for LocalResponse {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.url)
    }

    fn body(self: Box<Self>) -> OwnedFuture<Vec<u8>, Error> {
        let result = std::fs::read(&self.path).map_err(|e| Error::FetchError(e.to_string()));
        Box::pin(async move { result })
    }

    fn text_encoding(&self) -> Option<&'static Encoding> {
        None
    }

    fn status(&self) -> u16 {
        0
    }

    fn redirected(&self) -> bool {
        false
    }

    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, Error> {
        use std::io::Read;
        if self.file.is_none() {
            match std::fs::File::open(&self.path) {
                Ok(f) => self.file = Some(f),
                Err(e) => {
                    let e = Error::FetchError(e.to_string());
                    return Box::pin(async move { Err(e) });
                }
            }
        }
        let mut buf = vec![0; 64 * 1024];
        let res = self.file.as_mut().unwrap().read(&mut buf);
        Box::pin(async move {
            match res {
                Ok(0) => Ok(None),
                Ok(n) => {
                    buf.truncate(n);
                    Ok(Some(buf))
                }
                Err(e) => Err(Error::FetchError(e.to_string())),
            }
        })
    }

    fn expected_length(&self) -> Result<Option<u64>, Error> {
        Ok(std::fs::metadata(&self.path).ok().map(|m| m.len()))
    }
}

/// Ads, visitor counters and score services. Most are gone, and games do without
/// them, so nobody has to look for their files.
fn is_ad_or_counter(url: &Url) -> bool {
    // A script that runs on the game's server: nothing to copy.
    const SCRIPTS: [&str; 7] = ["php", "asp", "aspx", "jsp", "cgi", "cfm", "pl"];
    let name = url.path().rsplit('/').next().unwrap_or_default();
    if name.rsplit_once('.').is_some_and(|(_, e)| SCRIPTS.iter().any(|s| e.eq_ignore_ascii_case(s))) {
        return true;
    }
    const HOSTS: [&str; 7] =
        ["agi.armorgames.com", "mochiads.com", "mochibot.com", "google-analytics.com", "cpmstar.com", "doubleclick.net", "googlesyndication.com"];
    url.host_str().is_some_and(|host| {
        HOSTS.iter().any(|h| host.strip_suffix(h).is_some_and(|sub| sub.is_empty() || sub.ends_with('.')))
    })
}

/// Whether a game made the name from a variable that wasn't set. ("nul": Drag
/// Racer V3, which has no music file.)
fn is_no_name(name: &std::ffi::OsStr) -> bool {
    let name = Path::new(name).file_stem().unwrap_or_default();
    ["nul", "null", "undefined", "NaN"].iter().any(|n| name == *n)
}

impl NavigatorBackend for LocalNavigator {
    fn navigate_to_url(
        &self,
        url: &str,
        _target: &str,
        _vars_method: Option<(NavigationMethod, IndexMap<String, String>)>,
    ) {
        tracing::info!("Game tried to open {url} (no browser on this device)");
    }

    fn fetch(&self, request: Request) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        let url_str = request.url().to_owned();
        let result = match self.resolve_url(&url_str) {
            Ok(url) if means_the_page(&url_str) => Err(ErrorResponse {
                url: url.to_string(),
                error: Error::FetchError("That is the web page around the game".into()),
            }),
            Ok(url) => {
                let mut fs_url = url.clone();
                fs_url.set_query(None);
                fs_url.set_fragment(None);
                match self.local_path(&fs_url) {
                    // A copy on the memory card wins over the stand-in.
                    Some(path) if path.is_file() => {
                        if url.scheme() != "file" {
                            tracing::info!("Serving {url} from {}", path.display());
                        }
                        Ok(Box::new(LocalResponse { url: url.to_string(), path, file: None })
                            as Box<dyn SuccessResponse>)
                    }
                    _ if api_stub(&url).is_some() => {
                        tracing::info!("Serving {url} from the built-in stand-in");
                        Ok(Box::new(StaticResponse { url: url.to_string(), body: api_stub(&url) }) as Box<dyn SuccessResponse>)
                    }
                    Some(path) => {
                        if let Some(name) = path.file_name().filter(|n| !is_ad_or_counter(&url) && !is_no_name(n)) {
                            self.missing.lock().unwrap().push(name.to_string_lossy().into_owned());
                        }
                        Err(ErrorResponse {
                            url: url.to_string(),
                            error: Error::FetchError(format!("{} not found", path.display())),
                        })
                    }
                    None => Err(ErrorResponse {
                        url: url.to_string(),
                        error: Error::FetchError("Network access is not available".into()),
                    }),
                }
            }
            Err(e) => Err(ErrorResponse { url: url_str, error: Error::FetchError(e.to_string()) }),
        };
        if let Err(e) = &result {
            tracing::warn!("Fetch failed for {}: {}", e.url, e.error);
        }
        let on_the_web = |url: &str| Url::parse(url).is_ok_and(|url| url.scheme() != "file");
        let wait = result.as_ref().is_err_and(|e| on_the_web(&e.url)).then(|| self.web.wait());
        Box::pin(async move {
            if let Some(wait) = wait {
                // (An error: the sender is gone, which is the signal.)
                let _ = wait.recv().await;
            }
            result
        })
    }

    fn resolve_url(&self, url: &str) -> Result<Url, ParseError> {
        match Url::parse(url) {
            Ok(u) => Ok(u),
            Err(ParseError::RelativeUrlWithoutBase) => self.base_url.join(url),
            Err(e) => Err(e),
        }
    }

    fn spawn_future(&mut self, future: OwnedFuture<(), Error>) {
        self.spawner.spawn_local(future);
    }

    fn pre_process_url(&self, url: Url) -> Url {
        url
    }

    fn connect_socket(
        &mut self,
        host: String,
        port: u16,
        timeout: Duration,
        handle: SocketHandle,
        receiver: Receiver<Vec<u8>>,
        sender: Sender<SocketAction>,
    ) {
        let spawned = std::thread::Builder::new()
            .name("rufflevita-socket".into())
            .stack_size(128 * 1024)
            .spawn({
                let sender = sender.clone();
                move || run_socket(host, port, timeout, handle, receiver, sender)
            });
        if let Err(e) = spawned {
            tracing::warn!("Couldn't start a socket thread: {e}");
            let _ = sender.try_send(SocketAction::Connect(handle, ConnectionState::Failed));
        }
    }
}

/// An XMLSocket or Socket connection, on its own threads: connects, then
/// passes what arrives to the player and writes what the game sends until
/// either side closes. The player closes a socket by dropping its end of
/// `receiver`.
fn run_socket(
    host: String,
    port: u16,
    timeout: Duration,
    handle: SocketHandle,
    receiver: Receiver<Vec<u8>>,
    sender: Sender<SocketAction>,
) {
    use std::io::{ErrorKind, Read, Write};
    use std::net::{Shutdown, TcpStream, ToSocketAddrs};

    let started = std::time::Instant::now();
    let addrs = match (host.as_str(), port).to_socket_addrs() {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!("Socket: couldn't look up {host}: {e}");
            let _ = sender.send_blocking(SocketAction::Connect(handle, ConnectionState::Failed));
            return;
        }
    };
    let mut result = Err(std::io::Error::new(ErrorKind::NotFound, "no address"));
    for addr in addrs {
        let left = timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(100));
        result = TcpStream::connect_timeout(&addr, left);
        if result.is_ok() {
            break;
        }
    }
    let stream = match result {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Socket: couldn't connect to {host}:{port}: {e}");
            let state = if e.kind() == ErrorKind::TimedOut { ConnectionState::TimedOut } else { ConnectionState::Failed };
            let _ = sender.send_blocking(SocketAction::Connect(handle, state));
            return;
        }
    };
    tracing::info!("Socket: connected to {host}:{port}");
    let _ = stream.set_nodelay(true);
    if sender.send_blocking(SocketAction::Connect(handle, ConnectionState::Connected)).is_err() {
        return;
    }

    // Writes on this thread; the reader gets its own.
    let reader = stream.try_clone().ok().and_then(|mut read| {
        let sender = sender.clone();
        std::thread::Builder::new()
            .name("rufflevita-socket-read".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match read.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sender.send_blocking(SocketAction::Data(handle, buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    }
                }
                let _ = sender.send_blocking(SocketAction::Close(handle));
            })
            .ok()
    });
    let mut write = stream;
    if reader.is_some() {
        while let Ok(data) = receiver.recv_blocking() {
            if write.write_all(&data).is_err() {
                break;
            }
        }
    } else {
        tracing::warn!("Socket: couldn't start the reader");
        let _ = sender.send_blocking(SocketAction::Close(handle));
    }
    // The game closed it (or writing failed): wake the reader up.
    let _ = write.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_is_not_the_game() {
        assert!(["", " ", "?id=1230768000000", "#top"].iter().all(|u| super::means_the_page(u)));
        assert!(["a.swf?id=1", "http://h.dev/?id=1", "./"].iter().all(|u| !super::means_the_page(u)));
    }

    #[test]
    fn portal_apis_are_stubbed() {
        for u in [
            "http://www.kongregate.com/flash/API_AS3_Local.swf",
            "https://chat.kongregate.com/flash/API_AS3_d43c4b859e74432475c1627346078677.swf",
            "http://static.mindjolt.com/api/as3/api_as3_local.swf",
        ] {
            assert!(api_stub(&Url::parse(u).unwrap()).is_some(), "{u}");
        }
        assert!(api_stub(&Url::parse("http://www.kongregate.com/games/x.swf").unwrap()).is_none());
        let smbc = "http://data.explodingrabbit.com/super-mario-bros-crossover/data.txt.gz";
        assert!(api_stub(&Url::parse(smbc).unwrap()).is_some());
        assert!(api_stub(&Url::parse("file:///ux0:data/FlashGames/API_AS3_Local.swf").unwrap()).is_none());
    }

    #[test]
    fn vita_style_paths_round_trip() {
        let url = path_to_url(Path::new("ux0:data/FlashGames/My Game.swf"));
        assert_eq!(url, "file:///ux0:data/FlashGames/My%20Game.swf");
        let joined = Url::parse(&url).unwrap().join("levels/l2.swf").unwrap();
        assert_eq!(joined.as_str(), "file:///ux0:data/FlashGames/levels/l2.swf");
        let decoded = percent_decode(joined.path());
        assert_eq!(decoded, "/ux0:data/FlashGames/levels/l2.swf");
        assert_eq!(percent_decode("/a%20b%2"), "/a b%2");
        let url = path_to_url(Path::new("/games/100%41 fun.swf"));
        assert_eq!(url_to_path(&Url::parse(&url).unwrap()).unwrap(), Path::new("/games/100%41 fun.swf"));
    }
}
