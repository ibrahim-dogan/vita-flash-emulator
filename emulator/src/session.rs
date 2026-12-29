//! A running game: the Ruffle player plus the translation from Vita input
//! to the keyboard/mouse events Flash content expects.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glow::HasContext;
use ruffle_core::backend::navigator::NullExecutor;
use ruffle_core::config::Letterbox;
use ruffle_core::events::{LogicalKey, MouseButton, PlayerEvent, TextControlCode};
use ruffle_core::tag_utils::SwfMovie;
use ruffle_core::{Player, PlayerBuilder, PlayerRuntime, StageScaleMode};
use ruffle_render_glow::GlowRenderBackend;

use crate::backends::audio::SdlAudioBackend;
use crate::backends::log::TracingLogBackend;
use crate::backends::navigator::{LocalNavigator, MissingFiles, WebRequests};
use crate::backends::storage::DiskStorageBackend;
use crate::backends::ui::SdlUiBackend;
use crate::config::{Action, FpsView, Profile, ScaleMode, StickMode};
use crate::input::{Btn, Input, InputEvent, Panel, TouchPhase};
use crate::keys;
use crate::platform::{self, SCREEN_H, SCREEN_W};
use crate::swfinfo::Image;
use crate::ui::{Gfx, Icon, theme};

/// Something the game loop must act on.
pub enum Signal {
    None,
    OpenMenu,
}

const MOUSE_FROM_BUTTON: u8 = 1;
const MOUSE_FROM_TOUCH: u8 = 2;
/// How long a single script may run before Ruffle stops it. Flash Player
/// allows 15 s on a desktop PC; the Vita is dozens of times slower, and games
/// that build a level in one go (Happy Wheels) need far longer. It only
/// matters for scripts stuck in a loop, where the app would wait this long.
const MAX_SCRIPT_DURATION: Duration =
    Duration::from_secs(if cfg!(target_os = "vita") { 120 } else { 15 });
/// How long the mouse stays on the stage after its last use.
const MOUSE_IDLE: Duration = Duration::from_secs(5);
/// How many frames the speed display draws.
const FRAME_TIMES: usize = 32;

struct RearTouch {
    finger: i64,
    last: (f32, f32),
    start: Instant,
    travel: f32,
}

/// Over about how many frames the garbage is collected when memory fills up.
const COLLECT_FRAMES: usize = 128;

/// How far collecting the garbage bit by bit is.
#[derive(Clone, Copy, PartialEq)]
enum Collecting {
    No,
    /// The collector still sleeps.
    Waking,
    Working,
}

pub struct Session {
    pub key: String,
    pub name: String,
    pub profile: Profile,
    player: Arc<Mutex<Player>>,
    executor: NullExecutor,
    movie_size: (f32, f32),
    last_tick: Instant,
    events: crate::event_queue::EventQueue,

    key_counts: HashMap<u16, u32>,
    /// Action started by each button while in-game, released on button up.
    active: [Option<Action>; 12],
    /// Keys held by stick directions: [left, right] x [up, down, left, right].
    stick_keys: [[Option<u16>; 4]; 2],
    mouse_sources: u8,
    /// Last mouse activity (cursor, touch, click). While the mouse is on the
    /// stage Ruffle hit-tests the whole display list after every update, so
    /// it is taken off the stage when idle.
    mouse_used: Option<Instant>,
    /// `frames` when the mouse was last used (timedemo idle check).
    mouse_used_frame: u64,
    cursor: (f32, f32),
    cursor_shown_until: Instant,
    front_finger: Option<i64>,
    rear: Option<RearTouch>,

    fps_frames: u32,
    /// Frames of the game itself in the last second. (`fps` counts drawn ones;
    /// a picture that stands still isn't drawn again.)
    pub game_fps: f32,
    target_fps: f32,
    /// The seconds measured, and the sum of their speeds (1 is full speed).
    speeds: (u32, f32),
    /// How many frames the player had run when `fps_since` was set.
    frames_run_then: u64,
    /// What the last ticks that ran a frame took with the drawing after them, in
    /// ms; the oldest is at `frame_time_at`.
    frame_times: [f32; FRAME_TIMES],
    frame_time_at: usize,
    last_frame_run: u64,
    fps_since: Instant,
    game_fps_since: Instant,
    running: bool,
    /// When shared objects were last written to disk, for the periodic
    /// autosave (games that save on exit still persist if the Vita is powered
    /// off or crashes mid-game).
    last_autosave: Instant,
    /// The heap use (bytes) at which unused objects are freed at once.
    collect_at: usize,
    /// The heap's size from which on the garbage is collected bit by bit, and
    /// how far that is.
    collect_gradually_at: usize,
    collecting: Collecting,
    pub fps: f32,
    perf: PerfTotals,
    /// Per-frame breakdown shown under the FPS counter.
    perf_line: String,
    perf_logged: Instant,
    pub started: Instant,
    /// Game ticks so far; one frame each in timedemo mode.
    pub frames: u64,
    /// Timedemo (`RUFFLEVITA_BENCH=<first>-<last>`): every tick runs
    /// exactly one frame, and the time spent in that range is reported.
    bench: Option<Bench>,
    pub auto_cover_taken: bool,
    missing: MissingFiles,
    web: WebRequests,
}

