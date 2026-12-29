//! Settings: a game's button bindings, sticks and display options, and the
//! launcher's own (General). Used from the library, Explore (General only)
//! and the in-game pause menu (where changes apply live).

use crate::config::{Action, Corner, FpsView, PhysicsMode, Profile, Quality, ScaleMode, StickMode};
use crate::input::{Btn, InputEvent, Panel, TouchPhase};
use crate::keys;
use crate::keyscan::{Sender, senders};
use crate::platform::{SCREEN_H, SCREEN_W};
use crate::screens::keypicker::{KeyPicker, PickResult};
use crate::ui::vita::{self, Part};
use crate::ui::{self, FontId, Gfx, Icon, Rect, theme};

pub enum SettingsResult {
    None,
    /// Something changed that should apply immediately (in-game preview).
    Changed,
    Close,
    MakeDefault,
    /// Download Explore's game list again.
    RefreshCatalog,
    /// Give the game a home screen bubble.
    AddBubble,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Controls,
    GameKeys,
    Display,
    HomeScreen,
    General,
}

impl Tab {
    fn name(self) -> &'static str {
        match self {
            Tab::Controls => "Controls",
            Tab::GameKeys => "Game keys",
            Tab::Display => "Display",
            Tab::HomeScreen => "Home screen",
            Tab::General => "General",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Button(Btn),
    LeftStick,
    RightStick,
    ResetControls,
    /// A key the game uses, and what sends it.
    GameKey(u16),
    Scale,
    Quality,
    Physics,
    Jit,
    ShowFps,
    FpsCorner,
    CursorSpeed,
    RearTouch,
    VSync,
    DarkMode,
    MakeDefault,
    RefreshCatalog,
    AddBubble,
}

const PANEL: Rect = Rect::new(96.0, 28.0, 768.0, 462.0);
const LIST_TOP: f32 = PANEL.y + 112.0;
const LIST_H: f32 = PANEL.h - 124.0;
const ROW_H: f32 = 42.0;

/// The controls as they lie on the console: the left hand's, the right hand's.
const LEFT_HAND: [Row; 7] = [
    Row::Button(Btn::L),
    Row::Button(Btn::Up),
    Row::Button(Btn::Down),
    Row::Button(Btn::Left),
    Row::Button(Btn::Right),
    Row::LeftStick,
    Row::Button(Btn::Select),
];
const RIGHT_HAND: [Row; 7] = [
    Row::Button(Btn::R),
    Row::Button(Btn::Triangle),
    Row::Button(Btn::Circle),
    Row::Button(Btn::Cross),
    Row::Button(Btn::Square),
    Row::RightStick,
    Row::Button(Btn::Start),
];
const PER_HAND: usize = LEFT_HAND.len();
/// The row after both hands': "Reset".
const RESET: usize = PER_HAND * 2;
const CONTROL_H: f32 = 46.0;
const CONTROL_W: f32 = 222.0;

/// Where a row of the controls tab is.
fn control_rect(i: usize) -> Rect {
    let top = LIST_TOP + 6.0;
    match i {
        RESET => Rect::new(PANEL.center_x() - 90.0, top + 6.0 * CONTROL_H + 2.0, 180.0, 38.0),
        _ => {
            let x = if i < PER_HAND { PANEL.x + 18.0 } else { PANEL.right() - 18.0 - CONTROL_W };
            Rect::new(x, top + (i % PER_HAND) as f32 * CONTROL_H, CONTROL_W, 40.0)
        }
    }
}

pub struct SettingsScreen {
    /// The game whose settings these are; `None` for General alone.
    pub game_name: Option<String>,
    pub profile: Profile,
    pub vsync: bool,
    pub dark_mode: bool,
    /// Opened from the pause menu: no launcher-only actions.
    in_game: bool,
    tabs: Vec<Tab>,
    tab: Tab,
    cursor: usize,
    scroll: f32,
    picker: Option<KeyPicker>,
    /// The keys the game uses, as far as its code tells.
    keys: Vec<u16>,
    /// The key waiting for a button to be pressed for it.
    binding: Option<u16>,
    tab_rects: Vec<Rect>,
    touch_row: Option<usize>,
}

impl SettingsScreen {
    /// A game's settings (with General as the last tab), or with no game
    /// just General.
    pub fn new(game: Option<(String, Profile)>, vsync: bool, dark_mode: bool, in_game: bool) -> Self {
        let tabs = match (&game, in_game) {
            // A bubble from inside a game would end it: library only.
            (Some(_), false) => vec![Tab::Controls, Tab::Display, Tab::HomeScreen, Tab::General],
            (Some(_), true) => vec![Tab::Controls, Tab::Display, Tab::General],
            (None, _) => vec![Tab::General],
        };
        let (game_name, profile) = match game {
            Some((name, profile)) => (Some(name), profile),
            None => (None, Profile::default()),
        };
        Self {
            game_name,
            profile,
            vsync,
            dark_mode,
            in_game,
            tab: tabs[0],
            tabs,
            cursor: 0,
            scroll: 0.0,
            picker: None,
            keys: Vec::new(),
            binding: None,
            tab_rects: Vec::new(),
            touch_row: None,
        }
    }

