//! Finds the keyboard keys a movie reacts to by reading its code, so the
//! settings can list them and a new game's buttons can be set to them.
//!
//! This reads the bytecode without running it. A key counts as `sure` when the
//! code asks for it by name or number (`Key.isDown(Key.LEFT)`,
//! `on (keyPress "a")`, `e.keyCode == 65`), and as `maybe` when a number
//! that could be a key code is compared near code that reads one. Keys that
//! are computed, or live in a movie loaded later, can't be seen. For those,
//! [`take_asked`] tells which keys an AVM1 game asks for as it runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use swf::SwfStr;
use swf::avm1::types::{Action as Op1, Value};
use swf::avm2::types::{AbcFile, Index, Multiname, Op, TraitKind};

use crate::config::{self, Action, Profile, StickMode};
use crate::input::Btn;
use crate::keys;
use crate::swfinfo::tags;

/// Raise when the scan learns something new, so games are looked at again.
const VERSION: u32 = 3;

/// The keys a game uses, by their ids in [`keys::KEYS`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameKeys {
    version: u32,
    /// Uncompressed size of the scanned movie: another file, another scan.
    size: u64,
    pub sure: BTreeSet<String>,
    pub maybe: BTreeSet<String>,
    /// The first player's keys, when the game keeps them together in an
    /// object: up, down, left, right, then what the fingers do.
    pub player: Vec<String>,
    /// The game also asks for keys this scan couldn't name.
    pub open: bool,
    /// Includes what the game loaded as it ran: a wrapper's real game.
    pub loaded: bool,
    /// Includes keys the running game asked for.
    pub asked: bool,
}

/// What movies loaded by the running game added, until [`take_loaded`].
static LOADED: Mutex<Option<GameKeys>> = Mutex::new(None);
static WATCHING: AtomicBool = AtomicBool::new(false);
/// Whether to listen for keys the scan didn't see (scrambled code, say).
static LISTENING: AtomicBool = AtomicBool::new(false);
/// The keys the running game asked for so far, and when that last changed.
static HEARD: Mutex<Option<([u32; 8], Instant)>> = Mutex::new(None);

/// Looks at the movies a game loads as it runs, unless an earlier run did.
pub fn watch(known: Option<&GameKeys>) {
    WATCHING.store(!known.is_some_and(|k| k.loaded), Ordering::Relaxed);
    *LOADED.lock().unwrap() = None;
    LISTENING.store(known.is_some_and(|k| k.sure.is_empty() || k.open || k.asked), Ordering::Relaxed);
    *HEARD.lock().unwrap() = None;
    for keys in &ruffle_core::ASKED_KEYS {
        keys.store(0, Ordering::Relaxed);
    }
    ruffle_core::loader::MOVIE_LOADED.get_or_init(|| |movie| {
        // Bigger ones hold sounds and pictures; no code is worth the memory.
        if !WATCHING.load(Ordering::Relaxed) || movie.data().len() > 2 * MAX_EMBEDDED {
            return;
        }
        let scan = || scan(movie.data(), movie.version(), movie.is_action_script_3());
        let Ok(found) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(scan)) else { return };
        if !found.sure.is_empty() || !found.maybe.is_empty() || movie.data().len() > 300_000 {
            LOADED.lock().unwrap().get_or_insert_default().add(found);
        }
    });
}

/// What was found since the last call.
pub fn take_loaded() -> Option<GameKeys> {
    if !WATCHING.load(Ordering::Relaxed) {
        return None;
    }
    LOADED.lock().unwrap().take()
}

/// The keys the running game has asked for, once it stops asking for new ones.
pub fn take_asked() -> Option<GameKeys> {
    /// A game that asks for more just looks at the whole keyboard.
    const MOST: u32 = 24;
    if !LISTENING.load(Ordering::Relaxed) {
        return None;
    }
    let now = std::array::from_fn(|i| ruffle_core::ASKED_KEYS[i].load(Ordering::Relaxed));
    let mut heard = HEARD.lock().unwrap();
    match &mut *heard {
        Some((keys, _)) if *keys == now => {}
        _ => {
            *heard = Some((now, Instant::now()));
            return None;
        }
    }
    let (keys, since) = heard.as_mut()?;
    // (Taken: not again until there are more.)
    let far = Duration::from_secs(1 << 30);
    if since.elapsed() < Duration::from_millis(1500) || *since > Instant::now() {
        return None;
    }
    *since += far;
    let count: u32 = keys.iter().map(|k| k.count_ones()).sum();
    if count == 0 || count > MOST {
        return None;
    }
    let codes = (0..256).filter(|c| keys[c / 32] & (1 << (c % 32)) != 0);
    let sure = codes.filter_map(|c| from_code(c as i64)).map(str::to_owned).collect();
    Some(GameKeys { sure, asked: true, ..Default::default() })
}

fn path(game_key: &str) -> PathBuf {
    crate::platform::data_dir().join("keys").join(format!("{}.ron", config::file_key(game_key)))
}

impl GameKeys {
    /// What an earlier scan of this game found.
    pub fn load(game_key: &str) -> Option<Self> {
        let path = path(game_key);
        if !path.exists() {
            return None;
        }
        config::read_ron::<Self>(&path).filter(|k| k.version == VERSION)
    }

