//! Per-game profiles (bindings + display options) and global settings,
//! persisted as RON under the data directory.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::keyscan::GameKeys;
use crate::input::Btn;
use crate::keys;
use crate::platform;

/// What pressing a Vita button does in-game.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Action {
    None,
    Key(u16),
    MouseLeft,
    /// Opens RuffleVita's pause menu.
    Menu,
}

impl Action {
    pub fn label(self) -> String {
        match self {
            Action::None => "\u{2014}".into(),
            Action::Key(k) => keys::display_name(k),
            Action::MouseLeft => "Mouse click".into(),
            Action::Menu => "RuffleVita menu".into(),
        }
    }
}

impl From<Action> for String {
    fn from(a: Action) -> String {
        match a {
            Action::None => "none".into(),
            Action::Key(k) => format!("key:{}", keys::get(k).id),
            Action::MouseLeft => "mouse_left".into(),
            Action::Menu => "menu".into(),
        }
    }
}

impl TryFrom<String> for Action {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        match s.as_str() {
            "none" => Ok(Action::None),
            "mouse_left" => Ok(Action::MouseLeft),
            "menu" => Ok(Action::Menu),
            other => other
                .strip_prefix("key:")
                .and_then(keys::find)
                .map(Action::Key)
                .ok_or_else(|| format!("unknown action {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StickMode {
    Off,
    Arrows,
    Wasd,
    Mouse,
}

impl StickMode {
    pub const ALL: [StickMode; 4] = [StickMode::Arrows, StickMode::Wasd, StickMode::Mouse, StickMode::Off];
    pub fn label(self) -> &'static str {
        match self {
            StickMode::Off => "Off",
            StickMode::Arrows => "Arrow keys",
            StickMode::Wasd => "WASD",
            StickMode::Mouse => "Mouse cursor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScaleMode {
    /// Keep aspect ratio, letterbox (always, even for NoScale movies).
    Fit,
    /// Fill the screen, distorting the aspect ratio.
    Stretch,
    /// Fill the screen, cropping the edges.
    Zoom,
    /// Whatever the movie asks for.
    Native,
}

impl ScaleMode {
    pub const ALL: [ScaleMode; 4] = [ScaleMode::Fit, ScaleMode::Stretch, ScaleMode::Zoom, ScaleMode::Native];
    pub fn label(self) -> &'static str {
        match self {
            ScaleMode::Fit => "Fit to screen",
            ScaleMode::Stretch => "Stretch",
            ScaleMode::Zoom => "Zoom (crop)",
            ScaleMode::Native => "Movie default",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Low,
    Medium,
    High,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Low, Quality::Medium, Quality::High];
    pub fn label(self) -> &'static str {
        match self {
            Quality::Low => "Low (fastest)",
            Quality::Medium => "Medium",
            Quality::High => "High",
        }
    }
    pub fn stage_quality(self) -> ruffle_render::quality::StageQuality {
        use ruffle_render::quality::StageQuality;
        match self {
            Quality::Low => StageQuality::Low,
            Quality::Medium => StageQuality::Medium,
            Quality::High => StageQuality::High,
        }
    }
}

/// What the speed display shows while playing. Saved as a word; the switch
/// it once was (`true`/`false`) still loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", from = "FpsSetting")]
pub enum FpsView {
    Off,
    /// The number alone.
    Number,
    /// The number and the last frames' times.
    Graph,
    /// Also where the time goes, and the memory.
    Details,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FpsSetting {
    Switch(bool),
    View(String),
}

impl FpsView {
    pub const ALL: [FpsView; 4] = [FpsView::Off, FpsView::Number, FpsView::Graph, FpsView::Details];
    pub fn label(self) -> &'static str {
        match self {
            FpsView::Off => "Off",
            FpsView::Number => "Number",
            FpsView::Graph => "Graph",
            FpsView::Details => "Details",
        }
    }
}

impl From<FpsSetting> for FpsView {
    fn from(s: FpsSetting) -> Self {
        match s {
            FpsSetting::Switch(true) => FpsView::Details,
            FpsSetting::Switch(false) => FpsView::Off,
            FpsSetting::View(v) => FpsView::ALL.into_iter().find(|f| f.label().eq_ignore_ascii_case(&v)).unwrap_or(FpsView::Off),
        }
    }
}

impl From<FpsView> for String {
    fn from(v: FpsView) -> String {
        v.label().to_lowercase()
    }
}

/// The corner the speed display sits in, so that it needn't cover the score.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [Corner::TopLeft, Corner::TopRight, Corner::BottomRight, Corner::BottomLeft];
    pub fn label(self) -> &'static str {
        match self {
            Corner::TopLeft => "Top left",
            Corner::TopRight => "Top right",
            Corner::BottomLeft => "Bottom left",
            Corner::BottomRight => "Bottom right",
        }
    }
}

/// Per-game physics speed. `Fast` caps the iteration counts of Box2D's
/// `b2World.Step`, which makes physics-heavy games (wheelchair/bike/ragdoll
/// games) run faster at the cost of slightly looser, bouncier physics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhysicsMode {
    Normal,
    Fast,
}