    /// Lists the keys the game uses in a tab of their own.
    pub fn set_keys(&mut self, keys: Vec<u16>) {
        if !keys.is_empty() && !self.tabs.contains(&Tab::GameKeys) {
            self.tabs.insert(1, Tab::GameKeys);
        }
        self.keys = keys;
    }

    fn rows(&self) -> Vec<Row> {
        match self.tab {
            Tab::Controls => {
                let mut v = LEFT_HAND.to_vec();
                v.extend(RIGHT_HAND);
                v.push(Row::ResetControls);
                v
            }
            Tab::GameKeys => self.keys.iter().map(|k| Row::GameKey(*k)).collect(),
            Tab::Display => vec![
                Row::Scale,
                Row::Quality,
                Row::Physics,
                Row::Jit,
                Row::ShowFps,
                Row::FpsCorner,
                Row::CursorSpeed,
                Row::RearTouch,
                Row::MakeDefault,
            ],
            Tab::HomeScreen => vec![Row::AddBubble],
            Tab::General => {
                let mut v = vec![Row::VSync, Row::DarkMode];
                if !self.in_game {
                    v.push(Row::RefreshCatalog);
                }
                v
            }
        }
    }

    /// Moves `dir` (+1/-1) tabs along, wrapping.
    fn switch_tab(&mut self, dir: i32) {
        let n = self.tabs.len() as i32;
        let i = self.tabs.iter().position(|t| *t == self.tab).unwrap_or(0) as i32;
        self.set_tab(self.tabs[(i + dir).rem_euclid(n) as usize]);
    }

    fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.cursor = 0;
        self.scroll = 0.0;
    }

    /// Cycles an option row; `dir` is +1/-1. Returns true if something changed.
    fn cycle(&mut self, row: Row, dir: i32) -> bool {
        fn step<T: Copy + PartialEq>(all: &[T], cur: T, dir: i32) -> T {
            let i = all.iter().position(|x| *x == cur).unwrap_or(0) as i32;
            all[(i + dir).rem_euclid(all.len() as i32) as usize]
        }
        let p = &mut self.profile;
        match row {
            Row::LeftStick => p.left_stick = step(&StickMode::ALL, p.left_stick, dir),
            Row::RightStick => p.right_stick = step(&StickMode::ALL, p.right_stick, dir),
            Row::Scale => p.scale = step(&ScaleMode::ALL, p.scale, dir),
            Row::Quality => p.quality = step(&Quality::ALL, p.quality, dir),
            Row::Physics => p.physics = step(&PhysicsMode::ALL, p.physics, dir),
            Row::Jit => p.jit = !p.jit,
            Row::ShowFps => p.show_fps = step(&FpsView::ALL, p.show_fps, dir),
            Row::FpsCorner => p.fps_corner = step(&Corner::ALL, p.fps_corner, dir),
            Row::RearTouch => p.rear_touch = !p.rear_touch,
            Row::VSync => self.vsync = !self.vsync,
            Row::DarkMode => {
                // Live, so the change shows right away.
                self.dark_mode = !self.dark_mode;
                crate::ui::gfx::set_dark(self.dark_mode);
            }
            Row::CursorSpeed => p.cursor_speed = (p.cursor_speed as i32 + dir).clamp(1, 10) as u8,
            _ => return false,
        }
        true
    }

