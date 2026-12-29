//! The Explore catalog: the Internet Archive's Flash games collection,
//! fetched as one search result, parsed into entries and cached on the
//! memory card, plus what we've learned about individual games (which file
//! to download, header info, whether a cover exists).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::platform;
use crate::swfinfo::SwfInfo;

/// Where the games come from.
pub const SOURCE_NAME: &str = "Internet Archive";
pub const SOURCE_HOST: &str = "archive.org";

/// Every item of the collection that holds a Flash file, in one reply
/// (about 6,500 items, 800 KB; the search API doesn't gzip). Only the
/// fields we show or sort by; `rows` is the API's maximum.
const CATALOG_URL: &str = "http://archive.org/advancedsearch.php?q=collection%3Asoftwarelibrary_flash_games+AND+format%3A%22Shockwave+Flash%22&fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=downloads&fl%5B%5D=publicdate&rows=10000&output=json";

pub fn catalog_url() -> &'static str {
    CATALOG_URL
}

/// An item's servers and files, as JSON; see [`parse_item`].
pub fn item_url(slug: &str) -> String {
    format!("http://archive.org/metadata/{slug}")
}

/// An item's picture: a small JPEG, 180 pixels wide.
pub fn cover_url(slug: &str) -> String {
    format!("http://archive.org/services/img/{slug}")
}

/// Refetch the catalog after this long.
pub const MAX_AGE_SECS: i64 = 7 * 24 * 3600;

#[derive(Clone, Debug)]
pub struct Entry {
    /// The item's identifier on archive.org, e.g. "raft-wars-2_202011".
    pub slug: String,
    pub title: String,
    /// Title in lower case, for sorting.
    lower: String,
    /// Title and identifier in lower case, for searching.
    pub search: String,
    /// How often the item was downloaded from the archive.
    pub downloads: u64,
    /// The day it was added to the archive, "YYYY-MM-DD".
    pub date: String,
    /// The file name it's saved as in the games folder; see `name_files`.
    file: String,
}

impl Entry {
    fn new(slug: String, title: &str, downloads: u64, date: String) -> Self {
        let title = clean_title(title, &slug);
        let lower = title.to_lowercase();
        let search = format!("{lower} {}", slug.replace(['-', '_', '.'], " ").to_lowercase());
        let file = format!("{}.swf", safe_name(&title));
        Entry { slug, title, lower, search, downloads, date, file }
    }

    pub fn year(&self) -> &str {
        self.date.get(..4).unwrap_or("")
    }

    /// The file name it's saved as in the games folder.
    pub fn file_name(&self) -> String {
        self.file.clone()
    }
}

/// A title as a file name.
fn safe_name(title: &str) -> String {
    title
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '-' } else { c })
        .collect()
}

/// Many titles in the archive aren't unique ("Asteroids" is there eight
/// times), and the file name is how we know a game is in the library: those
/// get their identifier added, "Asteroids (asteroids_swf).swf".
fn name_files(entries: &mut [Entry]) {
    let mut count: HashMap<String, u32> = HashMap::with_capacity(entries.len());
    for e in entries.iter() {
        *count.entry(e.file.to_lowercase()).or_default() += 1;
    }
    for e in entries.iter_mut() {
        if count.get(&e.file.to_lowercase()).is_some_and(|n| *n > 1) {
            e.file = format!("{} ({}).swf", safe_name(&e.title), e.slug);
        }
    }
}

/// Whether the UI fonts can be expected to draw `c`: Latin, Greek and
/// Cyrillic, and common punctuation.
fn drawable(c: char) -> bool {
    matches!(c, ' '..='\u{7e}' | '\u{a1}'..='\u{52f}' | '\u{2010}'..='\u{2027}' | '\u{20ac}' | '\u{2122}')
}