/// What a key does in a text field, besides typing.
fn text_control(id: &str) -> Option<TextControlCode> {
    Some(match id {
        "Backspace" => TextControlCode::Backspace,
        "Delete" => TextControlCode::Delete,
        "Enter" => TextControlCode::Enter,
        "Left" => TextControlCode::MoveLeft,
        "Right" => TextControlCode::MoveRight,
        "Home" => TextControlCode::MoveLeftLine,
        "End" => TextControlCode::MoveRightLine,
        _ => return None,
    })
}

impl Session {
    /// The game's display tree as text (script `tree`).
    #[cfg_attr(target_os = "vita", allow(dead_code))]
    pub fn display_tree(&self) -> String {
        self.player.lock().unwrap().rv_display_tree()
    }
}

impl Session {
    pub fn new(
        gl: Arc<glow::Context>,
        audio: &sdl2::AudioSubsystem,
        window: &sdl2::video::Window,
        movie: SwfMovie,
        movie_url: &str,
        key: String,
        name: String,
        profile: Profile,
    ) -> Result<Self, String> {
        let movie_size = (movie.width().to_pixels() as f32, movie.height().to_pixels() as f32);
        let renderer = GlowRenderBackend::new(gl, false, profile.quality.stage_quality())
            .map_err(|e| format!("Renderer: {e}"))?;
        let audio = SdlAudioBackend::new(audio).map_err(|e| format!("Audio: {e}"))?;
        let executor = NullExecutor::new();
        let missing = MissingFiles::default();
        let web = WebRequests::default();
        let navigator = LocalNavigator::new(&executor, movie_url, missing.clone(), web.clone());
        let storage = DiskStorageBackend::new(platform::saves_dir(), &key, &name, movie_url);

        // RuffleVita: apply the per-game physics speed before the movie runs.
        ruffle_core::set_phys_iter_cap(profile.physics.iteration_cap());
        let compiled = crate::compiler::wanted(profile.compiler, &key);
        ruffle_core::set_jit_enabled(compiled);
        if compiled && movie.is_action_script_3() {
            crate::compiler::started(&key);
        }

        let (scale, force) = scale_mode(profile.scale);
        let builder = PlayerBuilder::new();
        // Development: where the time goes. Without a timedemo it's logged with the
        // speed, every ten seconds.
        if std::env::var_os("RUFFLEVITA_PROF").is_some() {
            ruffle_core::rv_prof::start_sampler(crate::platform::profiler_thread_setup);
            ruffle_core::rv_prof::set_active(std::env::var_os("RUFFLEVITA_BENCH").is_none());
        }
        // Timedemo: load everything up front so the frame count is repeatable.
        let builder = if std::env::var_os("RUFFLEVITA_BENCH").is_some() {
            ruffle_core::rv_clock::enable();
            builder.with_load_behavior(ruffle_core::LoadBehavior::Blocking)
        } else {
            builder
        };
        let player = builder
            .with_renderer(renderer)
            .with_audio(audio)
            .with_ui(SdlUiBackend::new(Box::new(window.clone())))
            .with_storage(Box::new(storage))
            .with_navigator(navigator)
            .with_log(TracingLogBackend)
            .with_movie(movie)
            .with_viewport_dimensions(SCREEN_W, SCREEN_H, 1.0)
            .with_letterbox(Letterbox::On)
            .with_scale_mode(scale, force)
            .with_quality(profile.quality.stage_quality())
            .with_player_runtime(PlayerRuntime::FlashPlayer)
            .with_max_execution_duration(MAX_SCRIPT_DURATION)
            .with_autoplay(true)
            .build();

        let now = Instant::now();
        Ok(Self {
            key,
            name,
            profile,
            player,
            executor,
            movie_size,
            last_tick: now,
            events: Default::default(),
            key_counts: HashMap::new(),
            active: [None; 12],
            stick_keys: [[None; 4]; 2],
            mouse_sources: 0,
            mouse_used: None,
            mouse_used_frame: 0,
            cursor: (SCREEN_W as f32 * 0.5, SCREEN_H as f32 * 0.5),
            cursor_shown_until: now,
            front_finger: None,
            rear: None,
            fps_frames: 0,
            game_fps: 0.0,
            target_fps: 30.0,
            collect_at: 0,
            collect_gradually_at: 0,
            collecting: Collecting::No,
            web,
            speeds: (0, 0.0),
            frames_run_then: 0,
            frame_times: [0.0; FRAME_TIMES],
            frame_time_at: 0,
            last_frame_run: 0,
            fps_since: now,
            game_fps_since: now,
            running: true,
            last_autosave: now,
            fps: 0.0,
            perf: PerfTotals::default(),
            perf_line: String::new(),
            perf_logged: now,
            started: now,
            frames: 0,
            bench: Bench::from_env(),
            auto_cover_taken: false,
            missing,
        })
    }