    fn activate(&mut self, row: Row) -> SettingsResult {
        match row {
            Row::Button(b) => {
                self.picker = Some(KeyPicker::new(b, self.profile.action(b)));
                SettingsResult::None
            }
            Row::GameKey(k) => {
                self.binding = Some(k);
                SettingsResult::None
            }
            Row::ResetControls => {
                let d = Profile::default();
                self.profile.buttons = d.buttons;
                self.profile.left_stick = d.left_stick;
                self.profile.right_stick = d.right_stick;
                SettingsResult::Changed
            }
            Row::MakeDefault => SettingsResult::MakeDefault,
            Row::RefreshCatalog => SettingsResult::RefreshCatalog,
            Row::AddBubble => SettingsResult::AddBubble,
            other => {
                if self.cycle(other, 1) {
                    SettingsResult::Changed
                } else {
                    SettingsResult::None
                }
            }
        }
    }

    fn move_on_controls(&mut self, b: Btn) {
        let (hand, row) = (self.cursor / PER_HAND, self.cursor % PER_HAND);
        self.cursor = match (b, self.cursor) {
            (Btn::Up, RESET) => PER_HAND - 1,
            (Btn::Down, RESET) => 0,
            (Btn::Left, RESET) => PER_HAND - 1,
            (Btn::Right, RESET) => RESET - 1,
            (Btn::Up, _) if row == 0 => RESET,
            (Btn::Down, _) if row == PER_HAND - 1 => RESET,
            (Btn::Up, i) => i - 1,
            (Btn::Down, i) => i + 1,
            _ => (1 - hand) * PER_HAND + row,
        };
    }

    pub fn update(&mut self, events: &[InputEvent], dt: f32) -> SettingsResult {
        if let Some(picker) = &mut self.picker {
            match picker.update(events) {
                PickResult::None => return SettingsResult::None,
                PickResult::Cancel => {
                    self.picker = None;
                    return SettingsResult::None;
                }
                PickResult::Chosen(action) => {
                    let btn = picker.btn;
                    self.profile.set_action(btn, action);
                    self.picker = None;
                    return SettingsResult::Changed;
                }
            }
        }

        if let Some(key) = self.binding {
            for ev in events {
                match ev {
                    // Select is the way to the menu: not given away here.
                    InputEvent::Button(Btn::Select, true) => self.binding = None,
                    InputEvent::Button(b, true) => {
                        self.profile.set_action(*b, Action::Key(key));
                        self.binding = None;
                        return SettingsResult::Changed;
                    }
                    InputEvent::Touch(t) if t.panel == Panel::Front && matches!(t.phase, TouchPhase::Down) => self.binding = None,
                    _ => {}
                }
            }
            return SettingsResult::None;
        }

        let rows = self.rows();
        let on_controls = self.tab == Tab::Controls;
        let mut result = SettingsResult::None;
        for ev in events {
            let r = match ev {
                InputEvent::Button(b, true) => match b {
                    Btn::Up | Btn::Down | Btn::Left | Btn::Right if on_controls => {
                        self.move_on_controls(*b);
                        SettingsResult::None
                    }
                    Btn::Up => {
                        self.cursor = (self.cursor + rows.len() - 1) % rows.len();
                        SettingsResult::None
                    }
                    Btn::Down => {
                        self.cursor = (self.cursor + 1) % rows.len();
                        SettingsResult::None
                    }
                    Btn::Left | Btn::Right => {
                        let dir = if *b == Btn::Left { -1 } else { 1 };
                        if self.cycle(rows[self.cursor], dir) { SettingsResult::Changed } else { SettingsResult::None }
                    }
                    Btn::L | Btn::R => {
                        self.switch_tab(if *b == Btn::L { -1 } else { 1 });
                        return SettingsResult::None;
                    }
                    Btn::Cross => self.activate(rows[self.cursor]),
                    Btn::Circle | Btn::Start => SettingsResult::Close,
                    _ => SettingsResult::None,
                },
                InputEvent::Touch(t) if t.panel == Panel::Front => {
                    let row_at = |y: f32, scroll: f32| -> Option<usize> {
                        if on_controls {
                            return (0..rows.len()).find(|i| control_rect(*i).contains(t.x, y));
                        }
                        if y < LIST_TOP || y >= LIST_TOP + LIST_H {
                            return None;
                        }
                        let i = ((y - LIST_TOP + scroll) / ROW_H) as usize;
                        (i < rows.len()).then_some(i)
                    };
                    match t.phase {
                        TouchPhase::Down => {
                            if !PANEL.contains(t.x, t.y) {
                                SettingsResult::Close
                            } else if let Some(i) = self.tab_rects.iter().position(|r| r.contains(t.x, t.y)) {
                                if self.tabs[i] != self.tab {
                                    self.set_tab(self.tabs[i]);
                                    return SettingsResult::None;
                                }
                                SettingsResult::None
                            } else {
                                self.touch_row = row_at(t.y, self.scroll).filter(|_| PANEL.contains(t.x, t.y));
                                if let Some(i) = self.touch_row {
                                    self.cursor = i;
                                }
                                SettingsResult::None
                            }
                        }
                        TouchPhase::Up => {
                            let hit = row_at(t.y, self.scroll);
                            if hit.is_some() && hit == self.touch_row {
                                self.touch_row = None;
                                self.activate(rows[self.cursor])
                            } else {
                                self.touch_row = None;
                                SettingsResult::None
                            }
                        }
                        TouchPhase::Move => SettingsResult::None,
                    }
                }
                _ => SettingsResult::None,
            };
            if !matches!(r, SettingsResult::None) {
                result = r;
                if matches!(result, SettingsResult::Close) {
                    return result;
                }
            }
        }

        // Keep the cursor row in view.
        let top = self.cursor as f32 * ROW_H;
        let mut target = self.scroll;
        if top < target {
            target = top;
        }
        if top + ROW_H > target + LIST_H {
            target = top + ROW_H - LIST_H;
        }
        let max = (rows.len() as f32 * ROW_H - LIST_H).max(0.0);
        self.scroll = ui::approach(self.scroll, target.clamp(0.0, max), dt, 20.0);
        result
    }