    pub fn save(&self, game_key: &str) {
        let path = path(game_key);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        config::write_ron(&path, self);
    }

    pub fn is_for(&self, size: usize) -> bool {
        self.size == size as u64
    }

    /// Every key found, the most useful first.
    pub fn all(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.sure.union(&self.maybe).filter_map(|id| keys::find(id)).collect();
        v.sort_by_key(|k| rank(keys::get(*k).id));
        v
    }

    pub fn add(&mut self, other: GameKeys) {
        self.sure.extend(other.sure);
        self.maybe.extend(other.maybe);
        self.maybe.retain(|id| !self.sure.contains(id));
        if self.player.is_empty() {
            self.player = other.player;
        }
        self.open |= other.open;
        self.loaded |= !other.asked;
        self.asked |= other.asked;
        self.version = VERSION;
    }

    fn uses(&self, id: &str) -> bool {
        self.sure.contains(id) || self.maybe.contains(id)
    }

    fn group(&self, ids: &[&str]) -> bool {
        ids.iter().all(|id| self.uses(id))
    }

    /// Points the controls of a game nobody has set up yet at the keys it
    /// uses. Only buttons that would send a key it doesn't seem to use change.
    /// Returns whether any did.
    pub fn suggest(&self, profile: &mut Profile) -> bool {
        let before = profile.clone();
        let factory = Profile::default();
        if let [up, down, left, right, actions @ ..] = &self.player[..] {
            let moves = [up, left, down, right];
            for (btn, id) in [Btn::Up, Btn::Left, Btn::Down, Btn::Right].into_iter().zip(moves) {
                if let Some(k) = keys::find(id).filter(|_| profile.action(btn) == factory.action(btn)) {
                    profile.set_action(btn, Action::Key(k));
                }
            }
            if moves == WASD && profile.left_stick == factory.left_stick {
                profile.left_stick = StickMode::Wasd;
            }
            let buttons = [Btn::Cross, Btn::Circle, Btn::Square, Btn::Triangle, Btn::L]
                .into_iter()
                .filter(|b| profile.action(*b) == factory.action(*b))
                .collect::<Vec<_>>();
            for (btn, k) in buttons.into_iter().zip(actions.iter().filter_map(|id| keys::find(id))) {
                profile.set_action(btn, Action::Key(k));
            }
            return *profile != before;
        }
        let arrows = ARROWS.iter().any(|id| self.uses(id));
        let wasd = self.group(&["A", "D"]) && (self.uses("W") || self.uses("S"));
        if wasd && !arrows {
            for (btn, id) in [Btn::Up, Btn::Left, Btn::Down, Btn::Right].into_iter().zip(WASD) {
                if profile.action(btn) == factory.action(btn) {
                    profile.set_action(btn, Action::Key(keys::key(id)));
                }
            }
            if profile.left_stick == factory.left_stick {
                profile.left_stick = StickMode::Wasd;
            }
        }
        let mut free = [Btn::Cross, Btn::Circle, Btn::Square, Btn::Triangle, Btn::L]
            .into_iter()
            .filter(|b| match profile.action(*b) {
                Action::Key(k) => profile.action(*b) == factory.action(*b) && !self.uses(keys::get(k).id),
                _ => false,
            })
            .collect::<Vec<_>>()
            .into_iter();
        for k in self.all() {
            let id = keys::get(k).id;
            // Muting or quitting by accident is worse than a button doing
            // nothing. Beside the arrows, WASD moves a second player or does
            // the same.
            if rank(id).0 == 2 || !self.sure.contains(id) || !senders(profile, k).is_empty() || (arrows && wasd && WASD.contains(&id)) {
                continue;
            }
            let Some(btn) = free.next() else { break };
            profile.set_action(btn, Action::Key(k));
        }
        *profile != before
    }
}

const ARROWS: [&str; 4] = ["Up", "Left", "Down", "Right"];
const WASD: [&str; 4] = ["W", "A", "S", "D"];

/// Order of usefulness: actions before pause, mute and menu keys.
fn rank(id: &str) -> (u8, usize) {
    const FIRST: [&str; 14] = ["Up", "Down", "Left", "Right", "W", "A", "S", "D", "Space", "Ctrl", "Shift", "Z", "X", "C"];
    const LAST: [&str; 10] = ["Enter", "P", "M", "Q", "Tab", "Escape", "Backspace", "Delete", "Home", "End"];
    if let Some(i) = FIRST.iter().position(|f| *f == id) {
        (0, i)
    } else if let Some(i) = LAST.iter().position(|l| *l == id) {
        (2, i)
    } else {
        // Letters before digits, which often pick a weapon or skip a level.
        let digit = id.starts_with(|c: char| c.is_ascii_digit());
        (1, keys::find(id).unwrap_or(0) as usize + if digit { 100 } else { 0 })
    }
}