    // ------------------------------------------------------------ settings

    pub fn apply_profile(&mut self, profile: Profile) {
        let old = std::mem::replace(&mut self.profile, profile);
        let mut player = self.player.lock().unwrap();
        if old.scale != self.profile.scale {
            let (mode, force) = scale_mode(self.profile.scale);
            player.set_forced_scale_mode(false);
            player.set_scale_mode(mode);
            player.set_forced_scale_mode(force);
        }
        if old.quality != self.profile.quality {
            player.set_quality(self.profile.quality.stage_quality());
        }
        if old.physics != self.profile.physics {
            ruffle_core::set_phys_iter_cap(self.profile.physics.iteration_cap());
        }
    }

    /// Where the stage lands on screen, used to crop screenshots.
    pub fn stage_rect(&self) -> (u32, u32, u32, u32) {
        let (sw, sh) = (SCREEN_W as f32, SCREEN_H as f32);
        match self.profile.scale {
            ScaleMode::Stretch | ScaleMode::Zoom => (0, 0, SCREEN_W, SCREEN_H),
            ScaleMode::Fit | ScaleMode::Native => {
                let (mw, mh) = (self.movie_size.0.max(1.0), self.movie_size.1.max(1.0));
                let s = (sw / mw).min(sh / mh);
                let (w, h) = ((mw * s).round(), (mh * s).round());
                (((sw - w) * 0.5) as u32, ((sh - h) * 0.5) as u32, w as u32, h as u32)
            }
        }
    }

    /// Files the game tried to load that don't exist (reported once each).
    pub fn take_missing(&self) -> Vec<String> {
        let mut m = self.missing.lock().unwrap();
        let mut out: Vec<String> = m.drain(..).collect();
        out.dedup();
        out
    }

    // --------------------------------------------------------------- input

    fn send(&mut self, ev: PlayerEvent) {
        self.events.push(ev);
    }

    fn press_key(&mut self, k: u16) {
        let n = self.key_counts.entry(k).or_insert(0);
        *n += 1;
        if *n == 1 {
            let info = keys::get(k);
            self.send(PlayerEvent::KeyDown { key: info.descriptor() });
            // A real keyboard also types the character. AVM1 buttons only see
            // `on (keyPress "<Space>")` / `on (keyPress "a")` through that text
            // event (Electric Man 2 and Murder start with Space this way).
            if let LogicalKey::Character(c) = info.logical {
                self.send(PlayerEvent::TextInput { codepoint: c });
            }
            // And it edits the text field it's typed into.
            if let Some(code) = text_control(info.id) {
                self.send(PlayerEvent::TextControl { code });
            }
        }
    }

    /// A key of the on-screen keyboard: down and up again.
    fn tap_key(&mut self, k: u16) {
        if !self.key_counts.contains_key(&k) {
            let key = keys::get(k).descriptor();
            self.send(PlayerEvent::KeyDown { key });
            self.send(PlayerEvent::KeyUp { key });
        }
    }