    fn value(&self, row: Row) -> (String, bool) {
        let p = &self.profile;
        let on_off = |b: bool| if b { "On".to_owned() } else { "Off".to_owned() };
        match row {
            Row::Button(b) => (p.action(b).label(), false),
            Row::LeftStick => (p.left_stick.label().into(), true),
            Row::RightStick => (p.right_stick.label().into(), true),
            Row::Scale => (p.scale.label().into(), true),
            Row::Quality => (p.quality.label().into(), true),
            Row::Physics => (p.physics.label().into(), true),
            Row::Jit => (on_off(p.jit), true),
            Row::ShowFps => (p.show_fps.label().into(), true),
            Row::FpsCorner => (p.fps_corner.label().into(), true),
            Row::RearTouch => (on_off(p.rear_touch), true),
            Row::VSync => (on_off(self.vsync), true),
            Row::DarkMode => (on_off(self.dark_mode), true),
            Row::CursorSpeed => (format!("{}", p.cursor_speed), true),
            Row::GameKey(k) if senders(p, k).is_empty() => ("No button".into(), false),
            Row::GameKey(_) | Row::ResetControls | Row::MakeDefault | Row::RefreshCatalog | Row::AddBubble => (String::new(), false),
        }
    }

    fn label(row: Row) -> (&'static str, Option<&'static str>) {
        match row {
            Row::Button(b) => (b.label(), None),
            Row::GameKey(k) => (keys::get(k).label, None),
            Row::LeftStick => ("Left stick", None),
            Row::RightStick => ("Right stick", None),
            Row::ResetControls => ("Reset controls to defaults", None),
            Row::Scale => ("Screen fit", Some("How the game fills the 960\u{00d7}544 screen")),
            Row::Quality => ("Render quality", Some("Low turns off bitmap smoothing")),
            Row::Physics => ("Physics speed", Some("Fast speeds up physics-heavy games; a little looser")),
            Row::Jit => ("AS3 compiler (experimental)", Some("Runs AS3 code faster; applies from the next start")),
            Row::ShowFps => ("Speed display", Some("How fast the game runs, of the speed it was made for")),
            Row::FpsCorner => ("Speed display corner", Some("Move it off the score")),
            Row::CursorSpeed => ("Stick cursor speed", None),
            Row::RearTouch => ("Rear touchpad as trackpad", Some("Drag to move the cursor, tap to click")),
            Row::VSync => ("V-Sync (all games)", Some("Off can raise FPS but may tear")),
            Row::DarkMode => ("Dark mode", Some("Dark menus and library; games are unaffected")),
            Row::MakeDefault => ("Use these settings for new games", None),
            Row::RefreshCatalog => ("Refresh the Explore catalog", Some("Downloads the list of games again")),
            Row::AddBubble => ("Add to the home screen", Some("A bubble that opens this game straight away")),
        }
    }

