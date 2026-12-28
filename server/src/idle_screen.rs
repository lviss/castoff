//! What to display on-screen when the server has no active playback (no
//! file loaded yet, or paused at end-of-file with nothing queued next) --
//! castoff's answer to a Chromecast's ambient/idle screen.
//!
//! `IdleScreen` is the seam future content types plug into: `Clock` is the
//! only variant implemented today, but a future static-wallpaper variant is
//! just another `render`/`refresh_interval` match arm here, not a rewrite of
//! `Player`'s idle/active-playback wiring or of `IdleScreenController` below.
//! Web pages are deliberately not such a variant -- a real browser engine
//! cannot be an mpv OSD overlay, so they are a second Cage client instead
//! (`webpage.rs`); see docs/DEVELOPMENT.md's "How webpage (dashboard) display works".

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use libmpv2::events::{Event, PropertyData};
use libmpv2::{Format, Mpv};
use tracing::warn;

use crate::settings::SettingsStore;

/// `mpv_observe_property` id used for the end-of-file watch. Only one
/// property is ever observed on a given `Mpv`, so any id works.
const EOF_WATCH_ID: u64 = 1;

/// `osd-overlay` id the currently-shown idle screen's background rect draws
/// into. Only one idle screen is ever shown at a time, so every variant
/// sharing these two ids is enough for `IdleScreenController::hide` to clear
/// them generically.
///
/// ASS/libass only honors one `\pos`/`\an` override per event, so the
/// background rect and the foreground content (e.g. the clock text) must be
/// two separate `osd-overlay` calls with distinct ids -- combining them into
/// one ASS event makes the second `\pos`/`\an` block (and everything
/// positioned by it) fail to render.
const OSD_OVERLAY_BG_ID: i64 = 9000;
const OSD_OVERLAY_FG_ID: i64 = 9001;

/// Virtual ASS canvas the clock is drawn on; mpv scales this to whatever the
/// real output resolution is, so positions/sizes below are resolution
/// independent.
const CANVAS_WIDTH: i64 = 1920;
const CANVAS_HEIGHT: i64 = 1080;
/// ~16% of the canvas height -- half the original centered clock's size, to
/// match the smaller bottom-right placement (a Chromecast-ambient-screen
/// look, see `CLOCK_PADDING_X`/`CLOCK_PADDING_Y`).
const CLOCK_FONT_SIZE: i64 = 178;

/// Padding from the right/bottom canvas edges the clock's bottom-right
/// corner sits at, so it doesn't touch the screen border.
const CLOCK_PADDING_X: i64 = 80;
const CLOCK_PADDING_Y: i64 = 60;

/// The wallpaper photo's capture-date/location label (see
/// `photo_metadata.rs`, `combine_wallpaper_label`), drawn as a second line
/// below the clock when a wallpaper photo with valid EXIF capture-date and/
/// or GPS metadata is showing -- a Chromecast-ambient-screen look. ~1/3 of
/// the clock's own text size, per the captain's ask.
const DATE_FONT_SIZE: i64 = CLOCK_FONT_SIZE / 3;
const _: () = assert!(DATE_FONT_SIZE < CLOCK_FONT_SIZE);

/// See `IdleScreenController`'s `on_eof` field.
pub(crate) type OnEof = Arc<dyn Fn(&IdleScreenController) -> bool + Send + Sync>;

/// See `IdleScreenController`'s `on_change` field.
pub(crate) type OnChange = Arc<dyn Fn(&IdleScreenController) + Send + Sync>;

/// See `IdleScreenController`'s `on_wallpaper_tick` field.
pub(crate) type OnWallpaperTick = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// Content shown while nothing is playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleScreen {
    /// A simple on-screen clock (local time, `HH:MM`), anchored to the
    /// bottom-right corner of a blank background.
    Clock,
}

impl IdleScreen {
    /// How often `render` needs to be called to keep the screen current, or
    /// `None` for content a single `render` call is enough for (e.g. a
    /// future static wallpaper).
    fn refresh_interval(self) -> Option<Duration> {
        match self {
            IdleScreen::Clock => Some(Duration::from_secs(1)),
        }
    }