/// The buttons and sticks that send a key.
pub fn senders(profile: &Profile, key: u16) -> Vec<Sender> {
    let mut v: Vec<Sender> =
        Btn::ALL.iter().filter(|b| profile.action(**b) == Action::Key(key)).map(|b| Sender::Button(*b)).collect();
    let id = keys::get(key).id;
    for (mode, name) in [(profile.left_stick, "Left stick"), (profile.right_stick, "Right stick")] {
        if (mode == StickMode::Arrows && ARROWS.contains(&id)) || (mode == StickMode::Wasd && WASD.contains(&id)) {
            v.push(Sender::Stick(name));
        }
    }
    v
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sender {
    Button(Btn),
    Stick(&'static str),
}

/// The key id of a Flash key code (`Keyboard.keyCode`).
fn from_code(code: i64) -> Option<&'static str> {
    Some(match code {
        8 => "Backspace",
        9 => "Tab",
        13 => "Enter",
        16 => "Shift",
        17 => "Ctrl",
        18 => "Alt",
        27 => "Escape",
        32 => "Space",
        33 => "PageUp",
        34 => "PageDown",
        35 => "End",
        36 => "Home",
        37 => "Left",
        38 => "Up",
        39 => "Right",
        40 => "Down",
        46 => "Delete",
        48..=57 | 65..=90 => {
            let c = code as u8 as char;
            return keys::KEYS.iter().map(|k| k.id).find(|id| id.len() == 1 && id.starts_with(c));
        }
        112 => "F1",
        113 => "F2",
        186 => ";",
        187 => "=",
        188 => ",",
        189 => "-",
        190 => ".",
        191 => "/",
        219 => "[",
        221 => "]",
        222 => "'",
        _ => return None,
    })
}

/// The key id of a character (`Key.getAscii`).
fn from_char(code: i64) -> Option<&'static str> {
    match code {
        8 | 9 | 13 | 27 | 32 => from_code(code),
        97..=122 => from_code(code - 32),
        48..=57 | 65..=90 => from_code(code),
        _ => {
            let c = u8::try_from(code).ok()? as char;
            keys::KEYS.iter().map(|k| k.id).find(|id| id.len() == 1 && id.starts_with(c))
        }
    }
}

/// The key id of an `on (keyPress …)` condition.
fn from_button_code(code: u8) -> Option<&'static str> {
    Some(match code {
        1 => "Left",
        2 => "Right",
        3 => "Home",
        4 => "End",
        6 => "Delete",
        8 => "Backspace",
        13 => "Enter",
        14 => "Up",
        15 => "Down",
        16 => "PageUp",
        17 => "PageDown",
        18 => "Tab",
        19 => "Escape",
        32..=126 => return from_char(code as i64),
        _ => return None,
    })
}

/// The key id of a constant's name: `Key.PGUP`, `Keyboard.PAGE_UP`, `FlxKey.A`.
fn from_name(name: &str) -> Option<&'static str> {
    let up = name.to_ascii_uppercase();
    Some(match up.as_str() {
        "LEFT" => "Left",
        "RIGHT" => "Right",
        "UP" => "Up",
        "DOWN" => "Down",
        "SPACE" | "SPACEBAR" => "Space",
        "ENTER" => "Enter",
        "SHIFT" => "Shift",
        "CONTROL" | "CTRL" => "Ctrl",
        "ALTERNATE" | "ALT" => "Alt",
        "ESCAPE" | "ESC" => "Escape",
        "TAB" => "Tab",
        "BACKSPACE" => "Backspace",
        "DELETE" | "DELETEKEY" => "Delete",
        "HOME" => "Home",
        "END" => "End",
        "PGUP" | "PAGE_UP" | "PAGEUP" => "PageUp",
        "PGDN" | "PAGE_DOWN" | "PAGEDOWN" => "PageDown",
        _ => {
            const DIGITS: [&str; 10] = ["ZERO", "ONE", "TWO", "THREE", "FOUR", "FIVE", "SIX", "SEVEN", "EIGHT", "NINE"];
            if let Some(d) = DIGITS.iter().position(|d| *d == up) {
                return from_code(48 + d as i64);
            }
            let last = up.strip_prefix("NUMBER_").unwrap_or(&up);
            match last.as_bytes() {
                [c @ (b'A'..=b'Z' | b'0'..=b'9')] => return from_code(*c as i64),
                _ => return None,
            }
        }
    })
}

/// Scans a movie's tags (uncompressed, without the header).
pub fn scan(data: &[u8], version: u8, as3: bool) -> GameKeys {
    let mut s = Scan { version, ..Default::default() };
    s.movie(data, as3, 0);
    s.resolve_variables();
    s.maybe.retain(|id| !s.sure.contains(id));
    let player = s.player.iter().map(|id| id.to_string()).collect();
    let set = |ids: BTreeSet<&str>| ids.into_iter().map(str::to_owned).collect();
    GameKeys { version: VERSION, size: data.len() as u64, sure: set(s.sure), maybe: set(s.maybe), player, open: s.open, loaded: false, asked: false }
}

/// Largest movie inside a movie that is worth inflating to look at.
const MAX_EMBEDDED: usize = 24 * 1024 * 1024;

#[derive(Default)]
struct Scan {
    version: u8,
    sure: BTreeSet<&'static str>,
    maybe: BTreeSet<&'static str>,
    player: Vec<&'static str>,
    open: bool,
    /// AVM1 variables by name: the numbers they are set to anywhere, and
    /// those a key was looked up with.
    values: BTreeMap<Vec<u8>, BTreeSet<i64>>,
    asked: BTreeSet<Vec<u8>>,
    /// Which variables are set from which.
    copies: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
}