    pub fn draw(&mut self, g: &mut Gfx) {
        g.rect(Rect::new(0.0, 0.0, SCREEN_W as f32, SCREEN_H as f32), theme::INK.alpha(0.55));
        ui::card(g, PANEL, theme::RADIUS + 2.0, theme::PAPER);

        let cy = PANEL.y + 38.0;
        g.icon(Icon::Sliders, PANEL.x + 28.0, cy - 12.0, 24.0, theme::INK);
        let heading = if self.game_name.is_some() { "Game settings" } else { "Settings" };
        g.text_mid(FontId::Display, 26.0, PANEL.x + 62.0, cy + 1.0, theme::INK, heading);
        if let Some(name) = &self.game_name {
            let name = g.ellipsize(FontId::Bold, 15.0, name, 330.0);
            g.text_mid_right(FontId::Bold, 15.0, PANEL.right() - 28.0, cy + 1.0, theme::MUTED, &name);
        }

        // Tabs.
        let names: Vec<&str> = self.tabs.iter().map(|t| t.name()).collect();
        let active = self.tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
        self.tab_rects = ui::tabs(g, PANEL.x + 28.0, PANEL.y + 82.0, &names, active);

        // Rows.
        let rows = self.rows();
        if self.tab == Tab::Controls {
            self.draw_controls(g, &rows);
        } else {
            self.draw_list(g, &rows);
        }

        let action = match rows.get(self.cursor) {
            Some(Row::Button(_) | Row::GameKey(_)) => "Change",
            Some(Row::ResetControls) => "Reset",
            Some(Row::MakeDefault) => "Apply",
            Some(Row::RefreshCatalog) => "Refresh",
            Some(Row::AddBubble) => "Add",
            _ => "Next",
        };
        if let Some(key) = self.binding {
            let r = Rect::new(SCREEN_W as f32 * 0.5 - 230.0, SCREEN_H as f32 * 0.5 - 66.0, 460.0, 132.0);
            g.rect(Rect::new(0.0, 0.0, SCREEN_W as f32, SCREEN_H as f32), theme::INK.alpha(0.55));
            ui::card(g, r, theme::RADIUS + 2.0, theme::PAPER);
            let text = format!("Press the button for {}", keys::display_name(key));
            g.text_mid_center(FontId::Display, 24.0, r.center_x(), r.center_y() - 16.0, theme::INK, &text);
            g.text_mid_center(FontId::Regular, 15.0, r.center_x(), r.center_y() + 24.0, theme::MUTED, "Touch the screen to cancel");
            return;
        }
        match &self.picker {
            Some(p) => p.draw(g),
            None if self.tabs.len() > 1 => {
                ui::footer(g, &[(Btn::R, "Tab"), (Btn::Circle, "Done"), (Btn::Cross, action)]);
            }
            None => {
                ui::footer(g, &[(Btn::Circle, "Done"), (Btn::Cross, action)]);
            }
        }
    }