/// Tidies an archive title: one line, only letters our fonts have. Titles
/// that are mostly in another script (Japanese, Korean, Chinese) are named
/// after the identifier instead.
fn clean_title(raw: &str, slug: &str) -> String {
    let mut kept = String::with_capacity(raw.len());
    let mut dropped = 0;
    for c in raw.chars() {
        if drawable(c) {
            kept.push(c);
        } else if c.is_whitespace() || c.is_control() {
            kept.push(' ');
        } else {
            dropped += 1;
        }
    }
    let mut title = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if dropped > 0 {
        // What was around the dropped words: "Keys / " or "Minute ()".
        title = title.replace("()", "").split_whitespace().collect::<Vec<_>>().join(" ");
        title = title.trim_matches(|c: char| c == ' ' || matches!(c, '|' | '/' | '-' | '~' | ':')).to_owned();
    }
    let letters = title.chars().filter(|c| c.is_alphanumeric()).count();
    if letters == 0 || dropped > letters || title.starts_with("http") { title_from_slug(slug) } else { title }
}

/// "raft-wars-2" -> "Raft Wars 2", "stick-war_v2" -> "Stick War (v2)".
pub fn title_from_slug(slug: &str) -> String {
    let (base, version) = match slug.rsplit_once("_v") {
        Some((b, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => (b, Some(v)),
        _ => (slug, None),
    };
    const SMALL: [&str; 11] = ["a", "an", "and", "at", "by", "for", "in", "of", "on", "the", "to"];
    let words: Vec<String> = base
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .enumerate()
        .map(|(i, w)| {
            if i > 0 && SMALL.contains(&w) {
                return w.to_owned();
            }
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect();
    let mut title = words.join(" ");
    if let Some(v) = version {
        title.push_str(&format!(" (v{v})"));
    }
    title
}

/// Identifiers go into addresses and file names as they are.
fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 120
        && !slug.starts_with('.')
        && slug.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A JSON string, number or list of them (the archive's way of writing a
/// field that was filled in twice) as text; anything else as nothing.
fn loose<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    fn text(v: serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) => Some(s),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Array(a) => a.into_iter().next().and_then(text),
            _ => None,
        }
    }
    Ok(text(serde_json::Value::deserialize(d)?))
}

#[derive(Deserialize)]
struct SearchReply {
    response: SearchResponse,
}

#[derive(Deserialize)]
struct SearchResponse {
    docs: Vec<SearchDoc>,
}

#[derive(Deserialize)]
struct SearchDoc {
    #[serde(default, deserialize_with = "loose")]
    identifier: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    title: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    downloads: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    publicdate: Option<String>,
}

/// Reads the archive's search reply. Items without a usable identifier are
/// left out; one without a title is named after its identifier.
pub fn parse_catalog(json: &[u8]) -> Result<Vec<Entry>, String> {
    let reply: SearchReply =
        serde_json::from_slice(json).map_err(|e| format!("The catalog from {SOURCE_HOST} couldn't be read ({e})."))?;
    let mut entries: Vec<Entry> = reply
        .response
        .docs
        .into_iter()
        .filter_map(|d| {
            let slug = d.identifier.filter(|s| valid_slug(s))?;
            let downloads = d.downloads.and_then(|n| n.parse().ok()).unwrap_or(0);
            let date = d.publicdate.as_deref().and_then(|p| p.get(..10)).unwrap_or("").to_owned();
            Some(Entry::new(slug, d.title.as_deref().unwrap_or(""), downloads, date))
        })
        .collect();
    name_files(&mut entries);
    Ok(entries)
}

/// Where one game's file is, from the item's metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Servers holding the item, best first.
    pub hosts: Vec<String>,
    /// The item's folder on them, e.g. "/20/items/1100_Squish".
    pub dir: String,
    /// The Flash file in it.
    pub file: String,
    pub size: Option<u64>,
    /// How many Flash files the item has (we take one).
    pub files: u32,
}

impl Item {
    /// The file's address on each server, to try in order. These servers
    /// answer over plain http; `archive.org/download/...` would send us to
    /// one that insists on HTTPS.
    pub fn urls(&self) -> Vec<String> {
        let path: Vec<String> = self.file.split('/').map(percent_encode).collect();
        self.hosts.iter().map(|h| format!("http://{h}{}/{}", self.dir, path.join("/"))).collect()
    }
}

fn percent_encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Deserialize)]
struct ItemReply {
    #[serde(default, deserialize_with = "loose")]
    d1: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    d2: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    server: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    dir: Option<String>,
    #[serde(default)]
    files: Vec<ItemFile>,
}