/// The strings the code around refers to by number.
type Pool<'a> = Rc<Vec<&'a SwfStr>>;

/// What a value on the AVM1 stack is known to be.
#[derive(Clone, Copy)]
enum Sym<'a> {
    Unknown,
    Num(i64),
    Str(&'a SwfStr),
    /// The `Key` object.
    Key,
    /// A variable or member of this name.
    Var(&'a SwfStr),
    /// `Key.getCode()`
    Code,
    /// `Key.getAscii()`
    Ascii,
}

/// What one AVM1 function (or frame script) compares.
#[derive(Default)]
struct Block<'a> {
    reads_code: bool,
    numbers: Vec<i64>,
    /// Variables and registers that hold `Key.getCode()`.
    names: Vec<&'a SwfStr>,
    registers: Vec<u8>,
}

impl Scan {
    fn sure(&mut self, id: Option<&'static str>) {
        self.sure.extend(id);
    }

    /// A movie's tags, without its header.
    fn movie(&mut self, data: &[u8], as3: bool, depth: u32) {
        if !as3 {
            return self.avm1_tags(data, 0);
        }
        for (code, tag) in tags(data) {
            match code {
                // Data: a wrapper's real game may be in there.
                87 if depth == 0 && tag.len() < MAX_EMBEDDED => {
                    let inner = tag.get(6..).unwrap_or(&[]);
                    if matches!(inner.get(..3), Some(b"FWS" | b"CWS" | b"ZWS"))
                        && let Ok(buf) = swf::decompress_swf(inner)
                    {
                        let outer = std::mem::replace(&mut self.version, buf.header.version());
                        self.movie(&buf.data, buf.header.is_action_script_3(), 1);
                        self.version = outer;
                    }
                }
                72 => self.abc(tag),
                // Flags, then a name ending in 0.
                82 => {
                    let rest = tag.get(4..).unwrap_or(&[]);
                    let name = rest.iter().position(|b| *b == 0).map_or(rest.len(), |i| i + 1);
                    self.abc(&rest[name..]);
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------- AVM1

    fn avm1_tags(&mut self, data: &[u8], depth: u32) {
        for (code, tag) in tags(data) {
            match code {
                12 => self.script(tag, &Pool::default(), 0),
                59 => self.script(tag.get(2..).unwrap_or(&[]), &Pool::default(), 0),
                // A clip: id, frame count, then tags of its own.
                39 if depth < 4 => self.avm1_tags(tag.get(4..).unwrap_or(&[]), depth + 1),
                7 | 34 => {
                    let mut r = swf::read::Reader::new(tag, self.version);
                    let button = if code == 7 { r.read_define_button_1() } else { r.read_define_button_2() };
                    for action in button.map(|b| b.actions).unwrap_or_default() {
                        self.sure(action.key_press().and_then(|k| from_button_code(k.get())));
                        self.script(action.action_data, &Pool::default(), 0);
                    }
                }
                // Only those with clip actions, by the first flag.
                26 | 70 if tag.first().is_some_and(|f| f & 0x80 != 0) => {
                    let mut r = swf::read::Reader::new(tag, self.version);
                    let place = r.read_place_object_2_or_3(if code == 26 { 2 } else { 3 });
                    for action in place.ok().and_then(|p| p.clip_actions).unwrap_or_default() {
                        self.sure(action.key_code.and_then(from_button_code));
                        self.script(action.action_data, &Pool::default(), 0);
                    }
                }
                _ => {}
            }
        }
    }

    fn script<'a>(&mut self, code: &'a [u8], pool: &Pool<'a>, depth: u32) {
        let mut block = Block::default();
        self.actions(code, pool, &mut block, depth);
        if block.reads_code {
            self.maybe.extend(block.numbers.iter().filter_map(|n| from_code(*n)));
        }
    }

    fn actions<'a>(&mut self, code: &'a [u8], pool: &Pool<'a>, block: &mut Block<'a>, depth: u32) {
        if depth > 16 {
            return;
        }
        let mut pool = pool.clone();
        let mut stack: Vec<Sym<'a>> = Vec::new();
        let mut reader = swf::avm1::read::Reader::new(code, self.version);
        // Stops at the first thing that isn't valid code.
        while let Ok(op) = reader.read_action() {
            let mut pop = || stack.pop().unwrap_or(Sym::Unknown);
            match op {
                Op1::End => break,
                Op1::ConstantPool(p) => pool = Rc::new(p.strings),
                Op1::Push(p) => {
                    for v in p.values {
                        stack.push(match v {
                            Value::Int(i) => Sym::Num(i as i64),
                            Value::Float(f) if f.fract() == 0.0 => Sym::Num(f as i64),
                            Value::Double(d) if d.fract() == 0.0 => Sym::Num(d as i64),
                            Value::Str(s) => Sym::Str(s),
                            Value::Register(r) if block.registers.contains(&r) => Sym::Code,
                            Value::ConstantPool(i) => pool.get(i as usize).map_or(Sym::Unknown, |s| Sym::Str(s)),
                            _ => Sym::Unknown,
                        });
                    }
                }
                Op1::GetVariable => {
                    let v = match pop() {
                        Sym::Str(s) if is(s, "Key") => Sym::Key,
                        Sym::Str(s) if block.names.contains(&s) => Sym::Code,
                        Sym::Str(s) => Sym::Var(s),
                        _ => Sym::Unknown,
                    };
                    stack.push(v);
                }
                Op1::GetMember => {
                    let (name, object) = (pop(), pop());
                    stack.push(match (object, name) {
                        (Sym::Key, Sym::Str(s)) => {
                            s.as_bytes().is_ascii().then(|| s.to_str_lossy(swf::UTF_8)).and_then(|s| from_name(&s)).and_then(code_of).map_or(Sym::Unknown, Sym::Num)
                        }
                        (_, Sym::Str(s)) if is(s, "Key") => Sym::Key,
                        (_, Sym::Str(s)) => Sym::Var(s),
                        _ => Sym::Unknown,
                    });
                }
                Op1::SetVariable | Op1::DefineLocal => {
                    let (value, name) = (pop(), pop());
                    if let (Sym::Code, Sym::Str(name)) = (value, name) {
                        block.names.push(name);
                    }
                    self.assigned(name, value);
                }
                Op1::SetMember => {
                    let (value, name) = (pop(), pop());
                    pop();
                    self.assigned(name, value);
                }
                Op1::InitObject => {
                    let n = if let Sym::Num(n) = pop() { n.clamp(0, 256) } else { 0 };
                    let mut members = Vec::new();
                    for _ in 0..n {
                        let (value, name) = (pop(), pop());
                        if let (Sym::Str(name), Sym::Num(n)) = (name, value) {
                            members.push((lower(name), n));
                        }
                        self.assigned(name, value);
                    }
                    // The last member is on top.
                    members.reverse();
                    self.key_set(&members);
                    stack.push(Sym::Unknown);
                }
                Op1::CallMethod => {
                    let (name, object, count) = (pop(), pop(), pop());
                    let n = if let Sym::Num(n) = count { n.clamp(0, 64) } else { 0 };
                    let args: Vec<Sym> = (0..n).map(|_| pop()).collect();
                    let mut result = Sym::Unknown;
                    if let (Sym::Key, Sym::Str(name)) = (object, name) {
                        if is(name, "isDown") {
                            match args.first() {
                                Some(Sym::Num(n)) => self.sure(from_code(*n)),
                                Some(Sym::Var(name)) => {
                                    self.asked.insert(lower(name));
                                }
                                _ => self.open = true,
                            }
                        } else if is(name, "getCode") {
                            block.reads_code = true;
                            result = Sym::Code;
                        } else if is(name, "getAscii") {
                            result = Sym::Ascii;
                        }
                    }
                    stack.push(result);
                }
                Op1::Equals | Op1::Equals2 | Op1::StrictEquals => {
                    match (pop(), pop()) {
                        (Sym::Code, Sym::Num(n)) | (Sym::Num(n), Sym::Code) => self.sure(from_code(n)),
                        (Sym::Ascii, Sym::Num(n)) | (Sym::Num(n), Sym::Ascii) => self.sure(from_char(n)),
                        (Sym::Code, Sym::Var(v)) | (Sym::Var(v), Sym::Code) => {
                            self.asked.insert(lower(v));
                        }
                        (_, Sym::Num(n)) | (Sym::Num(n), _) => block.numbers.push(n),
                        _ => {}
                    }
                    stack.push(Sym::Unknown);
                }
                Op1::StoreRegister(to) => {
                    block.registers.retain(|r| *r != to.register);
                    if let Some(Sym::Code) = stack.last() {
                        block.registers.push(to.register);
                    }
                }
                // A function is a block of its own, but sees the same names.
                Op1::DefineFunction(f) => {
                    self.script(f.actions, &pool, depth + 1);
                    stack.push(Sym::Unknown);
                }
                Op1::DefineFunction2(f) => {
                    self.script(f.actions, &pool, depth + 1);
                    stack.push(Sym::Unknown);
                }
                Op1::With(w) => self.actions(w.actions, &pool, block, depth + 1),
                Op1::Try(t) => {
                    self.actions(t.try_body, &pool, block, depth + 1);
                    if let Some((_, body)) = t.catch_body {
                        self.actions(body, &pool, block, depth + 1);
                    }
                    if let Some(body) = t.finally_body {
                        self.actions(body, &pool, block, depth + 1);
                    }
                }
                // Anything else: what it leaves on the stack isn't a key.
                _ => stack.clear(),
            }
        }
    }

    /// `{up: 87, down: 83, left: 65, right: 68, attack: 79}`: a player's keys.
    fn key_set(&mut self, members: &[(Vec<u8>, i64)]) {
        let is = |name: &[u8], word: &str| name.windows(word.len()).any(|w| w == word.as_bytes());
        let key = |word: &str| members.iter().find(|(name, _)| is(name, word)).and_then(|(_, n)| from_code(*n));
        let (Some(up), Some(down), Some(left), Some(right)) = (key("up"), key("down"), key("left"), key("right")) else { return };
        let moves = [up, down, left, right];
        if BTreeSet::from(moves).len() < 4 {
            return;
        }
        let all = members.iter().filter_map(|(_, n)| from_code(*n));
        // The first is the first player's.
        if !self.player.is_empty() {
            self.maybe.extend(all);
            return;
        }
        self.sure.extend(all);
        self.player.extend(moves);
        // A taunt can wait for the last button, and pausing has no place there.
        let rank = |name: &[u8]| ["taunt", "chat", "mute"].iter().any(|w| is(name, w));
        let mut actions: Vec<_> = members.iter().filter(|(name, _)| !is(name, "start") && !is(name, "pause")).collect();
        actions.sort_by_key(|(name, _)| rank(name));
        for id in actions.into_iter().filter_map(|(_, n)| from_code(*n)) {
            if !self.player.contains(&id) {
                self.player.push(id);
            }
        }
    }

    fn assigned(&mut self, name: Sym, value: Sym) {
        match (name, value) {
            (Sym::Str(name), Sym::Num(n)) if from_code(n).is_some() => {
                self.values.entry(lower(name)).or_default().insert(n);
            }
            (Sym::Str(name), Sym::Var(from)) if !name.as_bytes().eq_ignore_ascii_case(from.as_bytes()) => {
                self.copies.entry(lower(name)).or_default().insert(lower(from));
            }
            _ => {}
        }
    }

    /// `leftKey = 37; … Key.isDown(leftKey)`: every number the variable is given.
    fn resolve_variables(&mut self) {
        for name in std::mem::take(&mut self.asked) {
            // Its own numbers, or those of the variables it is set from.
            let mut numbers = BTreeSet::new();
            let mut names = vec![name];
            let mut next = 0;
            while numbers.is_empty() && next < names.len() && names.len() < 32 {
                if let Some(n) = self.values.get(&names[next]) {
                    numbers.extend(n);
                }
                let from = self.copies.get(&names[next]).into_iter().flatten().filter(|f| !names.contains(f)).cloned().collect::<Vec<_>>();
                names.extend(from);
                next += 1;
            }
            match numbers {
                numbers if numbers.is_empty() => self.open = true,
                numbers if numbers.len() == 1 => self.sure(numbers.iter().find_map(|n| from_code(*n))),
                numbers => self.maybe.extend(numbers.iter().filter_map(|n| from_code(*n))),
            }
        }
    }

    // ------------------------------------------------------------- AVM2

    fn abc(&mut self, data: &[u8]) {
        let Ok(abc) = swf::avm2::read::Reader::new(data).read() else { return };
        let skip = library_methods(&abc);
        for body in &abc.method_bodies {
            if !skip.contains(&body.method.0) {
                self.method(&abc, &body.code);
            }
        }
    }

    fn method(&mut self, abc: &AbcFile, code: &[u8]) {
        /// What the last instruction left on the stack.
        #[derive(Clone, Copy, PartialEq)]
        enum Last<'a> {
            Other,
            /// `Keyboard` or a class like it.
            KeyClass,
            /// An object of key states by name (`FlxG.keys`).
            KeyStates,
            /// `event.keyCode` / `event.charCode`
            Code,
            Char,
            Num(i64),
            Str(&'a str),
        }
        let mut reader = swf::avm2::read::Reader::new(code);
        let (mut last, mut before) = (Last::Other, Last::Other);
        let mut reads_code = false;
        let mut numbers: Vec<i64> = Vec::new();
        while !reader_done(&mut reader) {
            let Ok(op) = reader.read_op() else { break };
            let next = match op {
                Op::PushByte { value } => Last::Num(value as i8 as i64),
                Op::PushShort { value } => Last::Num(value as i64),
                Op::PushInt { value } => abc
                    .constant_pool
                    .ints
                    .get((value.0 as usize).wrapping_sub(1))
                    .map_or(Last::Other, |n| Last::Num(*n as i64)),
                Op::PushString { value } => string(abc, value).map_or(Last::Other, Last::Str),
                Op::GetLex { index } => match name_of(abc, index) {
                    Some(n) if is_key_class(n) => Last::KeyClass,
                    _ => Last::Other,
                },
                Op::GetProperty { index } => match (last, name_of(abc, index)) {
                    (Last::KeyClass | Last::KeyStates, Some(n)) if from_name(n).is_some() => {
                        let id = from_name(n);
                        self.sure(id);
                        // `Keyboard.LEFT == e.keyCode` must not count its number too.
                        Last::Other
                    }
                    (_, Some("keyCode")) => {
                        reads_code = true;
                        Last::Code
                    }
                    (_, Some("charCode")) => Last::Char,
                    (_, Some("keys")) => Last::KeyStates,
                    _ => Last::Other,
                },
                Op::CallProperty { index, num_args: 1 } => {
                    let name = name_of(abc, index).unwrap_or("").to_ascii_lowercase();
                    let asks = ["isdown", "iskeydown", "keydown", "keyisdown", "ispressed", "iskeypressed", "pressed", "justpressed"];
                    if asks.contains(&name.as_str()) {
                        match last {
                            Last::Num(n) => self.sure(from_code(n)),
                            Last::Str(s) if s.len() > 1 || name.contains("pressed") => self.sure(from_name(s)),
                            _ => {}
                        }
                    }
                    Last::Other
                }
                Op::Equals | Op::StrictEquals | Op::IfEq { .. } | Op::IfNe { .. } | Op::IfStrictEq { .. } | Op::IfStrictNe { .. } => {
                    match (before, last) {
                        (Last::Code, Last::Num(n)) | (Last::Num(n), Last::Code) => self.sure(from_code(n)),
                        (Last::Char, Last::Num(n)) | (Last::Num(n), Last::Char) => self.sure(from_char(n)),
                        (_, Last::Num(n)) | (Last::Num(n), _) => numbers.push(n),
                        _ => {}
                    }
                    Last::Other
                }
                // These leave the value what it was.
                Op::ConvertI | Op::ConvertU | Op::ConvertD | Op::CoerceA | Op::Dup | Op::Label => continue,
                Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. } => continue,
                _ => Last::Other,
            };
            (before, last) = (last, next);
        }
        if reads_code {
            self.maybe.extend(numbers.iter().filter_map(|n| from_code(*n)));
        }
    }
}

/// Whether an AVM1 name is this one; old movies don't mind the case.
fn is(name: &SwfStr, other: &str) -> bool {
    name.as_bytes().eq_ignore_ascii_case(other.as_bytes())
}

fn lower(name: &SwfStr) -> Vec<u8> {
    name.as_bytes().to_ascii_lowercase()
}

/// The Flash key code of a key id.
fn code_of(id: &'static str) -> Option<i64> {
    (8..=222).find(|c| from_code(*c) == Some(id))
}

fn reader_done(reader: &mut swf::avm2::read::Reader) -> bool {
    use swf::extensions::ReadSwfExt;
    reader.as_slice().is_empty()
}

fn string(abc: &AbcFile, index: Index<String>) -> Option<&str> {
    let bytes = abc.constant_pool.strings.get((index.0 as usize).checked_sub(1)?)?;
    std::str::from_utf8(bytes).ok()
}

fn name_of(abc: &AbcFile, index: Index<Multiname>) -> Option<&str> {
    match abc.constant_pool.multinames.get((index.0 as usize).checked_sub(1)?)? {
        Multiname::QName { name, .. } | Multiname::Multiname { name, .. } => string(abc, *name),
        _ => None,
    }
}

fn is_key_class(name: &str) -> bool {
    matches!(name, "Keyboard" | "Key" | "Keys" | "KeyCode" | "KeyCodes" | "KeyboardCode" | "FlxKey")
}

/// Methods of Adobe's own components and of ad and score services: their
/// text fields and lists handle keys the game doesn't.
fn library_methods(abc: &AbcFile) -> BTreeSet<u32> {
    let mut skip = BTreeSet::new();
    for (instance, class) in abc.instances.iter().zip(&abc.classes) {
        if !package(abc, instance.name).is_some_and(is_library) {
            continue;
        }
        skip.extend([instance.init_method.0, class.init_method.0]);
        for t in instance.traits.iter().chain(&class.traits) {
            if let TraitKind::Method { method, .. } | TraitKind::Getter { method, .. } | TraitKind::Setter { method, .. } = &t.kind {
                skip.insert(method.0);
            }
        }
    }
    skip
}

fn is_library(package: &str) -> bool {
    ["fl.", "mx.", "spark.", "flashx.", "mochi.", "com.google.", "com.greensock.", "com.newgrounds."]
        .iter()
        .any(|p| package.starts_with(p))
}

fn package(abc: &AbcFile, index: Index<Multiname>) -> Option<&str> {
    use swf::avm2::types::Namespace as Ns;
    let Multiname::QName { namespace, .. } = abc.constant_pool.multinames.get((index.0 as usize).checked_sub(1)?)? else {
        return None;
    };
    match abc.constant_pool.namespaces.get((namespace.0 as usize).checked_sub(1)?)? {
        Ns::Package(s) | Ns::PackageInternal(s) | Ns::Namespace(s) => string(abc, *s),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(sure: &[&str], maybe: &[&str]) -> GameKeys {
        let set = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect();
        GameKeys { sure: set(sure), maybe: set(maybe), ..Default::default() }
    }

    fn sent(p: &Profile, b: Btn) -> &'static str {
        match p.action(b) {
            Action::Key(k) => keys::get(k).id,
            _ => "",
        }
    }

    /// `Key.isDown(65)`, as Flash compiles it.
    #[test]
    fn asks_by_number() {
        let push = |v: &[u8]| [&[0x96, v.len() as u8, 0][..], v].concat();
        let int = |n: u8| push(&[7, n, 0, 0, 0]);
        let text = |s: &str| push(&[&[0][..], s.as_bytes(), &[0]].concat());
        let call = |arg: Vec<u8>| [arg, int(1), text("Key"), vec![0x1c], text("isDown"), vec![0x52, 0x17, 0]].concat();
        let scan_code = |code: Vec<u8>| {
            let head = ((12u16 << 6) | 0x3f).to_le_bytes();
            let tag = [&head[..], &(code.len() as u32).to_le_bytes(), &code].concat();
            scan(&tag, 8, false)
        };
        let k = scan_code(call(int(65)));
        assert_eq!((k.sure.into_iter().collect::<Vec<_>>(), k.open), (vec!["A".to_owned()], false));
        // Key.isDown(Key.LEFT)
        let k = scan_code(call([text("Key"), vec![0x1c], text("LEFT"), vec![0x4e]].concat()));
        assert!(k.sure.contains("Left"));
        // code = Key.getCode(); if (code == 83)
        let get = [int(0), text("Key"), vec![0x1c], text("getCode"), vec![0x52]].concat();
        let k = scan_code([text("code"), get, vec![0x1d], text("code"), vec![0x1c], int(83), vec![0x49, 0x17, 0]].concat());
        assert!(k.sure.contains("S"));
        // A variable nobody sets to a number
        assert!(scan_code(call([text("k"), vec![0x1c]].concat())).open);
    }

    #[test]
    fn codes_and_names() {
        assert_eq!(from_code(65), Some("A"));
        assert_eq!(from_button_code(b'a'), Some("A"));
        assert_eq!(from_button_code(1), Some("Left"));
        assert_eq!(from_name("PGUP"), Some("PageUp"));
        assert_eq!(from_name("NUMBER_1"), Some("1"));
        assert_eq!(from_name("CAPSLOCK"), None);
        assert!((0..256).filter_map(from_code).chain((0..=255).filter_map(from_button_code)).all(|id| keys::find(id).is_some()));
    }

    #[test]
    fn suggests_wasd_and_free_buttons() {
        let mut p = Profile::default();
        assert!(found(&["W", "A", "S", "D", "Space", "R"], &[]).suggest(&mut p));
        assert_eq!((sent(&p, Btn::Up), sent(&p, Btn::Left), p.left_stick), ("W", "A", StickMode::Wasd));
        assert_eq!((sent(&p, Btn::Cross), sent(&p, Btn::Circle), sent(&p, Btn::Square)), ("Space", "R", "Z"));
    }

    #[test]
    fn takes_a_players_keys_together() {
        let mut s = Scan::default();
        let set = |m: &[(&str, i64)]| m.iter().map(|(n, v)| (n.as_bytes().to_vec(), *v)).collect::<Vec<_>>();
        s.key_set(&set(&[("top", 1), ("left", 3), ("right", 3)]));
        assert!(s.player.is_empty());
        // Super Smash Flash 2's
        s.key_set(&set(&[("_up", 87), ("_down", 83), ("_left", 65), ("_right", 68), ("_button1", 79), ("_button2", 80), ("_grab", 0), ("_start", 8), ("_taunt", 49), ("_shield", 73), ("_jump", 87)]));
        s.key_set(&set(&[("_up", 38), ("_down", 40), ("_left", 37), ("_right", 39)]));
        assert_eq!(s.player, ["W", "S", "A", "D", "O", "P", "I", "1"]);
        let k = GameKeys { player: s.player.iter().map(|p| p.to_string()).collect(), ..found(&["Enter"], &["Up"]) };
        let mut p = Profile::default();
        assert!(k.suggest(&mut p));
        assert_eq!([Btn::Up, Btn::Left, Btn::Cross, Btn::Circle, Btn::Square, Btn::Triangle].map(|b| sent(&p, b)), ["W", "A", "O", "P", "I", "1"]);
        assert_eq!(p.left_stick, StickMode::Wasd);
    }

    #[test]
    fn leaves_what_works_alone() {
        let mut p = Profile::default();
        // Arrows and Space are there already; P is only a maybe.
        assert!(!found(&["Up", "Left", "Right", "Space"], &["P"]).suggest(&mut p));
        // Both sets: the arrows stay, and WASD doesn't take the buttons.
        assert!(!found(&["Up", "Left", "Right", "Down", "W", "A", "S", "D"], &[]).suggest(&mut p));
        // A button the user's default changed stays.
        p.set_action(Btn::Circle, Action::Key(keys::key("Q")));
        found(&["Left", "Ctrl"], &[]).suggest(&mut p);
        assert_eq!((sent(&p, Btn::Circle), sent(&p, Btn::Cross)), ("Q", "Ctrl"));
        // What isn't certain stays off the buttons.
        assert!(!found(&[], &["W", "A", "S"]).suggest(&mut Profile::default()));
    }

    /// Prints what is found in real games: `KEYSCAN_FILES=a.swf:b.swf cargo test scan_files -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn scan_files() {
        for file in std::env::var("KEYSCAN_FILES").unwrap_or_default().split(':') {
            let Some(buf) = std::fs::read(file).ok().and_then(|d| swf::decompress_swf(&d[..]).ok()) else { continue };
            let started = std::time::Instant::now();
            let k = scan(&buf.data, buf.header.version(), buf.header.is_action_script_3());
            let ids = |s: &BTreeSet<String>| s.iter().map(String::as_str).collect::<Vec<_>>().join(" ");
            let name = std::path::Path::new(file).file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let as3 = if buf.header.is_action_script_3() { "AS3" } else { "AS2" };
            println!("{as3} {name}: {} | {} | {} |{} {} ms", ids(&k.sure), ids(&k.maybe), k.player.join(" "), if k.open { " open" } else { "" }, started.elapsed().as_millis());
        }
    }
}