    /// Draw one frame of this idle screen using mpv's own OSD facilities
    /// (an ASS overlay), rather than a second rendering stack or a second
    /// Cage-visible client. `opacity` is 0 (invisible) to 255 (fully opaque),
    /// applied to both the background and the content so the screen can be
    /// faded in without a separate cover layer. `twenty_four_hour` selects
    /// the clock's display format (see `settings::IdleSettings`).
    fn render(self, mpv: &Mpv, opacity: u8, twenty_four_hour: bool) -> Result<()> {
        match self {
            IdleScreen::Clock => {
                // ASS alpha is inverted from opacity: 00 is opaque, FF is
                // transparent.
                let alpha = 255 - opacity;
                // A black rectangle covering the whole canvas -- so the last
                // video frame doesn't linger behind the clock -- and the
                // time, anchored to the bottom-right corner (`\an3`), are sent as
                // two separate ASS events/overlays: see `OSD_OVERLAY_BG_ID`'s
                // doc comment for why they can't share one event.
                let bg = format!(
                    "{{\\an7\\pos(0,0)\\1c&H000000&\\1a&H{alpha:02X}&\\bord0\\shad0\\p1}}\
                     m 0 0 l {w} 0 l {w} {h} l 0 {h}{{\\p0}}",
                    w = CANVAS_WIDTH,
                    h = CANVAS_HEIGHT,
                );
                draw_ass(mpv, OSD_OVERLAY_BG_ID, &bg)
                    .map_err(|e| anyhow::anyhow!("osd-overlay (background) failed: {e:?}"))?;
                // No photo is showing behind the plain black backdrop, so
                // there is never a capture-date/location label to draw here.
                draw_ass(mpv, OSD_OVERLAY_FG_ID, &clock_fg_ass(alpha, twenty_four_hour, None))
                    .map_err(|e| anyhow::anyhow!("osd-overlay (foreground) failed: {e:?}"))
            }
        }
    }

    /// Draw just the clock text (and, when `date_label` is `Some`, the
    /// wallpaper photo's capture date and/or location below it), fully
    /// opaque, and clear the background rect outright (`format="none"`,
    /// same as `IdleScreenController::hide`) so whatever mpv is currently
    /// showing as the video frame -- an idle-screen wallpaper image, see
    /// `settings::IdleSettings::picture_duration_secs` -- shows through
    /// instead of being covered by the clock's own opaque backdrop. The
    /// clock itself is drawn exactly as `render` draws it otherwise; only
    /// the backdrop (and the optional date/location line) differ.
    fn render_over_wallpaper(
        self,
        mpv: &Mpv,
        twenty_four_hour: bool,
        date_label: Option<&str>,
    ) -> Result<()> {
        match self {
            IdleScreen::Clock => {
                mpv.command("osd-overlay", &[&OSD_OVERLAY_BG_ID.to_string(), "none", ""])
                    .map_err(|e| anyhow::anyhow!("osd-overlay (clear background) failed: {e:?}"))?;
                draw_ass(mpv, OSD_OVERLAY_FG_ID, &clock_fg_ass(0, twenty_four_hour, date_label))
                    .map_err(|e| anyhow::anyhow!("osd-overlay (foreground) failed: {e:?}"))
            }
        }
    }
}