#[derive(Deserialize)]
struct ItemFile {
    #[serde(default, deserialize_with = "loose")]
    name: Option<String>,
    #[serde(default, deserialize_with = "loose")]
    size: Option<String>,
}

/// Letters and digits in lower case, to compare names loosely.
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Reads `archive.org/metadata/<slug>` and picks the game's file. Nearly
/// every item has exactly one `.swf`; of several we take the one named like
/// the item, or else the largest (collections and games with level files).
pub fn parse_item(json: &[u8], slug: &str) -> Result<Item, String> {
    let reply: ItemReply =
        serde_json::from_slice(json).map_err(|e| format!("The reply from {SOURCE_HOST} couldn't be read ({e})."))?;
    // An item that's gone answers with an empty object.
    let gone = || format!("The {SOURCE_NAME} doesn't have this game any more.");
    let dir = reply.dir.filter(|d| d.starts_with('/') && !d.contains("..") && !d.contains(' ')).ok_or_else(gone)?;
    let mut hosts: Vec<String> = Vec::new();
    for h in [reply.d1, reply.d2, reply.server].into_iter().flatten() {
        let ok = h.ends_with(".archive.org") && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
        if ok && !hosts.contains(&h) {
            hosts.push(h);
        }
    }
    if hosts.is_empty() {
        return Err(gone());
    }

    let mut swfs: Vec<(String, Option<u64>)> = reply
        .files
        .into_iter()
        .filter_map(|f| {
            let name = f.name?;
            let ok = name.len() > 4
                && name.get(name.len() - 4..).is_some_and(|ext| ext.eq_ignore_ascii_case(".swf"))
                && !name.starts_with('/')
                && !name.split('/').any(|part| part.is_empty() || part == "..");
            ok.then(|| (name, f.size.and_then(|s| s.parse().ok())))
        })
        .collect();
    let files = swfs.len() as u32;
    if swfs.is_empty() {
        return Err("This entry has no Flash file to download.".into());
    }
    let stem = |name: &str| {
        let base = name.rsplit('/').next().unwrap_or(name);
        plain(&base[..base.len() - 4])
    };
    let want = plain(slug);
    // Largest first, then by name, so the choice never depends on the order
    // the archive lists the files in.
    swfs.sort_by(|a, b| b.1.unwrap_or(0).cmp(&a.1.unwrap_or(0)).then_with(|| a.0.cmp(&b.0)));
    let pick = swfs.iter().position(|(name, _)| stem(name) == want).unwrap_or(0);
    let (file, size) = swfs.swap_remove(pick);
    Ok(Item { hosts, dir, file, size, files })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Sort {
    #[default]
    Popular,
    Tested,
    Newest,
    Name,
}

/// How a game ran when we tried it on a Vita.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tested {
    Full,
    Nearly,
    Slow,
}

/// Only games whose speed was measured on the console, in play.
const TESTED: [(&str, Tested); 9] = [
    ("128954-the-last-stand-union-city", Tested::Full),
    ("learn_to_fly_3", Tested::Full),
    ("learn-to-fly-3_202401", Tested::Full),
    ("stick-war", Tested::Full),
    ("ageofwar2_202401", Tested::Full),
    ("supersmashflash_swf", Tested::Nearly),
    ("btd_5", Tested::Slow),
    ("happy_wheels-demo", Tested::Slow),
    ("3d_taxi_racing", Tested::Slow),
];