    fn release_key(&mut self, k: u16) {
        if let Some(n) = self.key_counts.get_mut(&k) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.key_counts.remove(&k);
                self.send(PlayerEvent::KeyUp { key: keys::get(k).descriptor() });
            }
        }
    }

    fn mouse_move(&mut self) {
        self.mouse_used = Some(Instant::now());
        self.mouse_used_frame = self.frames;
        let (x, y) = self.cursor;
        self.send(PlayerEvent::MouseMove { x: x as f64, y: y as f64 });
    }

    fn mouse_press(&mut self, source: u8) {
        let was = self.mouse_sources;
        self.mouse_sources |= source;
        if was == 0 {
            self.mouse_move();
            let (x, y) = self.cursor;
            self.send(PlayerEvent::MouseDown {
                x: x as f64,
                y: y as f64,
                button: MouseButton::Left,
                index: None,
            });
        }
    }

    fn mouse_release(&mut self, source: u8) {
        if self.mouse_sources & source == 0 {
            return;
        }
        self.mouse_sources &= !source;
        self.mouse_used = Some(Instant::now());
        self.mouse_used_frame = self.frames;
        if self.mouse_sources == 0 {
            let (x, y) = self.cursor;
            self.send(PlayerEvent::MouseUp { x: x as f64, y: y as f64, button: MouseButton::Left });
        }
    }

    fn show_cursor(&mut self) {
        self.cursor_shown_until = Instant::now() + Duration::from_secs(4);
    }

    pub fn cursor_visible(&self) -> bool {
        Instant::now() < self.cursor_shown_until
    }

    pub fn handle(&mut self, ev: &InputEvent, input: &Input) -> Signal {
        match ev {
            InputEvent::Button(b, true) => {
                // L + R + Start always opens the menu, whatever the bindings.
                let combo = [Btn::L, Btn::R, Btn::Start];
                if combo.contains(b) && combo.iter().all(|c| input.held(*c)) {
                    return Signal::OpenMenu;
                }
                let action = self.profile.action(*b);
                match action {
                    Action::Menu => return Signal::OpenMenu,
                    Action::None => {}
                    Action::Key(k) => self.press_key(k),
                    Action::MouseLeft => self.mouse_press(MOUSE_FROM_BUTTON),
                }
                self.active[*b as usize] = Some(action);
            }
            InputEvent::Button(b, false) => match self.active[*b as usize].take() {
                Some(Action::Key(k)) => self.release_key(k),
                Some(Action::MouseLeft) => self.mouse_release(MOUSE_FROM_BUTTON),
                _ => {}
            },
            InputEvent::Touch(t) if t.panel == Panel::Front => match t.phase {
                TouchPhase::Down if self.front_finger.is_none() => {
                    self.front_finger = Some(t.finger);
                    self.cursor = (t.x, t.y);
                    self.cursor_shown_until = Instant::now();
                    self.mouse_press(MOUSE_FROM_TOUCH);
                }
                TouchPhase::Move if self.front_finger == Some(t.finger) => {
                    self.cursor = (t.x, t.y);
                    self.mouse_move();
                }
                TouchPhase::Up if self.front_finger == Some(t.finger) => {
                    self.front_finger = None;
                    self.cursor = (t.x, t.y);
                    self.mouse_move();
                    self.mouse_release(MOUSE_FROM_TOUCH);
                }
                _ => {}
            },
            InputEvent::Touch(t) if self.profile.rear_touch => self.handle_rear(t.phase, t.finger, t.x, t.y),
            InputEvent::Text(s) => {
                for codepoint in s.chars() {
                    // Games that read the keys themselves have no text field.
                    if let Some(k) = keys::typing(codepoint) {
                        self.tap_key(k);
                    }
                    self.send(PlayerEvent::TextInput { codepoint });
                }
            }
            InputEvent::Backspace => {
                self.tap_key(keys::key("Backspace"));
                self.send(PlayerEvent::TextControl { code: TextControlCode::Backspace });
            }
            InputEvent::Enter => {
                self.tap_key(keys::key("Enter"));
                self.send(PlayerEvent::TextControl { code: TextControlCode::Enter });
            }
            _ => {}
        }
        Signal::None
    }

    /// Rear pad as a laptop-style trackpad: drag moves, tap clicks.
    fn handle_rear(&mut self, phase: TouchPhase, finger: i64, x: f32, y: f32) {
        match phase {
            TouchPhase::Down if self.rear.is_none() => {
                self.rear = Some(RearTouch { finger, last: (x, y), start: Instant::now(), travel: 0.0 });
            }
            TouchPhase::Move => {
                let Some(r) = self.rear.as_mut().filter(|r| r.finger == finger) else { return };
                let (dx, dy) = (x - r.last.0, y - r.last.1);
                r.last = (x, y);
                r.travel += dx.abs() + dy.abs();
                self.cursor.0 = (self.cursor.0 + dx * 1.3).clamp(0.0, SCREEN_W as f32 - 1.0);
                self.cursor.1 = (self.cursor.1 + dy * 1.3).clamp(0.0, SCREEN_H as f32 - 1.0);
                self.show_cursor();
                self.mouse_move();
            }
            TouchPhase::Up => {
                let Some(r) = self.rear.take_if(|r| r.finger == finger) else { return };
                if r.travel < 12.0 && r.start.elapsed() < Duration::from_millis(250) {
                    self.mouse_press(MOUSE_FROM_TOUCH);
                    self.mouse_release(MOUSE_FROM_TOUCH);
                }
            }
            _ => {}
        }
    }

    /// Per-frame analog stick handling.
    pub fn update_sticks(&mut self, input: &Input, dt: f32) {
        for (i, (stick, mode)) in [(input.left, self.profile.left_stick), (input.right, self.profile.right_stick)]
            .into_iter()
            .enumerate()
        {
            let s = stick.filtered();
            let dirs: Option<[&str; 4]> = match mode {
                StickMode::Arrows => Some(["Up", "Down", "Left", "Right"]),
                StickMode::Wasd => Some(["W", "S", "A", "D"]),
                StickMode::Mouse => {
                    let mag = (s.x * s.x + s.y * s.y).sqrt();
                    if mag > 0.0 {
                        let speed = 250.0 + self.profile.cursor_speed as f32 * 90.0;
                        let v = speed * mag.powf(1.6) / mag;
                        self.cursor.0 = (self.cursor.0 + s.x * v * dt).clamp(0.0, SCREEN_W as f32 - 1.0);
                        self.cursor.1 = (self.cursor.1 + s.y * v * dt).clamp(0.0, SCREEN_H as f32 - 1.0);
                        self.show_cursor();
                        self.mouse_move();
                    }
                    None
                }
                StickMode::Off => None,
            };
            // Hysteresis so a stick resting near the threshold doesn't chatter.
            let values = [-s.y, s.y, -s.x, s.x];
            for d in 0..4 {
                let want = dirs.map(|names| keys::key(names[d]));
                let held = self.stick_keys[i][d];
                let on = match held {
                    Some(_) => values[d] > 0.35,
                    None => values[d] > 0.5,
                };
                match (held, on && want.is_some()) {
                    (None, true) => {
                        let k = want.unwrap();
                        self.press_key(k);
                        self.stick_keys[i][d] = Some(k);
                    }
                    (Some(k), false) => {
                        self.release_key(k);
                        self.stick_keys[i][d] = None;
                    }
                    (Some(k), true) if Some(k) != want => {
                        self.release_key(k);
                        self.stick_keys[i][d] = None;
                    }
                    _ => {}
                }
            }
        }
    }

    /// Lets go of everything, e.g. before showing the pause menu, so no key
    /// stays stuck down in the game.
    pub fn release_all(&mut self) {
        for b in 0..12 {
            match self.active[b].take() {
                Some(Action::Key(k)) => self.release_key(k),
                Some(Action::MouseLeft) => self.mouse_release(MOUSE_FROM_BUTTON),
                _ => {}
            }
        }
        for i in 0..2 {
            for d in 0..4 {
                if let Some(k) = self.stick_keys[i][d].take() {
                    self.release_key(k);
                }
            }
        }
        let held: Vec<u16> = self.key_counts.keys().copied().collect();
        for k in held {
            self.key_counts.insert(k, 1);
            self.release_key(k);
        }
        self.front_finger = None;
        self.rear = None;
        self.mouse_release(MOUSE_FROM_TOUCH | MOUSE_FROM_BUTTON);
        self.flush_events(true);
    }

    /// `all`: also those that would wait for the game's next frame.
    fn flush_events(&mut self, all: bool) {
        // Timedemo: idle by game frames (5 s at 30 fps), not wall time, so
        // the run is the same however fast it goes.
        let recent = match self.bench {
            Some(_) => self.mouse_used.is_some() && self.frames.saturating_sub(self.mouse_used_frame) < 150,
            None => self.mouse_used.is_some_and(|t| t.elapsed() < MOUSE_IDLE),
        };
        let mouse_active = self.mouse_sources != 0 || recent;
        let mut player = self.player.lock().unwrap();
        // Set before handling events so the first click after idling still hits.
        player.set_mouse_in_stage(mouse_active);
        if !mouse_active {
            self.events.mouse_left();
        }
        for ev in self.events.take(player.frames_run(), all) {
            player.handle_event(ev);
        }
    }

    // ------------------------------------------------------------- running

    pub fn set_running(&mut self, running: bool) {
        self.running = running;
        self.fps_frames = 0;
        self.fps_since = Instant::now();
        self.perf = PerfTotals::default();
        let mut player = self.player.lock().unwrap();
        player.set_is_playing(running);
        self.frames_run_then = player.frames_run();
        self.game_fps_since = Instant::now();
        if !running {
            player.flush_shared_objects();
        }
        drop(player);
        self.last_tick = Instant::now();
    }

    /// Delivers input and advances the movie by the real time elapsed.
    pub fn tick(&mut self) {
        let _zone = ruffle_core::rv_prof::zone(ruffle_core::rv_prof::Zone::Tick);
        {
            let _zone = ruffle_core::rv_prof::zone(ruffle_core::rv_prof::Zone::Input);
            self.flush_events(false);
        }
        let now = Instant::now();
        // Clamp long gaps (loading, suspend) so the game doesn't fast-forward.
        let dt = (now - self.last_tick).as_secs_f64().min(0.1) * 1000.0;
        self.last_tick = now;
        {
            let _zone = ruffle_core::rv_prof::zone(ruffle_core::rv_prof::Zone::Executor);
            let loaded = self.player.lock().unwrap().is_movie_loaded();
            self.web.tick(loaded);
            self.executor.run();
        }
        let instr_before = if self.bench.is_some() { instructions_retired() } else { 0 };
        let mut player = self.player.lock().unwrap();
        let dt = if self.bench.is_some() { 1000.0 / player.frame_rate() } else { dt };
        // Development: RUFFLEVITA_TEST_PANIC=<frame> fakes a crash, to test recovery.
        static TEST_PANIC: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        if *TEST_PANIC.get_or_init(|| std::env::var("RUFFLEVITA_TEST_PANIC").ok().and_then(|v| v.parse().ok())) == Some(self.frames) {
            panic!("RUFFLEVITA_TEST_PANIC at frame {}", self.frames);
        }
        player.tick(dt);
        if self.collecting != Collecting::No {
            let working = player.collect_gradually(COLLECT_FRAMES);
            self.collecting = match self.collecting {
                Collecting::Waking if !working => Collecting::Waking,
                Collecting::Working if !working => Collecting::No,
                _ => Collecting::Working,
            };
            if self.collecting == Collecting::No {
                if let Some((left, size)) = crate::platform::heap() {
                    self.collect_gradually_at = left + (size.saturating_sub(left) / 6).clamp(4 << 20, 16 << 20);
                }
            }
        }
        if self.frames % 8 == 0 {
            if let Some((used, size)) = crate::platform::heap() {
                // Filling up: collect the garbage over many frames, so that the
                // game needn't stand still for it later.
                if self.collecting == Collecting::No && used >= self.collect_gradually_at.max(size / 100 * 75) {
                    self.collecting = Collecting::Waking;
                }
                // Nearly full: free what the game no longer uses before memory
                // runs out, and again after each further few MB. Not earlier,
                // as the game stands still meanwhile.
                if used >= self.collect_at.max(size / 100 * 88) {
                    let start = Instant::now();
                    player.collect_garbage();
                    let left = crate::platform::heap().map_or(used, |(left, _)| left);
                    self.collecting = Collecting::No;
                    self.collect_gradually_at = left + (4 << 20);
                    self.collect_at = left + (size.saturating_sub(left) / 3).clamp(2 << 20, 16 << 20);
                    tracing::info!(
                        "heap {} of {} MB: freed {} MB in {} ms",
                        used >> 20,
                        size >> 20,
                        used.saturating_sub(left) >> 20,
                        start.elapsed().as_millis()
                    );
                }
            }
        }
        let (frames_run, rate) = (player.frames_run(), player.frame_rate() as f32);
        // Periodic autosave: write shared objects to disk every 30 s so a
        // power-off or crash mid-game keeps progress, even for games that only
        // save on exit. Skipped in timedemo mode. (Also flushed on pause/close.)
        if self.bench.is_none() && self.last_autosave.elapsed() >= Duration::from_secs(30) {
            player.flush_shared_objects();
            self.last_autosave = Instant::now();
        }
        drop(player);
        let spent = now.elapsed();
        self.perf.tick += spent;
        self.frames += 1;
        self.target_fps = rate;
        if frames_run != self.last_frame_run {
            self.last_frame_run = frames_run;
            self.frame_time_at = (self.frame_time_at + 1) % FRAME_TIMES;
            self.frame_times[(self.frame_time_at + FRAME_TIMES - 1) % FRAME_TIMES] = spent.as_secs_f32() * 1000.0;
        }
        let el = self.game_fps_since.elapsed().as_secs_f32();
        if el >= 1.0 {
            self.game_fps = (frames_run - self.frames_run_then.min(frames_run)) as f32 / el;
            self.speeds.0 += 1;
            self.speeds.1 += (self.game_fps / rate.max(1.0)).min(1.0);
            self.frames_run_then = frames_run;
            self.game_fps_since = Instant::now();
        }
        if let Some(b) = &mut self.bench {
            b.add_tick(self.frames, spent, instructions_retired().saturating_sub(instr_before));
        }
    }

    /// Timedemo mode: run as fast as possible instead of pacing frames.
    pub fn benchmarking(&self) -> bool {
        self.bench.is_some()
    }

    pub fn needs_render(&self) -> bool {
        self.player.lock().unwrap().needs_render()
    }

    pub fn time_til_next_frame(&self) -> Duration {
        self.player.lock().unwrap().time_til_next_frame()
    }

    pub fn render(&mut self) {
        let start = Instant::now();
        self.player.lock().unwrap().render();
        let spent = start.elapsed();
        self.perf.render += spent;
        self.frame_times[(self.frame_time_at + FRAME_TIMES - 1) % FRAME_TIMES] += spent.as_secs_f32() * 1000.0;
        let draws = ruffle_render_glow::take_draw_calls();
        self.perf.draws += draws;
        if let Some(b) = &mut self.bench {
            b.add_render(self.frames, spent, draws);
        }
        if !self.running {
            return;
        }
        self.fps_frames += 1;
        let el = self.fps_since.elapsed().as_secs_f32();
        if el >= 1.0 {
            self.fps = self.fps_frames as f32 / el;
            self.update_perf_line();
            self.fps_frames = 0;
            self.fps_since = Instant::now();
        }
    }

    /// Time spent flushing the overlay and swapping buffers, which is where
    /// vitaGL waits for the GPU to finish the previous frame.
    pub fn add_present_time(&mut self, d: Duration) {
        self.perf.present += d;
    }

    /// How fast the game ran, of its full speed; `None` when it was hardly played.
    pub fn speed(&self) -> Option<f32> {
        let (seconds, sum) = self.speeds;
        (seconds >= 20 && self.bench.is_none()).then(|| sum / seconds as f32)
    }

    fn update_perf_line(&mut self) {
        let frames = self.fps_frames.max(1) as f32;
        let ms = |d: Duration| d.as_secs_f32() * 1000.0 / frames;
        let p = std::mem::take(&mut self.perf);
        let draws = p.draws as f32 / frames;
        self.perf_line = format!(
            "tick {:.1} \u{b7} render {:.1} \u{b7} present {:.1} ms \u{b7} {draws:.0} draws",
            ms(p.tick),
            ms(p.render),
            ms(p.present),
        );
        if self.profile.show_fps != FpsView::Off && self.perf_logged.elapsed() >= Duration::from_secs(10) {
            self.perf_logged = Instant::now();
            let mem = crate::platform::memory_summary().unwrap_or_default();
            let jit = ruffle_core::jit_summary().unwrap_or_else(|| "JIT off".into());
            tracing::info!("{}: {:.1} FPS \u{b7} {} \u{b7} {jit} \u{b7} {mem}", self.key, self.fps, self.perf_line);
            if self.bench.is_none() && ruffle_core::rv_prof::is_enabled() {
                for line in ruffle_core::rv_prof::report(14).lines() {
                    tracing::info!("{line}");
                }
            }
            #[cfg(feature = "opstats")]
            tracing::info!("{}", ruffle_core::opstats::report(30));
        }
    }

    /// Draws the virtual cursor and FPS counter over the frame.
    pub fn draw_overlay(&self, g: &mut Gfx) {
        if self.cursor_visible() {
            let (x, y) = self.cursor;
            let size = 30.0;
            // Icon art has its hotspot at (0.2, 0.08) of the box.
            let (ox, oy) = (x - size * 0.2, y - size * 0.08);
            g.icon(Icon::CursorOutline, ox, oy, size, crate::ui::Color::hex(0x000000).alpha(0.85));
            g.icon(Icon::CursorFill, ox, oy, size, crate::ui::Color::hex(0xFFFFFF));
        }
        self.draw_speed(g);
    }

    /// The speed display. Full speed is what the game asks for: many run at
    /// 24 or 30 frames a second everywhere.
    fn draw_speed(&self, g: &mut Gfx) {
        use crate::config::Corner;
        use crate::ui::{FontId, Rect};
        let view = self.profile.show_fps;
        if view == FpsView::Off {
            return;
        }
        let color = |speed: f32| match speed {
            s if s >= 0.93 => theme::MINT,
            s if s >= 0.7 => theme::SUN,
            _ => theme::TOMATO,
        };
        let target = self.target_fps.max(1.0);
        let details: Vec<String> = match view {
            FpsView::Details => std::iter::once(self.perf_line.clone())
                .chain(crate::platform::memory_summary())
                .filter(|l| !l.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let measured = self.speeds.0 > 0;
        let number = if measured { format!("{:.0}", self.game_fps) } else { "\u{2013}".to_owned() };
        let number_w = g.measure(FontId::Display, 22.0, &number).max(24.0);
        let graph_w = if view == FpsView::Number { 0.0 } else { FRAME_TIMES as f32 * 3.0 + 12.0 };
        let of = format!("of {target:.0}");
        let of_w = if view == FpsView::Number { 0.0 } else { g.measure(FontId::Regular, 12.0, &of) + 6.0 };
        let mut w = number_w + of_w + graph_w + 20.0;
        for l in &details {
            w = w.max(g.measure(FontId::Regular, 12.0, l) + 20.0);
        }
        let h = 32.0 + details.len() as f32 * 17.0 + if details.is_empty() { 0.0 } else { 4.0 };
        let (sw, sh) = (SCREEN_W as f32, SCREEN_H as f32);
        let x = if matches!(self.profile.fps_corner, Corner::TopLeft | Corner::BottomLeft) { 8.0 } else { sw - w - 8.0 };
        let y = if matches!(self.profile.fps_corner, Corner::TopLeft | Corner::TopRight) { 8.0 } else { sh - h - 8.0 };
        let r = Rect::new(x.round(), y.round(), w.round(), h);
        g.rounded(r, 9.0, theme::INK.alpha(0.86));

        let cy = r.y + 16.0;
        let mut x = r.x + 10.0;
        let number_color = if measured { color(self.game_fps / target) } else { theme::ON_INK_DIM };
        g.text_mid(FontId::Display, 22.0, x, cy + 1.0, number_color, &number);
        x += number_w + 6.0;
        if view != FpsView::Number {
            g.text_mid(FontId::Regular, 12.0, x, cy + 3.0, theme::ON_INK_DIM, &of);
            x += of_w + 6.0;
            // One bar per frame: up to the line it was in time.
            let (bottom, top) = (r.y + 27.0, r.y + 5.0);
            let budget = 1000.0 / target;
            for i in 0..FRAME_TIMES {
                let ms = self.frame_times[(self.frame_time_at + i) % FRAME_TIMES];
                let part = (ms / budget / 2.0).clamp(0.0, 1.0);
                let bar = ((bottom - top) * part).max(1.0).round();
                g.rect(Rect::new(x + i as f32 * 3.0, bottom - bar, 2.0, bar), color(budget / ms.max(0.1)));
            }
            let line = (bottom - (bottom - top) * 0.5).round();
            g.rect(Rect::new(x, line, FRAME_TIMES as f32 * 3.0 - 1.0, 1.0), theme::PAPER.alpha(0.45));
        }
        for (i, l) in details.iter().enumerate() {
            g.text_mid(FontId::Regular, 12.0, r.x + 10.0, r.y + 41.0 + i as f32 * 17.0, theme::PAPER, l);
        }
    }

    /// Reads the stage area of the current back buffer (call right after
    /// `render`, before drawing any overlay).
    pub fn capture(&self, gl: &glow::Context) -> Option<Image> {
        let (x, y, w, h) = self.stage_rect();
        if w == 0 || h == 0 {
            return None;
        }
        let mut data = vec![0u8; (w * h * 4) as usize];
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            gl.read_pixels(
                x as i32,
                (SCREEN_H - y - h) as i32,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut data)),
            );
        }
        // GL rows are bottom-up.
        let stride = (w * 4) as usize;
        let mut flipped = vec![0u8; data.len()];
        for row in 0..h as usize {
            let src = (h as usize - 1 - row) * stride;
            flipped[row * stride..(row + 1) * stride].copy_from_slice(&data[src..src + stride]);
        }
        for px in flipped.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Reject blank frames (all one colour) as covers.
        let first = [flipped[0], flipped[1], flipped[2]];
        let varied = flipped.chunks_exact(4).step_by(97).any(|p| {
            (p[0] as i32 - first[0] as i32).abs() + (p[1] as i32 - first[1] as i32).abs()
                + (p[2] as i32 - first[2] as i32).abs()
                > 24
        });
        varied.then_some(Image { w, h, rgba: flipped })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // (After a panic `game_crashed` looks at the note first.)
        crate::compiler::ended();
        if let Ok(mut player) = self.player.lock() {
            player.flush_shared_objects();
        }
        if let Some(mem) = crate::platform::memory_summary() {
            tracing::info!("{} ended \u{b7} {mem}", self.key);
        }
    }
}