/// The clock text's ASS event, anchored by its bottom-right corner
/// (`\an3`) to the bottom-right of the canvas with `CLOCK_PADDING_X`/
/// `CLOCK_PADDING_Y` margin, at `CLOCK_FONT_SIZE`, shared by
/// `IdleScreen::render` and `render_over_wallpaper` so the two backdrops
/// (opaque black vs. a wallpaper image) draw an identical clock. When
/// `date_label` is `Some` (the capture date, the location, or both combined
/// by `combine_wallpaper_label`), it is appended as a second, smaller
/// (`DATE_FONT_SIZE`) line below the clock via ASS's `\N` line break -- still
/// one `osd-overlay` event, so `\an3\pos` anchors the bottom-right corner of
/// the whole two-line block (i.e. the date/location line's corner), which is
/// what pushes the clock line up to make room, and right-aligns that line
/// with the clock above it, rather than overlapping or drifting from it.
fn clock_fg_ass(alpha: u8, twenty_four_hour: bool, date_label: Option<&str>) -> String {
    let text = local_time_display(twenty_four_hour);
    let x = CANVAS_WIDTH - CLOCK_PADDING_X;
    let y = CANVAS_HEIGHT - CLOCK_PADDING_Y;
    let date_line = date_label
        .map(|date| format!("\\N{{\\fs{DATE_FONT_SIZE}}}{date}"))
        .unwrap_or_default();
    format!(
        "{{\\an3\\pos({x},{y})\\1c&HFFFFFF&\\1a&H{alpha:02X}\\fs{fs}\\bord0\\shad0}}{text}{date_line}",
        fs = CLOCK_FONT_SIZE,
    )
}

fn draw_ass(mpv: &Mpv, id: i64, ass: &str) -> std::result::Result<(), libmpv2::Error> {
    mpv.command(
        "osd-overlay",
        &[
            &id.to_string(),
            "ass-events",
            ass,
            &CANVAS_WIDTH.to_string(),
            &CANVAS_HEIGHT.to_string(),
        ],
    )
}

/// The idle clock's text, in either 24-hour (`HH:MM`) or 12-hour (`H:MM AM`/
/// `H:MM PM`) format depending on `twenty_four_hour`
/// (`settings::IdleSettings::twenty_four_hour`).
fn local_time_display(twenty_four_hour: bool) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `tm` is a plain-old-data struct `localtime_r` fully populates.
    unsafe { libc::localtime_r(&secs, &mut tm) };
    if twenty_four_hour {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    } else {
        let hour12 = match tm.tm_hour % 12 {
            0 => 12,
            h => h,
        };
        let suffix = if tm.tm_hour < 12 { "AM" } else { "PM" };
        format!("{hour12}:{:02} {suffix}", tm.tm_min)
    }
}

#[derive(Default)]
struct State {
    current: Option<IdleScreen>,
    /// Bumped on every show/hide so a redraw thread from a superseded
    /// `show` notices it's stale and exits instead of piling up.
    generation: u64,
    /// Whether mpv's current video frame is an idle-screen wallpaper image
    /// (loaded via `loadfile`) rather than the plain black backdrop. mpv's
    /// own `idle-active` property goes false once a wallpaper image is
    /// loaded, so `Player`'s status snapshot needs this to still report
    /// `Idle` to FCast clients (see `IdleScreenController::is_wallpaper_active`).
    wallpaper_active: bool,
    /// When the wallpaper was last rotated, so the refresh thread knows when
    /// `settings::IdleSettings::picture_duration_secs` has elapsed. `None`
    /// means "never, rotate on the next opportunity" -- reset by every fresh
    /// `show`, so idling picks a first wallpaper promptly rather than waiting
    /// a full interval.
    last_wallpaper_change: Option<Instant>,
    /// The current wallpaper image's capture-date and/or location label
    /// (see `combine_wallpaper_label`), computed once per rotation in
    /// `maybe_rotate_wallpaper` rather than on every ~1s redraw tick. `None`
    /// when the image has neither a plausible EXIF capture date nor a
    /// resolvable GPS location to show.
    wallpaper_detail_label: Option<String>,
}