pub fn tested(slug: &str) -> Option<Tested> {
    TESTED.iter().find(|(s, _)| *s == slug).map(|(_, t)| *t)
}

impl Sort {
    pub const ALL: [Sort; 4] = [Sort::Popular, Sort::Tested, Sort::Newest, Sort::Name];

    pub fn next(self) -> Sort {
        let i = Sort::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Sort::ALL[(i + 1) % Sort::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            Sort::Popular => "Popular",
            Sort::Tested => "Tested on Vita",
            Sort::Name => "A\u{2013}Z",
            Sort::Newest => "Newest",
        }
    }
}

pub struct Catalog {
    pub entries: Vec<Entry>,
    /// Unix time the catalog was downloaded.
    pub fetched: i64,
}

fn root() -> PathBuf {
    platform::data_dir().join("explore")
}

/// Everything Explore saves lives in a folder named after the source, so a
/// catalog, details and covers saved from another one are never mixed in.
fn dir() -> PathBuf {
    root().join(SOURCE_HOST)
}

fn cache_path() -> PathBuf {
    dir().join("catalog.tsv")
}

pub fn covers_dir() -> PathBuf {
    dir().join("covers")
}

/// Deletes what RuffleVita 1.3 and older saved from Silvergames, the
/// previous source: its catalog would list games that can't be downloaded
/// any more, and its details and covers are for other games.
pub fn remove_old_source() {
    let root = root();
    let _ = std::fs::remove_file(root.join("catalog.tsv"));
    let _ = std::fs::remove_file(root.join("probes.ron"));
    let _ = std::fs::remove_dir_all(root.join("covers"));
}

/// First line of the saved catalog.
const CACHE_HEADER: &str = "# archive.org 1 fetched ";

impl Catalog {
    pub fn new(entries: Vec<Entry>) -> Catalog {
        Catalog { entries, fetched: platform::now_unix() }
    }

    pub fn load_cached() -> Option<Catalog> {
        Self::parse_cached(&std::fs::read_to_string(cache_path()).ok()?)
    }

    fn parse_cached(text: &str) -> Option<Catalog> {
        let mut lines = text.lines();
        let fetched = lines.next()?.strip_prefix(CACHE_HEADER)?.trim().parse().ok()?;
        let mut entries: Vec<Entry> = lines
            .filter_map(|l| {
                let mut f = l.splitn(4, '\t');
                let (slug, downloads, date, title) = (f.next()?, f.next()?.parse().ok()?, f.next()?, f.next()?);
                valid_slug(slug).then(|| Entry::new(slug.to_owned(), title, downloads, date.to_owned()))
            })
            .collect();
        name_files(&mut entries);
        (!entries.is_empty()).then_some(Catalog { entries, fetched })
    }

    fn to_cached(&self) -> String {
        let mut out = format!("{CACHE_HEADER}{}\n", self.fetched);
        for e in &self.entries {
            out.push_str(&format!("{}\t{}\t{}\t{}\n", e.slug, e.downloads, e.date, e.title));
        }
        out
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(dir());
        if let Err(e) = std::fs::write(cache_path(), self.to_cached()) {
            tracing::warn!("Couldn't save the Explore catalog: {e}");
        }
    }

    pub fn stale(&self) -> bool {
        platform::now_unix() - self.fetched > MAX_AGE_SECS
    }