impl PhysicsMode {
    pub const ALL: [PhysicsMode; 2] = [PhysicsMode::Normal, PhysicsMode::Fast];
    pub fn label(self) -> &'static str {
        match self {
            PhysicsMode::Normal => "Normal",
            PhysicsMode::Fast => "Fast (looser)",
        }
    }
    /// The iteration cap passed to the engine (0 = no cap).
    pub fn iteration_cap(self) -> u32 {
        match self {
            PhysicsMode::Normal => 0,
            PhysicsMode::Fast => 3,
        }
    }
}

/// Whether AS3 code is compiled on the console (see `compiler`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Compiler {
    /// Unless the game crashed with it.
    Auto,
    On,
    Off,
}

impl Compiler {
    pub const ALL: [Compiler; 3] = [Compiler::Auto, Compiler::On, Compiler::Off];
    pub fn label(self) -> &'static str {
        match self {
            Compiler::Auto => "Automatic",
            Compiler::On => "On",
            Compiler::Off => "Off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub buttons: BTreeMap<Btn, Action>,
    pub left_stick: StickMode,
    pub right_stick: StickMode,
    pub scale: ScaleMode,
    pub quality: Quality,
    pub physics: PhysicsMode,
    /// Read when a game starts.
    pub compiler: Compiler,
    pub show_fps: FpsView,
    pub fps_corner: Corner,
    /// Virtual cursor speed, 1..=10.
    pub cursor_speed: u8,
    /// Use the rear touchpad as a trackpad for the mouse cursor.
    pub rear_touch: bool,
}

impl Default for Profile {
    fn default() -> Self {
        let mut buttons = BTreeMap::new();
        let k = |id| Action::Key(keys::key(id));
        buttons.insert(Btn::Up, k("Up"));
        buttons.insert(Btn::Down, k("Down"));
        buttons.insert(Btn::Left, k("Left"));
        buttons.insert(Btn::Right, k("Right"));
        buttons.insert(Btn::Cross, k("Space"));
        buttons.insert(Btn::Circle, k("X"));
        buttons.insert(Btn::Square, k("Z"));
        buttons.insert(Btn::Triangle, k("C"));
        buttons.insert(Btn::L, k("Shift"));
        buttons.insert(Btn::R, Action::MouseLeft);
        buttons.insert(Btn::Start, k("Enter"));
        buttons.insert(Btn::Select, Action::Menu);
        Self {
            buttons,
            left_stick: StickMode::Arrows,
            right_stick: StickMode::Mouse,
            scale: ScaleMode::Fit,
            quality: Quality::High,
            physics: PhysicsMode::Normal,
            compiler: Compiler::Auto,
            show_fps: FpsView::Off,
            fps_corner: Corner::TopLeft,
            cursor_speed: 5,
            rear_touch: false,
        }
    }
}

impl Profile {
    pub fn action(&self, btn: Btn) -> Action {
        self.buttons.get(&btn).copied().unwrap_or(Action::None)
    }

    pub fn set_action(&mut self, btn: Btn, action: Action) {
        self.buttons.insert(btn, action);
    }
}

/// Library ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sort {
    Recent,
    Name,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub sort: Sort,
    pub last_game: Option<String>,
    pub vsync: bool,
    /// Dark theme for the launcher UI (all games).
    pub dark_mode: bool,
    /// Template for games that have no profile of their own yet.
    pub default_profile: Profile,
    /// Skip the VitaShell instructions when a bubble is saved as a VPK.
    pub hide_bubble_help: bool,
    /// The bubble installer had no permission ("Enable Unsafe Homebrew" is
    /// off): save VPKs straight away instead of restarting to find out.
    pub bubble_install_denied: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sort: Sort::Recent,
            last_game: None,
            vsync: true,
            dark_mode: false,
            default_profile: Profile::default(),
            hide_bubble_help: false,
            bubble_install_denied: false,
        }
    }
}

fn settings_path() -> PathBuf {
    platform::data_dir().join("settings.ron")
}

/// Stable, filesystem-safe file stem for a game key (its path relative to
/// the games directory).
pub fn file_key(game_key: &str) -> String {
    // FNV-1a keeps names short and avoids characters FAT/exFAT rejects.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in game_key.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn profile_path(game_key: &str) -> PathBuf {
    platform::profiles_dir().join(format!("{}.ron", file_key(game_key)))
}

/// What a game would have got from the web page that embedded it, read from
/// a text file next to it (`Game.ini` beside `Game.swf`):
///
/// ```text
/// # The address the game thinks it was loaded from.
/// url = http://example.com/game.swf?server=1
/// # FlashVars; the line may repeat.
/// flashvars = name=value&other=value
/// ```
///
/// The url's query counts as FlashVars too, as it does in a browser. Files
/// the game loads still come from its folder.
#[derive(Default, Debug, PartialEq)]
pub struct LaunchOptions {
    pub url: Option<String>,
    pub flashvars: Vec<(String, String)>,
}