fn scale_mode(mode: ScaleMode) -> (StageScaleMode, bool) {
    match mode {
        ScaleMode::Fit => (StageScaleMode::ShowAll, true),
        ScaleMode::Stretch => (StageScaleMode::ExactFit, true),
        ScaleMode::Zoom => (StageScaleMode::NoBorder, true),
        ScaleMode::Native => (StageScaleMode::ShowAll, false),
    }
}

/// Time accumulated per phase since the FPS counter last updated.
#[derive(Default)]
struct PerfTotals {
    tick: Duration,
    render: Duration,
    present: Duration,
    draws: u32,
}

/// Timedemo totals over a fixed range of frames.
struct Bench {
    first: u64,
    last: u64,
    tick: Duration,
    render: Duration,
    draws: u64,
    worst_tick: Duration,
    /// Instructions retired during ticks (main thread, macOS only).
    instructions: u64,
}

impl Bench {
    fn from_env() -> Option<Bench> {
        let spec = std::env::var("RUFFLEVITA_BENCH").ok()?;
        let (a, b) = spec.split_once('-')?;
        Some(Bench {
            first: a.trim().parse().ok()?,
            last: b.trim().parse().ok()?,
            tick: Duration::ZERO,
            render: Duration::ZERO,
            draws: 0,
            worst_tick: Duration::ZERO,
            instructions: 0,
        })
    }