/// Owns idle-screen state for one `Player`: which screen (if any) is
/// currently shown, the low-frequency redraw timer that keeps it current,
/// and the mpv event watcher that notices natural end-of-file.
pub(crate) struct IdleScreenController {
    mpv: Arc<Mpv>,
    state: Arc<Mutex<State>>,
    /// Serializes whole play/stop operations (see `Player::operation`),
    /// shared here so the wallpaper rotation's own `loadfile` call can never
    /// race a real `Play`/`Stop`'s `loadfile` -- both always take this lock
    /// before touching what mpv has loaded.
    operation: Arc<Mutex<()>>,
    /// Notified on every real `show`/`hide` transition (never from the
    /// per-second refresh thread's own re-renders, which don't change
    /// `current`) so `Player` can push an unprompted `PlaybackUpdate` for
    /// idle/active transitions that happen off of any of its own methods --
    /// e.g. the eof watcher bringing the clock back after a natural
    /// end-of-file. Takes `&Self` (rather than capturing it) for the same
    /// reason `on_eof` does: built and threaded into `new` before this
    /// controller exists (see `Player::build`). A plain callback, not a
    /// `PlaybackUpdateMessage` sender directly, so this module doesn't need
    /// to know about FCast message types.
    on_change: Option<OnChange>,
    /// Called by the eof watcher when mpv reaches end-of-file on its own,
    /// *before* it would otherwise show the idle screen -- lets `Player` try
    /// to advance the play queue instead (see `player.rs`'s queue
    /// auto-advance). Takes `&Self` (rather than capturing it) because this
    /// closure is built and threaded in before this controller exists (see
    /// `Player::build`). Returns whether it handled the end-of-file (started
    /// something else playing): when `false` or unset, the eof watcher falls
    /// back to showing the idle screen as before.
    on_eof: Option<OnEof>,
    /// Picks the next wallpaper image to rotate to (see
    /// `images.rs`'s `ImageStore::pick_next_wallpaper`), called by the
    /// existing Clock refresh thread once
    /// `settings::IdleSettings::picture_duration_secs` has elapsed.
    /// `None` (the callback itself, or its `Some(())` return) means "nothing
    /// tagged," in which case the refresh thread leaves today's plain black
    /// backdrop alone -- unset entirely in the same test constructors that
    /// pass no `on_eof`.
    on_wallpaper_tick: Option<OnWallpaperTick>,
    /// Current clock format, wallpaper-rotation interval, and zoom-to-fill
    /// setting, read live on every redraw -- see `settings::SettingsStore`'s
    /// doc comment for why a remote change needs no restart.
    settings: SettingsStore,
    /// Every refresh thread `show` has ever spawned (see its doc comment),
    /// test-only teardown so `shutdown_refresh_threads` can stop and join
    /// all of them, not just whichever is current.
    #[cfg_attr(not(test), allow(dead_code))]
    refresh_threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Sticky flag the refresh thread checks on every wake, set by
    /// `shutdown_refresh_threads`. See that method's doc comment for why
    /// this exists alongside the thread's own generation check.
    #[cfg_attr(not(test), allow(dead_code))]
    refresh_shutdown: Arc<AtomicBool>,
}