impl LaunchOptions {
    pub fn path_for(swf: &std::path::Path) -> PathBuf {
        swf.with_extension("ini")
    }

    pub fn load(swf: &std::path::Path) -> Self {
        let path = Self::path_for(swf);
        let Ok(text) = std::fs::read_to_string(&path) else { return Self::known(swf) };
        let opts = Self::parse(&text);
        tracing::info!("Launch options from {}: {opts:?}", path.display());
        opts
    }

    /// What a game is known to need when nothing is set for it.
    fn known(swf: &std::path::Path) -> Self {
        // These save only for a player logged in to Mochi, whose servers are
        // gone, or on Kongregate.
        const KONGREGATE: [&str; 1] = ["shoppingcarthero3"];
        let name = swf.file_stem().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        let name: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
        match KONGREGATE.iter().find(|g| name.contains(*g)) {
            Some(game) => Self { url: Some(format!("http://chat.kongregate.com/gamez/{game}.swf")), ..Self::default() },
            None => Self::default(),
        }
    }

    fn parse(text: &str) -> Self {
        let mut opts = Self::default();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "url" if !value.is_empty() => {
                    if let Ok(u) = url::Url::parse(value) {
                        opts.flashvars.extend(u.query_pairs().into_owned());
                    }
                    opts.url = Some(value.to_owned());
                }
                "flashvars" => opts.flashvars.extend(url::form_urlencoded::parse(value.as_bytes()).into_owned()),
                other => tracing::warn!("Launch options: unknown setting {other:?}"),
            }
        }
        opts
    }
}

pub fn read_ron<T: for<'de> Deserialize<'de>>(path: &std::path::Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    match ron::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("Ignoring unreadable {}: {e}", path.display());
            None
        }
    }
}

/// Writes atomically (temp file + rename) so a crash never leaves a
/// half-written config behind.
pub fn write_ron<T: Serialize>(path: &std::path::Path, value: &T) {
    let text = match ron::ser::to_string_pretty(value, ron::ser::PrettyConfig::default()) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("Couldn't serialise {}: {e}", path.display());
            return;
        }
    };
    let tmp = path.with_extension("tmp");
    let result = std::fs::write(&tmp, text).and_then(|_| {
        // newlib's rename won't replace an existing file.
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path)
    });
    if let Err(e) = result {
        tracing::error!("Couldn't write {}: {e}", path.display());
    }
}

impl Settings {
    pub fn load() -> Self {
        read_ron(&settings_path()).unwrap_or_default()
    }

    pub fn save(&self) {
        write_ron(&settings_path(), self);
    }

    /// The game's own settings. Until the user changes any, the default ones
    /// with the buttons set to the keys the game uses.
    pub fn load_profile(&self, game_key: &str) -> Profile {
        read_ron(&profile_path(game_key)).unwrap_or_else(|| {
            let mut profile = self.default_profile.clone();
            if let Some(keys) = GameKeys::load(game_key) {
                keys.suggest(&mut profile);
            }
            profile
        })
    }

    /// Whether the user has changed any of this game's settings.
    pub fn has_profile(&self, game_key: &str) -> bool {
        profile_path(game_key).exists()
    }

    pub fn save_profile(&self, game_key: &str, profile: &Profile) {
        write_ron(&profile_path(game_key), profile);
    }
}

#[cfg(test)]
mod launch_options_tests {
    use super::LaunchOptions;

    #[test]
    fn url_query_and_flashvars() {
        let o = LaunchOptions::parse("# comment\nurl = http://h.dev/g.swf?server=a%20b\n\nflashvars = x=1&y=two+words\nFlashVars=z=\n");
        assert_eq!(o.url.as_deref(), Some("http://h.dev/g.swf?server=a%20b"));
        let pairs: Vec<(&str, &str)> = o.flashvars.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        assert_eq!(pairs, [("server", "a b"), ("x", "1"), ("y", "two words"), ("z", "")]);
        assert_eq!(LaunchOptions::parse(""), LaunchOptions::default());
        let known = |name: &str| LaunchOptions::known(std::path::Path::new(name)).url.is_some();
        assert!(known("ux0:data/FlashGames/Shopping Cart Hero 3.swf") && known("shopping-cart-hero-3_v2.swf"));
        assert!(!known("Shopping Cart Hero 2.swf"));
    }

    #[test]
    fn the_fps_switch_still_loads() {
        let load = |s: &str| ron::from_str::<super::Profile>(s).unwrap().show_fps;
        assert_eq!(load("(show_fps:true)"), super::FpsView::Details);
        assert_eq!(load("(show_fps:false)"), super::FpsView::Off);
        let saved = ron::to_string(&super::Profile { show_fps: super::FpsView::Graph, ..super::Profile::default() }).unwrap();
        assert_eq!(load(&saved), super::FpsView::Graph);
    }
}