    /// The controls laid out around a drawing of the console.
    fn draw_controls(&self, g: &mut Gfx, rows: &[Row]) {
        for (i, row) in rows.iter().enumerate() {
            let r = control_rect(i);
            let selected = i == self.cursor;
            let ink = if selected { theme::ON_ACCENT } else { theme::INK };
            if selected {
                g.rounded_outline(r, 11.0, theme::BORDER, theme::INK, theme::SUN);
            }
            let left = i < PER_HAND;
            let cy = r.center_y();
            // The button at the outer edge, what it sends next to it.
            let edge = |w: f32| if left { r.x + 10.0 + w * 0.5 } else { r.right() - 10.0 - w * 0.5 };
            match row {
                Row::Button(b) => {
                    let gw = ui::button_glyph_width(g, *b, 26.0);
                    ui::button_glyph(g, *b, edge(gw), cy, 26.0);
                    let action = self.profile.action(*b);
                    let x = r.x + 10.0 + gw.max(28.0) + 10.0;
                    match action {
                        Action::Key(k) => {
                            let cap = keys::cap_name(k);
                            let x = if left { x } else { r.right() - 20.0 - gw.max(28.0) - ui::keycap_width(g, &cap) };
                            ui::keycap(g, x, cy, &cap, theme::PAPER);
                        }
                        _ => {
                            let color = if action == Action::None && !selected { theme::FAINT } else { ink };
                            let text = if action == Action::None { "Nothing".to_owned() } else { action.label() };
                            if left {
                                g.text_mid(FontId::Bold, 15.0, x, cy, color, &text);
                            } else {
                                g.text_mid_right(FontId::Bold, 15.0, r.right() - 20.0 - gw.max(28.0), cy, color, &text);
                            }
                        }
                    }
                }
                Row::LeftStick | Row::RightStick => {
                    g.icon(Icon::Stick, edge(26.0) - 13.0, cy - 13.0, 26.0, ink);
                    let mode = if left { self.profile.left_stick } else { self.profile.right_stick };
                    let color = if mode == StickMode::Off && !selected { theme::FAINT } else { ink };
                    if left {
                        g.text_mid(FontId::Bold, 15.0, r.x + 48.0, cy, color, mode.label());
                    } else {
                        g.text_mid_right(FontId::Bold, 15.0, r.right() - 48.0, cy, color, mode.label());
                    }
                }
                _ => {
                    if !selected {
                        g.rounded_outline(r, 11.0, 2.0, theme::INK, theme::PAPER_DIM);
                    }
                    let (label, w) = ("Reset controls", g.measure(FontId::Bold, 15.0, "Reset controls"));
                    let x = r.center_x() - (w + 26.0) * 0.5;
                    g.icon(Icon::Refresh, x, cy - 9.0, 18.0, ink);
                    g.text_mid(FontId::Bold, 15.0, x + 26.0, cy, ink, label);
                }
            }
        }

        let (w, x) = (250.0, PANEL.center_x() - 125.0);
        let y = LIST_TOP + 16.0;
        let marked = match rows.get(self.cursor) {
            Some(Row::Button(b)) => Some(Part::Button(*b)),
            Some(Row::LeftStick) => Some(Part::LeftStick),
            Some(Row::RightStick) => Some(Part::RightStick),
            _ => None,
        };
        vita::draw(g, x, y, w, marked);

        // The keys the game uses, those without a button in red.
        if self.keys.is_empty() {
            return;
        }
        // Most games that take the arrows and WASD take either.
        let has = |names: [&str; 4]| names.iter().all(|n| !senders(&self.profile, keys::key(n)).is_empty());
        let moves = has(["Up", "Down", "Left", "Right"]) || has(["W", "A", "S", "D"]);
        let no_button = |k: u16| {
            let is_move = ["Up", "Down", "Left", "Right", "W", "A", "S", "D"].contains(&keys::get(k).id);
            senders(&self.profile, k).is_empty() && !(moves && is_move)
        };
        let missing = self.keys.iter().filter(|k| no_button(**k)).count();
        let mut cy = y + w / vita::ASPECT + 34.0;
        let title = match missing {
            0 => "Every key of this game has a button",
            1 => "One key of this game has no button",
            _ => "Some keys of this game have no button",
        };
        g.text_mid_center(FontId::Bold, 13.5, PANEL.center_x(), cy, theme::MUTED, title);
        cy += 28.0;
        // Those first, in centred lines.
        let mut order: Vec<u16> = self.keys.clone();
        order.sort_by_key(|k| !no_button(*k));
        let caps: Vec<(String, bool, f32)> = order
            .iter()
            .map(|k| {
                let cap = keys::cap_name(*k);
                let w = ui::keycap_width(g, &cap);
                (cap, no_button(*k), w)
            })
            .collect();
        let (mut i, max_w) = (0, w + 8.0);
        for _ in 0..3 {
            let mut line_w = 0.0;
            let start = i;
            while i < caps.len() && line_w + caps[i].2 <= max_w {
                line_w += caps[i].2 + 6.0;
                i += 1;
            }
            let mut x = PANEL.center_x() - (line_w - 6.0) * 0.5;
            for (cap, missing, _) in &caps[start..i] {
                x += ui::keycap(g, x, cy, cap, if *missing { theme::TOMATO } else { theme::PAPER_DIM }) + 6.0;
            }
            cy += 31.0;
        }
    }