impl IdleScreenController {
    pub(crate) fn new(
        mpv: Arc<Mpv>,
        operation: Arc<Mutex<()>>,
        on_change: Option<OnChange>,
        on_eof: Option<OnEof>,
        on_wallpaper_tick: Option<OnWallpaperTick>,
        settings: SettingsStore,
    ) -> Self {
        Self {
            mpv,
            state: Arc::new(Mutex::new(State::default())),
            operation,
            on_change,
            on_eof,
            on_wallpaper_tick,
            settings,
            refresh_threads: Mutex::new(Vec::new()),
            refresh_shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether mpv's current video frame is an idle-screen wallpaper image
    /// rather than the plain black backdrop -- see `State::wallpaper_active`.
    /// `Player::status`/`snapshot_status` use this to keep reporting `Idle`
    /// to FCast clients even though mpv's own `idle-active` goes false once a
    /// wallpaper image is loaded.
    pub(crate) fn is_wallpaper_active(&self) -> bool {
        self.state.lock().unwrap().wallpaper_active
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn current(&self) -> Option<IdleScreen> {
        self.state.lock().unwrap().current
    }

    /// The current wallpaper image's combined capture-date/location label
    /// (see `combine_wallpaper_label`), or `None` while no wallpaper photo
    /// is showing or it had neither a plausible EXIF capture date nor a
    /// resolvable GPS location. Not read by the server itself; exists so
    /// tests can observe this without rendered pixels (mpv's OSD has no
    /// overlay-content read-back).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn wallpaper_detail_label(&self) -> Option<String> {
        self.state.lock().unwrap().wallpaper_detail_label.clone()
    }

    /// Render `screen` at a fraction of full opacity without changing which
    /// screen is current or starting the refresh timer. `Player` uses this to
    /// fade the idle clock in on a Stop or a failed load: the clock is itself
    /// an OSD overlay, so `mpv`'s recency-based stacking means a cover rect
    /// cannot reveal it -- fading its own alpha in is the crossfade. The
    /// caller must not use this while `show`'s refresh thread is running.
    pub(crate) fn render_at(&self, screen: IdleScreen, opacity: u8) -> Result<()> {
        screen.render(&self.mpv, opacity, self.settings.get().twenty_four_hour)
    }

    pub(crate) fn show(&self, screen: IdleScreen) -> Result<()> {
        screen.render(&self.mpv, 255, self.settings.get().twenty_four_hour)?;

        let generation = {
            let mut state = self.state.lock().unwrap();
            state.current = Some(screen);
            state.generation += 1;
            // A fresh idle period starts on the plain backdrop and is free
            // to pick a wallpaper right away rather than waiting a full
            // rotation interval (see `State::last_wallpaper_change`).
            state.wallpaper_active = false;
            state.last_wallpaper_change = None;
            state.wallpaper_detail_label = None;
            state.generation
        };

        if let Some(interval) = screen.refresh_interval() {
            let mpv = Arc::clone(&self.mpv);
            let state = Arc::clone(&self.state);
            let operation = Arc::clone(&self.operation);
            let on_wallpaper_tick = self.on_wallpaper_tick.clone();
            let settings = self.settings.clone();
            let refresh_shutdown = Arc::clone(&self.refresh_shutdown);
            let handle = std::thread::spawn(move || loop {
                // `park_timeout` (rather than `sleep`) so
                // `shutdown_refresh_threads` can wake this thread immediately
                // via `unpark` instead of waiting out the rest of `interval`.
                std::thread::park_timeout(interval);
                if refresh_shutdown.load(Ordering::Acquire) {
                    return;
                }
                let still_current = {
                    let state = state.lock().unwrap();
                    state.generation == generation && state.current == Some(screen)
                };
                if !still_current {
                    return;
                }
                maybe_rotate_wallpaper(
                    &mpv,
                    &state,
                    &operation,
                    generation,
                    screen,
                    on_wallpaper_tick.as_ref(),
                    &settings,
                );
                // Re-check after `maybe_rotate_wallpaper`, which briefly
                // drops and re-takes the state lock around the `operation`
                // lock/`loadfile`: a real `Play`/`Stop` could have taken over
                // in that window, and this redraw must not land on top of it.
                // Held through the draw below too (not just the re-check):
                // `Player::play`/`stop` hold `operation` for their whole
                // cross-resource handoff, including `play_media`'s own
                // panscan reset before its `loadfile` -- without holding it
                // here too, a `Play` landing between the re-check and
                // `apply_zoom_to_fill` could reset panscan to 0 for real
                // video and then lose the race to this tick setting it back
                // to 1, silently zooming the now-playing video.
                let _operation = operation.lock().unwrap();
                let (still_current, on_wallpaper, detail_label) = {
                    let state = state.lock().unwrap();
                    (
                        state.generation == generation && state.current == Some(screen),
                        state.wallpaper_active,
                        state.wallpaper_detail_label.clone(),
                    )
                };
                if !still_current {
                    return;
                }
                let twenty_four_hour = settings.get().twenty_four_hour;
                let _ = if on_wallpaper {
                    // A wallpaper image is already on screen, so re-apply
                    // `panscan` on every tick too, not just at rotation: a
                    // remote `SetIdleSettings` toggling `zoom_to_fill` must
                    // take effect on the currently displayed image, the same
                    // way `twenty_four_hour` already does above, rather than
                    // waiting up to `picture_duration_secs` for the next
                    // rotation.
                    apply_zoom_to_fill(&mpv, &settings);
                    screen.render_over_wallpaper(&mpv, twenty_four_hour, detail_label.as_deref())
                } else {
                    screen.render(&mpv, 255, twenty_four_hour)
                };
            });
            let mut threads = self.refresh_threads.lock().unwrap();
            threads.retain(|h| !h.is_finished());
            threads.push(handle);
        }
        if let Some(cb) = &self.on_change {
            cb(self);
        }
        Ok(())
    }

    pub(crate) fn hide(&self) -> Result<()> {
        let hid = {
            let mut state = self.state.lock().unwrap();
            if state.current.take().is_none() {
                false
            } else {
                state.generation += 1;
                state.wallpaper_active = false;
                true
            }
        };
        if !hid {
            return Ok(());
        }
        // format="none" removes the overlay outright, rather than replacing
        // it with empty content.
        for id in [OSD_OVERLAY_BG_ID, OSD_OVERLAY_FG_ID] {
            self.mpv
                .command("osd-overlay", &[&id.to_string(), "none", ""])
                .map_err(|e| anyhow::anyhow!("osd-overlay (clear) failed: {e:?}"))?;
        }
        if let Some(cb) = &self.on_change {
            cb(self);
        }
        Ok(())
    }

    /// Test-only teardown: stops every refresh thread `show` has ever
    /// spawned and joins them. Without this, a refresh thread left running
    /// past the end of a test (nothing calls `hide`/a further `show` to
    /// change its `generation`) still wakes up on its own ~1s cadence and
    /// calls into `mpv` -- harmless while the real core just sits idle for
    /// the rest of the process, but a real hazard for a test-only teardown
    /// that is about to destroy that core out from under it (see
    /// `player.rs`'s `Player` `Drop` impl, which calls this *before* that
    /// destruction -- a captured backtrace showed exactly this thread
    /// crashing inside `mpv_command` once that destruction stopped being
    /// deferred to whenever `Arc<Mpv>`'s refcount happened to reach zero).
    /// `unpark` wakes any thread already blocked in `park_timeout`
    /// immediately rather than waiting out the rest of `interval`; the
    /// sticky flag covers the case where a thread hasn't parked yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn shutdown_refresh_threads(&self) {
        self.refresh_shutdown.store(true, Ordering::Release);
        for handle in self.refresh_threads.lock().unwrap().drain(..) {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }

    /// Spawn the background thread that watches for mpv reaching
    /// end-of-file on its own -- nothing queued next, since this server
    /// only ever loads a single file at a time -- and brings the idle
    /// screen back without needing an incoming FCast command to trigger it.
    /// Blocks on mpv's own event queue rather than polling, so it costs
    /// nothing while playback is ongoing. Returns the thread's `JoinHandle`
    /// so a test-only teardown can join it (see `player.rs`'s `Player`
    /// `Drop` impl); production never joins it; the thread runs for the
    /// server's lifetime and exits on `Event::Shutdown` at process exit.
    pub(crate) fn spawn_eof_watcher(self: &Arc<Self>) -> Option<std::thread::JoinHandle<()>> {
        let this = Arc::clone(self);
        if this
            .mpv
            .observe_property("eof-reached", Format::Flag, EOF_WATCH_ID)
            .is_err()
        {
            return None;
        }
        Some(std::thread::spawn(move || loop {
            // A negative timeout blocks until the next real event, but mpv's
            // own wakeup mechanism can also return `None` (its "no event"
            // sentinel) as a spurious wakeup with nothing queued -- looping
            // back and waiting again is the documented way to handle that,
            // not treating it as shutdown.
            match this.mpv.wait_event(-1.0) {
                Some(Ok(Event::PropertyChange {
                    change: PropertyData::Flag(true),
                    reply_userdata: EOF_WATCH_ID,
                    ..
                })) => {
                    let handled = this.on_eof.as_ref().is_some_and(|cb| cb(&this));
                    if !handled {
                        let _ = this.show(IdleScreen::Clock);
                    }
                }
                Some(Ok(Event::Shutdown)) => return,
                _ => {}
            }
        }))
    }
}

/// Called from the Clock refresh thread on every ~1s tick: rotates to a new
/// wallpaper image once `settings::IdleSettings::picture_duration_secs` has
/// elapsed since the last one (or immediately, the first time this idle
/// period ticks -- see `State::last_wallpaper_change`), leaving mpv and
/// `State` untouched otherwise. The caller re-reads `State` itself afterward
/// to decide what to draw, rather than trusting a return value here, since
/// this can also leave `wallpaper_active` at whatever it already was.
///
/// Takes the `operation` lock (see `IdleScreenController::operation`) around
/// its own `loadfile` and re-checks `generation`/`current` under that lock
/// (not just the caller's earlier, lock-free check) so a real `Play`/`Stop`
/// that started while this thread was waiting for the lock always wins --
/// this call must never clobber genuine playback that started in the
/// meantime.
fn maybe_rotate_wallpaper(
    mpv: &Mpv,
    state: &Mutex<State>,
    operation: &Mutex<()>,
    generation: u64,
    screen: IdleScreen,
    on_wallpaper_tick: Option<&OnWallpaperTick>,
    settings: &SettingsStore,
) {
    let Some(tick) = on_wallpaper_tick else {
        return;
    };
    let rotation_interval = Duration::from_secs(settings.get().picture_duration_secs as u64);
    let due = {
        let state = state.lock().unwrap();
        state
            .last_wallpaper_change
            .is_none_or(|t| t.elapsed() >= rotation_interval)
    };
    if !due {
        return;
    }
    let Some(path) = tick() else {
        return;
    };
    let Some(path_str) = path.to_str() else {
        return;
    };
    let _operation = operation.lock().unwrap();
    let still_current = {
        let state = state.lock().unwrap();
        state.generation == generation && state.current == Some(screen)
    };
    if !still_current {
        return;
    }
    // Set just before this `loadfile`: mpv's `panscan` is a persistent
    // property, not a per-`loadfile` argument, so it must be (re)applied here
    // too (the refresh thread's own tick also re-applies it live -- see
    // `apply_zoom_to_fill`'s doc comment -- but a rotation can land between
    // ticks and must not show even one frame with a stale value).
    apply_zoom_to_fill(mpv, settings);
    if mpv.command("loadfile", &[path_str, "replace"]).is_err() {
        return;
    }
    // Read once per rotation (not on every ~1s redraw tick) -- see
    // `State::wallpaper_detail_label`.
    let date_label = crate::photo_metadata::capture_date_label(&path);
    let location_label = crate::photo_metadata::location_label(&path);
    let mut state = state.lock().unwrap();
    state.wallpaper_active = true;
    state.last_wallpaper_change = Some(Instant::now());
    state.wallpaper_detail_label = combine_wallpaper_label(date_label, location_label);
}

/// Applies `settings::IdleSettings::zoom_to_fill` to mpv's own `panscan`
/// property for whatever wallpaper image is the current video frame. Called
/// both at rotation (`maybe_rotate_wallpaper`) and on every subsequent ~1s
/// redraw tick while that wallpaper stays on screen, the same way
/// `twenty_four_hour` is already re-read live on every tick: `panscan` is a
/// continuously-applied render property, not a per-`loadfile` argument, so a
/// remote `SetIdleSettings` toggling it takes effect on the currently
/// displayed image immediately, rather than only at the next rotation
/// (`picture_duration_secs` later). `panscan=1` zooms/crops the image to
/// fill the frame with no black bars; `panscan=0` is the historical
/// fit-with-bars behavior.
fn apply_zoom_to_fill(mpv: &Mpv, settings: &SettingsStore) {
    let panscan = if settings.get().zoom_to_fill { 1.0 } else { 0.0 };
    if let Err(e) = mpv.set_property("panscan", panscan) {
        warn!(error = ?e, panscan, "failed to apply zoom_to_fill's panscan to the wallpaper");
    }
}

/// Combines a wallpaper photo's capture-date and location labels into the
/// single line `render_over_wallpaper`'s `\an3`-anchored ASS block draws
/// under the clock (see `State::wallpaper_detail_label`) -- this is what
/// gets the date and location onto the same right-aligned line "for free,"
/// with no change needed to `clock_fg_ass`'s rendering or anchor. `"{date} ·
/// {location}"` when both are present; whichever one exists when only one
/// is; `None` when neither is.
fn combine_wallpaper_label(date: Option<String>, location: Option<String>) -> Option<String> {
    match (date, location) {
        (Some(date), Some(location)) => Some(format!("{date} · {location}")),
        (Some(date), None) => Some(date),
        (None, Some(location)) => Some(location),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_wallpaper_label_joins_both_with_a_middot_when_present() {
        assert_eq!(
            combine_wallpaper_label(Some("June 8, 2024".to_string()), Some("Monterey, CA".to_string())),
            Some("June 8, 2024 · Monterey, CA".to_string())
        );
    }

    #[test]
    fn combine_wallpaper_label_falls_back_to_whichever_one_is_present() {
        assert_eq!(
            combine_wallpaper_label(Some("June 8, 2024".to_string()), None),
            Some("June 8, 2024".to_string())
        );
        assert_eq!(
            combine_wallpaper_label(None, Some("Monterey, CA".to_string())),
            Some("Monterey, CA".to_string())
        );
    }

    #[test]
    fn combine_wallpaper_label_is_none_when_neither_is_present() {
        assert_eq!(combine_wallpaper_label(None, None), None);
    }

    /// Without a date label, the clock is drawn as a single ASS line -- no
    /// `\N` line break and no second, smaller `\fs` override.
    #[test]
    fn clock_fg_ass_without_a_date_label_has_no_second_line() {
        let ass = clock_fg_ass(0, true, None);
        assert!(!ass.contains("\\N"), "no line break without a date label: {ass}");
    }

    /// With a date label, it is appended as a second ASS line below the
    /// clock (`\N`), at `DATE_FONT_SIZE` (~1/3 of `CLOCK_FONT_SIZE`, the
    /// captain's ask) rather than the clock's own `CLOCK_FONT_SIZE`.
    #[test]
    fn clock_fg_ass_with_a_date_label_draws_it_smaller_on_a_second_line() {
        let ass = clock_fg_ass(0, true, Some("June 8, 2024"));
        assert!(ass.contains("\\N"), "date must start on a new ASS line: {ass}");
        assert!(
            ass.contains(&format!("\\fs{DATE_FONT_SIZE}}}June 8, 2024")),
            "date line must switch to the smaller font size: {ass}"
        );
    }

    /// 24-hour format must be exactly `HH:MM` (zero-padded, no AM/PM suffix,
    /// hour 00-23) -- `settings::IdleSettings::twenty_four_hour = true`'s
    /// contract.
    #[test]
    fn twenty_four_hour_format_is_hh_mm_with_no_suffix() {
        let text = local_time_display(true);
        let (hour, minute) = text.split_once(':').expect("HH:MM must contain a colon");
        assert_eq!(hour.len(), 2, "hour must be zero-padded to two digits");
        assert_eq!(minute.len(), 2, "minute must be zero-padded to two digits");
        let hour: u32 = hour.parse().expect("hour must be numeric");
        assert!(hour <= 23, "24-hour format's hour must be 0-23, got {hour}");
    }

    /// 12-hour format must end in an AM/PM suffix with an hour in 1-12
    /// (never 0) -- `settings::IdleSettings::twenty_four_hour = false`'s
    /// contract.
    #[test]
    fn twelve_hour_format_has_an_am_pm_suffix_and_an_hour_from_one_to_twelve() {
        let text = local_time_display(false);
        let (time, suffix) = text
            .rsplit_once(' ')
            .expect("12-hour format must have a space before AM/PM");
        assert!(
            suffix == "AM" || suffix == "PM",
            "suffix must be AM or PM, got {suffix:?}"
        );
        let (hour, _minute) = time.split_once(':').expect("H:MM must contain a colon");
        let hour: u32 = hour.parse().expect("hour must be numeric");
        assert!(
            (1..=12).contains(&hour),
            "12-hour format's hour must be 1-12, got {hour}"
        );
    }
}