    /// Indices of the entries matching `query` (all words, any order).
    /// Titles starting with the query come first, then titles where every
    /// word starts a word, then the rest ("raft" also finds "Minecraft");
    /// `sort` orders each group.
    pub fn view(&self, query: &str, sort: Sort) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        let rank = |e: &Entry| -> Option<u8> {
            if !words.iter().all(|w| e.search.contains(w)) {
                return None;
            }
            if words.is_empty() || e.search.starts_with(q.as_str()) {
                return Some(0);
            }
            let starts_word = |w: &str| e.search.split(' ').any(|t| t.starts_with(w));
            Some(if words.iter().all(|w| starts_word(w)) { 1 } else { 2 })
        };
        let mut v: Vec<(u8, usize)> = (0..self.entries.len())
            .filter(|i| sort != Sort::Tested || tested(&self.entries[*i].slug).is_some())
            .filter_map(|i| rank(&self.entries[i]).map(|r| (r, i)))
            .collect();
        let e = &self.entries;
        let by_name = |a: usize, b: usize| e[a].lower.cmp(&e[b].lower).then(a.cmp(&b));
        v.sort_by(|&(ra, a), &(rb, b)| {
            ra.cmp(&rb).then_with(|| match sort {
                Sort::Popular => e[b].downloads.cmp(&e[a].downloads).then_with(|| by_name(a, b)),
                Sort::Tested => {
                    let speed = |i: usize| tested(&e[i].slug);
                    speed(a).cmp(&speed(b)).then(e[b].downloads.cmp(&e[a].downloads))
                }
                Sort::Name => by_name(a, b),
                Sort::Newest => e[b].date.cmp(&e[a].date).then_with(|| by_name(a, b)),
            })
        });
        v.into_iter().map(|(_, i)| i).collect()
    }
}

/// What a quick look at one game found.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Probe {
    /// Header info from the first few KB, or why it couldn't be read.
    pub info: Option<Result<SwfInfo, String>>,
    /// Exact size, from the archive's file list.
    pub total: Option<u64>,
    /// Whether the archive has a picture of it (saved in `covers_dir`).
    pub has_cover: bool,
    /// How many Flash files the item has; one of them is the download.
    #[serde(default)]
    pub files: u32,
    /// The look failed for a passing reason (Wi-Fi off, a timeout): shown
    /// for now, but not saved, so the game is looked at again next time.
    #[serde(skip)]
    pub passing: bool,
}

fn probes_path() -> PathBuf {
    dir().join("probes.ron")
}