    fn draw_list(&self, g: &mut Gfx, rows: &[Row]) {
        let list = Rect::new(PANEL.x + 16.0, LIST_TOP, PANEL.w - 32.0, LIST_H);
        g.push_clip(list);
        for (i, row) in rows.iter().enumerate() {
            let r = Rect::new(list.x, list.y + i as f32 * ROW_H - self.scroll, list.w - 8.0, ROW_H - 4.0);
            if r.bottom() < list.y || r.y > list.bottom() {
                continue;
            }
            let selected = i == self.cursor;
            let ink = if selected { theme::ON_ACCENT } else { theme::INK };
            if selected {
                g.rounded_outline(r, 10.0, theme::BORDER, theme::INK, theme::SUN);
            }
            let mut lx = r.x + 16.0;
            match row {
                Row::Button(b) => {
                    let gw = ui::button_glyph_width(g, *b, 24.0);
                    ui::button_glyph(g, *b, lx + gw * 0.5, r.center_y(), 24.0);
                    lx += gw.max(24.0) + 12.0;
                }
                Row::LeftStick | Row::RightStick => {
                    g.icon(Icon::Stick, lx, r.center_y() - 12.0, 24.0, ink);
                    lx += 36.0;
                }
                Row::GameKey(_) => {
                    g.icon(Icon::Keyboard, lx, r.center_y() - 11.0, 22.0, ink);
                    lx += 36.0;
                }
                Row::ResetControls => {
                    g.icon(Icon::Refresh, lx, r.center_y() - 11.0, 22.0, ink);
                    lx += 36.0;
                }
                Row::MakeDefault => {
                    g.icon(Icon::Check, lx, r.center_y() - 11.0, 22.0, ink);
                    lx += 36.0;
                }
                Row::RefreshCatalog => {
                    g.icon(Icon::Refresh, lx, r.center_y() - 11.0, 22.0, ink);
                    lx += 36.0;
                }
                Row::AddBubble => {
                    g.icon(Icon::Play, lx, r.center_y() - 11.0, 22.0, ink);
                    lx += 36.0;
                }
                _ => {}
            }
            let (label, help) = Self::label(*row);
            let name = if let Row::GameKey(k) = row { keys::display_name(*k) } else { label.to_owned() };
            let label = name.as_str();
            match (help, selected) {
                (Some(h), true) => {
                    g.text_mid(FontId::Bold, 15.5, lx, r.center_y() - 8.0, ink, label);
                    g.text_mid(FontId::Regular, 12.0, lx, r.center_y() + 10.0, ink.alpha(0.7), h);
                }
                _ => {
                    g.text_mid(FontId::Bold, 15.5, lx, r.center_y(), ink, label);
                }
            }

            if let Row::GameKey(k) = row {
                // From the right: the buttons and sticks that send it.
                let mut x = r.right() - 16.0;
                for s in senders(&self.profile, *k).into_iter().rev() {
                    match s {
                        Sender::Button(b) => {
                            let w = ui::button_glyph_width(g, b, 24.0).max(24.0);
                            ui::button_glyph(g, b, x - w * 0.5, r.center_y(), 24.0);
                            x -= w + 10.0;
                        }
                        Sender::Stick(name) => {
                            let color = if selected { ink } else { theme::MUTED };
                            x -= g.text_mid_right(FontId::Bold, 15.5, x, r.center_y(), color, name) + 12.0;
                        }
                    }
                }
            }
            let (value, cyclable) = self.value(*row);
            if !value.is_empty() {
                let right = r.right() - 16.0;
                let vcolor = if selected { ink } else { theme::MUTED };
                if cyclable && selected {
                    g.icon(Icon::ChevronRight, right - 16.0, r.center_y() - 8.0, 16.0, ink);
                    let w = g.text_mid_right(FontId::Bold, 15.5, right - 22.0, r.center_y(), vcolor, &value);
                    g.icon(Icon::ChevronLeft, right - 22.0 - w - 22.0, r.center_y() - 8.0, 16.0, ink);
                } else {
                    g.text_mid_right(FontId::Bold, 15.5, right, r.center_y(), vcolor, &value);
                }
            }
        }
        g.pop_clip();
        crate::screens::scrollbar(g, list, self.scroll, rows.len() as f32 * ROW_H);
    }
}