    fn in_range(&self, frame: u64) -> bool {
        frame >= self.first && frame <= self.last
    }

    fn add_tick(&mut self, frame: u64, spent: Duration, instructions: u64) {
        if frame == self.first {
            ruffle_core::rv_prof::set_active(true);
            for s in &ruffle_render_glow::RENDER_STATS {
                s.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if self.in_range(frame) {
            self.tick += spent;
            self.instructions += instructions;
            self.worst_tick = self.worst_tick.max(spent);
        }
        if frame == self.last {
            let n = (self.last - self.first + 1) as f64;
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            tracing::info!(
                "BENCH frames {}-{}: tick {:.3} ms/frame (worst {:.1}) \u{b7} {:.2} M instr/frame \u{b7} render {:.3} ms/frame \u{b7} {:.1} draws/frame",
                self.first,
                self.last,
                ms(self.tick) / n,
                ms(self.worst_tick),
                self.instructions as f64 / n / 1e6,
                ms(self.render) / n,
                self.draws as f64 / n,
            );
            let stats: Vec<String> = ruffle_render_glow::RENDER_STATS
                .iter()
                .zip(ruffle_render_glow::RENDER_STAT_NAMES)
                .map(|(s, name)| format!("{name} {:.1}", s.load(std::sync::atomic::Ordering::Relaxed) as f64 / n))
                .collect();
            tracing::info!("BENCH render per frame: {}", stats.join(" \u{b7} "));
            ruffle_core::rv_prof::set_active(false);
            if ruffle_core::rv_prof::is_enabled() {
                for line in ruffle_core::rv_prof::report(30).lines() {
                    tracing::info!("{line}");
                }
            }
        }
    }

    fn add_render(&mut self, frame: u64, spent: Duration, draws: u32) {
        if self.in_range(frame) {
            self.render += spent;
            self.draws += draws as u64;
        }
    }
}

/// Instructions retired by the calling thread so far (macOS), for timedemos:
/// a steadier stand-in for the Vita's CPU than wall time on a desktop.
fn instructions_retired() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn thread_selfcounts(kind: i32, buf: *mut u64, nbytes: usize) -> i32;
        }
        // THSC_CPI: instructions, cycles.
        let mut counts = [0u64; 2];
        if unsafe { thread_selfcounts(1, counts.as_mut_ptr(), 16) } == 0 {
            return counts[0];
        }
    }
    0
}