pub fn load_probes() -> HashMap<String, Probe> {
    std::fs::read_to_string(probes_path())
        .ok()
        .and_then(|t| ron::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_probes(probes: &HashMap<String, Probe>) {
    let _ = std::fs::create_dir_all(dir());
    let keep: HashMap<&String, &Probe> = probes.iter().filter(|(_, p)| !p.passing).collect();
    match ron::to_string(&keep) {
        Ok(t) => {
            let _ = std::fs::write(probes_path(), t);
        }
        Err(e) => tracing::warn!("Couldn't save Explore details: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(slug: &str, title: &str, downloads: u64, date: &str) -> Entry {
        Entry::new(slug.to_owned(), title, downloads, date.to_owned())
    }

    #[test]
    fn titles() {
        assert_eq!(title_from_slug("raft-wars-2"), "Raft Wars 2");
        assert_eq!(title_from_slug("stick-war_v2"), "Stick War (v2)");
        assert_eq!(title_from_slug("1-on-1-soccer"), "1 on 1 Soccer");
        assert_eq!(title_from_slug("papa-louie-2_nomo"), "Papa Louie 2 Nomo");
    }

    #[test]
    fn cleans_titles() {
        assert_eq!(clean_title("Bear's  Life\t", "bears-life"), "Bear's Life");
        assert_eq!(clean_title("Tommys Entf\u{fc}hrung", "x"), "Tommys Entf\u{fc}hrung");
        assert_eq!(clean_title("Bob \u{2018}n\u{2019} Weave", "x"), "Bob \u{2018}n\u{2019} Weave");
        // Scripts the UI fonts don't have.
        assert_eq!(clean_title("The Labyrinth of Keys / \u{9375}\u{306e}\u{8ff7}\u{8def}", "x"), "The Labyrinth of Keys");
        assert_eq!(clean_title("\u{5de7}\u{864e}\u{76ca}\u{667a}\u{4eb2}\u{5b50}", "qiaohu-games"), "Qiaohu Games");
        assert_eq!(clean_title("", "1100_Squish"), "1100 Squish");
    }

    #[test]
    fn search_ranks_word_starts_first() {
        let c = Catalog {
            entries: ["2d-minecraft", "raft-wars-2", "aircraft-race", "raft-wars", "mega-raft"]
                .iter()
                .map(|s| entry(s, &title_from_slug(s), 1, "2013-01-01"))
                .collect(),
            fetched: 0,
        };
        let titles: Vec<&str> = c.view("raft", Sort::Name).iter().map(|&i| c.entries[i].title.as_str()).collect();
        assert_eq!(titles, ["Raft Wars", "Raft Wars 2", "Mega Raft", "2d Minecraft", "Aircraft Race"]);
    }

    #[test]
    fn sorts() {
        let c = Catalog {
            entries: vec![
                entry("b", "Bowman", 50, "2021-03-01"),
                entry("a", "Asteroids", 7, "2024-01-23"),
                entry("c", "Cat Invaders", 900, "2020-11-14"),
            ],
            fetched: 0,
        };
        let slugs = |sort| c.view("", sort).iter().map(|&i| c.entries[i].slug.as_str()).collect::<Vec<_>>().concat();
        assert_eq!(slugs(Sort::Popular), "cba");
        assert_eq!(slugs(Sort::Name), "abc");
        assert_eq!(slugs(Sort::Newest), "abc");
        assert_eq!(Sort::default(), Sort::Popular);
        assert_eq!(Sort::ALL.iter().fold(Sort::Popular, |s, _| s.next()), Sort::Popular);
        assert_eq!(slugs(Sort::Tested), "");
    }

    /// The head and six rows of a real reply (28 November 2026). The last
    /// four rows are made up: shapes the parser has to cope with.
    const SEARCH: &str = r#"{"responseHeader":{"status":0,"QTime":471,"params":{"query":"collection:softwarelibrary_flash_games","qin":"collection:softwarelibrary_flash_games","fields":"identifier,title,downloads,publicdate","wt":"json","rows":10000,"start":0}},"response":{"numFound":6495,"start":0,"docs":[
{"downloads":346,"identifier":"baby-hazel-alien-friend","publicdate":"2024-01-23T13:51:28Z","title":"Baby Hazel Alien Friend"},
{"downloads":250,"identifier":"avatarmaker_202401","publicdate":"2024-01-07T20:13:26Z","title":"Avatar Maker (AKA \"Create My Picture\")"},
{"downloads":279,"identifier":"bears-life","publicdate":"2025-03-08T15:35:39Z","title":"Bear's Life"},
{"downloads":2276,"identifier":"thquiz","publicdate":"2021-05-04T09:03:04Z","title":"東方大問題 ～ 東方クイズFLASH Ver 1.4"},
{"downloads":5154,"identifier":"asteroids_swf","publicdate":"2021-03-09T15:29:28Z","title":"Asteroids"},
{"downloads":315,"identifier":"asteroids_202011","publicdate":"2020-11-26T17:04:04Z","title":"asteroids"},
{"downloads":"12","identifier":"twice-filled","publicdate":["2022-01-02T00:00:00Z"],"title":["Filled in Twice","Second title"]},
{"identifier":"no-title-or-counts"},
{"downloads":1,"identifier":"bad id/../x","title":"Left out"},
{"downloads":1,"title":"No identifier"}
]}}"#;

    #[test]
    fn parses_the_search_reply() {
        let e = parse_catalog(SEARCH.as_bytes()).unwrap();
        let slugs: Vec<&str> = e.iter().map(|e| e.slug.as_str()).collect();
        assert_eq!(
            slugs,
            [
                "baby-hazel-alien-friend",
                "avatarmaker_202401",
                "bears-life",
                "thquiz",
                "asteroids_swf",
                "asteroids_202011",
                "twice-filled",
                "no-title-or-counts"
            ]
        );
        assert_eq!(e[0].title, "Baby Hazel Alien Friend");
        assert_eq!((e[0].downloads, e[0].date.as_str(), e[0].year()), (346, "2024-01-23", "2024"));
        assert_eq!(e[1].title, "Avatar Maker (AKA \"Create My Picture\")");
        assert_eq!(e[1].file_name(), "Avatar Maker (AKA -Create My Picture-).swf");
        assert_eq!(e[2].file_name(), "Bear's Life.swf");
        assert_eq!(e[3].title, "Thquiz");
        assert_eq!((e[6].title.as_str(), e[6].downloads, e[6].date.as_str()), ("Filled in Twice", 12, "2022-01-02"));
        assert_eq!(e[7].title, "No Title Or Counts");
        assert_eq!((e[7].downloads, e[7].date.as_str()), (0, ""));
        assert!(e[3].search.contains("thquiz") && e[1].search.contains("avatarmaker 202401"));
        assert!(parse_catalog(b"<html>Too many requests</html>").is_err());
        assert!(parse_catalog(b"{}").is_err());
    }

    #[test]
    fn same_titles_get_different_files() {
        let e = parse_catalog(SEARCH.as_bytes()).unwrap();
        // Also when only the case differs: the memory card doesn't tell those apart.
        assert_eq!(e[4].file_name(), "Asteroids (asteroids_swf).swf");
        assert_eq!(e[5].file_name(), "asteroids (asteroids_202011).swf");
        let mut names: Vec<String> = e.iter().map(|e| e.file_name().to_lowercase()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), e.len());
    }

    #[test]
    fn saved_catalog_round_trips() {
        let c = Catalog { entries: parse_catalog(SEARCH.as_bytes()).unwrap(), fetched: 1795901182 };
        let back = Catalog::parse_cached(&c.to_cached()).unwrap();
        assert_eq!(back.fetched, c.fetched);
        assert_eq!(back.entries.len(), c.entries.len());
        for (a, b) in c.entries.iter().zip(&back.entries) {
            assert_eq!((&a.slug, &a.title, a.downloads, &a.date, &a.file), (&b.slug, &b.title, b.downloads, &b.date, &b.file));
        }
    }

    #[test]
    fn a_catalog_saved_from_silvergames_is_not_loaded() {
        let old = "# fetched 1760000000\nraft-wars-2\t3984588\t2013-03-14\nbowman\t34816\t2008-11-20\n";
        assert!(Catalog::parse_cached(old).is_none());
    }

    /// `archive.org/metadata/1100_Squish` (28 November 2026), without the
    /// checksums.
    const ITEM: &str = r#"{"alternate_locations":{"servers":[{"server":"dn721909.ca.archive.org","dir":"/0/items/1100_Squish"}],"workable":[{"server":"dn721909.ca.archive.org","dir":"/0/items/1100_Squish"}]},"created":1795901182,"d1":"ia601801.us.archive.org","d2":"ia801801.us.archive.org","dir":"/20/items/1100_Squish","files":[{"name":"1100_Squish_archive.torrent","source":"metadata","mtime":"1605831910","size":"1973","format":"Archive BitTorrent"},{"name":"1100_Squish_files.xml","source":"original","format":"Metadata"},{"name":"1100_Squish_meta.xml","source":"original","mtime":"1605831909","size":"897","format":"Metadata"},{"name":"1100_Squish_screenshot.jpg","source":"original","mtime":"1605310891","size":"273235","format":"Emulator Screenshot","rotation":"0"},{"name":"Squish.swf","source":"original","mtime":"1605310866","size":"273895","format":"Shockwave Flash"},{"name":"__ia_thumb.jpg","source":"original","mtime":"1605831909","size":"7005","format":"Item Tile","rotation":"0"}],"files_count":7,"item_last_updated":1605831910,"item_size":567088,"metadata":{"identifier":"1100_Squish","title":"Squish","mediatype":"software","collection":["softwarelibrary_flash_games","softwarelibrary_flash"]},"server":"ia801801.us.archive.org","uniq":1339375562,"workable_servers":["ia801801.us.archive.org","ia601801.us.archive.org"]}"#;

    #[test]
    fn parses_an_item() {
        let item = parse_item(ITEM.as_bytes(), "1100_Squish").unwrap();
        assert_eq!(item.hosts, ["ia601801.us.archive.org", "ia801801.us.archive.org"]);
        assert_eq!((item.dir.as_str(), item.file.as_str(), item.size, item.files), ("/20/items/1100_Squish", "Squish.swf", Some(273895), 1));
        assert_eq!(
            item.urls(),
            [
                "http://ia601801.us.archive.org/20/items/1100_Squish/Squish.swf",
                "http://ia801801.us.archive.org/20/items/1100_Squish/Squish.swf"
            ]
        );
    }

    fn item_with(files: &str) -> String {
        format!(r#"{{"d1":"ia601601.us.archive.org","server":"ia601601.us.archive.org","dir":"/1/items/x","files":[{files}]}}"#)
    }

    #[test]
    fn picks_one_of_several_flash_files() {
        // From `mixelsflashgames`: nine games, none named like the item.
        let files = r#"{"name":"Cragsters.swf","size":"1221155"},{"name":"Infernites.swf","size":"3447741"},{"name":"Fang Gang.swf","size":"2303037"},{"name":"__ia_thumb.jpg","size":"9000000"}"#;
        let item = parse_item(item_with(files).as_bytes(), "mixelsflashgames").unwrap();
        assert_eq!((item.file.as_str(), item.size, item.files), ("Infernites.swf", Some(3447741), 3));
        assert_eq!(item.hosts.len(), 1);

        // A file named like the item wins over a larger one.
        let files = r#"{"name":"levels/Big Pack.SWF","size":"900"},{"name":"My_Game.swf","size":100},{"name":"intro.swf"}"#;
        let item = parse_item(item_with(files).as_bytes(), "my-game").unwrap();
        assert_eq!((item.file.as_str(), item.size, item.files), ("My_Game.swf", Some(100), 3));
        let item = parse_item(item_with(files).as_bytes(), "other").unwrap();
        assert_eq!(item.file, "levels/Big Pack.SWF");
        assert_eq!(item.urls(), ["http://ia601601.us.archive.org/1/items/x/levels/Big%20Pack.SWF"]);
    }

    #[test]
    fn encodes_file_names() {
        // From `swords-and-sandals-2-flash` and `smf2-mods`.
        let files = r#"{"name":"Swords and Sandals 2 (Full).swf","size":"2865101"}"#;
        let item = parse_item(item_with(files).as_bytes(), "swords-and-sandals-2-flash").unwrap();
        assert!(item.urls()[0].ends_with("/1/items/x/Swords%20and%20Sandals%202%20%28Full%29.swf"));
        assert_eq!(percent_encode("Mario_flash2 (Versi\u{f3}n ruso).swf"), "Mario_flash2%20%28Versi%C3%B3n%20ruso%29.swf");
    }

    #[test]
    fn items_without_a_game() {
        // An item that was removed answers `{}`.
        assert!(parse_item(b"{}", "gone").unwrap_err().contains("any more"));
        let zip_only = item_with(r#"{"name":"frogsplat.zip","size":"2000000"},{"name":"../evil.swf"},{"name":".swf"}"#);
        assert!(parse_item(zip_only.as_bytes(), "frogsplat").unwrap_err().contains("no Flash file"));
        // Servers that aren't the archive's are not used.
        let odd = r#"{"d1":"example.com","dir":"/1/items/x","files":[{"name":"a.swf"}]}"#;
        assert!(parse_item(odd.as_bytes(), "x").is_err());
        assert!(parse_item(b"not json", "x").is_err());
    }
}
