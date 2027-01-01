//! Thin wrapper around libmpv2 that maps FCast-shaped requests onto mpv
//! commands/properties, and reads back mpv state as an FCast PlaybackUpdate.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use libmpv2::events::{mpv_event_id, Event};
use libmpv2::Mpv;
use tokio::sync::watch;
use tracing::{debug, error, warn};

use crate::fcast::{
    PlayMessage, PlayTarget, PlaybackState, PlaybackUpdateMessage, QueueItemMessage,
    QueueStateMessage, RemoteCommand,
};
use crate::idle_screen::{IdleScreen, IdleScreenController, OnChange};
use crate::images::ImageStore;
use crate::jellyfin::{JellyfinSession, NowPlaying};
use crate::overlay::PlaybackOverlay;
use crate::queue::Queue;
use crate::settings::{IdleSettings, SettingsStore};
use crate::webpage::WebpageController;

/// What `upload.rs`'s `DELETE` routes need to react to an image being
/// removed -- cleaning up any play-queue entry that plays it directly, and
/// then removing the image itself -- without pulling a full `Player`/mpv
/// core into that module's own lightweight HTTP tests (see `Handles` above
/// for the same "bundle only what's needed" reasoning). `Player` is the
/// only production implementation.
pub trait ImageDeletion: Send + Sync {
    /// Delete one stored image by id, first removing any queue entry that
    /// plays it directly (see `Player::delete_image`). Returns whether `id`
    /// was a known image.
    fn delete_image(&self, id: &str) -> Result<bool>;
    /// Delete every stored image, with the same queue cleanup per image
    /// (see `Player::delete_all_images`).
    fn delete_all_images(&self) -> Result<()>;
}

pub struct Player {
    mpv: Arc<Mpv>,
    idle: Arc<IdleScreenController>,
    /// The browser engine that renders web pages (`webpage`): a second
    /// fullscreen client of the same Cage session, shown over mpv's window.
    webpage: Arc<WebpageController>,
    /// Loading spinner and start/stop fade drawn on top of whatever mpv is
    /// showing (see `overlay.rs`).
    overlay: Arc<PlaybackOverlay>,
    /// Serializes whole `play`/`stop` operations. The media path and the
    /// webpage path touch each other's state (a webpage `Play` stops mpv and
    /// raises the idle clock; a media `Play` takes the browser down and hides
    /// the clock), so without this a webpage `Play` on one FCast connection
    /// can interleave with a media `Play` on another and leave the clock
    /// painted over playing video. The asynchronous fallback in
    /// `spawn_async_event_watcher` takes it too.
    operation: Arc<Mutex<()>>,
    /// The in-flight `loadfile` submission and the server's own
    /// media-vs-web-page decision for it (`Play`s whose sender did not
    /// classify the URL); see `Routing`.
    routing: Arc<Mutex<Routing>>,
    /// The play queue: items queued after (or as) the currently playing one
    /// (`queue.rs`). `play` appends to it and either plays the new item
    /// immediately (nothing else is playing) or leaves it queued;
    /// `queue_jump_forward`/`queue_jump_backward` and the eof-triggered
    /// auto-advance (`auto_advance_queue`, wired through
    /// `IdleScreenController`'s `on_eof`) move the current position within
    /// it.
    queue: Arc<Mutex<Queue>>,
    /// Where `queue` is persisted (see `queue::default_state_path`), or
    /// `None` if no writable state directory could be resolved -- the queue
    /// then stays in-memory only for this run (logged once at startup by
    /// `Player::new`).
    state_path: Option<PathBuf>,
    /// Uploaded images and their wallpaper tag (`images.rs`), shared with the
    /// upload HTTP endpoint (`upload.rs`, via `image_store`) and the
    /// idle-screen wallpaper rotation timer (`idle_screen.rs`, via the
    /// `on_wallpaper_tick` callback built in `build`).
    images: Arc<ImageStore>,
    /// Castoff's own Jellyfin login and Session REST client
    /// (`jellyfin.rs`). `pause`/`resume`/`seek`/`set_volume` and the new
    /// `remote_command` route to it instead of mpv whenever the displayed
    /// web page's origin matches this session's logged-in server (see
    /// `JellyfinSession::controls`), so Jellyfin becomes one more
    /// controllable source through FCast's existing opcodes rather than a
    /// parallel control path.
    jellyfin: Arc<JellyfinSession>,
    /// The last *confirmed* answer (by any publisher: `queue_state()`
    /// itself, auto-advance, a reverted queue position, or a metadata-lookup
    /// republish, all via `jellyfin_queue_placeholder`) to whether the
    /// synthetic Jellyfin placeholder is showing rather than the real queue
    /// -- see `jellyfin_queue_placeholder`'s doc comment, the single writer
    /// of this flag. `queue_jump_forward`/`backward`/`to_index` go through
    /// `Player::jellyfin_placeholder_showing`, which makes its own fresh poll
    /// before deciding and only falls back to this cached value when that
    /// poll fails -- so a transient Jellyfin outage can't be misread as a
    /// confirmed "nothing playing" and let a jump act on `self.queue` while
    /// the client is still looking at the placeholder.
    jellyfin_placeholder_active: Arc<AtomicBool>,
    /// Persistent idle-screen display settings (clock format, idle-picture
    /// rotation interval) the Android app gets/sets remotely via
    /// `Opcode::RequestIdleSettings`/`SetIdleSettings` -- see `settings.rs`.
    /// Shared with `idle` (`IdleScreenController`), which reads it live on
    /// every redraw rather than needing a restart when it changes.
    settings: SettingsStore,
    /// Broadcasts the latest `PlaybackUpdate`-shaped snapshot whenever any
    /// method below changes playback state, or an async transition does (a
    /// `PlaybackRestart`, an idle-screen show/hide, or the browser fallback
    /// taking the screen -- see `IdleScreenController`'s `on_change`
    /// callback, `fall_back_to_browser` and `spawn_lifecycle_watcher`).
    /// `main.rs` gives every connected FCast sender its own subscription
    /// (`subscribe_status`) so it can push updates onto that sender's
    /// already-open socket without polling. `watch` (not `broadcast`)
    /// deliberately: subscribers only ever care about the *current* status,
    /// so coalescing rapid updates into the latest value is correct here and
    /// sidesteps `broadcast`'s slow-subscriber lag/`RecvError::Lagged`
    /// entirely.
    status_tx: watch::Sender<PlaybackUpdateMessage>,
    /// Broadcasts the latest queue snapshot whenever it changes (an item is
    /// added, playback auto-advances past one, or a client jumps
    /// forward/backward) -- the same push-on-change model `status_tx` uses
    /// for `PlaybackUpdate` (see `main.rs`'s `push_updates`).
    queue_tx: watch::Sender<QueueStateMessage>,
    /// `yt-dlp`'s program name, for `spawn_metadata_lookup`'s background
    /// title/length lookup on a newly-queued YouTube URL. A field (not read
    /// from the environment at call time) so tests can point it at a stub
    /// (see `with_browser_and_ytdlp`) without a process-wide env var racing
    /// against other tests.
    ytdlp_program: String,
    /// Test-only (see `with_browser_and_ytdlp`): forces `spawn_metadata_lookup`
    /// to run synchronously instead of on a background thread, so a
    /// metadata-lookup test never leaves a real, untracked thread alive past
    /// its own return -- see `spawn_metadata_lookup`'s doc comment and
    /// `headless_mpv`'s.
    metadata_lookup_inline: bool,
    /// The three background watcher threads' handles (the idle screen's eof
    /// watcher, `spawn_async_event_watcher`'s and
    /// `spawn_lifecycle_watcher`'s). Joined by `Player`'s test-only `Drop`
    /// impl; production never reads this (the server holds one `Player` for
    /// its whole process lifetime, so these threads simply run until
    /// process exit). Each watcher holds either the shared `mpv` handle or
    /// its own `create_client`-derived one and only returns on
    /// `Event::Shutdown`, so without joining them a test's real mpv core is
    /// never actually torn down -- see `headless_mpv`'s doc comment's
    /// second hazard.
    #[cfg_attr(not(test), allow(dead_code))]
    watcher_threads: Vec<std::thread::JoinHandle<()>>,
}

/// The handles play/queue operations need, grouped so the free functions
/// below -- used both by `Player`'s own methods and the queue auto-advance
/// callback, which runs (via `IdleScreenController`'s `on_eof`) before a
/// `Player` exists to borrow `&self` from -- don't need a long parameter
/// list.
struct Handles<'a> {
    mpv: &'a Mpv,
    /// Kept as `&Arc<...>` (not `&WebpageController`): `play_webpage` needs
    /// an owned `Arc` to hand to `jellyfin::maybe_start_login`, which moves
    /// it into a detached background thread.
    webpage: &'a Arc<WebpageController>,
    overlay: &'a PlaybackOverlay,
    idle: &'a IdleScreenController,
    routing: &'a Mutex<Routing>,
    /// Kept as `&Arc<...>` (not `&JellyfinSession`): `play_webpage` needs an
    /// owned `Arc` to hand to `jellyfin::maybe_start_login`, which moves it
    /// into a detached background thread.
    jellyfin: &'a Arc<JellyfinSession>,
    /// Kept as `&Arc<...>`: `play_webpage` needs an owned `Arc` to hand to
    /// `jellyfin::maybe_start_login`, which moves it into a detached
    /// background thread so its own brief, bounded re-lock (see that
    /// function's doc comment) can serialize against a real `Play`/`Stop`.
    operation: &'a Arc<Mutex<()>>,
    /// See `Player`'s own field of the same name; threaded through here so
    /// `auto_advance_queue`'s own `queue_state_message`/`revert_queue_position`
    /// calls update (and consult) the same flag `Player::queue_jump_forward`/
    /// `backward`/`to_index` read.
    jellyfin_placeholder_active: &'a Arc<AtomicBool>,
}

/// The play queue state `spawn_async_event_watcher`'s background thread needs
/// for the run's lifetime, bundled into one parameter (owned, since the
/// thread's closure must move them in) rather than three -- the same reason
/// `Handles` exists. `QueueContext` is the borrowed shape built from these for
/// a single resolution (`fall_back_to_browser`).
struct QueueHandles {
    queue: Arc<Mutex<Queue>>,
    state_path: Option<PathBuf>,
    queue_tx: watch::Sender<QueueStateMessage>,
}

/// One `loadfile` submitted to mpv, tracked by the playlist entry mpv created
/// for it so `spawn_async_event_watcher` can attribute mpv's
/// `FileLoaded`/`EndFile` events to the submission they belong to instead of
/// to whichever entry mpv happens to report next.
struct Load {
    /// The URL handed to mpv.
    url: String,
    /// The sender did not classify the URL, so this load is the server's own
    /// media-vs-web-page probe and may fall back to the browser if it never
    /// loads.
    probing: bool,
    /// mpv has reported `FileLoaded` for this load. Once true the URL is
    /// media: a later failure is a playback error, never a fallback.
    loaded: bool,
    /// mpv's `playlist_entry_id` for the playlist entry `loadfile` created,
    /// read back from `playlist/0/id` (see `Routing::submit`). `None` when
    /// that read failed, in which case no mpv event matches this load and it
    /// is never re-routed.
    entry_id: Option<i64>,
    /// If this load was submitted as the play queue's new current item, where
    /// to revert `Queue`'s position if it ends up never playing (see
    /// `revert_queue_position`). `None` for a load `execute_play` was not
    /// asked to track against the queue.
    queue_rollback: Option<QueueRollback>,
}

/// The queue position to restore if a load submitted as the queue's current
/// item fails before ever playing -- an unreachable URL's mpv error surfaces
/// off `Player::play`'s call stack (see `spawn_async_event_watcher`), well
/// after the position was already committed and broadcast, so undoing it
/// needs to travel with the load's own tracking rather than live on the call
/// stack that submitted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueueRollback {
    /// The queue position this load was submitted as.
    index: usize,
    /// The position to restore if the load never plays.
    previous: Option<usize>,
}

/// The queue handles plus the specific rollback for the load being resolved
/// right now -- bundles what `fall_back_to_browser` needs about the queue
/// into one parameter, borrowed from a `QueueHandles` for the duration of one
/// resolution.
struct QueueContext<'a> {
    queue: &'a Mutex<Queue>,
    state_path: Option<&'a Path>,
    queue_tx: &'a watch::Sender<QueueStateMessage>,
    rollback: Option<QueueRollback>,
}

/// What the watcher should do with an mpv error that ended the submitted
/// load.
#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    /// The load was a probe that never loaded: hand its URL to the browser
    /// engine instead.
    FallBack(String, Option<QueueRollback>),
    /// The load had already loaded, or the sender classified it as media: a
    /// genuine playback error, never re-routed.
    PlaybackError(String, Option<QueueRollback>),
}

/// The server's media-vs-web-page decision in flight: the newest `loadfile`
/// submission that mpv has not finished with.
///
/// Attribution is by mpv's own `playlist_entry_id`, never by submission
/// order. `loadfile` creates a playlist entry, whose id is read back from
/// `playlist/0/id` (see `Routing::submit`), and mpv reports that same id on
/// `MPV_EVENT_END_FILE` (and `MPV_EVENT_START_FILE`). A submission's events
/// therefore resolve only that submission: an `EndFile` for any other entry
/// -- a playlist mpv expanded into entries of its own, or a superseded load
/// -- does not match and is ignored, so it can neither clear nor consume a
/// newer attempt's probe. `FileLoaded` carries no id of its own, so it is
/// attributed through the `MPV_EVENT_START_FILE` that precedes it
/// (`last_started`).
///
/// Only the newest submission is tracked; an older one is dropped when a new
/// `loadfile` is submitted, and its later events no longer match anything.
/// Correctness does not depend on the watcher draining an event before the
/// next `Play` arrives, because no decision is ever made from position.
/// `Stop`, and a direct webpage `Play`, cancel the in-flight decision
/// (`cancel`): it is no longer fallback-eligible, but its own events still
/// resolve it.
#[derive(Default)]
struct Routing {
    current: Option<Load>,
    /// `playlist_entry_id` of the most recent `MPV_EVENT_START_FILE`, so the
    /// `MPV_EVENT_FILE_LOADED` that follows it can be attributed without an
    /// id of its own.
    last_started: Option<i64>,
}

impl Routing {
    /// Record a `loadfile` that has just been submitted to mpv, together with
    /// the `playlist_entry_id` mpv assigned it. Called under the `operation`
    /// lock, before the watcher can drain any event for it.
    fn submit(
        &mut self,
        url: &str,
        probing: bool,
        entry_id: Option<i64>,
        queue_rollback: Option<QueueRollback>,
    ) {
        self.current = Some(Load {
            url: url.to_string(),
            probing,
            loaded: false,
            entry_id,
            queue_rollback,
        });
    }

    /// mpv started a file; remember its id so the `FileLoaded` that follows
    /// can be attributed to it.
    fn start_file(&mut self, entry_id: i64) {
        self.last_started = Some(entry_id);
    }

    /// mpv opened a file; if it is the submitted load, it is media from here
    /// on.
    fn file_loaded(&mut self) {
        if let Some(load) = self.current.as_mut() {
            if load.entry_id == self.last_started {
                load.loaded = true;
            }
        }
    }

    /// The submitted load ended cleanly (end-of-file, a playlist redirect, or
    /// a later `loadfile`/`stop` superseding it): it is over and never a
    /// fallback.
    fn resolve_end(&mut self, entry_id: i64) {
        if self
            .current
            .as_ref()
            .is_some_and(|load| load.entry_id == Some(entry_id))
        {
            self.current = None;
        }
    }

    /// The submitted load ended with an error. Returns what the watcher should
    /// do, or `None` when the error belongs to no submitted load (a playlist
    /// entry mpv expanded, a superseded submission, or mpv's own idle state).
    fn resolve_error(&mut self, entry_id: i64) -> Option<Resolution> {
        if self.current.as_ref()?.entry_id != Some(entry_id) {
            return None;
        }
        let load = self.current.take()?;
        if load.probing && !load.loaded {
            Some(Resolution::FallBack(load.url, load.queue_rollback))
        } else {
            Some(Resolution::PlaybackError(load.url, load.queue_rollback))
        }
    }

    /// Cancel the in-flight decision: it is no longer fallback-eligible, but
    /// it is not dropped -- its own mpv events still resolve it (as a playback
    /// error, since `probing` is now false), and until then a newer
    /// submission simply replaces it.
    fn cancel(&mut self) {
        if let Some(load) = self.current.as_mut() {
            load.probing = false;
        }
    }
}

impl Player {
    /// Create the mpv core. No window is opened and no decoding happens until
    /// the first `play()` call: mpv's `idle` mode holds an empty, otherwise
    /// dormant window that Cage can still fullscreen, without spinning up a
    /// decode pipeline for nothing on boat power. Shows the idle screen
    /// (see `idle_screen`) immediately, since there is no playback yet.
    pub fn new() -> Result<Self> {
        // `CASTOFF_MPV_VO` is a troubleshooting/test knob: on a host where mpv
        // cannot create a GPU context at all, its `gpu` video output aborts
        // the whole server inside mpv's context probing (an mpv assertion,
        // not a castoff one). Pointing this at `null` keeps the server alive
        // there; the appliance's default stays hardware-accelerated `gpu`.
        let vo = std::env::var("CASTOFF_MPV_VO").unwrap_or_else(|_| "gpu".to_string());
        // `CASTOFF_MPV_GPU_CONTEXT` is the counterpart knob, for a machine
        // that *has* a display but no GPU (the NixOS VM): mpv's automatic
        // context probing tries its Vulkan and then X11 contexts first, and
        // merely connecting to the X display cage advertises is enough to make
        // wlroots start its lazily-spawned Xwayland. Xwayland cannot bring up
        // a screen without a GPU, so it aborts -- and takes the whole kiosk
        // session down with it (wlroots asserts while tearing down the dead
        // Xwayland surface). Pinning the context to `wayland` keeps mpv on the
        // Wayland/EGL path the appliance already uses on real hardware, where
        // mpv's own auto-detection reaches it first. Unset or empty (the
        // shipping default) leaves that auto-detection alone.
        let gpu_context = std::env::var("CASTOFF_MPV_GPU_CONTEXT").unwrap_or_default();
        // `CASTOFF_MPV_HWDEC` exists for the same GPU-less machine, one
        // layer down: `auto-safe` probes VDPAU, whose backend lookup opens
        // an X display, so *playing* anything wakes the same doomed
        // Xwayland even with the context pinned above. The VM has no
        // hardware decoder to find anyway, so it overrides this default to
        // `no` (`nix/castoff.nix`'s vmVariant).
        //
        // The shipped default is plain `auto-safe`, *not* `auto-safe,v4l2m2m-copy`.
        // Appending `v4l2m2m-copy` (the V4L2 memory-to-memory hardware-decode
        // candidate `auto-safe` never tries on its own) looked like a clean win in
        // isolation -- confirmed live on an Odroid C2, it dropped mpv's CPU use
        // ~20x decoding H.264 (see
        // `/ai/firstmate/data/castoff-odroid-c2-youtube-stutter/report.md`) -- but
        // shipping it as the default (alongside `video_format.rs`'s codec cap,
        // which is what actually steers YouTube onto H.264 and therefore onto this
        // candidate at all) wedged the *entire* server on that same real Odroid C2
        // appliance: casting an ordinary YouTube video left the loading spinner
        // frozen forever, no error, no recovery short of restarting the service.
        // `gdb`'s thread-apply-all-bt on the stuck process showed mpv's single
        // `core` thread parked inside `avcodec_send_packet` -> ffmpeg's v4l2m2m
        // decoder -> a `poll()` that never returned -- the board's `meson-vdec`
        // driver (kernel-logged as "from the staging directory, the quality is
        // unknown") simply stopped producing decoded buffers. Every mpv client
        // call serializes through that one core thread, so the hang took the
        // whole server down with it, not just that one playback. A bare CLI mpv
        // given the exact same URL and `--hwdec=v4l2m2m-copy` could *not*
        // reproduce the hang across repeated manual trials -- consistent with
        // this being the same kind of real-world flakiness independently reported
        // for Mali/lima-based Odroid boards ("video playback is not stable, with
        // many videos needing to be started multiple times until they start
        // working", `/ai/firstmate/data/castoff-castoff-odroid-c2-deploy-feasibility-nix-39/report.md`)
        // rather than a deterministic bug this module could special-case around.
        // Plain software H.264 decode has no such failure mode and is still a
        // large win over the AV1 this module's codec cap steers *away* from
        // (measured on the same board: ~117% CPU for H.264 in software, vs. the
        // ~300-350% AV1 saturated) -- so the cap stays, and the hwdec default
        // reverts to never touching this driver at all. `CASTOFF_MPV_HWDEC`
        // remains available for a board (or a future, fixed driver) known not to
        // have this problem.
        let hwdec = std::env::var("CASTOFF_MPV_HWDEC").unwrap_or_else(|_| "auto-safe".to_string());
        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", vo.as_str())?;
            if !gpu_context.is_empty() {
                init.set_property("gpu-context", gpu_context.as_str())?;
            }
            init.set_property("fullscreen", "yes")?;
            init.set_property("force-window", "yes")?;
            init.set_property("idle", "yes")?;
            init.set_property("keep-open", "yes")?;
            // Prefer hardware decode when available: much lower CPU/power draw
            // than software decode for the long, mostly-static playback runs
            // this box is built for.
            init.set_property("hwdec", hwdec.as_str())?;
            init.set_property("input-default-bindings", "no")?;
            init.set_property("input-vo-keyboard", "no")?;
            init.set_property("osc", "no")?;
            // mpv's own default is 5 seconds (verified against the pinned
            // 0.41.0: `--list-options` shows `--image-display-duration`
            // "Double (0 to inf) (default: 5)"), after which mpv reaches
            // end-of-file on its own -- which would trigger this server's
            // queue auto-advance (`player.rs`'s `auto_advance_queue`, wired
            // through the idle-screen eof watcher) exactly as if the sender
            // had queued something after it. An image queue item must
            // instead sit indefinitely until the queue is explicitly
            // advanced, the same way a web page does -- so every image (both
            // a queued one and an idle-screen wallpaper, `idle_screen.rs`)
            // is held up forever unless something else supersedes it.
            // Confirmed empirically (`mpv --image-display-duration=inf`
            // never reaches EOF/exits on a still image under `--keep-open`)
            // rather than assumed; harmless for genuine video, since mpv
            // only consults this property when it has detected the input as
            // a single still image.
            init.set_property("image-display-duration", "inf")?;
            // Print mpv's own warning/error log lines to the server's stderr
            // (journald/console on the appliance). libmpv defaults to
            // `terminal=no`, so without this a failed asynchronous load --
            // e.g. `[ffmpeg] https: HTTP error 403 Forbidden` from a YouTube
            // stream URL yt-dlp resolved, or a `ytdl_hook`/`yt-dlp`
            // resolution failure -- was only visible to mpv's internal log
            // and never reached the console, leaving a silent black screen.
            // `all=warn` keeps this to actionable lines rather than
            // info-level chatter on every load.
            init.set_property("terminal", "yes")?;
            init.set_property("msg-level", "all=warn")?;
            // `terminal=yes` alone also claims mpv's *input*-terminal
            // subsystem (`--input-terminal`, C-side `consolecontrols`,
            // defaults to `true`: confirmed in the pinned mpv's
            // `options/options.c`), which installs mpv's own SIGINT/SIGQUIT/
            // SIGTERM handlers (`terminal_setup_getch` in
            // `osdep/terminal-unix.c`) that intercept the signal into an
            // async `quit 4` *command* on a background thread, instead of
            // the OS's normal "terminate the process" default action. This
            // server is a child of cage (`nix/castoff.nix`'s `cage-tty1`
            // unit), which inherits mpv's would-be controlling terminal
            // (`/dev/tty1`) and so is just as able to claim it as any real
            // terminal mpv is run from. Production never drives mpv through
            // its own `quit` command on shutdown -- only the test-only
            // `Player::Drop` (see this file's `headless_mpv` doc comment)
            // has ever exercised that path, with the real core-teardown/
            // thread-join hazards documented there -- so letting mpv's own
            // handler substitute for the OS's immediate kill on a real
            // `SIGTERM` risked the server (and so `cage`, which blocks on
            // reaping it) hanging past systemd's `TimeoutStopSec` on every
            // appliance restart/deploy, confirmed as the root cause of
            // `cage-tty1.service` needing a `SIGKILL` and never coming back
            // up after a `comin`-triggered `nixos-rebuild switch`. Disabling
            // just this half keeps `terminal=yes`'s actually-wanted effect
            // (mpv's warn/error lines still reach stderr) while restoring
            // the OS's normal, fast SIGTERM handling.
            init.set_property("input-terminal", "no")?;
            Ok(())
        })
        .map_err(|e| anyhow::anyhow!("failed to initialize mpv: {e:?}"))?;
        let mpv = Arc::new(mpv);
        let player = Self::from_mpv(mpv)?;
        player.show_idle_screen(IdleScreen::Clock)?;
        Ok(player)
    }

    fn from_mpv(mpv: Arc<Mpv>) -> Result<Self> {
        let state_path = crate::queue::default_state_path();
        if state_path.is_none() {
            warn!(
                "could not resolve a queue state directory (checked CASTOFF_STATE_DIR, \
                 STATE_DIRECTORY, XDG_STATE_HOME, HOME); the play queue will not survive a \
                 restart this run"
            );
        }
        Self::build(
            mpv,
            Arc::new(WebpageController::from_env()),
            state_path,
            Arc::new(ImageStore::from_env()),
            Arc::new(JellyfinSession::from_env()),
            crate::metadata::ytdlp_program(),
            false,
            crate::settings::default_state_path(),
        )
    }

    /// `from_mpv` with a caller-supplied browser program, so tests can drive
    /// the server's real process orchestration (spawn, supersede, terminate,
    /// spontaneous exit) without a compositor or a real engine -- the engine
    /// itself is covered end-to-end by `server/tests/webpage_display.rs`. No
    /// queue persistence (`state_path: None`): most tests don't care about it
    /// and every test in this one process would otherwise share (and
    /// clobber) the same default state file. `with_browser_and_state` is for
    /// the tests that do care.
    #[cfg(test)]
    fn with_browser(mpv: Arc<Mpv>, program: &str) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(program)),
            None,
            Arc::new(ImageStore::ephemeral_for_test()),
            Arc::new(JellyfinSession::ephemeral_for_test()),
            crate::metadata::ytdlp_program(),
            false,
            None,
        )
    }

    /// `with_browser`, but with queue persistence pointed at `state_path` --
    /// for tests exercising the queue surviving a simulated restart.
    #[cfg(test)]
    fn with_browser_and_state(mpv: Arc<Mpv>, program: &str, state_path: PathBuf) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(program)),
            Some(state_path),
            Arc::new(ImageStore::ephemeral_for_test()),
            Arc::new(JellyfinSession::ephemeral_for_test()),
            crate::metadata::ytdlp_program(),
            false,
            None,
        )
    }

    /// `with_browser`, but with `yt-dlp` also pointed at a caller-supplied
    /// stub -- for tests exercising `spawn_metadata_lookup` without a real
    /// `yt-dlp`/network round-trip. Runs the lookup inline (see
    /// `spawn_metadata_lookup`'s doc comment) rather than on a background
    /// thread, so these tests never leave one racing a later test's real
    /// headless mpv core.
    #[cfg(test)]
    fn with_browser_and_ytdlp(
        mpv: Arc<Mpv>,
        browser_program: &str,
        ytdlp_program: &str,
    ) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(browser_program)),
            None,
            Arc::new(ImageStore::ephemeral_for_test()),
            Arc::new(JellyfinSession::ephemeral_for_test()),
            ytdlp_program.to_string(),
            true,
            None,
        )
    }

    /// `with_browser`, but with a caller-supplied `JellyfinSession` -- for
    /// tests exercising FCast-to-Jellyfin routing (`pause`/`resume`/`seek`/
    /// `set_volume`/`remote_command`/`status`/`queue_state` all consult it
    /// when the displayed page's origin matches its login).
    #[cfg(test)]
    fn with_browser_and_jellyfin(
        mpv: Arc<Mpv>,
        program: &str,
        jellyfin: Arc<JellyfinSession>,
    ) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(program)),
            None,
            Arc::new(ImageStore::ephemeral_for_test()),
            jellyfin,
            crate::metadata::ytdlp_program(),
            false,
            None,
        )
    }

    /// `with_browser_and_jellyfin` plus `with_browser_and_ytdlp`'s stub
    /// `yt-dlp`/inline lookup -- for tests exercising the YouTube metadata
    /// lookup's own queue republish (`run_metadata_lookup`) while a Jellyfin
    /// page is displayed.
    #[cfg(test)]
    fn with_browser_jellyfin_and_ytdlp(
        mpv: Arc<Mpv>,
        browser_program: &str,
        jellyfin: Arc<JellyfinSession>,
        ytdlp_program: &str,
    ) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(browser_program)),
            None,
            Arc::new(ImageStore::ephemeral_for_test()),
            jellyfin,
            ytdlp_program.to_string(),
            true,
            None,
        )
    }

    /// `with_browser`, but with idle-settings persistence pointed at
    /// `settings_path` -- for tests exercising idle settings surviving a
    /// simulated restart (the `settings.rs` counterpart to
    /// `with_browser_and_state`'s queue persistence).
    #[cfg(test)]
    fn with_browser_and_settings_path(
        mpv: Arc<Mpv>,
        program: &str,
        settings_path: PathBuf,
    ) -> Result<Self> {
        Self::build(
            mpv,
            Arc::new(WebpageController::with_program(program)),
            None,
            Arc::new(ImageStore::ephemeral_for_test()),
            Arc::new(JellyfinSession::ephemeral_for_test()),
            crate::metadata::ytdlp_program(),
            false,
            Some(settings_path),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        mpv: Arc<Mpv>,
        webpage: Arc<WebpageController>,
        state_path: Option<PathBuf>,
        images: Arc<ImageStore>,
        jellyfin: Arc<JellyfinSession>,
        ytdlp_program: String,
        metadata_lookup_inline: bool,
        settings_path: Option<PathBuf>,
    ) -> Result<Self> {
        let (status_tx, _status_rx) =
            watch::channel(snapshot_status(&mpv, &webpage, false));
        let queue = Arc::new(Mutex::new(Queue::load(state_path.as_deref())));
        let (queue_tx, _queue_rx) = watch::channel(queue.lock().unwrap().to_state_message());
        let settings = SettingsStore::load(settings_path);
        // Fires whenever `IdleScreenController` shows/hides a screen (idle <->
        // active transitions the `Player` methods below don't themselves
        // cover, e.g. the eof-watcher bringing the clock back on a natural
        // end-of-file with nothing queued next, or a Stop/`play_webpage`
        // re-asserting it). Kept as a generic callback so `idle_screen.rs`
        // doesn't need to know about FCast message types. Takes `&self`
        // (rather than capturing an `Arc<IdleScreenController>`) for the same
        // reason `on_eof` does: this closure is built and threaded into
        // `IdleScreenController::new` below, before that controller exists.
        let on_change: OnChange = {
            let status_tx = status_tx.clone();
            let mpv = Arc::clone(&mpv);
            let webpage = Arc::clone(&webpage);
            Arc::new(move |idle: &IdleScreenController| {
                let _ = status_tx.send_replace(snapshot_status(
                    &mpv,
                    &webpage,
                    idle.is_wallpaper_active(),
                ));
            })
        };
        let overlay = Arc::new(PlaybackOverlay::new(Arc::clone(&mpv)));
        let operation = Arc::new(Mutex::new(()));
        let routing = Arc::new(Mutex::new(Routing::default()));
        let jellyfin_placeholder_active = Arc::new(AtomicBool::new(false));
        // Picks the next idle-screen wallpaper image (`idle_screen.rs`'s
        // rotation timer calls this on its own cadence); `None` when nothing
        // is tagged, in which case the timer leaves the plain background
        // alone. Kept as a generic callback (like `on_eof`) so
        // `idle_screen.rs` doesn't need to know about `ImageStore`.
        let on_wallpaper_tick: crate::idle_screen::OnWallpaperTick = {
            let images = Arc::clone(&images);
            Arc::new(move || images.pick_next_wallpaper())
        };
        // Tries to advance the play queue instead of letting the eof watcher
        // show the idle screen; built here (not as a `Player` method) because
        // it has to be threaded into `IdleScreenController::new` below,
        // before a `Player` exists to borrow `&self` from. Takes `idle` as a
        // parameter at call time (from the eof watcher, which already holds
        // it) rather than capturing it, for the same reason -- see
        // `auto_advance_queue`.
        let on_eof: crate::idle_screen::OnEof = {
            let mpv = Arc::clone(&mpv);
            let webpage = Arc::clone(&webpage);
            let overlay = Arc::clone(&overlay);
            let routing = Arc::clone(&routing);
            let operation = Arc::clone(&operation);
            let queue = Arc::clone(&queue);
            let jellyfin = Arc::clone(&jellyfin);
            let jellyfin_placeholder_active = Arc::clone(&jellyfin_placeholder_active);
            let status_tx = status_tx.clone();
            let queue_tx = queue_tx.clone();
            let state_path = state_path.clone();
            Arc::new(move |idle: &IdleScreenController| {
                let handles = Handles {
                    mpv: &mpv,
                    webpage: &webpage,
                    overlay: &overlay,
                    idle,
                    routing: &routing,
                    jellyfin: &jellyfin,
                    operation: &operation,
                    jellyfin_placeholder_active: &jellyfin_placeholder_active,
                };
                auto_advance_queue(
                    &handles,
                    &operation,
                    &queue,
                    state_path.as_deref(),
                    &status_tx,
                    &queue_tx,
                )
            })
        };
        let idle = Arc::new(IdleScreenController::new(
            Arc::clone(&mpv),
            Arc::clone(&operation),
            Some(on_change),
            Some(on_eof),
            Some(on_wallpaper_tick),
            settings.clone(),
        ));
        let eof_watcher = idle.spawn_eof_watcher();
        let async_watcher = spawn_async_event_watcher(
            &mpv,
            Arc::clone(&idle),
            Arc::clone(&webpage),
            Arc::clone(&jellyfin),
            Arc::clone(&routing),
            Arc::clone(&operation),
            Arc::clone(&jellyfin_placeholder_active),
            status_tx.clone(),
            QueueHandles {
                queue: Arc::clone(&queue),
                state_path: state_path.clone(),
                queue_tx: queue_tx.clone(),
            },
        )?;
        let lifecycle_watcher = spawn_lifecycle_watcher(
            Arc::clone(&mpv),
            Arc::clone(&idle),
            Arc::clone(&overlay),
            Arc::clone(&webpage),
            status_tx.clone(),
        )?;
        let watcher_threads = eof_watcher
            .into_iter()
            .chain([async_watcher, lifecycle_watcher])
            .collect();
        Ok(Self {
            mpv,
            idle,
            overlay,
            webpage,
            operation,
            routing,
            queue,
            state_path,
            images,
            jellyfin,
            jellyfin_placeholder_active,
            settings,
            status_tx,
            queue_tx,
            ytdlp_program,
            metadata_lookup_inline,
            watcher_threads,
        })
    }

    /// Subscribe to this player's playback-state-changed broadcast. Every
    /// connected FCast sender (`main.rs`) gets its own receiver so it can push
    /// unprompted `PlaybackUpdate` frames onto its own already-open socket.
    pub fn subscribe_status(&self) -> watch::Receiver<PlaybackUpdateMessage> {
        self.status_tx.subscribe()
    }

    /// Recompute and broadcast the current status to every subscriber. Called
    /// after every state-changing command (`play`/`pause`/`resume`/`stop`/
    /// `seek`/`set_speed`) succeeds; async transitions (`PlaybackRestart`, an
    /// idle-screen show/hide, the browser fallback) publish through their own
    /// paths instead (see `build`'s `on_change`, `fall_back_to_browser` and
    /// `handle_lifecycle_event`).
    fn publish_status(&self) {
        let _ = self.status_tx.send_replace(self.status());
    }

    /// Subscribe to this player's queue-changed broadcast. Every connected
    /// FCast sender (`main.rs`) gets its own receiver so it can push
    /// unprompted `QueueState` frames onto its own already-open socket.
    pub fn subscribe_queue(&self) -> watch::Receiver<QueueStateMessage> {
        self.queue_tx.subscribe()
    }

    /// The current queue as the wire shape sent to FCast senders: castoff's
    /// own persisted play queue normally, or -- while a Jellyfin page this
    /// session is logged into is displayed and has something playing -- one
    /// synthetic entry reflecting *that* session's now-playing item instead.
    ///
    /// Deliberately not a mirrored per-item queue: Jellyfin's session has
    /// its own separate playlist that castoff does not control and that can
    /// change for reasons having nothing to do with castoff (e.g. someone
    /// picks something else from their phone's Jellyfin app), so splicing it
    /// into castoff's own queue would make `QueueJumpToIndex` etc. promise
    /// something that doesn't work -- see the `castoff-jellyfin-integration-ux`
    /// report §3. The one entry's `title`/`duration_secs` are simply
    /// refreshed on every poll, the same "resolve asynchronously, leave
    /// absent on failure" contract `metadata.rs`'s YouTube title lookup
    /// already uses.
    pub fn queue_state(&self) -> QueueStateMessage {
        queue_state_message(
            &self.queue,
            &self.webpage,
            &self.jellyfin,
            &self.jellyfin_placeholder_active,
        )
    }

    /// Recompute and broadcast the current queue to every subscriber. Called
    /// after every queue mutation (`play` enqueueing/starting an item, a
    /// jump, or the eof-triggered auto-advance).
    fn publish_queue_state(&self) {
        let _ = self.queue_tx.send_replace(self.queue_state());
    }

    /// Persist the queue to `self.state_path` (a no-op if that couldn't be
    /// resolved at startup -- see `queue::default_state_path`).
    fn persist_queue(&self) {
        self.queue.lock().unwrap().save(self.state_path.as_deref());
    }

    /// The handles the free play/queue functions below need, borrowed from
    /// this player's own fields (see `Handles`).
    fn handles(&self) -> Handles<'_> {
        Handles {
            mpv: &self.mpv,
            webpage: &self.webpage,
            overlay: &self.overlay,
            idle: &self.idle,
            routing: &self.routing,
            jellyfin: &self.jellyfin,
            operation: &self.operation,
            jellyfin_placeholder_active: &self.jellyfin_placeholder_active,
        }
    }

    /// Whether nothing is genuinely playing right now, in the sense that
    /// matters for queueing: `play` uses this to decide whether a `Play`
    /// should start immediately (and become the queue's current item) or
    /// only be enqueued behind whatever is already playing.
    ///
    /// A displayed web page always counts as playing. Otherwise, a load
    /// still *loading* (the spinner is up, nothing has reached
    /// `PlaybackRestart` yet -- see `overlay.rs`'s `is_restarted`) counts as
    /// idle, same as the idle clock itself: nothing has committed to playing
    /// anything yet, so a fresh `Play` here supersedes the in-flight load
    /// exactly as it always has (mpv's own `loadfile ... replace`, and the
    /// rapid-re-Play spinner/routing behavior `player.rs`'s tests cover)
    /// rather than queueing behind it. Deliberately checks `is_restarted`,
    /// not `overlay.is_active()`: `is_active()` also covers `reveal`'s
    /// ~400ms cosmetic fade-out *after* `PlaybackRestart` already confirmed
    /// genuine playback, and a `Play` arriving during that fade must queue,
    /// not interrupt.
    fn is_idle(&self) -> bool {
        !self.webpage.is_active()
            && (self.idle.current().is_some()
                || (self.overlay.is_active() && !self.overlay.is_restarted()))
    }

    /// Move to the next/previous queue item (see `queue::Queue::jump_forward`/
    /// `jump_backward`) and, if one exists, play it -- what the Android
    /// task's Next/Previous buttons call (`Opcode::QueueJumpForward`/
    /// `QueueJumpBackward` in `main.rs`). A no-op, not an error, when already
    /// at either edge of the queue, and likewise whenever the synthetic
    /// Jellyfin placeholder `queue_state()` reports is currently in play: a
    /// jump against `self.queue` here would silently play whatever unrelated
    /// item that index holds instead of the item the client was just shown.
    /// Gated on `jellyfin_placeholder_showing`, which refreshes the decision
    /// with a fresh poll immediately before reading it rather than trusting
    /// `self.jellyfin_placeholder_active` as last written by some unrelated,
    /// possibly long-past `queue_state_message` call (e.g. the last
    /// `Play`/`RequestQueue`) -- that flag alone can go stale if the Jellyfin
    /// tab's own session starts (or stops) playing something with no queue
    /// mutation in between. See `jellyfin_queue_placeholder`'s own doc
    /// comment for why a *failed* fresh poll falls back to the cached flag
    /// instead of being treated as a confirmed "nothing playing".
    /// Deliberately *not* gated on
    /// the page merely being Jellyfin's (`jellyfin_controls_active_page()`)
    /// -- while that session has nothing playing yet (e.g. still browsing
    /// its library), `queue_state()` falls through to the real queue too, so
    /// a jump here must act on it rather than silently no-op.
    pub fn queue_jump_forward(&self) -> Result<()> {
        if self.jellyfin_placeholder_showing() {
            return Ok(());
        }
        let _operation = self.operation.lock().unwrap();
        let mut queue = self.queue.lock().unwrap();
        let previous = queue.position();
        let item = queue.jump_forward().cloned();
        drop(queue);
        self.play_jumped_item(item, previous)
    }

    /// See `queue_jump_forward`.
    pub fn queue_jump_backward(&self) -> Result<()> {
        if self.jellyfin_placeholder_showing() {
            return Ok(());
        }
        let _operation = self.operation.lock().unwrap();
        let mut queue = self.queue.lock().unwrap();
        let previous = queue.position();
        let item = queue.jump_backward().cloned();
        drop(queue);
        self.play_jumped_item(item, previous)
    }

    /// Jump straight to an arbitrary queue index (see `queue::Queue::jump_to`)
    /// and, if that index is in range, play it -- what the Android task's
    /// tappable queue list calls (`Opcode::QueueJumpToIndex` in `main.rs`).
    /// Same shape and rollback-on-failed-load contract as `queue_jump_forward`/
    /// `queue_jump_backward`, including a no-op (not an error) for an
    /// out-of-range index, or while the synthetic Jellyfin placeholder is
    /// shown instead of the real queue (see `queue_jump_forward`).
    pub fn queue_jump_to_index(&self, index: usize) -> Result<()> {
        if self.jellyfin_placeholder_showing() {
            return Ok(());
        }
        let _operation = self.operation.lock().unwrap();
        let mut queue = self.queue.lock().unwrap();
        let previous = queue.position();
        let item = queue.jump_to(index).cloned();
        drop(queue);
        self.play_jumped_item(item, previous)
    }

    /// Fresh (not blindly cached) check for whether the synthetic Jellyfin
    /// placeholder is what `queue_state()` would report right now -- see
    /// `queue_jump_forward`'s doc comment for why the jump opcodes must not
    /// trust `self.jellyfin_placeholder_active` without first refreshing it.
    ///
    /// Goes through the exact same `jellyfin_queue_placeholder` function
    /// `queue_state_message` itself calls, rather than keeping a second,
    /// separately-written copy of the same decision: that function is the
    /// single writer of `self.jellyfin_placeholder_active`, with its own doc
    /// comment explaining why a failed poll leaves the flag untouched
    /// instead of being read as a confirmed "nothing is playing" -- having
    /// two independent writers with different error semantics on one shared
    /// flag is exactly what let the flag and this guard's decision disagree
    /// before.
    fn jellyfin_placeholder_showing(&self) -> bool {
        jellyfin_queue_placeholder(&self.webpage, &self.jellyfin, &self.jellyfin_placeholder_active)
            .is_some()
    }

    /// Empty the play queue (see `queue::Queue::clear`) -- what the Android
    /// task's "clear queue" button calls (`Opcode::ClearQueue` in `main.rs`).
    /// Always stops playback first -- same visible effect as `Opcode::Stop`
    /// -- since clearing leaves nothing in the queue left to be "current".
    /// `is_idle()` is deliberately permissive about a still-loading item (it
    /// exists so `play()` can let a fresh `Play` interrupt an in-flight
    /// load), which would wrongly treat a load already claimed as the
    /// queue's current position as nothing-to-stop; `stop_locked()` already
    /// has its own `already_idle` check to avoid blinking the idle clock
    /// when genuinely idle, so it's safe to call unconditionally here. Then
    /// persist and publish the (now empty) queue, the same push-on-change
    /// model every other queue mutation uses.
    pub fn queue_clear(&self) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.stop_locked()?;
        self.queue.lock().unwrap().clear();
        self.persist_queue();
        self.publish_queue_state();
        Ok(())
    }

    /// Shared tail of `queue_jump_forward`/`queue_jump_backward`: publish the
    /// queue's new position and, if a jump actually moved somewhere, play it.
    /// Called with `self.operation` already held. `previous` is the position
    /// the jump moved away from, so a load that fails without ever playing
    /// can be rolled back to it (see `revert_queue_position`) instead of
    /// leaving every client (and the persisted queue) reporting a failed
    /// item as the current one.
    fn play_jumped_item(&self, item: Option<PlayMessage>, previous: Option<usize>) -> Result<()> {
        let Some(item) = item else {
            return Ok(());
        };
        let index = self.queue.lock().unwrap().position();
        self.persist_queue();
        self.publish_queue_state();
        let rollback = index.map(|index| QueueRollback { index, previous });
        let result = execute_play(&self.handles(), &item, rollback);
        if result.is_err() {
            revert_queue_position(
                &self.queue,
                self.state_path.as_deref(),
                &self.queue_tx,
                &self.webpage,
                &self.jellyfin,
                &self.jellyfin_placeholder_active,
                rollback,
            );
        }
        if result.is_ok() {
            self.publish_status();
        }
        result
    }

    /// Show `screen` (currently only `IdleScreen::Clock`) until the next
    /// `hide_idle_screen`/`show_idle_screen` call.
    pub fn show_idle_screen(&self, screen: IdleScreen) -> Result<()> {
        self.idle.show(screen)
    }

    /// Clear whatever idle screen is currently shown, if any. Not called by
    /// the server itself outside of tests any more: `play_media` (a free
    /// function since the play queue was added) hides the idle screen via
    /// its own `Handles` directly. Kept as a `Player` method for tests that
    /// drive idle-screen state without a full `Play`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn hide_idle_screen(&self) -> Result<()> {
        self.idle.hide()
    }

    /// The idle screen currently shown, or `None` while actively playing.
    /// Not read anywhere in the server itself today; exists so tests can
    /// observe idle-screen state without inferring it from mpv properties.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn idle_screen(&self) -> Option<IdleScreen> {
        self.idle.current()
    }

    /// The currently-rotated idle-screen wallpaper's combined capture-date/
    /// location label (see
    /// `idle_screen::IdleScreenController::wallpaper_detail_label`), or
    /// `None` while no wallpaper photo is showing or it had neither a
    /// plausible EXIF capture date nor a resolvable GPS location.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn wallpaper_detail_label(&self) -> Option<String> {
        self.idle.wallpaper_detail_label()
    }

    /// Whether a web page is currently displayed by the browser engine.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn webpage_active(&self) -> bool {
        self.webpage.is_active()
    }

    /// Whether the loading spinner is currently up. Not read by the server
    /// itself; exists so tests can observe loading state directly.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn loading_overlay_active(&self) -> bool {
        self.overlay.is_active()
    }

    /// Queue `msg` and, if nothing is currently playing or loading, play it
    /// immediately (it then becomes the queue's current item); otherwise it
    /// is only appended, to be reached by auto-advance or an explicit jump
    /// later (`queue_jump_forward`/`queue_jump_backward`) -- see docs/DEVELOPMENT.md's
    /// "Queueing (private extension)". `msg` is validated up front either
    /// way, so an invalid `Play` (e.g. inline `content` with no `url`) is
    /// rejected synchronously rather than silently queued to fail later.
    pub fn play(&self, msg: &PlayMessage) -> Result<()> {
        // Hold the operation lock for the whole cross-resource handoff (see
        // the field's doc comment). The guard is released on every return
        // path, including errors.
        let _operation = self.operation.lock().unwrap();
        validate_play_message(msg)?;

        let should_play_now = self.is_idle();
        // Resolved synchronously (no lookup needed) when `msg.url` is a
        // `file://` path into this server's own `ImageStore` -- an uploaded
        // image queued as a playable item, not just tagged wallpaper (see
        // `ImageStore::thumbnail_path_for_file_url`'s doc comment). `None`
        // for anything else, including a YouTube URL, whose thumbnail (if
        // any) only resolves later via `spawn_metadata_lookup`.
        let thumbnail = msg
            .url
            .as_deref()
            .and_then(|url| self.images.thumbnail_path_for_file_url(url));
        let mut rollback = None;
        let index;
        let id;
        {
            let mut queue = self.queue.lock().unwrap();
            (index, id) = queue.push(msg.clone(), thumbnail);
            if should_play_now {
                rollback = Some(QueueRollback {
                    index,
                    previous: queue.position(),
                });
                queue.set_position(Some(index));
            }
        }
        self.persist_queue();
        self.publish_queue_state();
        spawn_metadata_lookup(
            msg,
            index,
            id,
            &self.ytdlp_program,
            &self.queue,
            self.state_path.as_deref(),
            &self.queue_tx,
            &self.webpage,
            &self.jellyfin,
            &self.jellyfin_placeholder_active,
            self.metadata_lookup_inline,
        );

        let result = if should_play_now {
            execute_play(&self.handles(), msg, rollback)
        } else {
            Ok(())
        };
        if result.is_err() {
            revert_queue_position(
                &self.queue,
                self.state_path.as_deref(),
                &self.queue_tx,
                &self.webpage,
                &self.jellyfin,
                &self.jellyfin_placeholder_active,
                rollback,
            );
        }
        // Publish on every path (media or web page, played now or only
        // queued). A media load may still report `Idle` at this instant --
        // mpv resolves `idle-active` off this call stack (see docs/DEVELOPMENT.md's
        // FCast notes) -- but the async `PlaybackRestart`/idle-screen paths publish
        // the later `Playing`; a web-page `Play` is `Playing` here already.
        if result.is_ok() {
            self.publish_status();
        }
        result
    }

    /// Whether the page currently displayed by the browser engine is a
    /// Jellyfin server `self.jellyfin` is logged into -- the condition that
    /// routes `pause`/`resume`/`seek`/`set_volume`/`remote_command` to it
    /// instead of mpv (see `jellyfin.rs`'s `JellyfinSession::controls`).
    fn jellyfin_controls_active_page(&self) -> bool {
        self.webpage
            .active_url()
            .is_some_and(|url| self.jellyfin.controls(&url))
    }

    pub fn pause(&self) -> Result<()> {
        if self.jellyfin_controls_active_page() {
            self.jellyfin.pause()?;
        } else {
            self.mpv
                .set_property("pause", true)
                .map_err(|e| anyhow::anyhow!("pause failed: {e:?}"))?;
        }
        self.publish_status();
        Ok(())
    }

    pub fn resume(&self) -> Result<()> {
        if self.jellyfin_controls_active_page() {
            self.jellyfin.resume()?;
        } else {
            self.mpv
                .set_property("pause", false)
                .map_err(|e| anyhow::anyhow!("resume failed: {e:?}"))?;
        }
        self.publish_status();
        Ok(())
    }

    /// Send a directional/select remote-navigation command (castoff's own
    /// FCast `Opcode::RemoteCommand`) to the displayed Jellyfin page, if any
    /// -- see docs/DEVELOPMENT.md's Jellyfin section. Errors (rather than silently
    /// no-opping) when no Jellyfin page is on screen: unlike
    /// `pause`/`resume`/`seek`, there is no mpv equivalent to harmlessly
    /// fall back to.
    pub fn remote_command(&self, command: RemoteCommand) -> Result<()> {
        if !self.jellyfin_controls_active_page() {
            anyhow::bail!(
                "no displayed Jellyfin page to send a remote-navigation command to"
            );
        }
        self.jellyfin.remote_command(command)?;
        self.publish_status();
        Ok(())
    }

    /// Stop playback and return to mpv's idle state (no decode pipeline
    /// running), fading the old video out and the idle clock in rather than
    /// cutting straight to it, and taking a displayed web page down too
    /// (waiting for the engine to be gone) so the screen really is the
    /// server's again when this returns. A Stop while already idle and not
    /// loading is a no-op transition (just re-asserts the clock), so it
    /// doesn't blink the screen.
    ///
    /// "Already idle" is signalled by the idle clock being on screen, not by
    /// mpv's `idle-active`: with `keep-open=yes` (see `new()`) a clip that
    /// reached end-of-file on its own is not `idle-active` -- mpv stays paused
    /// on the last frame -- even though the eof watcher has already brought
    /// the clock back. Keying off `idle-active` there would conceal the
    /// visible clock to black and fade it straight back in: an ~800ms blink
    /// for a Stop that changes nothing. `fade_in_idle_clock` also cannot be
    /// used while the clock is already shown -- its `render_at` contract
    /// forbids running alongside `show`'s refresh thread -- so taking the
    /// no-op branch here is what keeps that path structurally out of reach.
    pub fn stop(&self) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.stop_locked()
    }

    /// `stop`'s body, for callers (`queue_clear`) that already hold
    /// `self.operation` and would deadlock re-acquiring it through `stop`
    /// itself.
    fn stop_locked(&self) -> Result<()> {
        // A `Play` still being decided is over too: without this, an error
        // arriving for it right after a `Stop` would open the browser on a
        // cast the sender already stopped. The entries are cancelled, not
        // dropped -- see `Routing::cancel`.
        self.routing.lock().unwrap().cancel();
        self.webpage.hide();
        let clock_showing = self.idle.current().is_some();
        let was_loading = self.overlay.is_active();
        let already_idle = clock_showing && !was_loading;
        if !already_idle && !was_loading {
            if let Err(e) = self.overlay.conceal() {
                let _ = abort_loading_to_idle(&self.handles());
                return Err(e);
            }
        }
        if let Err(e) = self.mpv.command("stop", &[]) {
            let _ = abort_loading_to_idle(&self.handles());
            return Err(anyhow::anyhow!("stop failed: {e:?}"));
        }
        let result = if already_idle {
            self.show_idle_screen(IdleScreen::Clock)
        } else {
            fade_in_idle_clock(&self.handles())
        };
        // Both branches already publish via `IdleScreenController`'s
        // `on_change` callback (`show_idle_screen`/`fade_in_idle_clock` end by
        // showing the clock), but publish explicitly too so `stop` doesn't
        // rely on that indirection to notify subscribers.
        if result.is_ok() {
            self.publish_status();
        }
        result
    }

    pub fn seek(&self, time: f64) -> Result<()> {
        if self.jellyfin_controls_active_page() {
            self.jellyfin.seek(time)?;
        } else {
            self.mpv
                .command("seek", &[&time.to_string(), "absolute"])
                .map_err(|e| anyhow::anyhow!("seek failed: {e:?}"))?;
        }
        self.publish_status();
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) -> Result<()> {
        if self.jellyfin_controls_active_page() {
            return self.jellyfin.set_volume(volume);
        }
        self.mpv
            .set_property("volume", to_mpv_volume(volume))
            .map_err(|e| anyhow::anyhow!("set_volume failed: {e:?}"))
    }

    pub fn set_speed(&self, speed: f64) -> Result<()> {
        self.mpv
            .set_property("speed", speed)
            .map_err(|e| anyhow::anyhow!("set_speed failed: {e:?}"))?;
        self.publish_status();
        Ok(())
    }

    /// Snapshot current playback state as an FCast PlaybackUpdate: mpv's own
    /// state normally, or -- while a Jellyfin page this session is logged
    /// into is displayed -- that session's real now-playing position and
    /// duration instead (mpv itself is only carrying the idle clock *behind*
    /// the browser engine's window, same as for any other web page; see
    /// `snapshot_status`). A Jellyfin poll failure (e.g. the tab hasn't
    /// registered a session yet) falls back to the plain webpage snapshot
    /// rather than erroring a status request.
    pub fn status(&self) -> PlaybackUpdateMessage {
        let base = snapshot_status(&self.mpv, &self.webpage, self.idle.is_wallpaper_active());
        if !self.jellyfin_controls_active_page() {
            return base;
        }
        match self.jellyfin.now_playing() {
            Ok(Some(now_playing)) => PlaybackUpdateMessage {
                generation_time: base.generation_time,
                state: if now_playing.is_paused {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                },
                time: now_playing.position_secs,
                duration: now_playing.duration_secs,
                // `SetSpeed` is not routed to Jellyfin (there is no
                // `GeneralCommand` this client sends for it) and mpv's own
                // `speed` property is unrelated to this tab's playback rate,
                // so reporting it here would be a false reading rather than
                // a real one -- same "absent, not misleading" contract as
                // `time`/`duration` for a page with no mpv timeline.
                speed: None,
            },
            Ok(None) => base,
            Err(e) => {
                debug!(error = %e, "Jellyfin now-playing poll failed; reporting plain webpage status");
                base
            }
        }
    }

    /// Current volume on FCast's 0.0-1.0 scale: the controlled Jellyfin
    /// session's own `VolumeLevel` while a Jellyfin page is displayed (mpv's
    /// `volume` property is unrelated to that tab's audio and `set_volume`
    /// never touches it in that case), falling back to the last volume
    /// `set_volume` itself successfully sent when Jellyfin has nothing to
    /// report yet (e.g. nothing is playing there -- still browsing its
    /// library is a normal window), and only falling through to mpv's own
    /// property when neither is available (no Jellyfin page displayed at
    /// all).
    pub fn volume(&self) -> f64 {
        if self.jellyfin_controls_active_page() {
            if let Ok(Some(now_playing)) = self.jellyfin.now_playing() {
                if let Some(volume) = now_playing.volume {
                    return volume;
                }
            }
            if let Some(volume) = self.jellyfin.last_set_volume() {
                return volume;
            }
        }
        let v: f64 = self.mpv.get_property("volume").unwrap_or(0.0);
        v / 100.0
    }

    /// The uploaded-image store, shared with the upload HTTP endpoint
    /// (`upload.rs`, spawned from `main.rs`).
    pub fn image_store(&self) -> Arc<ImageStore> {
        Arc::clone(&self.images)
    }

    /// Tag or untag a previously uploaded image for idle-screen wallpaper
    /// rotation (`Opcode::SetImageWallpaper`). Errors when `id` is not a
    /// known uploaded image.
    pub fn set_image_wallpaper(&self, id: &str, wallpaper: bool) -> Result<()> {
        if self.images.set_wallpaper(id, wallpaper) {
            Ok(())
        } else {
            anyhow::bail!("no uploaded image with id {id:?}")
        }
    }

    /// The current idle-screen settings (`Opcode::RequestIdleSettings`/
    /// `SetIdleSettings`'s reply).
    pub fn idle_settings(&self) -> IdleSettings {
        self.settings.get()
    }

    /// Set the idle-screen settings (`Opcode::SetIdleSettings`): clock
    /// format, idle-picture rotation interval, and whether a wallpaper
    /// image is zoomed to fill the display. Persisted immediately
    /// (`SettingsStore::set`) and picked up live by the idle screen's own
    /// render/rotation code on its next ~1s tick -- no restart needed.
    pub fn set_idle_settings(&self, settings: IdleSettings) {
        self.settings.set(settings);
    }

    /// Remove every queue entry whose url matches `is_removed` (an uploaded
    /// image's own `file://` URL, see `ImageStore::file_url_for`) and, if
    /// that included the queue's current item, react exactly the way
    /// `auto_advance_queue` does for an ordinary end-of-file skip: play
    /// whatever now takes its place, or fall back to the idle clock if
    /// nothing does -- a single step, taken once for the whole batch
    /// `is_removed` matches, not once per matched entry (see
    /// `delete_all_images`, the one caller that removes more than one
    /// image's entries at a time). Called with `self.operation` already
    /// held, by `delete_image`/`delete_all_images` below.
    ///
    /// `previous` in the `QueueRollback` threaded through here is always
    /// `None`, unlike `play`/`play_jumped_item`/`auto_advance_queue`: there
    /// is no sensible position to roll back *to* if this load also fails,
    /// since the old current item is gone for good (its image was just
    /// deleted), not merely superseded. But the rollback's `index` still
    /// has to travel with the submission exactly as those callers' do --
    /// `execute_play` threads it into `Routing::submit` (see
    /// `play_media`/`Routing`), which is what lets an *asynchronous*
    /// failure (resolved later by `spawn_async_event_watcher`, well after
    /// this call returns -- see its own doc comment) also revert the queue
    /// position; a synchronous failure is reverted directly below, the same
    /// way `auto_advance_queue` and `play_jumped_item` do.
    fn remove_queue_entries_matching_locked(
        &self,
        mut is_removed: impl FnMut(&str) -> bool,
    ) -> Result<()> {
        let (removal, next_item, landing_index) = {
            let mut queue = self.queue.lock().unwrap();
            let removal =
                queue.remove_matching(|msg| msg.url.as_deref().is_some_and(&mut is_removed));
            (removal, queue.current_item().cloned(), queue.position())
        };
        if removal.removed_count == 0 {
            return Ok(());
        }
        self.persist_queue();
        self.publish_queue_state();
        if !removal.removed_current {
            return Ok(());
        }
        match next_item {
            Some(item) => {
                let rollback = landing_index.map(|index| QueueRollback {
                    index,
                    previous: None,
                });
                match execute_play(&self.handles(), &item, rollback) {
                    Ok(()) => {
                        self.publish_status();
                        Ok(())
                    }
                    Err(e) => {
                        error!(
                            error = %e,
                            "failed to auto-advance past a deleted image's queue entry; stopping"
                        );
                        let result = self.stop_locked();
                        revert_queue_position(
                            &self.queue,
                            self.state_path.as_deref(),
                            &self.queue_tx,
                            &self.webpage,
                            &self.jellyfin,
                            &self.jellyfin_placeholder_active,
                            rollback,
                        );
                        result
                    }
                }
            }
            None => self.stop_locked(),
        }
    }
}

impl ImageDeletion for Player {
    /// Delete one stored image by id (`upload.rs`'s `DELETE /images/<id>`
    /// route), first removing any play-queue entry that plays it directly
    /// so the queue never holds a broken item once the underlying file is
    /// gone. Returns whether `id` was a known image.
    fn delete_image(&self, id: &str) -> Result<bool> {
        let _operation = self.operation.lock().unwrap();
        let Some(url) = self.images.file_url_for(id) else {
            return Ok(false);
        };
        self.remove_queue_entries_matching_locked(|entry_url| entry_url == url)?;
        Ok(self.images.delete(id))
    }

    /// Delete every stored image (`upload.rs`'s `DELETE /images` route --
    /// the Wallpapers screen's "delete all" action), with the same queue
    /// cleanup as `delete_image`, but as one queue mutation for the whole
    /// batch: removing each image's queue entries separately would let an
    /// intermediate survivor -- itself about to be deleted this same call --
    /// actually start playing before the next iteration removes it too,
    /// cascading through real mpv loads and overlay fades instead of
    /// advancing once to the final survivor.
    fn delete_all_images(&self) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        let urls: std::collections::HashSet<String> = self
            .images
            .list()
            .iter()
            .filter_map(|image| self.images.file_url_for(&image.id))
            .collect();
        self.remove_queue_entries_matching_locked(|entry_url| urls.contains(entry_url))?;
        self.images.delete_all();
        Ok(())
    }
}

/// Test-only: without this, a test's real headless mpv core (see
/// `headless_mpv`) and its background watcher threads outlive the test --
/// each watcher holds either the shared `mpv` handle or its own
/// `create_client`-derived one and blocks in `wait_event` until
/// `Event::Shutdown`, which nothing ever triggers on its own. Across a whole
/// `cargo test` run that leaves dozens of real, fully-alive mpv/ffmpeg cores
/// accumulating for the rest of the process (not just momentarily, at
/// creation) -- the actual mechanism behind the "several dozen real headless
/// mpv cores" hazard `headless_mpv`'s doc comment describes, which
/// `RUST_TEST_THREADS=1` alone does not prevent: it only serializes
/// concurrent *creation*, not this indefinite accumulation.
///
/// This used to just send mpv's `quit` command and join `watcher_threads`,
/// relying on `self.mpv`'s eventual `Arc` drop (libmpv2's `Mpv::Drop`) to
/// call `mpv_destroy` once every clone (this field, plus the ones
/// `IdleScreenController` and `PlaybackOverlay` each hold) is gone -- which
/// is still exactly what this impl does, for only those two client-held
/// fields now rather than the untracked refresh/spinner threads too (below).
/// The refresh/spinner thread joins here are real, independently-worth-fixing
/// concurrency hazards, but neither was the underlying SIGSEGV's root cause:
/// that was a `libmpv2` `create_client` use-after-free, fixed at its two call
/// sites in `spawn_async_event_watcher`/`spawn_lifecycle_watcher`. See
/// AGENTS.md's entry on this bug for the full investigation and the valgrind
/// evidence that settled it.
#[cfg(test)]
impl Drop for Player {
    fn drop(&mut self) {
        // Both of these poll/sleep on their own timer rather than blocking on
        // mpv's event queue, so nothing about the `quit` below wakes them;
        // left running, either can still be mid-`mpv.command()` on the
        // shared core once it starts tearing down. Must run before `quit`,
        // see each one's own doc comment.
        self.idle.shutdown_refresh_threads();
        self.overlay.shutdown_spinner_threads();
        let _ = self.mpv.command("quit", &[]);
        for handle in self.watcher_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

/// `msg`'s validity as a `Play`, independent of whether it ends up playing
/// immediately or only queued (see `Player::play`): a webpage target needs a
/// `url`, and the media path (explicit or the server's own probe) needs a
/// `url` or rejects inline `content`-only messages outright (not yet
/// supported -- see docs/DEVELOPMENT.md's Design principles).
fn validate_play_message(msg: &PlayMessage) -> Result<()> {
    if msg.explicit_target() == Some(PlayTarget::Webpage) {
        if msg.url.is_none() {
            anyhow::bail!(
                "Play message targets a web page (container {:?}) but has no `url`; \
                 pass the page's http(s):// or file:// URL",
                msg.container.as_deref().unwrap_or("")
            );
        }
        return Ok(());
    }
    match (msg.url.as_deref(), msg.content.as_deref()) {
        (Some(_), _) => Ok(()),
        (None, Some(_)) => anyhow::bail!(
            "Play message carries inline `content` (e.g. a DASH manifest) with no `url`; \
             inline manifest playback is not yet supported"
        ),
        (None, None) => anyhow::bail!("Play message has neither `url` nor `content`"),
    }
}

/// Dispatch a (already-validated) `Play` to the media or web-page path,
/// exactly as `Player::play` did inline before the play queue existed. Used
/// both by `Player::play`'s "play now" branch and by the queue paths that
/// replay an already-queued item (`Player::play_jumped_item`,
/// `auto_advance_queue`) -- a free function (not a `Player` method) because
/// the latter runs before a `Player` exists (see `Handles`).
fn execute_play(
    h: &Handles,
    msg: &PlayMessage,
    queue_rollback: Option<QueueRollback>,
) -> Result<()> {
    match msg.explicit_target() {
        // The sender said what this is: honour it, with no fallback.
        Some(PlayTarget::Webpage) => {
            let url = msg
                .url
                .as_deref()
                .expect("validate_play_message guarantees a webpage Play has a url");
            // A direct page takes the screen immediately; any media attempt
            // still being decided is cancelled (its own mpv event still
            // resolves its entry, so it cannot resolve a later load).
            h.routing.lock().unwrap().cancel();
            play_webpage(h, url)
        }
        // The sender classified this as media: honour it, with no fallback,
        // but still track the submission so its own events are attributed to
        // it and can never resolve an older probe.
        Some(PlayTarget::Media) => play_media(h, msg, false, queue_rollback),
        // The sender did not say (the common case: an app that only knows a
        // URL). The server decides for itself: try mpv first -- which is
        // what makes YouTube, every other yt-dlp-supported source and plain
        // media work with no client help -- and let
        // `spawn_async_event_watcher` hand the URL to the browser if that
        // attempt fails before the file loads. See docs/DEVELOPMENT.md's
        // "How the server decides between media and a web page".
        None => play_media(h, msg, true, queue_rollback),
    }
}

/// The media path: hand `msg`'s URL to mpv. `probing` is true when the
/// sender did not classify the URL, i.e. this load is the server's own
/// media-vs-web-page probe (see `Routing`). `queue_rollback`, if this load is
/// the play queue's new current item, travels with the submission so a
/// later async failure (see `spawn_async_event_watcher`) can undo the
/// position it already committed.
fn play_media(
    h: &Handles,
    msg: &PlayMessage,
    probing: bool,
    queue_rollback: Option<QueueRollback>,
) -> Result<()> {
    let target = match (msg.url.as_deref(), msg.content.as_deref()) {
        (Some(url), _) => url,
        (None, Some(_)) => anyhow::bail!(
            "Play message carries inline `content` (e.g. a DASH manifest) with no `url`; \
             inline manifest playback is not yet supported"
        ),
        (None, None) => anyhow::bail!("Play message has neither `url` nor `content`"),
    };
    // A page the browser engine is showing must not stay on top of the
    // media: take it down before mpv takes the screen.
    h.webpage.hide();
    // Fade the old content (previous video or the idle clock) out to black,
    // then put the spinner up over it, *before* submitting the load: the
    // spinner must be visible for the whole wait, so it can't be raced by an
    // instant `PlaybackRestart` from a fast load. It stays up until
    // `spawn_lifecycle_watcher` sees playback genuinely restart (or the load
    // fail), and redraws only until then. Any failure here rolls the overlay
    // back to the idle clock, so a partial setup can't leave an opaque
    // overlay with no spinner thread and no watcher event coming to clear it.
    let begin_loading = || -> Result<()> {
        h.overlay.conceal()?;
        h.idle.hide()?;
        h.overlay.spawn_spinner()
    };
    if let Err(e) = begin_loading() {
        let _ = abort_loading_to_idle(h);
        return Err(e);
    }
    // Set just before this `loadfile`, not once at `Player::new`: the
    // display size it caps to (`video_format::resolve_ytdl_format`'s
    // `osd-height` read) can change live (e.g. the NixOS VM's
    // `wlr-randr`-driven follow-resize, see `AGENTS.md`), and re-reading it
    // fresh on every load is how `overlay.rs` already handles the same
    // signal. A no-op for direct media (`ytdl_hook` only consults this
    // property for a URL it resolves at all), so setting it unconditionally
    // here is harmless for non-YouTube content.
    let ytdl_format = crate::video_format::resolve_ytdl_format(h.mpv);
    if let Err(e) = h.mpv.set_property("ytdl-format", ytdl_format.as_str()) {
        warn!(
            error = ?e,
            ytdl_format,
            "failed to set ytdl-format before loadfile; mpv will use its current/default value"
        );
    }
    // `panscan` is a persistent mpv property (see `idle_screen.rs`'s
    // `maybe_rotate_wallpaper`), so a prior wallpaper rotation with
    // `zoom_to_fill` on would otherwise leave it at 1 here, silently
    // zooming/cropping real media too. This path never zooms real video.
    if let Err(e) = h.mpv.set_property("panscan", 0.0) {
        warn!(
            error = ?e,
            "failed to reset panscan before media loadfile; a prior wallpaper zoom setting may \
             leak into this playback"
        );
    }
    if let Err(e) = h.mpv.command("loadfile", &[target, "replace"]) {
        // Nothing will load, so no async error/restart is coming to take the
        // spinner down; do it here and fall back to the idle clock.
        let _ = abort_loading_to_idle(h);
        return Err(anyhow::anyhow!("loadfile failed for url {target:?}: {e:?}"));
    }
    // `loadfile` synchronously creates a playlist entry for the URL; read
    // back its id so the background event watcher can attribute this load's
    // `FileLoaded`/`EndFile` events to that exact entry instead of to
    // whichever entry mpv reports next. (A playlist URL may already have
    // been expanded by the time this runs; the id read then belongs to the
    // first expanded entry, which is still this cast's media, and mpv's
    // events for the remaining entries no longer match this submission.)
    // Every caller holds the operation lock across this and the `loadfile`
    // call, so the watcher cannot drain an event for it before the entry
    // exists.
    let entry_id = match h.mpv.get_property::<i64>("playlist/0/id") {
        Ok(id) => Some(id),
        Err(e) => {
            warn!(
                error = ?e,
                url = target,
                "could not read mpv's playlist entry id for the submitted load; this URL \
                 will not be eligible for the web-page fallback"
            );
            None
        }
    };
    h.routing
        .lock()
        .unwrap()
        .submit(target, probing, entry_id, queue_rollback);
    // `keep-open=yes` (see `new()`) leaves `pause` set to `true` once a
    // previous file hits EOF, and mpv does not reset that property on the
    // next `loadfile`. Without this, a second Play call loads the new file
    // but stays paused on its first frame forever: silent, endless black
    // screen with no error, since `time-pos` never advances past 0.
    if let Err(e) = h.mpv.set_property("pause", false) {
        // The load is queued but nothing guarantees a `PlaybackRestart`
        // (playback is still paused), so don't leave the spinner up over the
        // opaque fade: clear it and fall back to the idle clock.
        let _ = abort_loading_to_idle(h);
        return Err(anyhow::anyhow!("failed to unpause after loadfile: {e:?}"));
    }
    if let Some(time) = msg.time {
        let _ = h.mpv.set_property("start", time);
    }
    if let Some(volume) = msg.volume {
        let _ = h.mpv.set_property("volume", to_mpv_volume(volume));
    }
    if let Some(speed) = msg.speed {
        let _ = h.mpv.set_property("speed", speed);
    }
    Ok(())
}

/// Hand the screen to the browser engine (`webpage`) while keeping the
/// server's own idle machinery running behind it: mpv stops (decode pipeline
/// dormant, boat power) and shows the idle clock, which is what Cage reveals
/// again when the page is stopped -- or when the engine exits by itself.
fn play_webpage(h: &Handles, url: &str) -> Result<()> {
    // Bring the engine up before touching mpv, so a failure to start one (no
    // browser installed) is reported to the sender and leaves mpv's
    // playback (if any) untouched.
    h.webpage.show(url, h.jellyfin.controls(url))?;
    // If this page's origin turns out to be a Jellyfin server the server
    // isn't already logged into, this starts that login dance in the
    // background (see `jellyfin.rs`'s module doc comment) -- never here on
    // this call stack, since it can block for minutes waiting on a human.
    crate::jellyfin::maybe_start_login(h.jellyfin, h.webpage, h.operation, url);
    // The inverse case: the server is already logged in (durable
    // `jellyfin.json`), but a server restart gave the browser a fresh,
    // empty profile with no session of its own -- see
    // `maybe_restore_session`'s doc comment.
    crate::jellyfin::maybe_restore_session(h.jellyfin, h.webpage, url);
    h.mpv
        .command("stop", &[])
        .map_err(|e| anyhow::anyhow!("stop before displaying a web page failed: {e:?}"))?;
    // A media `Play` this page supersedes may have left the loading overlay
    // (and its redraw thread) up. Take it down before drawing the clock that
    // sits behind the page: otherwise the spinner would keep redrawing over
    // the page -- and over the idle clock after the engine exits -- at its
    // animation cadence, forever. `clear` is a no-op when nothing is up (see
    // `overlay.rs`).
    h.overlay.clear()?;
    h.idle.show(IdleScreen::Clock)
}

/// Fade the idle clock in from black: drop the cover overlays (the screen
/// behind is already black from `conceal` or the loading overlay), ramp the
/// clock's own OSD alpha up, then install it as the current idle screen. The
/// clock cannot be revealed by fading a cover rect away: mpv stacks overlays
/// by recency, so a clock re-created after the rect would sit above it and
/// pop in instead of fading.
fn fade_in_idle_clock(h: &Handles) -> Result<()> {
    // The clock is already the current screen, so `show`'s refresh thread is
    // running and `render_at` must not be used alongside it (see its
    // contract); there is also nothing to fade. Drop any overlay and
    // re-assert the clock. This is the case a Stop after a clip reached
    // end-of-file, or a `conceal` failure before `hide`, lands in -- keeping
    // the alpha-fade path structurally out of reach rather than relying on a
    // timing assumption.
    if h.idle.current().is_some() {
        h.overlay.clear()?;
        return h.idle.show(IdleScreen::Clock);
    }
    // Cancel/remove only the spinner; the opaque fade rect stays as the
    // black backdrop (a not-yet-cleared video frame must not flash through).
    // Draw the clock above it at zero opacity, ramp that alpha up, and only
    // then drop the rect -- by then the clock's own opaque background covers
    // the canvas, so removing the rect is invisible.
    let fade = || -> Result<()> {
        h.overlay.stop_spinner()?;
        h.idle.render_at(IdleScreen::Clock, 0)?;
        h.overlay
            .fade_in(|opacity| h.idle.render_at(IdleScreen::Clock, opacity))?;
        h.overlay.clear()?;
        h.idle.show(IdleScreen::Clock)
    };
    if let Err(e) = fade() {
        // A failure partway through (spinner teardown, an OSD alpha draw, or
        // dropping the opaque rect) would otherwise leave the overlay active
        // with the black rect up and no watcher event coming to clear it:
        // the screen stays opaque black until the next command. Roll back to
        // a visible clock, best-effort.
        let _ = h.overlay.clear();
        let _ = h.idle.show(IdleScreen::Clock);
        return Err(e);
    }
    Ok(())
}

/// A load ended without ever starting playback: cancel the spinner (if it's
/// up) and fade back to the idle clock, so a failed Play ends on the idle
/// screen with the console error report rather than an endless spinner.
/// Used by the synchronous error paths in `play_media`/`Player::stop`;
/// clearing the overlay and showing the clock are both idempotent, so it is
/// safe to call even when the overlay has already cleared itself.
fn abort_loading_to_idle(h: &Handles) -> Result<()> {
    fade_in_idle_clock(h)
}

/// Called by the idle-screen eof watcher (`idle_screen.rs`'s `on_eof`) when
/// mpv reaches end-of-file on its own, before it would otherwise show the
/// idle clock: tries to advance to the next queued item instead. Returns
/// whether it found (and successfully submitted a load for) one, so the eof
/// watcher knows whether to fall back to showing the idle clock itself.
///
/// The synthetic one-item Jellyfin placeholder `queue_state_message` reports
/// in place of the real queue, if a Jellyfin page is displayed and has
/// something playing right now. Deliberately takes no `Queue` lock at all:
/// `jellyfin.now_playing()` is a blocking HTTP call bounded only by
/// Jellyfin's own `REQUEST_TIMEOUT` (10s), and `queue_state_message`'s own
/// callers must never hold the shared `Queue` mutex across that call --
/// doing so once stalled every other queue mutation (`Play`,
/// `QueueJumpForward`/`Backward`/`ToIndex`, `ClearQueue`, auto-advance) for
/// up to the same 10s whenever the Jellyfin server was slow or unreachable.
///
/// This is the *single* writer of `placeholder_active`
/// (`Player::jellyfin_placeholder_showing`, the queue-jump guard, calls this
/// same function rather than keeping its own copy of this logic) -- a
/// *confirmed* `now_playing()` result (`Ok`, whether or not something is
/// actually playing) always overwrites the flag, but a failed poll leaves it
/// untouched and instead falls back to whatever it last confirmed: a
/// definitive "nothing playing" and an inconclusive "couldn't tell" must not
/// collapse into the same `None`, or a transient failure from one caller
/// (e.g. a `RequestQueue` reply) could clobber the flag to `false` and make a
/// *different* caller (e.g. a queue-jump opcode) wrongly conclude the
/// placeholder isn't showing even though Jellyfin may still genuinely have
/// something playing.
fn jellyfin_queue_placeholder(
    webpage: &WebpageController,
    jellyfin: &JellyfinSession,
    placeholder_active: &AtomicBool,
) -> Option<QueueStateMessage> {
    let Some(url) = webpage.active_url() else {
        placeholder_active.store(false, Ordering::Relaxed);
        return None;
    };
    if !jellyfin.controls(&url) {
        placeholder_active.store(false, Ordering::Relaxed);
        return None;
    }
    let now_playing = match jellyfin.now_playing() {
        Ok(now_playing) => {
            placeholder_active.store(now_playing.is_some(), Ordering::Relaxed);
            now_playing?
        }
        Err(_) => {
            if !placeholder_active.load(Ordering::Relaxed) {
                return None;
            }
            NowPlaying::default()
        }
    };
    Some(QueueStateMessage {
        generation_time: now_millis(),
        items: vec![QueueItemMessage {
            url,
            container: Some("text/html".to_string()),
            title: now_playing.title,
            duration_secs: now_playing.duration_secs,
            thumbnail: None,
        }],
        current_index: Some(0),
    })
}

/// The current queue as the wire shape sent to FCast senders -- `queue`'s
/// own persisted state normally, or `jellyfin_queue_placeholder`'s synthetic
/// entry instead (see `Player::queue_state`'s doc comment for why not a
/// mirrored per-item queue). A free function, not a `Player` method, so
/// every path that republishes the queue -- `Player::queue_state` itself,
/// `auto_advance_queue`, `revert_queue_position` and `run_metadata_lookup`,
/// the latter two reachable from contexts with no `&Player` to borrow from
/// -- broadcasts the exact same shape; before this existed as a shared
/// function, those three called `Queue::to_state_message()` directly, which
/// could advertise a queue the jump opcodes (gated on `placeholder_active`,
/// see `Player::queue_jump_forward`) would then silently refuse to act on.
/// Takes `&Mutex<Queue>`, not an already-locked `&Queue`: it only locks
/// `queue` for the fallback `to_state_message()` branch, after
/// `jellyfin_queue_placeholder`'s own network call (if any) has already
/// returned -- every caller must mutate/save the queue in its own, separate
/// locked section *before* calling this, not hold that lock across it.
/// `jellyfin_queue_placeholder` itself records whether this computation
/// found the placeholder into `placeholder_active`, so the queue-jump
/// opcodes (via `Player::jellyfin_placeholder_showing`, which calls back
/// into `jellyfin_queue_placeholder` rather than keeping a second,
/// separately-written copy of this decision) can gate on a flag that is
/// never written two different ways (see `Player`'s field of the same
/// name).
fn queue_state_message(
    queue: &Mutex<Queue>,
    webpage: &WebpageController,
    jellyfin: &JellyfinSession,
    placeholder_active: &AtomicBool,
) -> QueueStateMessage {
    let placeholder = jellyfin_queue_placeholder(webpage, jellyfin, placeholder_active);
    placeholder.unwrap_or_else(|| queue.lock().unwrap().to_state_message())
}

/// Takes the same field handles `Player`'s own methods use (`Handles`)
/// rather than `&Player`, because this is built and threaded into
/// `IdleScreenController::new` in `Player::build`, before a `Player` exists
/// to borrow from.
fn auto_advance_queue(
    h: &Handles,
    operation: &Mutex<()>,
    queue: &Mutex<Queue>,
    state_path: Option<&Path>,
    status_tx: &watch::Sender<PlaybackUpdateMessage>,
    queue_tx: &watch::Sender<QueueStateMessage>,
) -> bool {
    let _operation = operation.lock().unwrap();
    let previous = { queue.lock().unwrap().position() };
    let next = { queue.lock().unwrap().jump_forward().cloned() };
    let Some(item) = next else {
        return false;
    };
    let index = { queue.lock().unwrap().position() };
    queue.lock().unwrap().save(state_path);
    let _ = queue_tx.send_replace(queue_state_message(
        queue,
        h.webpage,
        h.jellyfin,
        h.jellyfin_placeholder_active,
    ));
    let rollback = index.map(|index| QueueRollback { index, previous });
    if let Err(e) = execute_play(h, &item, rollback) {
        error!(
            error = %e,
            url = item.url.as_deref().unwrap_or(""),
            "queue auto-advance failed to start the next item; returning to the idle clock"
        );
        revert_queue_position(
            queue,
            state_path,
            queue_tx,
            h.webpage,
            h.jellyfin,
            h.jellyfin_placeholder_active,
            rollback,
        );
        return false;
    }
    let _ = status_tx.send_replace(snapshot_status(h.mpv, h.webpage, h.idle.is_wallpaper_active()));
    true
}

/// Revert the queue's current position back to `rollback.previous` if it
/// still points at the position the failed load was submitted as -- i.e.
/// nothing else (a jump, or a newer `Play`) has moved the queue on since.
/// Shared by every path that resolves a load which became the queue's
/// current item without ever playing: `Player::play`/`play_jumped_item`'s
/// own synchronous failures, `auto_advance_queue`'s, and the asynchronous
/// ones `spawn_async_event_watcher`/`fall_back_to_browser` resolve well
/// after the position was already committed and broadcast.
///
/// Broadcasts through [`queue_state_message`], not `queue.to_state_message()`
/// directly, so a revert while a Jellyfin page is displayed and playing
/// republishes the same synthetic placeholder `Player::queue_state` would --
/// otherwise a client would see the real (and, while that placeholder is
/// shown, un-jumpable) queue reappear.
#[allow(clippy::too_many_arguments)]
fn revert_queue_position(
    queue: &Mutex<Queue>,
    state_path: Option<&Path>,
    queue_tx: &watch::Sender<QueueStateMessage>,
    webpage: &WebpageController,
    jellyfin: &JellyfinSession,
    placeholder_active: &AtomicBool,
    rollback: Option<QueueRollback>,
) {
    let Some(rollback) = rollback else { return };
    {
        let mut locked = queue.lock().unwrap();
        if locked.position() != Some(rollback.index) {
            return;
        }
        locked.set_position(rollback.previous);
        locked.save(state_path);
    }
    let _ = queue_tx.send_replace(queue_state_message(queue, webpage, jellyfin, placeholder_active));
}

/// Looks up `msg`'s title/length/thumbnail (`metadata::fetch_metadata`) and,
/// once resolved, records it on the queue entry at `index` and republishes
/// -- the same push-on-change model every other queue mutation uses (see
/// `QueueStateMessage`'s doc comment). A lookup that fails (bad URL,
/// `yt-dlp` erroring) just leaves the fields absent rather than touching the
/// queue entry at all. `index` stays valid even if the item is never
/// actually played (e.g. its own load later fails and
/// `revert_queue_position` moves `position` back): nothing but `Queue::clear`
/// ever removes an item, so short of that the entry the lookup was resolving
/// for is always still there to update. A lookup that resolves after a
/// `clear` finds `index` out of range, which `set_metadata` treats as a
/// no-op; `id` (the entry's identity from `Queue::push`, distinct from the
/// reusable `index`) additionally catches a `clear` followed by a `push`
/// that reused the same index for an unrelated entry, so that case is a
/// no-op too instead of overwriting the wrong item's metadata.
// `webpage`/`jellyfin` pushed this past clippy's default threshold, needed
// so a metadata-driven republish also goes through `queue_state_message`
// (see that function's doc comment); bundling these into a struct is a real
// signature refactor left for a future pass, not a mechanical lint fix.
#[allow(clippy::too_many_arguments)]
fn run_metadata_lookup(
    url: &str,
    index: usize,
    id: u64,
    ytdlp_program: &str,
    queue: &Arc<Mutex<Queue>>,
    state_path: Option<&Path>,
    queue_tx: &watch::Sender<QueueStateMessage>,
    webpage: &WebpageController,
    jellyfin: &JellyfinSession,
    placeholder_active: &AtomicBool,
) {
    let Some(metadata) = crate::metadata::fetch_metadata(ytdlp_program, url) else {
        return;
    };
    {
        let mut locked = queue.lock().unwrap();
        locked.set_metadata(
            index,
            id,
            metadata.title,
            metadata.duration_secs,
            metadata.thumbnail_url,
        );
        locked.save(state_path);
    }
    let _ = queue_tx.send_replace(queue_state_message(queue, webpage, jellyfin, placeholder_active));
}

/// Kicks off [`run_metadata_lookup`] for `msg`, scoped to URLs the server
/// recognizes as YouTube (`metadata::is_youtube_url`) so a Jellyfin or
/// local-file queue entry never shells out to `yt-dlp`; called
/// unconditionally from `Player::play` otherwise. In production
/// (`inline: false`) it runs on its own thread, since queuing a video itself
/// must never wait on this. Tests that need to exercise this path
/// (`with_browser_and_ytdlp`) pass `inline: true` instead, running it
/// synchronously on the calling thread: those tests shell out to a stub
/// `yt-dlp`, and a real, untracked background thread doing that fork/exec
/// can still be alive -- mid-teardown, unjoined -- when a *later* test spins
/// up its own real headless mpv core, which is the same class of hazard
/// `headless_mpv`'s doc comment already documents (a third confirmed
/// instance, via this newly-introduced concurrency source rather than the
/// first two). Running the lookup inline for tests removes that thread
/// entirely rather than racing to join it.
// Arg count predates this change (pre-existing YouTube-metadata feature) and
// grew past clippy's default threshold when `id` was added for entry-identity
// tracking; bundling these into a struct is a real signature refactor left
// for a future pass, not a mechanical lint fix.
#[allow(clippy::too_many_arguments)]
fn spawn_metadata_lookup(
    msg: &PlayMessage,
    index: usize,
    id: u64,
    ytdlp_program: &str,
    queue: &Arc<Mutex<Queue>>,
    state_path: Option<&Path>,
    queue_tx: &watch::Sender<QueueStateMessage>,
    webpage: &Arc<WebpageController>,
    jellyfin: &Arc<JellyfinSession>,
    placeholder_active: &Arc<AtomicBool>,
    inline: bool,
) {
    let Some(url) = msg.url.clone() else { return };
    if !crate::metadata::is_youtube_url(&url) {
        return;
    }
    if inline {
        run_metadata_lookup(
            &url,
            index,
            id,
            ytdlp_program,
            queue,
            state_path,
            queue_tx,
            webpage,
            jellyfin,
            placeholder_active,
        );
        return;
    }
    let program = ytdlp_program.to_string();
    let queue = Arc::clone(queue);
    let state_path = state_path.map(Path::to_path_buf);
    let queue_tx = queue_tx.clone();
    let webpage = Arc::clone(webpage);
    let jellyfin = Arc::clone(jellyfin);
    let placeholder_active = Arc::clone(placeholder_active);
    std::thread::spawn(move || {
        run_metadata_lookup(
            &url,
            index,
            id,
            &program,
            &queue,
            state_path.as_deref(),
            &queue_tx,
            &webpage,
            &jellyfin,
            &placeholder_active,
        );
    });
}

fn to_mpv_volume(fcast_volume: f64) -> f64 {
    (fcast_volume.clamp(0.0, 1.0)) * 100.0
}

/// Snapshot `mpv`'s current state (plus whether the browser engine is
/// showing a page) as an FCast `PlaybackUpdate`. Takes the handles rather
/// than `&Player` so the contexts that only hold those handles -- the
/// idle-screen `on_change` callback, the async-event watcher's browser
/// fallback, and the lifecycle watcher thread -- can publish the exact same
/// shape as `Player::status`.
fn snapshot_status(
    mpv: &Mpv,
    webpage: &WebpageController,
    wallpaper_active: bool,
) -> PlaybackUpdateMessage {
    let paused: bool = mpv.get_property("pause").unwrap_or(false);
    let idle: bool = mpv.get_property("idle-active").unwrap_or(true);
    let time: Option<f64> = mpv.get_property("time-pos").ok();
    let duration: Option<f64> = mpv.get_property("duration").ok();
    let speed: Option<f64> = mpv.get_property("speed").ok();
    let webpage_active = webpage.is_active();
    // No timeline to report for a web page, and none worth reporting for an
    // idle-screen wallpaper image either -- it's the idle screen, not
    // content the sender asked to play.
    let hide_timeline = webpage_active || wallpaper_active;

    let state = if webpage_active {
        // A displayed web page is live content the sender asked for, not
        // the idle screen; mpv is only carrying the clock *behind* the
        // engine's window (see `play_webpage`), so mpv's own state must
        // not make this look like nothing is playing.
        PlaybackState::Playing
    } else if idle || wallpaper_active {
        // A loaded wallpaper image (`idle_screen.rs`'s rotation timer) makes
        // mpv's own `idle-active` go false, but it is still the idle screen
        // from an FCast client's point of view, not content anyone asked to
        // play.
        PlaybackState::Idle
    } else if paused {
        PlaybackState::Paused
    } else {
        PlaybackState::Playing
    };

    PlaybackUpdateMessage {
        generation_time: now_millis(),
        state,
        time: if hide_timeline { None } else { time },
        duration: if hide_timeline { None } else { duration },
        speed,
    }
}

/// Spawn a background thread that handles mpv's *asynchronous* load
/// outcomes -- the ones `Player::play`'s immediate `loadfile` call can't see,
/// because `loadfile` only queues the load; mpv resolves/opens the target
/// (including running `ytdl_hook`'s `yt-dlp` subprocess for a YouTube URL)
/// afterwards, off of that call stack.
///
/// What an error means is decided against `Routing`'s in-flight submission,
/// attributed by mpv's `playlist_entry_id` (read from the raw
/// `MPV_EVENT_END_FILE`; libmpv2's safe `Event::EndFile` drops the id):
///
/// - The error belongs to the submitted load, that load was a probe (a `Play`
///   whose sender did not say what the URL is, see `Routing`), and it never
///   loaded: it answers the server's own question -- this URL is not media --
///   so the URL is handed to the browser engine instead, logged at `warn`
///   because it is a normal outcome for a web page.
/// - Otherwise (an explicit media `Play`, or a load that had already loaded)
///   it is a genuine playback error, logged at `error`, with
///   `describe_playback_error`'s plain-language reason next to mpv's own log
///   line (printed because `terminal=yes`, see `new()`), so the console
///   always says what went wrong instead of leaving a silent black screen.
/// - An error for an entry the server did not submit -- a load a newer `Play`
///   superseded, or an extra entry mpv expanded a playlist URL into -- belongs
///   to no tracked submission, so it cannot be attributed to the URL the
///   server is now on and is logged at `debug` by entry id alone.
///
/// This blocks on mpv's event queue (`mpv_wait_event(-1.0)`) rather than
/// polling, so it costs nothing until mpv actually has something to report,
/// consistent with the server's power-efficiency design principle. It uses
/// a second client handle from `Mpv::create_client` (its own independent
/// event queue onto the same player core, and therefore an independent
/// handle commands can still be issued from) so it never contends with the
/// `Player` methods' direct use of `mpv` from other threads.
///
/// The raw `mpv_wait_event` (rather than libmpv2's safe `wait_event`) is what
/// makes the id available at all: the safe enum keeps only the end reason and
/// error code, and drops `playlist_entry_id`.
// `jellyfin` pushed this past clippy's default threshold; bundling these
// into a struct is a real signature refactor left for a future pass, not a
// mechanical lint fix -- same call as `spawn_metadata_lookup`'s.
#[allow(clippy::too_many_arguments)]
fn spawn_async_event_watcher(
    mpv: &Mpv,
    idle: Arc<IdleScreenController>,
    webpage: Arc<WebpageController>,
    jellyfin: Arc<JellyfinSession>,
    routing: Arc<Mutex<Routing>>,
    operation: Arc<Mutex<()>>,
    jellyfin_placeholder_active: Arc<AtomicBool>,
    status_tx: watch::Sender<PlaybackUpdateMessage>,
    queue: QueueHandles,
) -> Result<std::thread::JoinHandle<()>> {
    // `None`, not `Some("castoff-event-watcher")`: libmpv2 6.0.0's
    // `create_client` passes `CString::new(name)?.as_ptr()` straight into the
    // FFI call -- the `CString` is a temporary in the `if` body's tail
    // expression, freed at the end of that `if` body, before
    // `mpv_create_client` is entered and ever reads through the pointer it
    // was just handed. Confirmed via `valgrind` memcheck as a real
    // use-after-free inside mpv's own `mp_new_client` (an `strlen` on already
    // -freed memory), not a hypothetical: this is the actual root cause of
    // this project's long-standing intermittent SIGSEGV (see AGENTS.md) --
    // the corrupted read there was heap-adjacent to, and ultimately
    // corrupted, state a *later* `enable_event` call crashed dereferencing.
    // `None` takes the FFI call's own `ptr::null()` branch instead, which
    // this bug cannot reach; the name was cosmetic (only used in mpv's own
    // logs), so losing it costs nothing here.
    let events = mpv
        .create_client(None)
        .map_err(|e| anyhow::anyhow!("failed to create mpv event client: {e:?}"))?;
    // A fresh client doesn't necessarily have these enabled; ask explicitly
    // for the ones this watcher depends on.
    for event in [
        mpv_event_id::StartFile,
        mpv_event_id::EndFile,
        mpv_event_id::FileLoaded,
    ] {
        events
            .enable_event(event)
            .map_err(|e| anyhow::anyhow!("failed to enable mpv event: {e:?}"))?;
    }
    let handle = std::thread::spawn(move || loop {
        // SAFETY: `events` owns a live mpv handle. The returned pointer is
        // valid until the next `mpv_wait_event` call on that handle, which
        // cannot happen until this iteration has finished using it (one
        // thread, one call per iteration).
        let raw = unsafe { libmpv2_sys::mpv_wait_event(events.ctx.as_ptr(), -1.0) };
        if raw.is_null() {
            continue;
        }
        let event = unsafe { &*raw };
        match event.event_id {
            libmpv2_sys::mpv_event_id_MPV_EVENT_SHUTDOWN => break,
            // A file is starting: remember its playlist entry id so the
            // `FileLoaded` that follows (which carries no id of its own) can
            // be attributed to it.
            libmpv2_sys::mpv_event_id_MPV_EVENT_START_FILE => {
                let start = unsafe { &*(event.data as *const libmpv2_sys::mpv_event_start_file) };
                routing.lock().unwrap().start_file(start.playlist_entry_id);
            }
            // mpv opened a file: if it is the submitted load, it is media
            // from here on. This is what makes "once mpv reports the file
            // loaded, a failure later -- even before the first frame -- is a
            // playback error, never re-routed" (docs/DEVELOPMENT.md) true. The operation
            // lock keeps this from being attributed to a load `play_media`
            // has submitted to mpv but not yet recorded in `Routing`.
            libmpv2_sys::mpv_event_id_MPV_EVENT_FILE_LOADED => {
                let _operation = operation.lock().unwrap();
                routing.lock().unwrap().file_loaded();
            }
            libmpv2_sys::mpv_event_id_MPV_EVENT_END_FILE => {
                // SAFETY: for `MPV_EVENT_END_FILE`, `data` points to an
                // `mpv_event_end_file` (see mpv's client.h).
                let end = unsafe { &*(event.data as *const libmpv2_sys::mpv_event_end_file) };
                if end.error != 0 {
                    // Hold the operation lock for the whole resolution: a
                    // fallback cannot then interleave with a newer
                    // `play`/`stop` (see `Player::operation`).
                    let _operation = operation.lock().unwrap();
                    let error = libmpv2::Error::Raw(end.error);
                    match routing.lock().unwrap().resolve_error(end.playlist_entry_id) {
                        Some(Resolution::FallBack(url, rollback)) => fall_back_to_browser(
                            &url,
                            &error,
                            &events,
                            &idle,
                            &webpage,
                            &jellyfin,
                            &operation,
                            &jellyfin_placeholder_active,
                            &status_tx,
                            QueueContext {
                                queue: &queue.queue,
                                state_path: queue.state_path.as_deref(),
                                queue_tx: &queue.queue_tx,
                                rollback,
                            },
                        ),
                        Some(Resolution::PlaybackError(url, rollback)) => {
                            error!(
                                url,
                                error = ?error,
                                reason = describe_playback_error(&error),
                                "mpv reported an async playback error -- playback did not start; \
                                 see the mpv log line(s) above for the underlying cause (e.g. a \
                                 ytdl_hook/yt-dlp resolution failure or an HTTP error from the \
                                 media/CDN host)"
                            );
                            revert_queue_position(
                                &queue.queue,
                                queue.state_path.as_deref(),
                                &queue.queue_tx,
                                &webpage,
                                &jellyfin,
                                &jellyfin_placeholder_active,
                                rollback,
                            );
                        }
                        // An error for an entry the server did not submit
                        // (a load a newer Play superseded, or an extra entry
                        // mpv expanded a playlist URL into): it belongs to no
                        // tracked submission, so it is not a playback error
                        // for the URL the server is now on and must not be
                        // logged as one.
                        None => debug!(
                            playlist_entry_id = end.playlist_entry_id,
                            error = ?error,
                            reason = describe_playback_error(&error),
                            "mpv reported a load error for an entry the server is no longer \
                             tracking (a superseded load or a playlist entry it expanded); see \
                             the mpv log line(s) above for the underlying cause"
                        ),
                    }
                } else {
                    // The clean end (end-of-file, a playlist redirect, or a
                    // later `loadfile`/`stop`) resolves the submitted load.
                    // Same lock as `FileLoaded`: it must not be attributed to
                    // a submission `play_media` has not recorded yet.
                    let _operation = operation.lock().unwrap();
                    routing.lock().unwrap().resolve_end(end.playlist_entry_id);
                }
            }
            _ => {}
        }
    });
    Ok(handle)
}

/// The server's own routing decision came back "not media": display `url` in
/// the browser engine instead, keeping the console honest about both the
/// failed attempt and the outcome.
///
/// Called from `spawn_async_event_watcher` with the `operation` lock already
/// held (see `Player::operation`), so the browser swap cannot interleave with
/// a newer `play`/`stop`.
// Same note as `spawn_async_event_watcher`'s: `jellyfin` pushed this past
// clippy's default threshold, and bundling these into a struct is a real
// signature refactor left for a future pass.
#[allow(clippy::too_many_arguments)]
fn fall_back_to_browser(
    url: &str,
    mpv_error: &libmpv2::Error,
    mpv: &Mpv,
    idle: &IdleScreenController,
    webpage: &Arc<WebpageController>,
    jellyfin: &Arc<JellyfinSession>,
    operation: &Arc<Mutex<()>>,
    placeholder_active: &AtomicBool,
    status_tx: &watch::Sender<PlaybackUpdateMessage>,
    queue: QueueContext,
) {
    warn!(
        url,
        error = ?mpv_error,
        reason = describe_playback_error(mpv_error),
        "URL is not playable as media; displaying it as a web page instead"
    );
    // Whatever mpv was doing is over; put the idle clock back so it is behind
    // the page, and stays there if the engine cannot be started either.
    let _ = mpv.command("stop", &[]);
    let _ = idle.show(IdleScreen::Clock);
    if let Err(e) = webpage.show(url, jellyfin.controls(url)) {
        error!(
            url,
            error = %e,
            media_error = ?mpv_error,
            "URL could not be played as media and could not be displayed as a web page \
             either; the screen is back to the server's idle clock"
        );
        revert_queue_position(
            queue.queue,
            queue.state_path,
            queue.queue_tx,
            webpage,
            jellyfin,
            placeholder_active,
            queue.rollback,
        );
    } else {
        crate::jellyfin::maybe_start_login(jellyfin, webpage, operation, url);
        crate::jellyfin::maybe_restore_session(jellyfin, webpage, url);
    }
    // This path never goes through a `Player` method: a successful `show`
    // flips `webpage.is_active()` from false to true, which is the
    // difference between `Idle` and `Playing` in `snapshot_status`. Without
    // this publish a subscriber would stay at the `Idle` status the
    // `idle.show` just above sent, and -- since the push task only starts
    // its ~1s tick once it has seen `Playing` -- would never be corrected
    // until some unrelated later state change.
    let _ = status_tx.send_replace(snapshot_status(mpv, webpage, idle.is_wallpaper_active()));
}

/// Spawn the background thread that tracks *playback lifecycle* on a second
/// mpv client handle: it takes the loading spinner down the moment mpv
/// reports that playback actually restarted (`PlaybackRestart` -- the first
/// frame is ready and rendering, not merely that `loadfile` was queued), and
/// hands the screen back to the idle clock if the load fails instead.
///
/// Like `spawn_async_event_watcher`, this blocks on `wait_event(-1.0)` with no
/// polling, and uses its own client so it doesn't contend with the idle
/// clock's eof watcher (which owns the main handle's event queue) or with
/// the async event watcher. A failed load surfaces here as `Some(Err(..))`
/// (mpv's `END_FILE` with an error code); an `END_FILE` at EOF while the
/// spinner is still up is a load that never reached `PlaybackRestart` and
/// also returns to idle. The STOP/REDIRECT end reasons a superseding
/// `loadfile` produces are ignored, so a rapid re-Play keeps its own spinner.
fn spawn_lifecycle_watcher(
    mpv: Arc<Mpv>,
    idle: Arc<IdleScreenController>,
    overlay: Arc<PlaybackOverlay>,
    webpage: Arc<WebpageController>,
    status_tx: watch::Sender<PlaybackUpdateMessage>,
) -> Result<std::thread::JoinHandle<()>> {
    // `None`: see `spawn_async_event_watcher`'s `create_client` call for why
    // -- the same libmpv2 `create_client` use-after-free applies here too.
    let events = mpv
        .create_client(None)
        .map_err(|e| anyhow::anyhow!("failed to create mpv lifecycle client: {e:?}"))?;
    // A fresh client doesn't necessarily have these enabled; ask explicitly
    // for the two this watcher depends on.
    for event in [
        libmpv2::events::mpv_event_id::PlaybackRestart,
        libmpv2::events::mpv_event_id::EndFile,
    ] {
        events
            .enable_event(event)
            .map_err(|e| anyhow::anyhow!("failed to enable mpv event: {e:?}"))?;
    }
    let handle = std::thread::spawn(move || loop {
        match events.wait_event(-1.0) {
            Some(Ok(event)) => {
                if !handle_lifecycle_event(event, &idle, &overlay, &mpv, &webpage, &status_tx) {
                    return;
                }
            }
            // `wait_event` surfaces an `END_FILE` with a nonzero error code as
            // `Err`; the concrete reason is already logged by
            // `spawn_async_event_watcher`. A failed load must never leave the
            // spinner up forever.
            Some(Err(_)) => restore_idle_clock(&idle, &overlay),
            None => {}
        }
    });
    Ok(handle)
}

/// Put the idle clock back and tear the spinner down because the in-flight
/// load is not going to start. A no-op when nothing is showing.
fn restore_idle_clock(idle: &IdleScreenController, overlay: &PlaybackOverlay) {
    if !overlay.is_active() {
        return;
    }
    // See `Player::fade_in_idle_clock`: keep the opaque rect as the backdrop,
    // fade the clock in above it, then drop the rect.
    let _ = overlay.stop_spinner();
    let _ = idle.render_at(IdleScreen::Clock, 0);
    let _ = overlay.fade_in(|opacity| idle.render_at(IdleScreen::Clock, opacity));
    let _ = overlay.clear();
    let _ = idle.show(IdleScreen::Clock);
}

/// Dispatch one lifecycle event; returns `false` when the watcher should stop
/// (mpv shutdown). A file that reaches end-of-file without ever emitting
/// `PlaybackRestart` is a load that never started rendering and returns to the
/// idle clock; STOP/REDIRECT are deliberately ignored because those are what a
/// superseding `loadfile` produces for the load being replaced, and clearing on
/// them would kill the newer load's spinner.
fn handle_lifecycle_event(
    event: Event<'_>,
    idle: &IdleScreenController,
    overlay: &PlaybackOverlay,
    mpv: &Mpv,
    webpage: &WebpageController,
    status_tx: &watch::Sender<PlaybackUpdateMessage>,
) -> bool {
    match event {
        // First frame is ready: stop spinning and fade the black overlay away
        // to reveal playback. This is the one state transition into Playing
        // that doesn't go through `IdleScreenController` (it neither shows
        // nor hides an idle screen), so it must publish explicitly --
        // everywhere else, a `Player` method's own `publish_status` call or
        // the idle-screen `on_change` callback already covers it.
        Event::PlaybackRestart => {
            overlay.mark_restarted();
            let _ = overlay.reveal();
            let _ = status_tx.send_replace(snapshot_status(mpv, webpage, idle.is_wallpaper_active()));
        }
        Event::EndFile(libmpv2::mpv_end_file_reason::Eof) => restore_idle_clock(idle, overlay),
        Event::Shutdown => return false,
        _ => {}
    }
    true
}

fn describe_playback_error(e: &libmpv2::Error) -> &'static str {
    use libmpv2::mpv_error;
    // Only the codes a failed network/media load actually produces are named
    // specially; anything else falls back to pointing at mpv's own log line.
    match e {
        libmpv2::Error::Raw(mpv_error::NothingToPlay) => {
            "nothing to play: mpv could not open any stream the URL resolved to \
             (the mpv log line above has the concrete cause, e.g. an HTTP 403)"
        }
        libmpv2::Error::Raw(mpv_error::LoadingFailed) => {
            "loading failed: mpv could not load/open this URL"
        }
        _ => "see the mpv log line above for the concrete cause",
    }
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A headless mpv core (`vo=null`/`ao=null`, no window or audio device),
/// sufficient to drive real `Player` behavior in a sandbox with no display
/// or sound hardware. Mirrors `Player::new`'s `keep-open` setting (needed for
/// the double-play regression test) and its `image-display-duration=inf`
/// (needed for the image-queue-item tests to see the same indefinite-hold
/// behavior production gets). `pub(crate)`, not private to this
/// module's own `tests` submodule, so `main.rs`'s tests can build a real
/// headless `Player` too rather than needing a second mock.
///
/// Several concurrency hazards have shown up as this suite grew to two
/// dozen-plus tests that each spin up one of these real cores: (1) libass's
/// default `auto` OSD font provider (used by the idle clock/spinner overlays,
/// `overlay.rs`) queries fontconfig, whose on-demand cache build is not safe
/// against many threads racing its first initialization at once -- in a
/// sandbox with no writable font cache directory (`nix build`'s checkPhase:
/// `HOME=/homeless-shelter`, no `/var/cache/fontconfig`) that reliably
/// crashed the whole test binary with a bare SIGSEGV inside fontconfig; (2)
/// even past that, many real mpv cores genuinely *alive* at once (not just
/// being created at once) still crashed the binary with an unrelated bare
/// SIGSEGV inside libmpv/ffmpeg, reproduced under both `nix build`'s sandbox
/// and plain `cargo test --release` outside it. `osd-font-provider=none`
/// below removes the fontconfig dependency entirely (tests never assert on
/// rendered glyphs -- no display to capture pixels from either, per
/// `AGENTS.md` -- only on overlay command success and state transitions, so
/// embedded/built-in fonts are sufficient); `.cargo/config.toml`'s
/// `RUST_TEST_THREADS=1` addresses the second hazard by never letting two of
/// these real cores be alive concurrently in the first place, which was
/// confirmed to make the whole suite pass reliably. Production
/// (`Player::new`) keeps the default `auto` font provider so the appliance
/// still renders with a real matched system font.
///
/// (3) A third, distinct source of the same class of hazard: `Player::play`'s
/// `spawn_metadata_lookup` (added for the play queue's title/length lookup)
/// used to fire an untracked, never-joined `std::thread::spawn` -- shelling
/// out to `yt-dlp` -- whenever a test queued a YouTube URL against a stub
/// `yt-dlp` (`with_browser_and_ytdlp`). `RUST_TEST_THREADS=1` only
/// serializes the test harness's own worker threads; it does nothing to stop
/// that leftover thread's fork/exec from still being in flight while the
/// *next* test's `headless_mpv()` initializes a fresh real core, which
/// reliably reproduced the same bare SIGSEGV (confirmed both under `nix
/// build`'s sandbox and plain `cargo test --release` outside it, same as
/// (2)). Fixed by giving `with_browser_and_ytdlp` a test-only synchronous
/// path (`spawn_metadata_lookup`'s `inline` parameter) that runs the lookup
/// on the calling thread instead of spawning one at all, rather than trying
/// to join a background thread the tests never captured a handle to; see
/// `metadata_lookup_never_leaves_a_background_thread_racing_a_later_real_mpv_core`.
/// Production (`Player::play`) still spawns the real background thread, since
/// queuing a video must never block on the lookup.
///
/// (4)/(5), found later (2026-12-02/03) investigating a fresh occurrence of the
/// same `SIGSEGV`: `IdleScreenController::show`'s ~1s idle-clock refresh
/// thread and `PlaybackOverlay::spawn_spinner`'s loading-spinner thread each
/// had the same shape as (3) -- an untracked `std::thread::spawn` whose
/// `JoinHandle` was simply discarded -- except each only exited on its own
/// *generation* changing (a later `show`/`hide`, or a later
/// `play`/`clear`/`reveal`), never on `Event::Shutdown`, so a test that
/// dropped `Player` before anything else touched that generation left it
/// genuinely still running, still periodically calling into `mpv`. Fixed the
/// same way as the watcher threads above (see `Player`'s `Drop` impl):
/// `IdleScreenController::shutdown_refresh_threads` and
/// `PlaybackOverlay::shutdown_spinner_threads` each set a sticky flag and
/// `unpark` (rather than wait out) every thread they have ever spawned, then
/// join all of them, called from `Player::Drop` before it sends `quit`. See
/// `idle_clock_and_spinner_threads_never_leave_a_background_thread_racing_a_later_real_mpv_core`.
/// **Fixing (4)/(5) (and (1)-(3)) did not eliminate the crash.** The actual
/// root cause was a `libmpv2` `create_client` use-after-free, found and fixed
/// separately (see AGENTS.md's entry on this bug for the valgrind evidence);
/// do not treat a future occurrence as explained by (1)-(5) without
/// confirming the current backtrace actually matches one of them.
#[cfg(test)]
pub(crate) fn headless_mpv() -> Arc<Mpv> {
    Arc::new(
        Mpv::with_initializer(|init| {
            init.set_property("vo", "null")?;
            init.set_property("ao", "null")?;
            init.set_property("idle", "yes")?;
            init.set_property("keep-open", "yes")?;
            init.set_property("image-display-duration", "inf")?;
            init.set_property("osd-font-provider", "none")?;
            Ok(())
        })
        .expect("failed to initialize headless mpv for test"),
    )
}

/// A `Player` over [`headless_mpv`], with the real (Chromium) browser engine
/// configured but never started by these tests, and its initial idle screen
/// showing (needed by the idle-screen test). `pub(crate)` for `main.rs`'s
/// push-path tests (see [`headless_mpv`]).
#[cfg(test)]
pub(crate) fn headless_player() -> Player {
    // No browser program that could exist: a test that accidentally trips
    // the unrouted-Play fallback fails to start an engine (and the watcher
    // logs it) instead of launching a real Chromium.
    let player = Player::with_browser(headless_mpv(), "/nonexistent/castoff-test-browser")
        .expect("create player");
    player
        .show_idle_screen(IdleScreen::Clock)
        .expect("show initial idle screen");
    player
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::*;

    /// [`headless_player`] with a caller-supplied browser engine program
    /// (see `stub_browser`) instead of Chromium.
    fn headless_player_with_browser(program: &Path) -> Player {
        let player = Player::with_browser(
            headless_mpv(),
            program.to_str().expect("stub browser path must be UTF-8"),
        )
        .expect("create player");
        player
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");
        player
    }

    /// [`headless_player_with_browser`], but also pointing `yt-dlp` at a
    /// caller-supplied stub (see `stub_ytdlp`) instead of a real `yt-dlp`.
    fn headless_player_with_ytdlp(browser_program: &Path, ytdlp_program: &Path) -> Player {
        let player = Player::with_browser_and_ytdlp(
            headless_mpv(),
            browser_program
                .to_str()
                .expect("stub browser path must be UTF-8"),
            ytdlp_program
                .to_str()
                .expect("stub yt-dlp path must be UTF-8"),
        )
        .expect("create player");
        player
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");
        player
    }

    /// A fresh scratch directory: tests share one process, so stub files
    /// must not be shared between them.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("castoff-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    /// Writes an executable stub standing in for the browser engine: it
    /// appends `"<pid> <argv...>"` to `stub.log` and then runs `body` (e.g.
    /// `sleep 300` to be terminated later, or `exit 0` to vanish). Lets these
    /// tests drive the server's real process orchestration -- spawn,
    /// supersede, terminate, spontaneous exit -- without a compositor; the
    /// real engine is covered end-to-end by `server/tests/webpage_display.rs`.
    fn stub_browser(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join(name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$$ $@\" >> \"{log}\"\n{body}\n",
                log = dir.join("stub.log").display(),
            ),
        )
        .expect("write stub browser");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make stub browser executable");
        script
    }

    /// Writes an executable stub standing in for `yt-dlp`, so
    /// `spawn_metadata_lookup`'s tests can drive it without a real `yt-dlp`
    /// binary or network access. Records its invocation to `<dir>/ytdlp.log`
    /// (so a test can wait for the (async) lookup to have actually run),
    /// prints `stdout_json` (a `yt-dlp -j`-shaped JSON line) and exits with
    /// `exit_code`.
    fn stub_ytdlp(dir: &Path, name: &str, stdout_json: &str, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join(name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> \"{log}\"\n\
                 cat <<'EOF'\n{stdout_json}\nEOF\n\
                 exit {exit_code}\n",
                log = dir.join("ytdlp.log").display(),
            ),
        )
        .expect("write stub yt-dlp");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make stub yt-dlp executable");
        script
    }

    /// Block until the stub browser has recorded its invocation(s), then
    /// return the log file's contents.
    fn wait_for_stub_log(dir: &Path) -> String {
        let log = dir.join("stub.log");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(contents) = std::fs::read_to_string(&log) {
                if !contents.trim().is_empty() {
                    return contents;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the stub browser engine was never started");
    }

    /// Poll the stub log until it contains `needle`; panics on timeout.
    fn wait_for_log_contains(dir: &Path, needle: &str) {
        let log = dir.join("stub.log");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let seen = std::fs::read_to_string(&log)
                .map(|contents| contents.contains(needle))
                .unwrap_or(false);
            if seen {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the stub browser log never contained {needle:?}");
    }

    /// Like [`stub_browser`], but the stub records the SIGTERM it receives and
    /// lingers `term_delay_secs` before exiting, so a test can hold one
    /// operation inside its terminate-and-wait window.
    fn stub_browser_lingering_on_term(dir: &Path, name: &str, term_delay_secs: u64) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join(name);
        let log = dir.join("stub.log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 trap 'echo \"term $$\" >> \"{log}\"; sleep {delay}; exit 0' TERM\n\
                 echo \"$$ $@\" >> \"{log}\"\n\
                 while true; do sleep 1; done\n",
                log = log.display(),
                delay = term_delay_secs,
            ),
        )
        .expect("write stub browser");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make stub browser executable");
        script
    }

    /// The pid the stub browser reported, parsed from `wait_for_stub_log`'s
    /// first invocation line.
    fn stub_pid(invocation: &str) -> u32 {
        invocation
            .split_whitespace()
            .next()
            .expect("stub log has a pid")
            .parse()
            .expect("stub pid is a number")
    }

    fn process_is_alive(pid: u32) -> bool {
        Path::new("/proc").join(pid.to_string()).exists()
    }

    fn wait_until_process_gone(pid: u32, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !process_is_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what} (pid {pid}) to exit");
    }

    fn webpage_play(url: &str) -> PlayMessage {
        PlayMessage {
            container: Some("text/html".to_string()),
            url: Some(url.to_string()),
            ..Default::default()
        }
    }

    /// A `Play` the way a client that only knows a URL sends it: no
    /// `container`, so the server decides the route itself.
    fn unclassified_play(url: &str) -> PlayMessage {
        PlayMessage {
            url: Some(url.to_string()),
            ..Default::default()
        }
    }

    /// A URL nothing can serve: mpv fails on it immediately (connection
    /// refused), which is what makes it a fast, deterministic stand-in for
    /// "not media" in these tests.
    const UNREACHABLE_URL: &str = "http://127.0.0.1:1/not-media";

    /// Poll `player`'s idle screen for up to 5s until it equals `expected`;
    /// panics on timeout. Needed because the eof-watch thread that brings
    /// the idle screen back after a natural end-of-file runs asynchronously.
    fn wait_until_idle_screen(player: &Player, expected: Option<IdleScreen>, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if player.idle_screen() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {what}");
    }

    /// Poll the queue's `current_index` for up to 30s until it equals
    /// `expected`; panics on timeout. The same generous window as
    /// `wait_until_loading_cleared`, since the queue position only settles
    /// once the async load failure it depends on has resolved.
    fn wait_until_queue_position(player: &Player, expected: Option<usize>, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if player.queue_state().current_index == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {what}");
    }

    /// Poll `mpv` for up to 5s until `pred` is true; panics on timeout so a
    /// stuck test fails fast instead of hanging.
    fn wait_until(mpv: &Mpv, pred: impl FnMut(&Mpv) -> bool, what: &str) {
        wait_until_timeout(mpv, Duration::from_secs(5), pred, what)
    }

    /// Poll `player`'s loading overlay for up to 30s until it is down; panics
    /// on timeout. The generous window covers a genuinely failing network
    /// load (`MPV_ERROR_NOTHING_TO_PLAY` after DNS/connect failure) in a
    /// sandbox with no network, which can take a while to give up.
    fn wait_until_loading_cleared(player: &Player, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if !player.loading_overlay_active() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {what}");
    }

    /// A minimal, valid 8kHz mono PCM WAV of `seconds` seconds of silence,
    /// built by hand so the tests need no media fixture on disk or encoder on
    /// `PATH`.
    fn silent_wav(seconds: u32) -> Vec<u8> {
        const SAMPLE_RATE: u32 = 8000;
        const CHANNELS: u16 = 1;
        const BITS: u16 = 16;
        let data_len = SAMPLE_RATE * seconds * CHANNELS as u32 * (BITS as u32 / 8);
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&CHANNELS.to_le_bytes());
        wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        wav.extend_from_slice(&(SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8)).to_le_bytes());
        wav.extend_from_slice(&(CHANNELS * BITS / 8).to_le_bytes()); // block align
        wav.extend_from_slice(&BITS.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        wav
    }

    /// Serve one HTTP request over a loopback port, but hold the response
    /// until the test releases it: the handler reads the request, signals
    /// `request_seen`, then blocks on `release` before sending any response
    /// bytes. That makes "the load is in flight and not a single response byte
    /// has arrived yet" a deterministic state to assert on, rather than a
    /// race against a fixed sleep. Returns the `http://` URL to hand to
    /// `Play` plus the two channels.
    #[allow(clippy::type_complexity)]
    fn spawn_gated_http_source(
        body: Vec<u8>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test http server");
        let addr = listener.local_addr().expect("local addr");
        let (request_seen_tx, request_seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = request_seen_tx.send(());
            let _ = release_rx.recv();
            let header = format!(
                "HTTP/1.0 200 OK\r\nContent-Type: audio/wav\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        (
            format!("http://{addr}/test.wav"),
            request_seen_rx,
            release_tx,
        )
    }

    /// Like `wait_until`, but with a caller-chosen timeout -- for cases (e.g.
    /// a real network `yt-dlp` resolution) where 5s can be too tight.
    fn wait_until_timeout(
        mpv: &Mpv,
        timeout: Duration,
        mut pred: impl FnMut(&Mpv) -> bool,
        what: &str,
    ) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred(mpv) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {what}");
    }

    /// A real, playable YUV4MPEG2 (`y4m`) media stream: a plain-text header
    /// plus raw BT.601 frames, which mpv/ffmpeg's yuv4mpeg demuxer recognizes
    /// by magic bytes (no file extension or video MIME type needed).
    fn y4m_stream(frames: usize) -> Vec<u8> {
        const WIDTH: usize = 160;
        const HEIGHT: usize = 90;
        let mut video =
            format!("YUV4MPEG2 W{WIDTH} H{HEIGHT} F25:1 Ip A1:1 C420mpeg2\n").into_bytes();
        for _ in 0..frames {
            video.extend_from_slice(b"FRAME\n");
            video.extend(std::iter::repeat_n(145u8, WIDTH * HEIGHT));
            video.extend(std::iter::repeat_n(54u8, (WIDTH / 2) * (HEIGHT / 2)));
            video.extend(std::iter::repeat_n(34u8, (WIDTH / 2) * (HEIGHT / 2)));
        }
        video
    }

    /// A real, decodable 1x1 PNG (the minimal valid PNG byte stream), so
    /// image-routing tests exercise mpv actually opening and displaying a
    /// static image file, not just an explicit `container` skipping the
    /// browser regardless of whether the "media" attempt itself succeeds.
    const MINIMAL_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xb5,
        0x1c, 0x0c, 0x02, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64,
        0x60, 0x00, 0x00, 0x00, 0x06, 0x00, 0x02, 0x30, 0x81, 0xd0, 0x2f, 0x00, 0x00, 0x00, 0x00,
        0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// A CRC-32 (the IEEE 802.3/zlib/PNG polynomial), needed to hand-build a
    /// PNG chunk for `minimal_png_with_exif_date`'s inserted `eXIf` chunk --
    /// not worth a dependency for one test fixture.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// `MINIMAL_PNG` with a real EXIF `DateTimeOriginal` of `date` embedded
    /// in PNG's own `eXIf` ancillary chunk (inserted right after `IHDR`,
    /// before `IDAT` -- `exif::Reader` reads PNG's `eXIf` chunk directly, see
    /// `photo_metadata.rs`'s doc comment). Still the exact same decodable 1x1
    /// pixel stream as `MINIMAL_PNG`, so mpv's real `idle-active` transition
    /// used to detect wallpaper rotation below stays just as deterministic
    /// as the plain-`MINIMAL_PNG` rotation test's.
    fn minimal_png_with_exif_date(date: &[u8; 19]) -> Vec<u8> {
        let exif_tiff =
            crate::photo_metadata::build_tiff_with_date_field(0x9003 /* DateTimeOriginal */, date);
        let mut type_and_data = Vec::with_capacity(4 + exif_tiff.len());
        type_and_data.extend_from_slice(b"eXIf");
        type_and_data.extend_from_slice(&exif_tiff);
        let mut chunk = Vec::with_capacity(4 + type_and_data.len() + 4);
        chunk.extend_from_slice(&(exif_tiff.len() as u32).to_be_bytes());
        chunk.extend_from_slice(&type_and_data);
        chunk.extend_from_slice(&crc32(&type_and_data).to_be_bytes());

        const IHDR_END: usize = 33; // PNG signature (8) + IHDR chunk (25).
        let mut png = MINIMAL_PNG[..IHDR_END].to_vec();
        png.extend_from_slice(&chunk);
        png.extend_from_slice(&MINIMAL_PNG[IHDR_END..]);
        png
    }

    /// `MINIMAL_PNG` with a real GPS EXIF fix embedded the same way
    /// `minimal_png_with_exif_date` embeds a capture date, but via
    /// `photo_metadata::build_tiff_with_gps_field` -- exercises the
    /// end-to-end wallpaper-rotation path for the location label the same
    /// way that sibling fixture exercises it for the date label.
    fn minimal_png_with_exif_gps(
        lat_dms: [(u32, u32); 3],
        lat_ref: u8,
        lon_dms: [(u32, u32); 3],
        lon_ref: u8,
    ) -> Vec<u8> {
        let exif_tiff =
            crate::photo_metadata::build_tiff_with_gps_field(lat_dms, lat_ref, lon_dms, lon_ref);
        let mut type_and_data = Vec::with_capacity(4 + exif_tiff.len());
        type_and_data.extend_from_slice(b"eXIf");
        type_and_data.extend_from_slice(&exif_tiff);
        let mut chunk = Vec::with_capacity(4 + type_and_data.len() + 4);
        chunk.extend_from_slice(&(exif_tiff.len() as u32).to_be_bytes());
        chunk.extend_from_slice(&type_and_data);
        chunk.extend_from_slice(&crc32(&type_and_data).to_be_bytes());

        const IHDR_END: usize = 33; // PNG signature (8) + IHDR chunk (25).
        let mut png = MINIMAL_PNG[..IHDR_END].to_vec();
        png.extend_from_slice(&chunk);
        png.extend_from_slice(&MINIMAL_PNG[IHDR_END..]);
        png
    }

    /// A loopback HTTP server that serves `body` with a `Content-Length`, like
    /// a plain media file host. Returns the port it is listening on.
    fn serve_media(body: Vec<u8>) -> u16 {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind media server");
        let port = listener.local_addr().expect("local addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        port
    }

    /// A one-way latch: a test trips it once and every connection
    /// `serve_gated_failure`'s server is holding -- or accepts afterwards --
    /// is answered. A `Condvar` rather than a channel because a release has
    /// to cover however many connections mpv opens: with `yt-dlp` on `PATH`
    /// mpv's `ytdl_hook` may probe the URL before the media connection, and a
    /// single-shot wakeup would leave the later one hanging forever.
    struct Gate {
        released: Mutex<bool>,
        cv: std::sync::Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                released: Mutex::new(false),
                cv: std::sync::Condvar::new(),
            })
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cv.notify_all();
        }

        fn wait(&self) {
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.cv.wait(released).unwrap();
            }
        }
    }

    /// A loopback HTTP server that accepts every request, tells the test each
    /// one arrived, then blocks until the test releases the gate before
    /// answering `500 Internal Server Error`.
    ///
    /// Holding the request open is what makes "mpv was handed the URL"
    /// observable without a race: while the server waits, mpv's load is
    /// genuinely in flight and `path` still names the URL, no matter how
    /// slowly the test gets around to reading it. A fast failure is exactly
    /// what can't be asserted on -- mpv clears `path` the moment the load
    /// ends, so a poll only wins if something (e.g. `yt-dlp` being on `PATH`,
    /// which is *not* true in the Nix build sandbox) happens to delay the
    /// failure. Answering `500` then fails the load with an error, which is
    /// what the server's media-vs-web-page decision keys on.
    ///
    /// Returns the port, a receiver that yields whenever a request arrives,
    /// and the gate that lets the held requests be answered.
    fn serve_gated_failure() -> (u16, std::sync::mpsc::Receiver<()>, Arc<Gate>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gated server");
        let port = listener.local_addr().expect("local addr").port();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let gate = Gate::new();
        let server_gate = Arc::clone(&gate);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let _ = accepted_tx.send(());
                server_gate.wait();
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\n\
                      Content-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
            }
        });
        (port, accepted_rx, gate)
    }

    #[test]
    fn play_rejects_inline_content_without_url() {
        let player = headless_player();
        let msg = PlayMessage {
            content: Some("<MPD>...</MPD>".to_string()),
            ..Default::default()
        };

        let err = player.play(&msg).expect_err("content-only play must fail");
        assert!(
            err.to_string().contains("inline `content`"),
            "unexpected error: {err}"
        );

        // The rejected message must never have reached mpv as a playback target:
        // the core stays idle rather than treating the manifest text as a path.
        let idle: bool = player.mpv.get_property("idle-active").unwrap_or(false);
        assert!(idle, "mpv should remain idle after a rejected play() call");
    }

    #[test]
    fn play_with_url_hands_the_url_to_mpv_and_leaves_idle_state() {
        let player = headless_player();
        // The loopback server holds its answer until released, so the load
        // stays genuinely in flight (and mpv's `path` stays set) long enough
        // to observe; a fast failure could clear the property first.
        let (port, accepted, gate) = serve_gated_failure();
        let url = format!("http://127.0.0.1:{port}/does-not-exist.mp4");
        let msg = PlayMessage {
            // An explicit media MIME type keeps this on the media path -- an
            // *unclassified* Play would instead be routed by the server, see
            // `unclassified_play_tries_media_before_falling_back_to_the_browser`.
            container: Some("video/mp4".to_string()),
            url: Some(url.clone()),
            ..Default::default()
        };

        // A real (if unreachable) URL is accepted and queued for playback,
        // unlike the `content`-only case above; mpv is the one that gets it.
        player.play(&msg).expect("play with a url must be accepted");
        accepted
            .recv_timeout(Duration::from_secs(5))
            .expect("mpv to reach the loopback server");
        assert_eq!(
            player
                .mpv
                .get_property::<String>("path")
                .unwrap_or_default(),
            url,
            "mpv must hold the URL as its in-flight media target"
        );
        gate.release();
        // ... and it stays on the media path: an explicit media container
        // never falls back to the browser, however the load ends.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!player.webpage_active());
    }

    /// The status watch must hold the current state even while no sender is
    /// connected (the server is the only writer between connections). Tokio's
    /// `watch::Sender::send` leaves the watched value unchanged when there are
    /// zero receivers, so a sender that connects mid-playback would otherwise
    /// be seeded with a stale `Idle` and never corrected during steady play.
    #[test]
    fn status_watch_holds_current_state_with_no_subscribers() {
        let player = headless_player();
        // Zero receivers: `build` drops its own initial receiver, and no
        // other subscriber exists. Seed a distinct value so the assertion
        // below can tell a real update from the initial snapshot.
        player.status_tx.send_replace(PlaybackUpdateMessage {
            generation_time: 1,
            state: PlaybackState::Paused,
            time: None,
            duration: None,
            speed: None,
        });

        player.publish_status();

        let rx = player.subscribe_status();
        assert_eq!(
            rx.borrow().state,
            player.status().state,
            "publish_status must replace the watched value with no subscribers"
        );
        assert_eq!(
            rx.borrow().state,
            PlaybackState::Idle,
            "a fresh idle player must publish Idle, not the seeded value"
        );
    }

    /// Regression test for a bug where a second `Play` after the first clip
    /// finished loaded correctly but never advanced past its first frame
    /// (silent black screen, no error): `keep-open=yes` leaves `pause=true`
    /// once a clip hits EOF, and mpv does not reset that property on the next
    /// `loadfile`, so the freshly loaded second clip inherited the stale
    /// pause. Uses a synthetic, network-free `lavfi` test source (no real
    /// video file needed) so this runs headless in CI.
    #[test]
    fn second_play_after_first_reaches_eof_is_not_left_paused() {
        let player = headless_player();
        let msg = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=1".to_string()),
            ..Default::default()
        };

        player.play(&msg).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property("eof-reached").unwrap_or(false),
            "first clip to reach eof",
        );
        // Sanity check on the test's own premise: `keep-open` should indeed
        // leave mpv paused at eof, otherwise this test is not exercising the
        // bug it claims to.
        assert!(
            player.mpv.get_property::<bool>("pause").unwrap_or(false),
            "sanity: keep-open=yes should pause mpv once eof is reached"
        );

        player.play(&msg).expect("second play");

        // Poll rather than a single synchronous read: the replayed clip is
        // itself only 1s long, and `keep-open=yes` re-pauses mpv the instant
        // it reaches its own eof, so an unlucky scheduling stall of ~1s
        // between the unpause call and the read could let the clip reach
        // eof and re-pause before a single check saw it unpaused --
        // indistinguishable from the real bug this test guards against, but
        // actually just insufficient margin. `wait_until`'s default 5s
        // budget is far wider than any realistic stall.
        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("pause").unwrap_or(true),
            "second play() to unpause the reloaded clip's first frame",
        );
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "second clip's playback time to advance past its first frame",
        );
    }

    /// Exercises the idle screen through all three triggers the spec calls
    /// for -- startup, natural end-of-file with nothing queued, and Stop --
    /// plus the one place it must disappear (a real Play). `show`/`hide`
    /// each round-trip through a real `mpv.command("osd-overlay", ...)` call
    /// (propagating any mpv error via `?`), and the eof case is driven by
    /// mpv's own `eof-reached` property flipping on a real synthetic clip
    /// rather than the test calling `show_idle_screen` itself, so this is
    /// checking that the real wiring fires at the right moments, not just
    /// that some function was called. (A headless `vo=null`/`ao=null` mpv
    /// core never produces a paintable frame -- confirmed empirically:
    /// `screenshot-to-file` errors out even while idle with `force-window`
    /// -- so there is no way to also assert on rendered pixels here.)
    #[test]
    fn idle_screen_appears_when_idle_and_disappears_once_playback_starts() {
        let player = headless_player();

        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "clock must be showing at startup, before any Play"
        );

        let msg = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=1".to_string()),
            ..Default::default()
        };
        player.play(&msg).expect("first play");
        assert_eq!(
            player.idle_screen(),
            None,
            "idle screen must be hidden once playback actually starts"
        );

        // Let the clip run to completion. `keep-open=yes` pauses mpv at eof
        // instead of unloading it, and nothing else queues a next file, so
        // the eof-watch thread should bring the clock back on its own.
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property("eof-reached").unwrap_or(false),
            "clip to reach eof",
        );
        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "idle screen to return after end-of-file with nothing queued next",
        );

        player.play(&msg).expect("second play");
        assert_eq!(
            player.idle_screen(),
            None,
            "idle screen must be hidden again once replay starts"
        );

        player.stop().expect("stop");
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "clock must return after an explicit Stop"
        );
    }

    /// Run `action` while sampling `player.loading_overlay_active()` at high
    /// frequency, and report whether the loading/fade overlay ever came up.
    /// The overlay only exists *during* a blocking `stop()` (it is torn down
    /// before the call returns), so whether a Stop took the fade path is not
    /// observable afterwards; this samples the real state while it runs.
    fn overlay_came_up_during(player: &Player, action: impl FnOnce()) -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::TryRecvError;

        let saw = AtomicBool::new(false);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let saw = &saw;
            scope.spawn(move || loop {
                if player.loading_overlay_active() {
                    saw.store(true, Ordering::SeqCst);
                }
                match done_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => {
                        if player.loading_overlay_active() {
                            saw.store(true, Ordering::SeqCst);
                        }
                        return;
                    }
                    Err(TryRecvError::Empty) => {}
                }
                std::thread::sleep(Duration::from_millis(2));
            });
            action();
            let _ = done_tx.send(());
        });
        saw.load(Ordering::SeqCst)
    }

    /// Regression test: a Stop after a clip has already ended must not blink
    /// the screen. `keep-open=yes` leaves mpv paused at the last frame (so
    /// `idle-active` is still false) while the eof watcher has already put the
    /// idle clock back; the old `was_playing = !idle-active` check therefore
    /// concealed the visible clock to black and faded it straight back in. The
    /// fade/loading overlay is the only thing that blacks the screen on a
    /// Stop, so it must never become active here, and the clock must stay up.
    #[test]
    fn stop_after_end_of_file_does_not_blink_the_idle_clock() {
        let player = headless_player();
        let msg = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=1".to_string()),
            ..Default::default()
        };
        player.play(&msg).expect("play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property("eof-reached").unwrap_or(false),
            "clip to reach eof",
        );
        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "clock to return after end-of-file",
        );
        // Sanity check on the test's own premise: with `keep-open=yes` mpv is
        // still not `idle-active` at this point, so the old
        // `was_playing = !idle-active` check did take the blink path.
        assert!(
            !player
                .mpv
                .get_property::<bool>("idle-active")
                .unwrap_or(true),
            "sanity: keep-open leaves mpv non-idle at eof, which caused the blink"
        );

        assert!(
            !overlay_came_up_during(&player, || player.stop().expect("stop")),
            "a Stop after end-of-file must not conceal the clock to black"
        );
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the clock must stay up across a no-op Stop"
        );
    }

    /// The other direction of the no-op rule: a Stop while playback is
    /// genuinely on screen must still take the fade path (video out through
    /// black, clock in) and land on the idle clock.
    #[test]
    fn stop_while_playing_fades_out_to_the_idle_clock() {
        let player = headless_player();
        let msg = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&msg).expect("play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.1,
            "playback to start",
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "the clock is hidden while the video plays"
        );

        assert!(
            overlay_came_up_during(&player, || player.stop().expect("stop")),
            "a Stop during playback must fade through the overlay"
        );
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the clock must return after the fade"
        );
    }

    /// Verifies real YouTube playback end-to-end through mpv's built-in
    /// `ytdl_hook` (see docs/DEVELOPMENT.md's "How YouTube playback works"): no server
    /// code shells out to `yt-dlp` itself, mpv's bundled Lua script does,
    /// automatically, for any URL it doesn't recognize as directly playable.
    /// Requires network access and `yt-dlp` on `PATH` (already the case in
    /// `nix develop`'s dev shell -- see `devShells.default` in flake.nix),
    /// so this is `#[ignore]`d by default: the sandboxed `nix build`/
    /// `nix flake check` checkPhase has no network access, and `yt-dlp` is a
    /// runtime-only dependency (see flake.nix), not a build input. Run with
    /// `nix develop -c cargo test -- --ignored`.
    #[test]
    #[ignore = "requires network access and yt-dlp on PATH; run with `cargo test -- --ignored`"]
    fn real_youtube_url_resolves_and_plays_via_ytdl_hook() {
        let player = headless_player();
        let msg = PlayMessage {
            // "Me at the zoo", the first video ever uploaded to YouTube:
            // short (19s), extremely unlikely to ever be removed -- a stable
            // target for this test.
            url: Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string()),
            ..Default::default()
        };

        player
            .play(&msg)
            .expect("play with a youtube url must be accepted");

        // `duration` is only known once ytdl_hook has resolved a real,
        // direct media URL via `yt-dlp` and mpv has opened it -- a bare
        // subprocess spawn with no real resolution wouldn't produce this.
        wait_until_timeout(
            &player.mpv,
            Duration::from_secs(30),
            |mpv| mpv.get_property::<f64>("duration").unwrap_or(0.0) > 0.0,
            "duration to be known (ytdl_hook resolved a real stream)",
        );
        let duration: f64 = player.mpv.get_property("duration").unwrap();
        assert!(
            (15.0..25.0).contains(&duration),
            "expected ~19s duration for the known test video, got {duration}"
        );

        wait_until_timeout(
            &player.mpv,
            Duration::from_secs(15),
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.5,
            "playback time-pos to advance",
        );
    }

    /// Verifies the actual fix this module exists for: with no hardware
    /// codec cap, mpv's/`ytdl_hook`'s own default `ytdl-format` prefers AV1
    /// over H.264 even for this tiny, 240p-only test video (confirmed
    /// independently outside the server by driving plain `yt-dlp`/`mpv`
    /// directly against the same URL: `yt-dlp -f "bestvideo+bestaudio/best"`
    /// selects `av01...`) -- exactly the codec the Odroid C2 investigation
    /// found saturating a weak CPU in software (`dav1d`). Setting
    /// `CASTOFF_MPV_HW_CODECS=h264` (the override a real board without a
    /// `/dev/video*` V4L2 M2M node, like this sandbox, would need in place
    /// of the runtime probe) makes a *second*, otherwise-identical `play()`
    /// through the real server code path (`play_media`'s
    /// `video_format::resolve_ytdl_format` call, `server/src/player.rs`)
    /// land on H.264 instead -- read back from mpv's own `video-format`
    /// property, which names the codec mpv actually decoded, not merely
    /// what `ytdl-format` was programmed to prefer. Requires network access
    /// and `yt-dlp` on `PATH`, same as its neighbor above.
    #[test]
    #[ignore = "requires network access and yt-dlp on PATH; run with `cargo test -- --ignored`"]
    fn hw_codec_cap_env_override_steers_real_youtube_playback_away_from_av1() {
        const YOUTUBE_URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";

        // Baseline: no cap set, so `resolve_hw_codecs` falls through to the
        // V4L2 probe, which finds nothing on this machine (no `/dev/video*`)
        // and leaves `ytdl-format` unrestricted.
        std::env::remove_var("CASTOFF_MPV_HW_CODECS");
        let baseline_player = headless_player();
        baseline_player
            .play(&PlayMessage {
                url: Some(YOUTUBE_URL.to_string()),
                ..Default::default()
            })
            .expect("play with a youtube url must be accepted");
        wait_until_timeout(
            &baseline_player.mpv,
            Duration::from_secs(30),
            |mpv| mpv.get_property::<f64>("duration").unwrap_or(0.0) > 0.0,
            "duration to be known (ytdl_hook resolved a real stream)",
        );
        wait_until_timeout(
            &baseline_player.mpv,
            Duration::from_secs(15),
            |mpv| mpv.get_property::<String>("video-format").is_ok(),
            "video-format to be known",
        );
        let baseline_format: String = baseline_player.mpv.get_property("video-format").unwrap();
        assert_eq!(
            baseline_format, "av1",
            "expected the uncapped default to pick this video's AV1 variant \
             (independently confirmed via a direct yt-dlp/mpv run against the same URL); \
             got {baseline_format}"
        );
        drop(baseline_player);

        // Capped: the override steers the same URL's selection to H.264.
        std::env::set_var("CASTOFF_MPV_HW_CODECS", "h264");
        let capped_player = headless_player();
        capped_player
            .play(&PlayMessage {
                url: Some(YOUTUBE_URL.to_string()),
                ..Default::default()
            })
            .expect("play with a youtube url must be accepted");
        wait_until_timeout(
            &capped_player.mpv,
            Duration::from_secs(30),
            |mpv| mpv.get_property::<f64>("duration").unwrap_or(0.0) > 0.0,
            "duration to be known (ytdl_hook resolved a real stream)",
        );
        wait_until_timeout(
            &capped_player.mpv,
            Duration::from_secs(15),
            |mpv| mpv.get_property::<String>("video-format").is_ok(),
            "video-format to be known",
        );
        let capped_format: String = capped_player.mpv.get_property("video-format").unwrap();
        std::env::remove_var("CASTOFF_MPV_HW_CODECS");
        assert_eq!(
            capped_format, "h264",
            "CASTOFF_MPV_HW_CODECS=h264 must steer real YouTube playback to an H.264 \
             variant instead of this video's default AV1 one; got {capped_format}"
        );
    }

    /// Regression test for ordering between concurrent `play()` calls (one
    /// per FCast connection, see `main.rs`'s per-connection
    /// `spawn_blocking`): the operation lock must serialize whole plays, so
    /// whatever mpv ends up on is exactly the load `Routing` recorded last,
    /// never an older submission's. Hammers `play()` from many threads at
    /// once, releasing them together via a `Barrier` to maximize
    /// interleaving, and asserts after every round that mpv's actual `path`
    /// and playlist entry still match `Routing`'s newest submission.
    #[test]
    fn concurrent_plays_leave_mpv_on_the_last_submitted_load() {
        let player = headless_player();
        const THREADS: usize = 8;
        const ROUNDS: usize = 30;

        for round in 0..ROUNDS {
            let barrier = std::sync::Barrier::new(THREADS);
            std::thread::scope(|scope| {
                for i in 0..THREADS {
                    let barrier = &barrier;
                    let player = &player;
                    scope.spawn(move || {
                        // The `duration` decimal encodes `(round, i)` uniquely
                        // (just to make each url distinguishable to mpv/us);
                        // it plays no role in the race being tested.
                        let uid = round * THREADS + i;
                        let msg = PlayMessage {
                            url: Some(format!(
                                "av://lavfi:testsrc=size=64x64:rate=10:duration={:.3}",
                                600.0 + uid as f64 * 0.001
                            )),
                            ..Default::default()
                        };
                        barrier.wait();
                        player.play(&msg).expect("play");
                    });
                }
            });

            // Let mpv's command queue settle so its `path` property reflects
            // the most recently submitted `loadfile`.
            wait_until(
                &player.mpv,
                {
                    let mut last_seen = String::new();
                    let mut stable_polls = 0;
                    move |mpv| {
                        let path: String = mpv.get_property("path").unwrap_or_default();
                        if path == last_seen {
                            stable_polls += 1;
                        } else {
                            stable_polls = 0;
                            last_seen = path;
                        }
                        stable_polls >= 3
                    }
                },
                "mpv path property to settle",
            );

            let mpv_path: String = player.mpv.get_property("path").unwrap_or_default();
            let mpv_entry: i64 = player.mpv.get_property("playlist/0/id").unwrap_or_default();
            let (url, entry_id) = {
                let routing = player.routing.lock().unwrap();
                let load = routing
                    .current
                    .as_ref()
                    .expect("the last submitted load must still be tracked");
                (load.url.clone(), load.entry_id)
            };
            assert_eq!(
                mpv_path, url,
                "round {round}: mpv must be on the URL of the last submitted load"
            );
            assert_eq!(
                Some(mpv_entry),
                entry_id,
                "round {round}: mpv's playlist entry must be the one Routing recorded"
            );
        }
    }

    /// A webpage `Play` (see `fcast::PlayMessage::explicit_target`) must
    /// start the browser engine on the page's URL, keep mpv on the idle clock
    /// *behind* it (so a clean hand-off needs no work when the page goes
    /// away), report Playing -- not the Idle mpv itself is in -- to the
    /// sender, and a `Stop` must terminate the engine's whole process group
    /// again.
    #[test]
    fn webpage_play_starts_the_browser_engine_and_stop_terminates_it() {
        let dir = scratch_dir("webpage-play");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("a webpage play must be accepted");

        assert!(
            player.webpage_active(),
            "the browser engine must be running"
        );
        let invocation = wait_for_stub_log(&dir);
        let pid = stub_pid(&invocation);
        assert!(
            invocation.contains("--app=http://127.0.0.1:9/dashboard"),
            "the engine must be handed the page's URL: {invocation}"
        );
        assert!(
            invocation.contains("--kiosk"),
            "the engine must run as a fullscreen kiosk client: {invocation}"
        );
        assert!(process_is_alive(pid), "the engine process must be running");

        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the idle clock must stay up behind the page, ready for the hand-off"
        );
        assert_eq!(
            player.status().state,
            PlaybackState::Playing,
            "a displayed page is Playing from the sender's point of view"
        );

        player.stop().expect("stop must terminate the engine");
        assert!(!player.webpage_active());
        wait_until_process_gone(pid, "the browser engine");
        assert_eq!(player.idle_screen(), Some(IdleScreen::Clock));
        assert_eq!(player.status().state, PlaybackState::Idle);
    }

    /// A minimal mock Jellyfin server for routing tests: serves exactly
    /// `responses.len()` requests in order, reporting each request's URL
    /// (and, for `Command` posts, its JSON body) back over `received` so a
    /// test can assert which REST call `Player` actually made, without
    /// re-testing `jellyfin.rs`'s own request-shape coverage here.
    /// A mock Jellyfin server for routing tests: cycles through `responses`
    /// indefinitely (so an incidental extra poll -- e.g. the `publish_status`
    /// every `Player` method already issues, which now also polls Jellyfin's
    /// now-playing state -- never starves a later, deliberately-asserted
    /// request of a reply) and reports each request's URL plus body over
    /// `received` so a test can see what `Player` actually sent, without
    /// re-testing `jellyfin.rs`'s own request-shape coverage here.
    ///
    /// Polls with a short timeout rather than blocking on `recv()` so
    /// `Drop` can always ask the server thread to stop and have it actually
    /// notice, instead of risking a join that hangs forever on a `recv()`
    /// with no further request coming.
    struct MockJellyfin {
        addr: String,
        received: std::sync::mpsc::Receiver<String>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockJellyfin {
        fn serving(responses: Vec<serde_json::Value>) -> Self {
            assert!(!responses.is_empty(), "serving() needs at least one response");
            let server = tiny_http::Server::http("127.0.0.1:0").expect("bind mock Jellyfin");
            let addr = server.server_addr().to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                use std::sync::atomic::Ordering;
                let mut bodies = responses.into_iter().cycle();
                while !thread_stop.load(Ordering::Relaxed) {
                    let Ok(Some(mut request)) = server.recv_timeout(Duration::from_millis(100))
                    else {
                        continue;
                    };
                    let mut observed = request.url().to_string();
                    let mut read_body = String::new();
                    if request.as_reader().read_to_string(&mut read_body).is_ok()
                        && !read_body.is_empty()
                    {
                        observed.push('\n');
                        observed.push_str(&read_body);
                    }
                    let _ = tx.send(observed);
                    let body = bodies.next().expect("cycle never ends");
                    let _ = request.respond(tiny_http::Response::from_string(body.to_string()));
                }
            });
            Self {
                addr,
                received: rx,
                stop,
                handle: Some(handle),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        /// Drain received requests until one contains `substr`, so a test
        /// isn't coupled to exactly how many incidental requests (e.g.
        /// status polls) precede the one it actually cares about.
        fn next_matching(&self, substr: &str) -> String {
            for _ in 0..20 {
                let req = self
                    .received
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the mock Jellyfin server must have received a request");
                if req.contains(substr) {
                    return req;
                }
            }
            panic!("no request matching {substr:?} seen within 20 requests");
        }
    }

    impl Drop for MockJellyfin {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// A mock Jellyfin server whose response can be swapped at runtime via
    /// `set_response`, for the one test that needs the *same* session to
    /// start reporting a `NowPlayingItem` with no queue mutation (and so no
    /// `queue_state_message` republish) in between -- `MockJellyfin::serving`
    /// cycles through a fixed list and can't model "the server's answer
    /// changed because the tab did something, not because castoff did".
    struct SwitchableJellyfin {
        addr: String,
        response: Arc<Mutex<serde_json::Value>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl SwitchableJellyfin {
        fn serving(initial: serde_json::Value) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").expect("bind mock Jellyfin");
            let addr = server.server_addr().to_string();
            let response = Arc::new(Mutex::new(initial));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_response = Arc::clone(&response);
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                use std::sync::atomic::Ordering;
                while !thread_stop.load(Ordering::Relaxed) {
                    let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100))
                    else {
                        continue;
                    };
                    let body = thread_response.lock().unwrap().clone();
                    let _ = request.respond(tiny_http::Response::from_string(body.to_string()));
                }
            });
            Self {
                addr,
                response,
                stop,
                handle: Some(handle),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn set_response(&self, value: serde_json::Value) {
            *self.response.lock().unwrap() = value;
        }
    }

    impl Drop for SwitchableJellyfin {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// [`headless_player_with_browser`], but with a `JellyfinSession`
    /// supplied instead of a fresh, logged-out one -- so routing tests can
    /// pre-authenticate it against a mock server.
    fn headless_player_with_browser_and_jellyfin(
        program: &Path,
        jellyfin: Arc<crate::jellyfin::JellyfinSession>,
    ) -> Player {
        let player = Player::with_browser_and_jellyfin(
            headless_mpv(),
            program.to_str().expect("stub browser path must be UTF-8"),
            jellyfin,
        )
        .expect("create player");
        player
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");
        player
    }

    /// [`headless_player_with_browser_and_jellyfin`], but also pointing
    /// `yt-dlp` at a caller-supplied stub (see `stub_ytdlp`), run inline --
    /// for tests exercising the metadata lookup's own queue republish while
    /// a Jellyfin page is displayed.
    fn headless_player_with_browser_jellyfin_and_ytdlp(
        browser_program: &Path,
        jellyfin: Arc<crate::jellyfin::JellyfinSession>,
        ytdlp_program: &Path,
    ) -> Player {
        let player = Player::with_browser_jellyfin_and_ytdlp(
            headless_mpv(),
            browser_program
                .to_str()
                .expect("stub browser path must be UTF-8"),
            jellyfin,
            ytdlp_program
                .to_str()
                .expect("stub yt-dlp path must be UTF-8"),
        )
        .expect("create player");
        player
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");
        player
    }

    /// `pause`/`resume`/`seek`/`set_volume` must route to the Jellyfin
    /// Session REST API, not mpv, once a page from the logged-in Jellyfin
    /// server's own origin is displayed -- the mechanism
    /// `castoff-jellyfin-integration-ux` calls "one more controllable
    /// source" through FCast's existing opcodes.
    #[test]
    fn playback_opcodes_route_to_jellyfin_when_its_page_is_displayed() {
        // One response, cycled: every request here is either `GET /Sessions`
        // (session resolution, and the `now_playing` poll every `Player`
        // method's own `publish_status` also triggers) or a `POST` whose
        // response body is never parsed, so this single array response
        // answers all of them.
        let mock = MockJellyfin::serving(vec![serde_json::json!([{ "Id": "s1" }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-playback-routing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        player.pause().expect("pause must route to Jellyfin");
        assert!(mock.next_matching("/Playing/Pause").contains("/Playing/Pause"));

        player.resume().expect("resume must route to Jellyfin");
        assert!(mock.next_matching("/Playing/Unpause").contains("/Playing/Unpause"));

        player.seek(12.5).expect("seek must route to Jellyfin");
        assert!(mock.next_matching("seekPositionTicks=125000000").contains("seekPositionTicks=125000000"));

        player
            .set_volume(0.5)
            .expect("set_volume must route to Jellyfin");
        let volume_request = mock.next_matching("\"Volume\":\"50\"");
        assert!(volume_request.contains("/Command"));
        assert!(volume_request.contains("\"Volume\":\"50\""));

        // None of the above must ever have touched mpv's own `pause`
        // property: it must still read back as unset/false.
        let mpv_paused: bool = player.mpv.get_property("pause").unwrap_or(false);
        assert!(
            !mpv_paused,
            "mpv itself must be untouched while Jellyfin handles playback"
        );
    }

    /// Regression guard for the pre-Jellyfin behavior: with no Jellyfin
    /// login at all (the common case today), a displayed web page's
    /// `pause`/`resume`/`seek`/`set_volume` must still fall through to mpv
    /// exactly as before -- `jellyfin_controls_active_page` must be false
    /// whenever there is no matching login, not just when the page itself
    /// isn't Jellyfin's.
    #[test]
    fn playback_opcodes_still_use_mpv_when_there_is_no_jellyfin_login() {
        let dir = scratch_dir("jellyfin-playback-routing-no-login");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);
        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("a webpage play must be accepted");

        player.pause().expect("pause must fall through to mpv");
        let mpv_paused: bool = player.mpv.get_property("pause").unwrap_or(false);
        assert!(mpv_paused, "with no Jellyfin login, pause must reach mpv");
    }

    /// `RemoteCommand` (castoff's own FCast directional-nav opcode) must
    /// dispatch a Jellyfin `GeneralCommand` when its page is on screen.
    #[test]
    fn remote_command_dispatches_to_jellyfin_when_its_page_is_displayed() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{ "Id": "s1" }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-remote-command-routing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        player
            .remote_command(crate::fcast::RemoteCommand::Select)
            .expect("remote_command must reach the displayed Jellyfin page");
        let request = mock.next_matching("\"Name\":\"Select\"");
        assert!(request.contains("/Command"));
        assert!(request.contains("\"Name\":\"Select\""));
    }

    /// With no Jellyfin page displayed, `remote_command` has nothing to
    /// send to (there is no mpv fallback, unlike the playback opcodes).
    #[test]
    fn remote_command_errors_without_a_displayed_jellyfin_page() {
        let dir = scratch_dir("jellyfin-remote-command-no-page");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        let err = player
            .remote_command(crate::fcast::RemoteCommand::MoveUp)
            .expect_err("no Jellyfin page is displayed");
        assert!(
            err.to_string().contains("no displayed Jellyfin page"),
            "unexpected error: {err}"
        );
    }

    /// Reproduces a live bug report: `RemoteCommand`s (`MoveUp`/`MoveDown`/
    /// `Back`) reached the Jellyfin server but never visibly moved anything
    /// in the tab. Root cause was jellyfin-web only auto-focusing an element
    /// in its TV layout mode (`webpage.rs`'s `JELLYFIN_TV_USER_AGENT` doc
    /// comment), so the real, observable fix is that the actual Chromium
    /// argv castoff launches for a Jellyfin page includes a TV-flavored
    /// `--user-agent` -- and does *not* for a plain (non-Jellyfin) page,
    /// where it would just be dead weight.
    #[test]
    fn jellyfin_pages_launch_chromium_with_a_tv_user_agent() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{ "Id": "s1" }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-tv-user-agent");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        let log = wait_for_stub_log(&dir).to_lowercase();
        assert!(
            log.contains("--user-agent=") && log.contains("tv"),
            "a displayed Jellyfin page must launch Chromium with a TV-flavored \
             --user-agent (jellyfin-web only auto-focuses on load in TV layout \
             mode, which is what makes D-pad navigation move anything); argv was: {log}"
        );
    }

    /// The same TV user-agent override must *not* apply to a plain,
    /// non-Jellyfin page -- it would be meaningless there and this project's
    /// intent is scoped to Jellyfin's own navigation gap, not a general
    /// browser behavior change.
    #[test]
    fn non_jellyfin_pages_do_not_get_the_tv_user_agent() {
        let dir = scratch_dir("jellyfin-tv-user-agent-not-applied");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);
        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("a webpage play must be accepted");

        let log = wait_for_stub_log(&dir).to_lowercase();
        assert!(
            !log.contains("--user-agent="),
            "a plain dashboard page must not get the Jellyfin-only TV user-agent: {log}"
        );
    }

    /// Regression test for the gap in the TV-user-agent fix above: it is
    /// keyed on *being already logged in* (`JellyfinSession::controls`),
    /// which is false the very first time a given server's page is cast --
    /// `play_webpage` shows it with the plain user agent, and only
    /// `maybe_start_login`'s background probe later learns it is a Jellyfin
    /// server. Without a relaunch, that first session would never get the
    /// TV user agent and every `RemoteCommand` in it would be a silent
    /// no-op until the page happened to be cast again. The real, observable
    /// fix is that the server relaunches the still-displayed page itself,
    /// with the TV user agent, once the probe confirms it.
    ///
    /// The probe-then-relaunch dance is fast enough (a handful of
    /// milliseconds, all loopback) that it can -- and, confirmed empirically,
    /// reliably does -- terminate the *original* (plain-user-agent) engine
    /// before the kernel ever schedules it to run even its first
    /// instruction: SIGTERM's default disposition kills unconditionally,
    /// with no userspace code required to run first. So the original
    /// display's own stub-log line is not a reliable signal of anything;
    /// this only asserts on the relaunch's own `--user-agent=` line, which
    /// is.
    #[test]
    fn jellyfin_pages_relaunch_with_a_tv_user_agent_even_on_the_first_not_yet_logged_in_cast() {
        let mock = MockJellyfin::serving(vec![serde_json::json!({ "ProductName": "Jellyfin Server" })]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());

        let dir = scratch_dir("jellyfin-first-cast-tv-user-agent-relaunch");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        wait_for_log_contains(&dir, "--user-agent=");
        let log = wait_for_stub_log(&dir).to_lowercase();
        assert!(
            log.contains("--user-agent=") && log.contains("tv"),
            "the page must end up relaunched with the TV user agent even on the very first, \
             not-yet-logged-in cast of a Jellyfin server: {log}"
        );
    }

    /// `status()` must report the real Jellyfin now-playing position and
    /// duration -- not mpv's own (idle) state -- while a page from the
    /// logged-in server is displayed, so a sender's progress bar reflects
    /// what is actually playing in the tab.
    #[test]
    fn status_reports_jellyfin_now_playing_when_its_page_is_displayed() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 50_000_000, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-status-routing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        let status = player.status();
        assert_eq!(status.state, PlaybackState::Playing);
        assert_eq!(status.time, Some(5.0));
        assert_eq!(status.duration, Some(600.0));
        assert_eq!(
            status.speed, None,
            "SetSpeed is not routed to Jellyfin, so mpv's own unrelated idle \
             speed must not be reported as this tab's playback rate"
        );
    }

    /// `volume()` must report the Jellyfin session's own `VolumeLevel` --
    /// not mpv's unrelated (idle) volume -- while a page from the logged-in
    /// server is displayed, so an FCast client's `VolumeUpdate` reply
    /// reflects what `set_volume` actually changed.
    #[test]
    fn volume_reports_the_jellyfin_sessions_own_level_when_its_page_is_displayed() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false, "VolumeLevel": 42 },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-volume-routing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        assert_eq!(player.volume(), 0.42);
    }

    /// While a Jellyfin page is displayed but nothing is playing there yet
    /// (a normal window: still browsing its library right after login,
    /// exactly the sub-state `queue_jump_opcodes_still_act_on_the_real_queue_while_nothing_plays_in_jellyfin_yet`
    /// below also covers), `set_volume` still routes to Jellyfin -- but
    /// `now_playing()` has nothing to report back. `volume()` must echo the
    /// value `set_volume` itself last sent there, not mpv's own unrelated
    /// idle volume: before this was fixed, a client's slider would snap back
    /// to mpv's default (1.0) right after successfully setting a different
    /// one.
    #[test]
    fn volume_falls_back_to_the_last_value_set_when_jellyfin_has_nothing_playing_yet() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{ "Id": "s1" }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-volume-fallback-no-now-playing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        player
            .set_volume(0.3)
            .expect("set_volume must route to Jellyfin even with nothing playing yet");
        assert_eq!(
            player.volume(),
            0.3,
            "volume() must echo the last value set_volume sent to Jellyfin, not mpv's \
             unrelated idle volume, while nothing is yet playing there"
        );
    }

    /// The synthetic one-item queue `queue_state()` reports while a Jellyfin
    /// page is displayed has no relation to `self.queue`'s own indices (see
    /// `queue_state`'s doc comment), so a client that taps the displayed
    /// entry and sends `QueueJumpToIndex(0)` -- or `QueueJumpForward`/
    /// `QueueJumpBackward` -- must not act on castoff's own queue and play
    /// whatever unrelated item happens to sit there.
    #[test]
    fn queue_jump_opcodes_are_a_no_op_while_a_jellyfin_page_is_displayed() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-queue-jump-no-op");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        let jellyfin_url = format!("{}/web/index.html", mock.base_url());
        player
            .play(&webpage_play(&jellyfin_url))
            .expect("the Jellyfin page must be accepted as a webpage Play");
        let unrelated_media = "av://lavfi:testsrc=size=64x64:rate=10:duration=1";
        player
            .play(&PlayMessage {
                url: Some(unrelated_media.to_string()),
                ..Default::default()
            })
            .expect("enqueue an unrelated media item behind the Jellyfin page");

        player
            .queue_jump_forward()
            .expect("jump forward must no-op, not error");
        player
            .queue_jump_backward()
            .expect("jump backward must no-op, not error");
        player
            .queue_jump_to_index(0)
            .expect("jump to index must no-op, not error");

        assert!(
            player.webpage_active(),
            "no jump must have taken the screen away from the Jellyfin page"
        );
    }

    /// The opposite sub-state from the test above: a Jellyfin page is
    /// displayed but its session has nothing playing yet (e.g. a human is
    /// still browsing its library right after logging in). `queue_state()`
    /// falls through to the real queue in that window (see its own doc
    /// comment), so the queue-jump opcodes must act on it too rather than
    /// no-op -- the no-op guard must track `queue_state()`'s own condition,
    /// not just "a Jellyfin page is on screen".
    #[test]
    fn queue_jump_opcodes_still_act_on_the_real_queue_while_nothing_plays_in_jellyfin_yet() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{ "Id": "s1" }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-queue-jump-still-works");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        let jellyfin_url = format!("{}/web/index.html", mock.base_url());
        player
            .play(&webpage_play(&jellyfin_url))
            .expect("the Jellyfin page must be accepted as a webpage Play");
        let unrelated_media = "av://lavfi:testsrc=size=64x64:rate=10:duration=1";
        player
            .play(&PlayMessage {
                url: Some(unrelated_media.to_string()),
                ..Default::default()
            })
            .expect("enqueue an unrelated media item behind the Jellyfin page");

        assert_eq!(
            player.queue_state().items.len(),
            2,
            "with nothing yet playing in Jellyfin, queue_state() must report the real queue"
        );

        player
            .queue_jump_forward()
            .expect("jump forward against the real queue");

        assert!(
            !player.webpage_active(),
            "the jump must have taken the screen away from the Jellyfin page, \
             since queue_state() was reporting the real queue, not a placeholder"
        );
    }

    /// Regression test: the queue-jump guard *does* make a fresh
    /// `now_playing()` poll of its own on every jump (see
    /// `jellyfin_placeholder_showing`'s doc comment), but a failed poll must
    /// fall back to the last confirmed state instead of being read as a
    /// confirmed "nothing is playing" -- otherwise a poll a moment after the
    /// one that produced the broadcast the client actually saw could
    /// disagree with it (the server going slow/unreachable in between).
    /// Reproduced directly: once the client has been shown the placeholder,
    /// the mock Jellyfin server is torn down -- simulating it going
    /// slow/unreachable -- before the jump is sent. A guard that treated
    /// this poll failure as a confirmed "nothing is playing" would wrongly
    /// let the jump proceed against the real queue; the fixed guard falls
    /// back to the cached flag instead and makes the same correct no-op
    /// decision.
    #[test]
    fn queue_jump_opcodes_honor_the_last_broadcast_mode_even_if_the_server_goes_unreachable() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-queue-jump-honors-last-broadcast");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        let jellyfin_url = format!("{}/web/index.html", mock.base_url());
        player
            .play(&webpage_play(&jellyfin_url))
            .expect("the Jellyfin page must be accepted as a webpage Play");
        let unrelated_media = "av://lavfi:testsrc=size=64x64:rate=10:duration=1";
        player
            .play(&PlayMessage {
                url: Some(unrelated_media.to_string()),
                ..Default::default()
            })
            .expect("enqueue an unrelated media item behind the Jellyfin page");
        assert!(
            player.jellyfin_placeholder_active.load(Ordering::Relaxed),
            "the client must have already been shown the Jellyfin placeholder at this point"
        );

        // Simulate the server going slow/unreachable: a guard that re-polled
        // `now_playing()` itself would now get a connection failure.
        drop(mock);

        player
            .queue_jump_forward()
            .expect("jump forward must no-op, not error, even with the server now unreachable");

        assert!(
            player.webpage_active(),
            "the jump must honor the placeholder mode the client was last shown, not a fresh \
             poll that (with the server now gone) would have failed and wrongly let the jump \
             proceed"
        );
    }

    /// Regression test for the "stale cached placeholder flag" finding: the
    /// opposite staleness direction from the test above. There, a *failed*
    /// poll had to fall back to the last known (showing) state; here, the
    /// Jellyfin tab's own session starts playing something entirely on its
    /// own, with no castoff-side queue mutation (and so no
    /// `queue_state_message` republish) in between to refresh
    /// `jellyfin_placeholder_active`. The jump guard must still notice, via
    /// its own fresh poll immediately before deciding, rather than act on
    /// the stale cached `false` and tear down the Jellyfin page to play an
    /// unrelated queued item the client was never shown.
    #[test]
    fn queue_jump_forward_notices_the_jellyfin_session_starting_to_play_with_no_republish_in_between()
    {
        let mock = SwitchableJellyfin::serving(serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
        }]));
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-queue-jump-notices-session-starting");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        let jellyfin_url = format!("{}/web/index.html", mock.base_url());
        player
            .play(&webpage_play(&jellyfin_url))
            .expect("the Jellyfin page must be accepted as a webpage Play");
        let unrelated_media = "av://lavfi:testsrc=size=64x64:rate=10:duration=1";
        player
            .play(&PlayMessage {
                url: Some(unrelated_media.to_string()),
                ..Default::default()
            })
            .expect("enqueue an unrelated media item behind the Jellyfin page");
        assert!(
            !player.jellyfin_placeholder_active.load(Ordering::Relaxed),
            "nothing was playing in Jellyfin yet, so the cached flag must still be false"
        );

        // The Jellyfin tab's own session now starts playing something on its
        // own -- no castoff-side queue mutation runs to refresh the cached
        // flag.
        mock.set_response(serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }]));

        player
            .queue_jump_forward()
            .expect("jump forward must no-op, not error, once Jellyfin itself is playing something");

        assert!(
            player.webpage_active(),
            "the jump must notice (via its own fresh poll) that the Jellyfin session now has \
             something playing and no-op, instead of acting on the stale cached flag and \
             tearing down the Jellyfin page to play the unrelated queued item"
        );
    }

    /// `queue_state()` must report one synthetic entry for the Jellyfin
    /// session's now-playing item while its page is displayed, not castoff's
    /// own (here: empty) persisted queue -- see the
    /// `castoff-jellyfin-integration-ux` report's "one evolving placeholder
    /// entry" recommendation.
    #[test]
    fn queue_state_reports_one_synthetic_jellyfin_item_when_its_page_is_displayed() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-queue-state-routing");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser_and_jellyfin(&browser, jellyfin);
        let url = format!("{}/web/index.html", mock.base_url());
        player
            .play(&webpage_play(&url))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        let queue = player.queue_state();
        assert_eq!(queue.current_index, Some(0));
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.items[0].url, url);
        assert_eq!(queue.items[0].title, Some("Big Buck Bunny".to_string()));
        assert_eq!(queue.items[0].duration_secs, Some(600.0));
    }

    /// A mock Jellyfin server that detects, by construction rather than by
    /// wall-clock inference, whether two requests ever reached it genuinely
    /// concurrently: once `arm_concurrency_check` is called, each accepted
    /// request increments a shared counter and then blocks (bounded by
    /// `wait_for_concurrency`) until the counter reaches 2 before answering.
    /// A request that is the *only* one to arrive within that window --
    /// exactly what a caller serialized behind another caller's held `Queue`
    /// lock would look like, since it would not even issue its own HTTP
    /// request until that lock is released -- times out and is recorded via
    /// `saw_serialized_request`, instead of this test inferring serialization
    /// from how long the whole round trip took.
    struct ConcurrentJellyfinMock {
        addr: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        armed: Arc<AtomicBool>,
        serialized: Arc<AtomicBool>,
    }

    impl ConcurrentJellyfinMock {
        fn serving(body: serde_json::Value, wait_for_concurrency: Duration) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").expect("bind mock Jellyfin");
            let addr = server.server_addr().to_string();
            let stop = Arc::new(AtomicBool::new(false));
            let armed = Arc::new(AtomicBool::new(false));
            let serialized = Arc::new(AtomicBool::new(false));
            let pending: Arc<(Mutex<usize>, std::sync::Condvar)> =
                Arc::new((Mutex::new(0), std::sync::Condvar::new()));
            let thread_stop = Arc::clone(&stop);
            let thread_armed = Arc::clone(&armed);
            let thread_serialized = Arc::clone(&serialized);
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) else {
                        continue;
                    };
                    let body = body.to_string();
                    if !thread_armed.load(Ordering::Relaxed) {
                        // Setup traffic (e.g. the publishes `play()` itself
                        // triggers before the test arms the check): answer
                        // immediately, uninvolved in the pairing below.
                        let _ = request.respond(tiny_http::Response::from_string(body));
                        continue;
                    }
                    let pending = Arc::clone(&pending);
                    let serialized = Arc::clone(&thread_serialized);
                    std::thread::spawn(move || {
                        let (lock, cvar) = &*pending;
                        let mut count = lock.lock().unwrap();
                        *count += 1;
                        cvar.notify_all();
                        let (guard, result) = cvar
                            .wait_timeout_while(count, wait_for_concurrency, |count| *count < 2)
                            .unwrap();
                        drop(guard);
                        if result.timed_out() {
                            serialized.store(true, Ordering::Relaxed);
                        }
                        let _ = request.respond(tiny_http::Response::from_string(body));
                    });
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
                armed,
                serialized,
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        /// Start pairing-checking subsequent requests -- call once setup
        /// traffic (anything before the concurrent batch under test) is
        /// done, so it isn't itself treated as an unpaired, "serialized"
        /// request.
        fn arm_concurrency_check(&self) {
            self.armed.store(true, Ordering::Relaxed);
        }

        /// Whether any armed request never saw a second, concurrent request
        /// arrive within the wait window.
        fn saw_serialized_request(&self) -> bool {
            self.serialized.load(Ordering::Relaxed)
        }
    }

    impl Drop for ConcurrentJellyfinMock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Regression test for the lock-ordering hazard fixed in
    /// `queue_state_message`/`jellyfin_queue_placeholder`: the shared `Queue`
    /// mutex must never be held across `jellyfin.now_playing()`'s blocking
    /// HTTP call. Before the fix, every `queue_state()` call locked `Queue`
    /// *before* polling Jellyfin, so a second concurrent caller would block
    /// on that lock and never even issue its own HTTP request until the
    /// first caller's network wait (and lock hold) finished -- exactly what
    /// `ConcurrentJellyfinMock`'s pairing window would catch as a lone,
    /// unpaired request.
    #[test]
    fn concurrent_queue_state_polls_do_not_serialize_through_the_queue_lock() {
        let mock = ConcurrentJellyfinMock::serving(
            serde_json::json!([{ "Id": "s1" }]),
            Duration::from_secs(3),
        );
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-concurrent-slow-queue-state");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = Arc::new(headless_player_with_browser_and_jellyfin(&browser, jellyfin));
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        mock.arm_concurrency_check();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let player = Arc::clone(&player);
                std::thread::spawn(move || player.queue_state())
            })
            .collect();
        for h in handles {
            h.join().expect("queue_state thread");
        }

        assert!(
            !mock.saw_serialized_request(),
            "two concurrent queue_state() calls must both reach the mock Jellyfin server \
             genuinely concurrently; a request that never saw a concurrent sibling within the \
             wait window means the second caller was blocked (e.g. serialized through the Queue \
             mutex) instead of polling independently"
        );
    }

    /// `run_metadata_lookup` (the YouTube title/duration resolution that
    /// follows enqueueing a video) is a *third* publisher of the queue
    /// broadcast, alongside `Player::queue_state()` itself and
    /// `auto_advance_queue`/`revert_queue_position`. While a Jellyfin page is
    /// displayed and playing, enqueueing a YouTube URL behind it must still
    /// end up reporting the one-item Jellyfin placeholder after the (inline,
    /// synchronous here) metadata lookup republishes -- not castoff's own
    /// real, now-two-item queue, which the queue-jump opcodes (gated on this
    /// same placeholder condition) would then silently refuse to act on.
    #[test]
    fn metadata_lookup_republish_still_reports_the_jellyfin_placeholder() {
        let mock = MockJellyfin::serving(vec![serde_json::json!([{
            "Id": "s1",
            "PlayState": { "PositionTicks": 0, "IsPaused": false },
            "NowPlayingItem": { "Name": "Big Buck Bunny", "RunTimeTicks": 6_000_000_000i64 },
        }])]);
        let jellyfin = Arc::new(crate::jellyfin::JellyfinSession::ephemeral_for_test());
        jellyfin.set_credentials(crate::jellyfin::JellyfinCredentials {
            server_url: mock.base_url(),
            access_token: "tok".to_string(),
            user_id: "user".to_string(),
            device_id: "device".to_string(),
            server_id: "srv-1".to_string(),
        });

        let dir = scratch_dir("jellyfin-metadata-lookup-queue-state");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let ytdlp = stub_ytdlp(&dir, "yt-dlp", r#"{"title": "A Video", "duration": 42.0}"#, 0);
        let player =
            headless_player_with_browser_jellyfin_and_ytdlp(&browser, jellyfin, &ytdlp);
        player
            .play(&webpage_play(&format!("{}/web/index.html", mock.base_url())))
            .expect("the Jellyfin page must be accepted as a webpage Play");

        // The Jellyfin page is "playing", so this only enqueues (`is_idle()`
        // is false); the inline metadata lookup runs synchronously inside
        // this same `play` call, so both publishes it and `publish_queue_state`
        // make have already landed by the time `play` returns.
        player
            .play(&PlayMessage {
                url: Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string()),
                ..Default::default()
            })
            .expect("youtube play enqueues behind the displayed Jellyfin page");

        let queue = player.queue_state();
        assert_eq!(
            queue.items.len(),
            1,
            "a Jellyfin page playing must still report its one-item placeholder, not the \
             real (now two-item) queue, after a metadata-lookup republish: {:?}",
            queue.items
        );
        assert_eq!(queue.current_index, Some(0));
        assert_eq!(queue.items[0].title.as_deref(), Some("Big Buck Bunny"));
    }

    /// Casting media while a page is displayed must take the screen back:
    /// the engine is terminated and mpv loads the media URL, so Cage's newest
    /// view is mpv's again.
    #[test]
    fn media_play_supersedes_a_displayed_webpage() {
        let dir = scratch_dir("webpage-superseded-by-media");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("webpage play");
        let pid = stub_pid(&wait_for_stub_log(&dir));
        assert!(player.webpage_active());

        // A displayed page counts as "currently playing" for queueing (see
        // `Player::is_idle`), so this second `Play` only enqueues; jumping
        // forward is what actually takes the screen back, the way the
        // Android task's Next button would.
        let media_url = "av://lavfi:testsrc=size=64x64:rate=10:duration=1";
        player
            .play(&PlayMessage {
                url: Some(media_url.to_string()),
                ..Default::default()
            })
            .expect("enqueue media play");
        assert!(
            player.webpage_active(),
            "an enqueued Play must not itself take the screen"
        );
        player.queue_jump_forward().expect("jump to the media item");

        assert!(
            !player.webpage_active(),
            "media must take the screen back from the page"
        );
        wait_until_process_gone(pid, "the superseded browser engine");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<String>("path").unwrap_or_default() == media_url,
            "mpv to load the media URL after the page was taken down",
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "media playback must hide the idle clock"
        );
    }

    /// Casting a second page must replace the first one's engine rather than
    /// stacking browsers.
    #[test]
    fn a_second_webpage_play_replaces_the_first_engine() {
        let dir = scratch_dir("webpage-superseded-by-page");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/first"))
            .expect("first webpage play");
        let first_pid = stub_pid(&wait_for_stub_log(&dir));

        // The first page is still displayed, so this only enqueues (see
        // `Player::is_idle`); jumping forward is what actually swaps the
        // engine, the way the Android task's Next button would.
        player
            .play(&webpage_play("http://127.0.0.1:9/second"))
            .expect("enqueue second webpage play");
        player
            .queue_jump_forward()
            .expect("jump to the second webpage");

        assert!(player.webpage_active());
        wait_until_process_gone(first_pid, "the first browser engine");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if std::fs::read_to_string(dir.join("stub.log"))
                .unwrap_or_default()
                .contains("--app=http://127.0.0.1:9/second")
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the second engine was never started");
    }

    /// Regression test for the shared-profile replacement race: every engine
    /// uses one `--user-data-dir`, and Chromium admits one browser per profile
    /// (ProcessSingleton). A replacement started while the incumbent still
    /// holds the profile's lock aborts or defers to the incumbent -- which the
    /// server then terminates -- so the sender's page never appears. The
    /// replacement must therefore only be started once the incumbent has
    /// actually exited. Observed directly: while the first engine is lingering
    /// in its SIGTERM handler, the second must not yet have been spawned.
    #[test]
    fn replacement_engine_starts_only_after_the_incumbent_is_gone() {
        let dir = scratch_dir("webpage-replacement-ordering");
        let browser = stub_browser_lingering_on_term(&dir, "browser-slow-term", 2);
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/first"))
            .expect("first webpage play");
        let first_pid = stub_pid(&wait_for_stub_log(&dir));

        // The first page is still displayed, so this only enqueues (see
        // `Player::is_idle`) -- it returns immediately, without waiting on
        // the first engine at all. The blocking wait-for-exit this test is
        // about only happens once something actually asks to take the
        // screen: the jump below.
        player
            .play(&webpage_play("http://127.0.0.1:9/second"))
            .expect("enqueue second webpage play");

        let second_started_while_first_lingered = std::thread::scope(|scope| {
            let jump = scope.spawn(|| player.queue_jump_forward());
            // The first engine logs its SIGTERM only once `show` has asked it
            // to go away and is waiting for it; sample shortly after, while it
            // still lingers (its handler sleeps 2s), for the second engine's
            // start line.
            wait_for_log_contains(&dir, "term ");
            std::thread::sleep(Duration::from_millis(500));
            let started = std::fs::read_to_string(dir.join("stub.log"))
                .unwrap_or_default()
                .contains("--app=http://127.0.0.1:9/second");
            jump.join()
                .expect("jump thread")
                .expect("jump to the second webpage");
            started
        });

        assert!(
            !second_started_while_first_lingered,
            "the replacement engine must not be spawned while the incumbent still holds \
             the shared browser profile"
        );
        wait_until_process_gone(first_pid, "the first browser engine");
        assert!(
            player.webpage_active(),
            "the second page's engine must be running once the first is gone"
        );
        player.stop().expect("stop after replacement");
    }

    /// A webpage `Play` that cannot be rendered must be refused before any
    /// engine is started: no `url`, or a URL that is not http(s)/file.
    #[test]
    fn unrenderable_webpage_plays_are_refused_without_starting_the_engine() {
        let dir = scratch_dir("webpage-refused");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        let err = player
            .play(&PlayMessage {
                container: Some("text/html".to_string()),
                content: Some("<html></html>".to_string()),
                ..Default::default()
            })
            .expect_err("a webpage play with no url must fail");
        assert!(
            err.to_string().contains("web page"),
            "unexpected error: {err}"
        );

        let err = player
            .play(&webpage_play("ftp://example.invalid/dashboard"))
            .expect_err("a non-http(s)/file url must fail");
        assert!(
            err.to_string().contains("http://"),
            "unexpected error: {err}"
        );

        assert!(!player.webpage_active());
        assert!(
            !dir.join("stub.log").exists(),
            "the engine must not be started for a refused Play"
        );
    }

    /// Regression test for `Player::play`/`Player::stop` interleaving across
    /// FCast connections: a media `Play` must not slip its `loadfile` under a
    /// concurrent `Stop` that is still taking a browser down, or the Stop's
    /// idle clock ends up painted over the playing media. Holds a `Stop`
    /// inside its terminate-and-wait window (the stub lingers on SIGTERM),
    /// then issues a media `Play` from the main thread: with the whole
    /// operation serialized the media play is the last word and the clock is
    /// hidden; without it the media play loads while the Stop waits and the
    /// Stop then raises the clock over the video.
    #[test]
    fn media_play_does_not_interleave_with_an_in_flight_stop() {
        let dir = scratch_dir("webpage-stop-serialized");
        let browser = stub_browser_lingering_on_term(&dir, "browser-slow-term", 2);
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("webpage play");
        let _pid = stub_pid(&wait_for_stub_log(&dir));

        let media = "av://lavfi:testsrc=size=64x64:rate=10:duration=30";
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| player.stop().expect("stop"));
            // The stub logs its SIGTERM only once `Stop` is inside
            // `terminate`, i.e. holding the operation lock and waiting on the
            // engine. Issue the media play exactly then.
            wait_for_log_contains(&dir, "term ");
            player
                .play(&PlayMessage {
                    url: Some(media.to_string()),
                    ..Default::default()
                })
                .expect("media play");
            stop.join().expect("stop thread");
        });

        assert_eq!(
            player.idle_screen(),
            None,
            "the Stop's idle clock must not be left painted over the media that \
             superseded it"
        );
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<String>("path").unwrap_or_default() == media,
            "mpv to load the media URL issued concurrently with the Stop",
        );
        assert!(
            !player.webpage_active(),
            "the browser engine must be gone once the Stop and the media play have settled"
        );
    }

    /// If the engine exits by itself (a crash), the server must notice
    /// without any incoming command and be idle again -- the clock Cage
    /// reveals was already on screen behind the page.
    #[test]
    fn browser_engine_exiting_on_its_own_returns_the_screen_to_idle() {
        let dir = scratch_dir("webpage-exit");
        let browser = stub_browser(&dir, "browser-exits", "exit 0");
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("webpage play");

        let deadline = Instant::now() + Duration::from_secs(5);
        while player.webpage_active() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !player.webpage_active(),
            "the server must notice the engine exited on its own"
        );
        assert_eq!(player.status().state, PlaybackState::Idle);
        assert_eq!(player.idle_screen(), Some(IdleScreen::Clock));
    }

    /// Regression test for the stale-`FileLoaded` race: mpv's `FileLoaded` for
    /// an older load must resolve *that* load, never mark a newer `Play` as
    /// loaded. The old design attributed `FileLoaded` by position, so a page
    /// `Play` whose loadfile was submitted while the previous load's
    /// `FileLoaded` was still queued lost its own probe and was never handed
    /// to the browser -- a black screen for a URL the server is required to
    /// display as a page.
    #[test]
    fn stale_file_loaded_resolves_its_own_load_not_a_newer_probe() {
        const MEDIA: &str = "http://127.0.0.1:1/media";
        const PAGE: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        // A (unrouted media, entry 1) is submitted, then B (unrouted page,
        // entry 2) supersedes it before the watcher has drained A's
        // `FileLoaded`.
        routing.submit(MEDIA, true, Some(1), None);
        routing.submit(PAGE, true, Some(2), None);
        routing.start_file(1);
        routing.file_loaded();

        // A's stale `FileLoaded` belongs to entry 1, not to B, so B keeps its
        // probe and still reaches the browser.
        assert_eq!(
            routing.resolve_error(2),
            Some(Resolution::FallBack(PAGE.to_string(), None)),
            "a stale FileLoaded must not mark the newer Play's probe as loaded"
        );
    }

    /// An error for an entry the server did not submit -- a playlist mpv
    /// expanded, or a superseded load -- resolves nothing: only the entry the
    /// submitted `loadfile` created can drive the routing decision.
    #[test]
    fn error_for_a_foreign_entry_never_resolves_the_submitted_load() {
        const PAGE: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        routing.submit(PAGE, true, Some(3), None);
        assert_eq!(routing.resolve_error(2), None);

        assert_eq!(
            routing.resolve_error(3),
            Some(Resolution::FallBack(PAGE.to_string(), None))
        );
    }

    /// A superseded probe's own error resolves no tracked submission, so it
    /// can neither consume nor be blamed on the newer probe that replaced it:
    /// the newer `Play` still falls back.
    #[test]
    fn superseded_load_error_does_not_resolve_the_newer_probe() {
        const FIRST: &str = "http://127.0.0.1:1/media";
        const SECOND: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        // Probe A (entry 1) is superseded by a newer probe B (entry 2)
        // before A's error is drained.
        routing.submit(FIRST, true, Some(1), None);
        routing.submit(SECOND, true, Some(2), None);

        // A's error matches no tracked submission (only B is tracked), so it
        // is not a playback error for B.
        assert_eq!(routing.resolve_error(1), None);

        // B keeps its own probe and still reaches the browser.
        assert_eq!(
            routing.resolve_error(2),
            Some(Resolution::FallBack(SECOND.to_string(), None)),
            "a superseded load's error must not consume or blame the newer probe"
        );
    }

    /// Once mpv reports the file loaded, a later error is a playback error, not
    /// a fallback -- even if the error arrives before the first frame.
    #[test]
    fn loaded_load_that_fails_later_is_a_playback_error() {
        const URL: &str = "http://127.0.0.1:1/media";
        let mut routing = Routing::default();

        routing.submit(URL, true, Some(1), None);
        routing.start_file(1);
        routing.file_loaded();
        assert_eq!(
            routing.resolve_error(1),
            Some(Resolution::PlaybackError(URL.to_string(), None))
        );
    }

    /// An explicit media `Play` is never re-routed, however it fails; and
    /// cancelling an in-flight probe (a `Stop` or a direct page `Play`) makes
    /// it non-fallback-eligible while keeping its entry for its own mpv event
    /// to resolve.
    #[test]
    fn explicit_media_and_cancelled_probes_never_fall_back() {
        const URL: &str = "http://127.0.0.1:1/media";
        let mut routing = Routing::default();

        routing.submit(URL, false, Some(1), None);
        assert_eq!(
            routing.resolve_error(1),
            Some(Resolution::PlaybackError(URL.to_string(), None))
        );

        routing.submit(URL, true, Some(2), None);
        routing.cancel();
        assert_eq!(
            routing.resolve_error(2),
            Some(Resolution::PlaybackError(URL.to_string(), None)),
            "a cancelled probe must not fall back, but its own event still resolves its entry"
        );
    }

    /// Regression test for the `Stop`/direct-page cancellation race: a
    /// non-error `EndFile` for the cancelled load's own entry must resolve
    /// *that* load, so a page `Play` submitted right after a `Stop` keeps its
    /// own fallback.
    #[test]
    fn stale_end_after_cancel_resolves_its_own_load_not_a_newer_probe() {
        const FIRST: &str = "http://127.0.0.1:1/media";
        const SECOND: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        routing.submit(FIRST, true, Some(1), None);
        routing.cancel();
        routing.submit(SECOND, true, Some(2), None);

        // mpv's non-error EndFile for FIRST (entry 1) arrives after SECOND
        // (entry 2) was queued.
        routing.resolve_end(1);
        assert_eq!(
            routing.resolve_error(2),
            Some(Resolution::FallBack(SECOND.to_string(), None)),
            "a stale EndFile after cancel must not consume the newer Play's probe"
        );
    }

    /// The symmetric case: a stale `FileLoaded` for a cancelled load must mark
    /// that load, not a newer `Play`, so the newer probe still falls back.
    #[test]
    fn stale_file_loaded_after_cancel_resolves_its_own_load() {
        const FIRST: &str = "http://127.0.0.1:1/media";
        const SECOND: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        routing.submit(FIRST, true, Some(1), None);
        routing.cancel();
        routing.submit(SECOND, true, Some(2), None);

        // mpv's FileLoaded for FIRST (entry 1) arrives after SECOND (entry 2)
        // was queued.
        routing.start_file(1);
        routing.file_loaded();
        assert_eq!(
            routing.resolve_error(2),
            Some(Resolution::FallBack(SECOND.to_string(), None)),
            "a stale FileLoaded after cancel must not mark the newer load as loaded"
        );
    }

    /// Regression test for the playlist misattribution that position-based
    /// attribution could not prevent: mpv expands a submitted `.m3u` into
    /// playlist entries of its own and reports `StartFile`/`FileLoaded`/
    /// `EndFile` for them, none of which belongs to a `loadfile` the server
    /// submitted. Those events must not resolve a newer page `Play`'s probe --
    /// otherwise the page the server is required to display is left on a
    /// black screen. The event order mirrors real mpv, and the behaviour is
    /// covered end to end by
    /// `server/tests/webpage_display.rs::unclassified_playlist_then_page_displays_the_page`.
    #[test]
    fn playlist_entry_events_do_not_swallow_the_next_probes_fallback() {
        const LIST: &str = "http://127.0.0.1:1/list.m3u";
        const PAGE: &str = "http://127.0.0.1:1/page";
        let mut routing = Routing::default();

        // A: the submitted playlist (entry 1). mpv redirects it to its first
        // expanded entry, id 2.
        routing.submit(LIST, true, Some(1), None);
        routing.start_file(1);
        routing.resolve_end(1);

        // B: an unrouted page (entry 3), submitted while the playlist's
        // expanded entry 2 is still playing.
        routing.submit(PAGE, true, Some(3), None);

        // mpv stops entry 2 when B's `loadfile` replaces it, then a late
        // `StartFile`/`FileLoaded` for entry 2 still arrives. None of it may
        // touch B's probe.
        routing.resolve_end(2);
        routing.start_file(2);
        routing.file_loaded();

        // B's own load fails, so it must still reach the browser.
        assert_eq!(
            routing.resolve_error(3),
            Some(Resolution::FallBack(PAGE.to_string(), None)),
            "a playlist entry's events must not swallow the newer Play's probe"
        );
    }

    /// Behavioural form of the cancellation race, against the real mpv core
    /// and the real event watcher: a `Stop` that leaves a stale `EndFile`
    /// queued, immediately followed by an unrouted page `Play`, must still
    /// fall back to the browser. The test holds the `operation` lock across
    /// the cancellation and the new submission, so the watcher cannot drain
    /// the stale event before the new probe is queued -- deterministic, with
    /// no sleeps.
    #[test]
    fn stop_then_unrouted_page_play_still_falls_back_to_the_browser() {
        let dir = scratch_dir("stop-then-page-fallback");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        // A long clip, so it is still in flight when it is cancelled.
        player
            .play(&unclassified_play(
                "av://lavfi:testsrc=size=64x64:rate=10:duration=30",
            ))
            .expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        // The `Stop` path: cancel the in-flight probe, then stop mpv (which
        // queues the stale `EndFile`). Holding the operation lock keeps the
        // watcher from draining that event until the new page Play is queued.
        let operation = player.operation.lock().unwrap();
        player.routing.lock().unwrap().cancel();
        player
            .mpv
            .command("stop", &[])
            .expect("stop mpv while holding the operation lock");
        play_media(
            &player.handles(),
            &unclassified_play(UNREACHABLE_URL),
            true,
            None,
        )
        .expect("submit the page Play");
        drop(operation);

        let invocation = wait_for_stub_log(&dir);
        assert!(
            invocation.contains(&format!("--app={UNREACHABLE_URL}")),
            "the page must still fall back to the browser: {invocation}"
        );
    }

    /// The server's own routing: a `Play` with no `container` goes to mpv
    /// first (the media path -- what makes YouTube and every other
    /// yt-dlp-supported source work with no client help), and when that
    /// attempt fails before the file loads, the same URL is handed to the
    /// browser engine instead.
    #[test]
    fn unclassified_play_tries_media_before_falling_back_to_the_browser() {
        let dir = scratch_dir("unclassified-fallback");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);
        let (port, accepted, gate) = serve_gated_failure();
        let url = format!("http://127.0.0.1:{port}/not-media");

        player
            .play(&unclassified_play(&url))
            .expect("an unclassified play must be accepted");

        // Media first: mpv is the one that was handed the URL. The loopback
        // server holds its answer until the test releases it, so the load
        // stays genuinely in flight -- and `path` stays set -- for as long as
        // it takes to observe it, instead of a fast failure clearing the
        // property between polls.
        accepted
            .recv_timeout(Duration::from_secs(5))
            .expect("mpv to reach the loopback server");
        assert_eq!(
            player
                .mpv
                .get_property::<String>("path")
                .unwrap_or_default(),
            url,
            "mpv must hold the URL as its in-flight media target"
        );
        gate.release();

        // Then the asynchronous failure turns into a browser engine run.
        let invocation = wait_for_stub_log(&dir);
        assert!(
            invocation.contains(&format!("--app={url}")),
            "the engine must be handed the same URL: {invocation}"
        );
        assert!(player.webpage_active());
        assert_eq!(player.status().state, PlaybackState::Playing);
        // The clock stays behind the page, so taking it down is clean.
        assert_eq!(player.idle_screen(), Some(IdleScreen::Clock));
    }

    /// Regression test for a `Play` the server routed to the media path that
    /// started playing and then failed: the load is marked as media as soon as
    /// mpv reports the file loaded, so a later failure is never re-routed to
    /// the browser.
    ///
    /// A real y4m stream is served over loopback HTTP and an unclassified
    /// `Play` starts it. Once mpv is actually playing (which is only possible
    /// after `FileLoaded`), a deterministic later failure is injected by
    /// handing mpv a URL it cannot open directly (bypassing `Player::play`, so
    /// no new `Play` supersedes the entry), and the browser engine must stay
    /// unused. (A real mid-playback network drop is not usable here: mpv
    /// treats a truncated or reset connection as end-of-stream, not an error
    /// -- verified against mpv 0.41 with an HTTP response cut off mid-body and
    /// with an RST mid-body, both of which exit 0 -- so it cannot exercise
    /// this boundary.)
    #[test]
    fn unclassified_play_that_started_playing_is_never_re_routed() {
        let dir = scratch_dir("unclassified-started-then-failed");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);
        let port = serve_media(y4m_stream(300));

        player
            .play(&unclassified_play(&format!(
                "http://127.0.0.1:{port}/clip.y4m"
            )))
            .expect("an unclassified play must be accepted");

        // The media path got somewhere with the URL: it is actually playing,
        // which is only possible after mpv reported the file loaded.
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the media to start playing",
        );

        // A later asynchronous failure must be a playback error, not a
        // fallback.
        player
            .mpv
            .command("loadfile", &["http://127.0.0.1:1/not-media", "replace"])
            .expect("hand mpv a URL it cannot open");

        std::thread::sleep(Duration::from_secs(2));
        assert!(
            !player.webpage_active(),
            "a URL that already started playing must never be re-routed to the browser"
        );
        assert!(
            !dir.join("stub.log").exists(),
            "the browser engine must never have been started for a URL that played"
        );
    }

    /// The other half of the server's decision: when the URL *is* playable
    /// media, the browser engine is never started. This is the YouTube-shaped
    /// case -- a source mpv/yt-dlp can play must not be re-routed.
    #[test]
    fn unclassified_play_of_playable_media_never_starts_the_browser() {
        let dir = scratch_dir("unclassified-media");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&unclassified_play(
                "av://lavfi:testsrc=size=64x64:rate=10:duration=30",
            ))
            .expect("an unclassified play must be accepted");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the media to start playing",
        );

        // Give a fallback every chance to happen before calling it absent.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !player.webpage_active(),
            "playable media must stay on the media path"
        );
        assert!(
            !dir.join("stub.log").exists(),
            "the browser engine must never have been started"
        );
    }

    /// An explicit `container` is still an override, in both directions: a
    /// media MIME type that fails is *not* silently re-routed to the browser.
    #[test]
    fn explicit_media_container_is_not_reinterpreted_as_a_web_page() {
        let dir = scratch_dir("explicit-media-no-fallback");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&PlayMessage {
                container: Some("video/mp4".to_string()),
                url: Some(UNREACHABLE_URL.to_string()),
                ..Default::default()
            })
            .expect("an explicit media play must be accepted");

        // Wait for mpv's attempt to be over, then check nothing took over.
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<bool>("idle-active").unwrap_or(false),
            "mpv to give up on the URL",
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !player.webpage_active(),
            "an explicit media container must not fall back to the browser"
        );
        assert!(
            !dir.join("stub.log").exists(),
            "the browser engine must never have been started"
        );
    }

    /// An `image/*` container (an uploaded image, see docs/DEVELOPMENT.md's "Image
    /// uploads") is not in `WEBPAGE_CONTAINERS`, so it already falls into
    /// `PlayTarget::Media` -- this confirms it end-to-end against a real,
    /// decodable image file: mpv actually opens it (idle-active goes false)
    /// and the browser is never started.
    #[test]
    fn explicit_image_container_routes_to_mpv_and_plays_natively() {
        let dir = scratch_dir("image-container-routes-to-mpv");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);
        let port = serve_media(MINIMAL_PNG.to_vec());

        player
            .play(&PlayMessage {
                container: Some("image/png".to_string()),
                url: Some(format!("http://127.0.0.1:{port}/photo.png")),
                ..Default::default()
            })
            .expect("an explicit image/* play must be accepted");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "mpv to load the image",
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !player.webpage_active(),
            "an image/* container must route to mpv, not the browser"
        );
        assert!(
            !dir.join("stub.log").exists(),
            "the browser engine must never have been started for an image/* container"
        );
    }

    /// The whole point of `Player::new` setting `image-display-duration=inf`:
    /// a queued image must sit up indefinitely like a web page, not
    /// auto-advance on its own like a fixed-duration slideshow. mpv's own
    /// unconfigured default is 5 seconds, so waiting past that point is what
    /// actually exercises the override rather than just not-yet-expiring.
    #[test]
    fn queued_image_is_held_up_indefinitely_not_a_fixed_duration_slideshow() {
        let player = headless_player();
        let port = serve_media(MINIMAL_PNG.to_vec());

        player
            .play(&PlayMessage {
                container: Some("image/png".to_string()),
                url: Some(format!("http://127.0.0.1:{port}/photo.png")),
                ..Default::default()
            })
            .expect("an explicit image/* play must be accepted");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "mpv to load the image",
        );

        std::thread::sleep(Duration::from_secs(6));
        assert!(
            !player.mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "an image queue item must not auto-advance/return to idle on its own"
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "the image must still be the active content, not the idle clock"
        );
    }

    /// End-to-end wiring for idle-screen wallpaper rotation
    /// (`idle_screen.rs`'s `maybe_rotate_wallpaper`, via the `on_wallpaper_tick`
    /// callback `Player::build` gives it): a tagged image is picked up by the
    /// existing ~1s Clock refresh thread and loaded into mpv while idle, and
    /// is still reported as `Idle` to FCast clients even though mpv itself
    /// now has a file loaded. `State::last_wallpaper_change` starts `None`,
    /// so this rotates on the very first tick rather than waiting a full
    /// configured picture-duration interval -- what makes this a fast test.
    #[test]
    fn idle_wallpaper_rotation_loads_a_tagged_image_while_idle() {
        let player = headless_player();
        let images = player.image_store();
        let stored = images.store(MINIMAL_PNG, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the idle-screen rotation to load the tagged wallpaper image",
        );

        assert_eq!(
            player.status().state,
            PlaybackState::Idle,
            "a rotated wallpaper must still report Idle, not Playing"
        );
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the idle clock stays the current idle screen while a wallpaper rotates behind it"
        );
        assert_eq!(
            player.wallpaper_detail_label(),
            None,
            "a wallpaper image with no EXIF capture-date/GPS metadata must show no detail label"
        );
    }

    /// `zoom_to_fill` must drive mpv's own `panscan` property on a wallpaper
    /// rotation -- see `idle_screen.rs`'s `maybe_rotate_wallpaper` -- rather
    /// than some daemon-side scaling/cropping. Asserted against mpv's real
    /// property read-back, the same way other idle-screen tests assert on
    /// real mpv state rather than rendered pixels (see `AGENTS.md`).
    #[test]
    fn zoom_to_fill_setting_sets_mpvs_panscan_property_on_wallpaper_rotation() {
        let player = headless_player();
        player.set_idle_settings(IdleSettings {
            twenty_four_hour: true,
            picture_duration_secs: 60,
            zoom_to_fill: true,
        });
        let images = player.image_store();
        let stored = images.store(MINIMAL_PNG, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the idle-screen rotation to load the tagged wallpaper image",
        );

        let panscan: f64 = player.mpv.get_property("panscan").unwrap_or(0.0);
        assert_eq!(
            panscan, 1.0,
            "zoom_to_fill = true must set mpv's panscan to 1 (zoomed, no black bars)"
        );
    }

    /// The default `zoom_to_fill = false` must reset mpv's `panscan` back to
    /// 0 on a wallpaper rotation, not just leave it unset -- a plausible
    /// wrong implementation that sets `panscan=1` unconditionally (ignoring
    /// this setting) would pass the test above while cropping every default
    /// wallpaper. `panscan` is set to 1 beforehand to simulate a prior
    /// rotation (or a stale `Play`) having left it there, so this rotation's
    /// own reset -- not a coincidental default -- is what the read-back
    /// proves.
    #[test]
    fn zoom_to_fill_false_resets_mpvs_panscan_property_on_wallpaper_rotation() {
        let player = headless_player();
        player
            .mpv
            .set_property("panscan", 1.0)
            .expect("simulate a prior rotation having left panscan=1");
        player.set_idle_settings(IdleSettings {
            twenty_four_hour: true,
            picture_duration_secs: 60,
            zoom_to_fill: false,
        });
        let images = player.image_store();
        let stored = images.store(MINIMAL_PNG, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the idle-screen rotation to load the tagged wallpaper image",
        );

        let panscan: f64 = player.mpv.get_property("panscan").unwrap_or(1.0);
        assert_eq!(
            panscan, 0.0,
            "zoom_to_fill = false must reset mpv's panscan to 0 (fit-with-bars)"
        );
    }

    /// A `SetIdleSettings` toggling `zoom_to_fill` must take effect on the
    /// wallpaper image already on screen via the idle screen's own ~1s
    /// redraw tick (see `idle_screen.rs`'s `apply_zoom_to_fill`), not only
    /// at the next rotation -- the same way `twenty_four_hour` already takes
    /// effect live. `picture_duration_secs` is set far longer than this
    /// test's `wait_until` timeout, so a rotation cannot be what flips
    /// `panscan` here; only the redraw tick can.
    #[test]
    fn toggling_zoom_to_fill_updates_panscan_on_the_current_wallpaper_without_a_rotation() {
        let player = headless_player();
        player.set_idle_settings(IdleSettings {
            twenty_four_hour: true,
            picture_duration_secs: 3600,
            zoom_to_fill: false,
        });
        let images = player.image_store();
        let stored = images.store(MINIMAL_PNG, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the idle-screen rotation to load the tagged wallpaper image",
        );
        assert_eq!(
            player.mpv.get_property::<f64>("panscan").unwrap_or(1.0),
            0.0,
            "zoom_to_fill = false must start fit-with-bars"
        );

        player.set_idle_settings(IdleSettings {
            twenty_four_hour: true,
            picture_duration_secs: 3600,
            zoom_to_fill: true,
        });

        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("panscan").unwrap_or(0.0) == 1.0,
            "the idle screen's own ~1s redraw tick to re-apply zoom_to_fill's panscan without \
             waiting for the next, 3600s-away rotation",
        );
    }

    /// `panscan` is a persistent mpv property: a prior wallpaper rotation
    /// with `zoom_to_fill` on (see the test above) leaves it at 1 on the
    /// shared mpv instance. Real media playback (`Player::play`) must reset
    /// it to 0 before its own `loadfile`, or a later cast would be silently
    /// zoomed/cropped like a wallpaper image -- see `play_media`'s panscan
    /// reset.
    #[test]
    fn real_media_play_resets_panscan_left_over_from_wallpaper_zoom() {
        let player = headless_player();
        player
            .mpv
            .set_property("panscan", 1.0)
            .expect("simulate a prior wallpaper rotation having set panscan=1");

        let msg = PlayMessage {
            container: Some("video/mp4".to_string()),
            url: Some(UNREACHABLE_URL.to_string()),
            ..Default::default()
        };
        let _ = player.play(&msg);

        let panscan: f64 = player.mpv.get_property("panscan").unwrap_or(1.0);
        assert_eq!(
            panscan, 0.0,
            "real media playback must reset mpv's panscan, not inherit a wallpaper's zoom"
        );
    }

    /// A wallpaper photo that does carry a plausible EXIF `DateTimeOriginal`
    /// must have it surfaced for idle-screen display under the clock (see
    /// `idle_screen.rs`'s `clock_fg_ass`), read from the photo's own
    /// metadata rather than any filesystem timestamp.
    #[test]
    fn idle_wallpaper_rotation_surfaces_the_photos_exif_capture_date() {
        let player = headless_player();
        let images = player.image_store();
        let png = minimal_png_with_exif_date(b"2024:06:08 12:34:56");
        let stored = images.store(&png, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the idle-screen rotation to load the tagged wallpaper image",
        );

        assert_eq!(
            player.wallpaper_detail_label(),
            Some("June 8, 2024".to_string()),
            "the photo's own EXIF DateTimeOriginal must be surfaced, not a file timestamp"
        );
    }

    /// A wallpaper photo that carries a plausible GPS EXIF fix must have its
    /// nearest big city surfaced for idle-screen display under the clock --
    /// the end-to-end sibling of the capture-date test above, for the new
    /// location half (`geocode::nearest_city`, offline, no network/API key).
    /// The fixture's coordinates are Monterey, CA's own (from the vendored
    /// `cities15000` dataset), so this must resolve back to itself flatly.
    #[test]
    fn idle_wallpaper_rotation_surfaces_the_photos_gps_location() {
        let player = headless_player();
        let images = player.image_store();
        let png = minimal_png_with_exif_gps(
            [(36, 1), (36, 1), (864, 1000)],
            b'N',
            [(121, 1), (53, 1), (40848, 1000)],
            b'W',
        );
        let stored = images.store(&png, "image/png").expect("store test image");
        assert!(images.set_wallpaper(&stored.id, true), "id must be found");

        // `loadfile` only queues mpv's load, and `idle-active` can flip to
        // `false` (mpv itself starting to decode) before this thread's own
        // synchronous `location_label`/`geocode::nearest_city` computation
        // -- a linear scan over the full vendored dataset, unlike the date
        // label's cheap string formatting -- has actually landed under
        // `maybe_rotate_wallpaper`'s state lock, especially under the CPU
        // contention of other tests' real mpv cores running concurrently.
        // Poll the label itself rather than `idle-active` as a readiness
        // proxy for it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut label = None;
        while Instant::now() < deadline {
            label = player.wallpaper_detail_label();
            if label.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        assert_eq!(
            label,
            Some("Monterey, CA".to_string()),
            "the photo's own EXIF GPS fix must resolve to the nearest big city, not be ignored"
        );
    }

    /// A fresh `Player` with no persisted settings must start on the
    /// documented defaults: 24-hour clock, 1-minute picture duration (see
    /// `settings::IdleSettings::default`).
    #[test]
    fn idle_settings_default_to_twenty_four_hour_and_one_minute() {
        let player = headless_player();
        let settings = player.idle_settings();
        assert!(settings.twenty_four_hour);
        assert_eq!(settings.picture_duration_secs, 60);
        assert!(!settings.zoom_to_fill);
    }

    /// `set_idle_settings` must both take effect immediately (read back via
    /// `idle_settings`) and survive a simulated restart -- the same
    /// persistence contract `Queue::save`/`Queue::load` give the play queue,
    /// now exercised through `Player` rather than `settings::SettingsStore`
    /// directly.
    #[test]
    fn set_idle_settings_persists_across_a_simulated_restart() {
        let dir = scratch_dir("idle-settings-persist");
        let settings_path = dir.join("idle_settings.json");

        let player = Player::with_browser_and_settings_path(
            headless_mpv(),
            "/nonexistent/castoff-test-browser",
            settings_path.clone(),
        )
        .expect("create player");

        let new_settings = IdleSettings {
            twenty_four_hour: false,
            picture_duration_secs: 300,
            zoom_to_fill: true,
        };
        player.set_idle_settings(new_settings);
        assert_eq!(player.idle_settings(), new_settings);

        let reopened = Player::with_browser_and_settings_path(
            headless_mpv(),
            "/nonexistent/castoff-test-browser",
            settings_path,
        )
        .expect("reopen player");
        assert_eq!(
            reopened.idle_settings(),
            new_settings,
            "a fresh Player must see what the previous one persisted"
        );
    }

    /// `idle_screen.rs`'s wallpaper rotation must actually read the
    /// *current* `picture_duration_secs` rather than a fixed interval:
    /// setting it to 1 second must make a second tagged image rotate in well
    /// within the default 60-second interval this replaces.
    #[test]
    fn idle_wallpaper_rotation_honors_a_configured_short_picture_duration() {
        let player = headless_player();
        player.set_idle_settings(IdleSettings {
            twenty_four_hour: true,
            picture_duration_secs: 1,
            zoom_to_fill: false,
        });
        let images = player.image_store();
        let first = images.store(MINIMAL_PNG, "image/png").expect("store first image");
        let second = images
            .store(MINIMAL_PNG, "image/png")
            .expect("store second image");
        assert!(images.set_wallpaper(&first.id, true), "first id must be found");
        assert!(images.set_wallpaper(&second.id, true), "second id must be found");

        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "the first wallpaper rotation",
        );
        let first_path: String = player.mpv.get_property("path").unwrap_or_default();

        wait_until(
            &player.mpv,
            |mpv| {
                let path: String = mpv.get_property("path").unwrap_or_default();
                !path.is_empty() && path != first_path
            },
            "a second wallpaper rotation within the configured 1-second duration",
        );
    }

    /// `Stop` ends an in-flight routing decision: a failed media attempt that
    /// resolves afterwards must not open the browser on a cast the sender has
    /// already stopped.
    #[test]
    fn stop_ends_an_in_flight_routing_decision() {
        let dir = scratch_dir("stop-during-probe");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&unclassified_play(UNREACHABLE_URL))
            .expect("an unclassified play must be accepted");
        player.stop().expect("stop");

        // Give the (already queued or still to come) failure time to arrive.
        std::thread::sleep(Duration::from_millis(750));
        assert!(
            !player.webpage_active(),
            "a Stop must cancel the server's own routing decision"
        );
        assert!(
            !dir.join("stub.log").exists(),
            "the browser engine must never have been started"
        );
        assert_eq!(player.idle_screen(), Some(IdleScreen::Clock));
    }

    /// An explicit web MIME type skips the media attempt entirely.
    #[test]
    fn explicit_webpage_container_skips_the_media_path() {
        let dir = scratch_dir("explicit-webpage");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("a webpage play must be accepted");

        let invocation = wait_for_stub_log(&dir);
        assert!(invocation.contains("--app=http://127.0.0.1:9/dashboard"));
        // mpv was never asked to play the URL.
        assert_ne!(
            player
                .mpv
                .get_property::<String>("path")
                .unwrap_or_default(),
            "http://127.0.0.1:9/dashboard"
        );
    }
    /// The spinner must be up for the *whole* wait of a slow load and gone as
    /// soon as playback actually starts rendering. The server is gated: it
    /// signals when it has received the request, then withholds every response
    /// byte until the test releases it, so there is a deterministic window in
    /// which mpv is genuinely still waiting on the network. Only the real mpv
    /// `PlaybackRestart` event may take the spinner down.
    #[test]
    fn loading_overlay_shows_during_slow_load_and_clears_when_playback_starts() {
        let player = headless_player();
        let (url, request_seen, release) = spawn_gated_http_source(silent_wav(5));
        assert!(
            !player.loading_overlay_active(),
            "no spinner before any Play"
        );

        let msg = PlayMessage {
            url: Some(url),
            ..Default::default()
        };
        player
            .play(&msg)
            .expect("play with a slow url must be accepted");

        assert!(
            player.loading_overlay_active(),
            "spinner must be up once the slow load is in flight"
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "the idle clock is hidden behind the loading overlay"
        );

        // Wait until mpv has actually opened the stream and its request has
        // reached the server, which is now withholding the response. The
        // spinner must still be up here: no response byte has been sent, so
        // mpv cannot have reached `PlaybackRestart` yet. This is the invariant
        // the old sleep-based test never actually asserted.
        request_seen
            .recv_timeout(Duration::from_secs(10))
            .expect("server to receive the load request");
        assert!(
            player.loading_overlay_active(),
            "spinner must stay up while the server withholds its first byte"
        );

        release.send(()).expect("release the server response");
        wait_until_loading_cleared(&player, "spinner to clear once playback restarts");
        assert!(
            !player.loading_overlay_active(),
            "spinner must stay cleared after playback starts"
        );
        // Playback really did start (not merely the overlay timing out): the
        // slow WAV is playing and its clock advances.
        wait_until_timeout(
            &player.mpv,
            Duration::from_secs(10),
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.0,
            "slow source to actually start playing",
        );
    }

    /// A superseding Play must not tear down the new load's spinner. mpv
    /// produces an `EndFile` for the load being replaced (STOP/REDIRECT) when
    /// a newer `loadfile` arrives; only an EOF-without-`PlaybackRestart` should
    /// return to idle. Both sources are gated, so while the second load is in
    /// flight nothing else can have legitimately cleared its overlay.
    #[test]
    fn rapid_replay_keeps_the_new_loads_spinner_up() {
        let player = headless_player();
        let (url_a, seen_a, _release_a) = spawn_gated_http_source(silent_wav(5));
        player
            .play(&PlayMessage {
                url: Some(url_a),
                ..Default::default()
            })
            .expect("first play");
        seen_a
            .recv_timeout(Duration::from_secs(10))
            .expect("server A to receive the first request");

        let (url_b, seen_b, release_b) = spawn_gated_http_source(silent_wav(5));
        player
            .play(&PlayMessage {
                url: Some(url_b),
                ..Default::default()
            })
            .expect("second play");
        seen_b
            .recv_timeout(Duration::from_secs(10))
            .expect("server B to receive the second request");

        // mpv has by now superseded load A, which emits an `EndFile` for A
        // (not EOF). B's spinner must survive it; if that event cleared the
        // overlay, B would stay uncovered over the opaque fade.
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            player.loading_overlay_active(),
            "a superseding load must keep the new spinner up"
        );

        release_b.send(()).expect("release server B");
        wait_until_loading_cleared(&player, "second spinner to clear once playback restarts");
    }

    /// A load that fails must not leave the spinner up (the console error
    /// report is the real feedback for failure): the overlay clears and the
    /// idle clock comes back. Uses an unresolvable host so the load fails
    /// asynchronously, which is the path this server's own error logger covers.
    #[test]
    fn failed_load_clears_loading_overlay_and_returns_to_idle_clock() {
        let player = headless_player();
        let msg = PlayMessage {
            url: Some("https://example.invalid/does-not-exist.mp4".to_string()),
            ..Default::default()
        };
        player
            .play(&msg)
            .expect("play is accepted; the load fails asynchronously");
        assert!(
            player.loading_overlay_active(),
            "spinner is up while the failing load is in flight"
        );

        wait_until_loading_cleared(&player, "spinner to clear after the load fails");
        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "idle clock to return after the load fails",
        );
    }

    /// Regression test: an unreachable URL becomes the queue's current item
    /// synchronously (`Player::play` commits the position before the load
    /// resolves), but the failure itself only surfaces asynchronously, well
    /// after that position was already broadcast and persisted. The queue
    /// must not go on reporting a failed load as the current item once the
    /// server settles back on the idle clock.
    #[test]
    fn queue_position_reverts_after_an_async_load_failure() {
        let player = headless_player();
        let msg = PlayMessage {
            url: Some("https://example.invalid/does-not-exist.mp4".to_string()),
            ..Default::default()
        };
        player
            .play(&msg)
            .expect("play is accepted; the load fails asynchronously");
        assert_eq!(
            player.queue_state().current_index,
            Some(0),
            "the failing item is provisionally current while its load is in flight"
        );

        wait_until_loading_cleared(&player, "spinner to clear after the load fails");
        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "idle clock to return after the load fails",
        );
        wait_until_queue_position(
            &player,
            None,
            "queue position to revert once the failed load resolves",
        );
        assert_eq!(
            player.queue_state().items.len(),
            1,
            "the failed item stays queued, just no longer marked current"
        );
    }

    /// A load that ends at EOF without ever emitting `PlaybackRestart` must
    /// return to the idle clock instead of leaving the spinner up over opaque
    /// black. mpv can end an incomplete/corrupted/interrupted remote source at
    /// EOF with no error code (mpv `client.h`, `MPV_END_FILE_REASON_EOF`).
    ///
    /// This server runs mpv with `keep-open=yes`, under which a *normal* EOF
    /// emits no `END_FILE` at all (the idle clock's `eof-reached` property
    /// watcher handles it instead); confirmed empirically. An
    /// EOF-before-`PlaybackRestart` load end could not be produced end-to-end
    /// either -- a zero-length WAV and a truncated remote WAV both emitted
    /// `PlaybackRestart` (or `MPV_ERROR_LOADING_FAILED`) first. So this drives
    /// the lifecycle watcher's real event handler with the real `Event` value
    /// it is built to receive and asserts the observable state transition.
    #[test]
    fn end_of_file_without_playback_restart_returns_to_idle_clock() {
        let player = headless_player();
        // Put the loading overlay up exactly as a Play does ...
        player.overlay.conceal().expect("conceal");
        player.hide_idle_screen().expect("hide idle");
        player.overlay.spawn_spinner().expect("spinner");
        assert!(player.loading_overlay_active(), "spinner must be up");

        // ... then deliver the load-will-not-start event the watcher handles.
        let keep_going = handle_lifecycle_event(
            Event::EndFile(libmpv2::mpv_end_file_reason::Eof),
            &player.idle,
            &player.overlay,
            &player.mpv,
            &player.webpage,
            &player.status_tx,
        );

        assert!(keep_going, "a normal EOF must not stop the watcher");
        assert!(
            !player.loading_overlay_active(),
            "the spinner must be torn down rather than stuck over opaque black"
        );
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the idle clock must return"
        );
    }

    /// A page `Play` that supersedes an in-flight media load must take the
    /// loading overlay (and its spinner thread) down. The page owns the
    /// screen, and a spinner redrawing over it -- and over the idle clock
    /// after the engine exits -- at the animation cadence is pure waste.
    #[test]
    fn webpage_play_clears_a_leftover_loading_overlay() {
        let dir = scratch_dir("webpage-clears-overlay");
        let browser = stub_browser(&dir, "browser-waiting", "sleep 300");
        let player = headless_player_with_browser(&browser);

        // Exactly what an in-flight media `Play` leaves behind while mpv is
        // still opening the URL.
        player.overlay.conceal().expect("conceal");
        player.hide_idle_screen().expect("hide idle");
        player.overlay.spawn_spinner().expect("spinner");
        assert!(player.loading_overlay_active(), "precondition: spinner up");

        player
            .play(&webpage_play("http://127.0.0.1:9/dashboard"))
            .expect("webpage play");

        assert!(
            !player.loading_overlay_active(),
            "the page must take the loading overlay down"
        );
        assert!(player.webpage_active(), "the engine must still be up");
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the clock sits behind the page"
        );
        wait_for_stub_log(&dir);
    }

    /// Regression test for the failed-setup path where the loading overlay has
    /// *already* cleared itself (e.g. `spawn_spinner`'s draw failed and its
    /// error path called `clear()`) after `hide_idle_screen()` removed the
    /// clock. `abort_loading_to_idle` must still put the clock back; otherwise
    /// `play()` returns Err with no overlay up and no clock, leaving an
    /// unadorned black screen until the next command.
    #[test]
    fn abort_restores_idle_clock_when_overlay_already_cleared() {
        let player = headless_player();
        assert_eq!(player.idle_screen(), Some(IdleScreen::Clock));

        player.overlay.conceal().expect("conceal");
        player.hide_idle_screen().expect("hide idle clock");
        // Exactly what `spawn_spinner`'s error path does when its draw fails.
        player.overlay.clear().expect("clear overlay");
        assert!(
            !player.loading_overlay_active(),
            "precondition: the overlay has already cleared itself"
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "precondition: clock hidden and overlay gone -- screen would be black"
        );

        abort_loading_to_idle(&player.handles()).expect("abort back to the idle clock");

        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "the idle clock must be restored even when the overlay had already cleared"
        );
    }

    /// The core of the queueing feature: a `Play` that arrives while
    /// something is genuinely playing (past `PlaybackRestart`, not merely
    /// loading) must not interrupt it -- it only joins the queue, to be
    /// reached by auto-advance or an explicit jump later.
    #[test]
    fn play_while_playing_enqueues_instead_of_interrupting() {
        let player = headless_player();
        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        let second = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=1".to_string()),
            ..Default::default()
        };
        player
            .play(&second)
            .expect("second play must be accepted (enqueued)");

        // mpv must still be on the first clip: the second Play only queued.
        let path: String = player.mpv.get_property("path").unwrap_or_default();
        assert!(
            path.contains("duration=30"),
            "a Play while something is playing must not interrupt it, got path {path:?}"
        );

        let state = player.queue_state();
        assert_eq!(state.items.len(), 2, "both items must be in the queue");
        assert_eq!(
            state.current_index,
            Some(0),
            "the currently playing item stays current; the second is only queued"
        );
    }

    /// When the current item reaches genuine end-of-file, the server must
    /// automatically start the next queued item instead of falling back to
    /// the idle clock (see `auto_advance_queue`).
    #[test]
    fn eof_auto_advances_to_the_next_queued_item() {
        let player = headless_player();
        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=1".to_string()),
            ..Default::default()
        };
        let second = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=5".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        player.play(&second).expect("second play enqueues");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        // Let the first clip run out on its own; auto-advance should move
        // the queue's position to the second item without ever needing an
        // incoming command.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut advanced = false;
        while Instant::now() < deadline {
            if player.queue_state().current_index == Some(1) {
                advanced = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            advanced,
            "the queue must auto-advance to the second item once the first reaches eof"
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "auto-advance must not fall back to the idle clock when a next item exists"
        );
    }

    /// `QueueJumpForward`/`QueueJumpBackward` (`Player::queue_jump_forward`/
    /// `queue_jump_backward`) move within the queue on demand, and are a
    /// no-op (not an error) past either edge.
    #[test]
    fn queue_jump_forward_and_backward_move_between_queued_items() {
        let player = headless_player();
        let clip = || PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip()).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );
        player.play(&clip()).expect("second play enqueues");
        assert_eq!(player.queue_state().current_index, Some(0));

        player.queue_jump_forward().expect("jump forward");
        assert_eq!(player.queue_state().current_index, Some(1));

        player.queue_jump_backward().expect("jump backward");
        assert_eq!(player.queue_state().current_index, Some(0));

        // Past either edge, a jump changes nothing and is not an error.
        player
            .queue_jump_backward()
            .expect("jump backward at the start is a no-op");
        assert_eq!(player.queue_state().current_index, Some(0));
    }

    /// `QueueJumpToIndex` (`Player::queue_jump_to_index`) moves straight to
    /// any in-range index in one call, not just one step at a time like
    /// `QueueJumpForward`/`QueueJumpBackward`.
    #[test]
    fn queue_jump_to_index_moves_directly_to_a_valid_index() {
        let player = headless_player();
        let clip = || PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip()).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );
        player.play(&clip()).expect("second play enqueues");
        player.play(&clip()).expect("third play enqueues");
        assert_eq!(player.queue_state().current_index, Some(0));

        player
            .queue_jump_to_index(2)
            .expect("jump straight to the third item");
        assert_eq!(player.queue_state().current_index, Some(2));
    }

    /// Jumping to the index that is already current is in range, so per
    /// `Queue::jump_to`'s contract (mirroring `jump_forward`/`jump_backward`:
    /// only an out-of-range index is a no-op) it sets the position again and
    /// replays that item, rather than being treated as a no-op -- confirmed
    /// here by observing playback actually restart.
    #[test]
    fn queue_jump_to_the_current_index_safely_replays_it() {
        let player = headless_player();
        let clip = || PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip()).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 1.0,
            "the clip to play past its first second",
        );
        assert_eq!(player.queue_state().current_index, Some(0));

        player
            .queue_jump_to_index(0)
            .expect("jump to the already-current index");
        assert_eq!(
            player.queue_state().current_index,
            Some(0),
            "the position does not change when re-jumping to itself"
        );
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(f64::MAX) < 1.0,
            "playback to restart from the beginning",
        );
    }

    /// An out-of-range `QueueJumpToIndex` is a no-op, not an error -- same
    /// contract as `jump_forward`/`jump_backward` past either edge.
    #[test]
    fn queue_jump_to_out_of_range_index_is_a_no_op() {
        let player = headless_player();
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the clip to start playing",
        );

        player
            .queue_jump_to_index(5)
            .expect("an out-of-range jump is a no-op, not an error");
        assert_eq!(
            player.queue_state().current_index,
            Some(0),
            "position must not move for an out-of-range index"
        );
    }

    /// `ClearQueue` (`Player::queue_clear`) with nothing playing just empties
    /// the queue -- there is no active playback to stop.
    #[test]
    fn clearing_the_queue_with_nothing_playing_just_empties_it() {
        let player = headless_player();
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the clip to start playing",
        );
        player.stop().expect("stop");
        wait_until_idle_screen(&player, Some(IdleScreen::Clock), "idle clock after stop");

        player.queue_clear().expect("clear an idle queue");

        let state = player.queue_state();
        assert!(state.items.is_empty(), "queue must be empty after clear");
        assert_eq!(state.current_index, None);
        assert_eq!(
            player.idle_screen(),
            Some(IdleScreen::Clock),
            "clearing an already-idle queue must not disturb the idle clock"
        );
    }

    /// Clearing the queue while its current item is actively playing must
    /// stop playback first -- mpv returning to idle is the visible effect,
    /// since after the clear there is nothing left in the queue to be
    /// "current".
    #[test]
    fn clearing_the_queue_mid_playback_stops_playback() {
        let player = headless_player();
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the clip to start playing",
        );
        assert_eq!(player.idle_screen(), None, "clip must be actively playing");

        player.queue_clear().expect("clear a playing queue");

        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "idle clock after clearing mid-playback",
        );
        let state = player.queue_state();
        assert!(state.items.is_empty(), "queue must be empty after clear");
        assert_eq!(state.current_index, None);
    }

    fn image_play(player: &Player, bytes: &[u8]) -> (crate::images::StoredImage, PlayMessage) {
        let stored = player
            .image_store()
            .store(bytes, "image/png")
            .expect("store test image");
        let url = player
            .image_store()
            .file_url_for(&stored.id)
            .expect("file url for stored image");
        let play = PlayMessage {
            url: Some(url),
            container: Some("image/png".to_string()),
            ..Default::default()
        };
        (stored, play)
    }

    /// Deleting an image that is not referenced by the queue at all must
    /// remove it from the store and leave the queue completely untouched --
    /// the common case (most stored images are wallpapers or past uploads,
    /// never queued).
    #[test]
    fn delete_image_not_in_the_queue_leaves_the_queue_untouched() {
        let player = headless_player();
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("play a clip");
        let (unrelated, _unqueued_play) = image_play(&player, MINIMAL_PNG);

        assert!(
            player.delete_image(&unrelated.id).expect("delete"),
            "a known id must report true"
        );

        assert!(player.image_store().get(&unrelated.id).is_none());
        let state = player.queue_state();
        assert_eq!(state.items.len(), 1, "the unrelated clip must still be queued");
        assert_eq!(state.current_index, Some(0));
    }

    /// Deleting an unknown id is a no-op that reports `false`, not an error.
    #[test]
    fn delete_image_on_an_unknown_id_reports_not_found() {
        let player = headless_player();
        assert!(!player.delete_image("does-not-exist").expect("delete"));
    }

    /// Deleting the image behind the queue's *currently playing* item must
    /// remove that broken entry and advance to whatever is now next --
    /// exactly like an ordinary end-of-file auto-advance -- rather than
    /// leaving a queue entry pointing at a file that no longer exists.
    #[test]
    fn deleting_the_currently_playing_images_entry_advances_to_the_next_item() {
        let player = headless_player();
        let (stored, image) = image_play(&player, MINIMAL_PNG);
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&image).expect("queue and play the image");
        // Wait for the loading overlay to fully clear, not just mpv's own
        // `idle-active` property: `Player::is_idle`'s doc comment notes a
        // load still has its spinner up (and so still counts as idle, open
        // to being superseded rather than queued behind) for a window after
        // `idle-active` already flips -- the second `play` below needs the
        // image to have genuinely settled as current first.
        wait_until_loading_cleared(&player, "the image's loading overlay to clear");
        player.play(&clip).expect("second play enqueues");
        assert_eq!(player.queue_state().current_index, Some(0));

        assert!(player.delete_image(&stored.id).expect("delete the playing image"));

        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the next queued clip to start playing",
        );
        let state = player.queue_state();
        assert_eq!(state.items.len(), 1, "the broken image entry must be gone");
        assert_eq!(
            state.current_index,
            Some(0),
            "the clip must have become the queue's current item"
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "deleting the playing image must not fall back to the idle clock when a next item exists"
        );
    }

    /// Same as above, but with nothing queued after the deleted image: the
    /// server must fall back to the idle clock, same as auto-advance
    /// finding no next item.
    #[test]
    fn deleting_the_only_queued_image_while_playing_returns_to_the_idle_clock() {
        let player = headless_player();
        let (stored, image) = image_play(&player, MINIMAL_PNG);
        player.play(&image).expect("queue and play the image");
        wait_until(
            &player.mpv,
            |mpv| !mpv.get_property::<bool>("idle-active").unwrap_or(true),
            "mpv to load the image",
        );

        assert!(player.delete_image(&stored.id).expect("delete the playing image"));

        wait_until_idle_screen(
            &player,
            Some(IdleScreen::Clock),
            "idle clock after deleting the only queued (and playing) image",
        );
        let state = player.queue_state();
        assert!(state.items.is_empty(), "the broken image entry must be gone");
        assert_eq!(state.current_index, None);
    }

    /// The same image queued more than once (e.g. shared twice) must have
    /// every one of its queue entries removed in one `delete_image` call,
    /// not just the first match.
    #[test]
    fn delete_image_removes_every_queue_entry_that_references_it_not_just_one() {
        let player = headless_player();
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("play a clip so the image only enqueues");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the clip to start playing",
        );
        let (stored, image) = image_play(&player, MINIMAL_PNG);
        player.play(&image).expect("queue the image once");
        player.play(&image).expect("queue the same image a second time");
        assert_eq!(player.queue_state().items.len(), 3);

        assert!(player.delete_image(&stored.id).expect("delete"));

        let state = player.queue_state();
        assert_eq!(
            state.items.len(),
            1,
            "both queued copies of the deleted image must be gone"
        );
        assert_eq!(state.current_index, Some(0), "the playing clip stays current");
    }

    /// `delete_all_images` (the Wallpapers screen's "delete all" action)
    /// must remove every stored image and clean up every queue entry that
    /// played one directly, while leaving an unrelated queued item (and
    /// playback) alone.
    #[test]
    fn delete_all_images_removes_every_image_and_cleans_the_queue() {
        let player = headless_player();
        let (_first_id, first_image) = image_play(&player, MINIMAL_PNG);
        player.play(&first_image).expect("queue and play the first image");
        // See the same wait in
        // `deleting_the_currently_playing_images_entry_advances_to_the_next_item`:
        // the second `play` below must not race the image's overlay still
        // settling, or it could supersede instead of merely enqueueing.
        wait_until_loading_cleared(&player, "the first image's loading overlay to clear");
        let clip = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&clip).expect("clip enqueues behind the image");
        let (_second_id, second_image) = image_play(&player, MINIMAL_PNG);
        player.play(&second_image).expect("second image enqueues");
        assert_eq!(player.queue_state().items.len(), 3);

        player.delete_all_images().expect("delete all images");

        assert!(
            player.image_store().list().is_empty(),
            "every stored image must be gone"
        );
        let state = player.queue_state();
        assert_eq!(
            state.items.len(),
            1,
            "only the unrelated clip must remain queued"
        );
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the remaining clip to start playing",
        );
        assert_eq!(
            player.idle_screen(),
            None,
            "the surviving clip must have taken over as current"
        );
    }

    /// A queued YouTube URL must eventually report a non-empty title,
    /// length and thumbnail in `QueueStateMessage`, resolved via
    /// `spawn_metadata_lookup` running a stub `yt-dlp` (`stub_ytdlp`) --
    /// never a real one, no network. The first clip occupies playback so
    /// the YouTube `Play` only enqueues: mpv itself never touches the URL,
    /// isolating this test to the metadata path.
    #[test]
    fn queued_youtube_url_eventually_reports_title_and_duration() {
        let dir = scratch_dir("metadata-success");
        let ytdlp = stub_ytdlp(
            &dir,
            "yt-dlp",
            r#"{"title": "A Charming Video", "duration": 212.5, "thumbnail": "https://i.ytimg.example/thumb.jpg"}"#,
            0,
        );
        let player =
            headless_player_with_ytdlp(Path::new("/nonexistent/castoff-test-browser"), &ytdlp);

        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        let youtube = PlayMessage {
            url: Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string()),
            ..Default::default()
        };
        player.play(&youtube).expect("youtube play enqueues");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut item = None;
        while Instant::now() < deadline {
            let state = player.queue_state();
            if let Some(found) = state.items.get(1).filter(|i| i.title.is_some()) {
                item = Some(found.clone());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let item = item.expect("the queued youtube item to eventually report a title");
        assert_eq!(item.title.as_deref(), Some("A Charming Video"));
        assert_eq!(item.duration_secs, Some(212.5));
        assert_eq!(
            item.thumbnail.as_deref(),
            Some("https://i.ytimg.example/thumb.jpg")
        );
    }

    /// An uploaded image queued as a playable item (its `Play.url` is a
    /// `file://` path into `ImageStore`'s own directory, see docs/DEVELOPMENT.md's
    /// "Image uploads (private extension)") must report an HTTP-reachable
    /// thumbnail path in `QueueStateMessage` -- resolved synchronously at
    /// `play` time, with no background lookup needed, unlike the YouTube
    /// case above.
    #[test]
    fn queued_uploaded_image_reports_an_http_thumbnail_path_not_the_file_url() {
        let player = headless_player();
        let stored = player
            .image_store()
            .store(MINIMAL_PNG, "image/png")
            .expect("store an uploaded image");
        let file_url = player
            .image_store()
            .file_url_for(&stored.id)
            .expect("file url for the stored image");

        let play = PlayMessage {
            url: Some(file_url),
            container: Some("image/png".to_string()),
            ..Default::default()
        };
        player.play(&play).expect("queue the uploaded image");

        let state = player.queue_state();
        let item = state.items.first().expect("the image must be queued");
        let expected = format!("/images/{}", stored.id);
        assert_eq!(
            item.thumbnail.as_deref(),
            Some(expected.as_str()),
            "a queued uploaded image must surface an HTTP-reachable thumbnail path, not its file:// URL"
        );
    }

    /// A live stream's `yt-dlp -j` output has a real `title` but
    /// `"duration": null` (duration is unknown while the stream is still
    /// live). That must not discard the title: the two fields resolve
    /// independently, so the queue entry ends up with the title populated
    /// and the duration left absent, rather than both absent.
    #[test]
    fn queued_youtube_live_stream_reports_title_with_absent_duration() {
        let dir = scratch_dir("metadata-live-stream");
        let ytdlp = stub_ytdlp(
            &dir,
            "yt-dlp",
            r#"{"title": "Live Right Now", "duration": null}"#,
            0,
        );
        let player =
            headless_player_with_ytdlp(Path::new("/nonexistent/castoff-test-browser"), &ytdlp);

        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        let youtube = PlayMessage {
            url: Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string()),
            ..Default::default()
        };
        player.play(&youtube).expect("youtube play enqueues");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut item = None;
        while Instant::now() < deadline {
            let state = player.queue_state();
            if let Some(found) = state.items.get(1).filter(|i| i.title.is_some()) {
                item = Some(found.clone());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let item = item.expect("the queued youtube item to eventually report a title");
        assert_eq!(item.title.as_deref(), Some("Live Right Now"));
        assert_eq!(
            item.duration_secs, None,
            "a live stream's unknown duration must stay absent, not block the title"
        );
    }

    /// A metadata lookup failure (`yt-dlp` erroring) must leave the queue
    /// entry intact -- still present, with `title`/`durationSecs` simply
    /// absent -- rather than failing the enqueue or ever populating those
    /// fields.
    #[test]
    fn metadata_lookup_failure_leaves_queue_entry_intact_with_fields_absent() {
        let dir = scratch_dir("metadata-failure");
        let ytdlp = stub_ytdlp(&dir, "yt-dlp", "not json", 1);
        let player =
            headless_player_with_ytdlp(Path::new("/nonexistent/castoff-test-browser"), &ytdlp);

        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        let youtube = PlayMessage {
            url: Some("https://youtu.be/jNQXAC9IVRw".to_string()),
            ..Default::default()
        };
        player
            .play(&youtube)
            .expect("youtube play enqueues even though its metadata lookup will fail");

        // Wait for the stub to actually have run (proves the lookup was
        // attempted, not merely scheduled), then confirm it never populated
        // the fields it failed to resolve.
        let log = dir.join("ytdlp.log");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !log.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(log.exists(), "the stub yt-dlp was never invoked");
        std::thread::sleep(Duration::from_millis(200));

        let state = player.queue_state();
        assert_eq!(
            state.items.len(),
            2,
            "the failed lookup must not remove the queue entry"
        );
        let item = &state.items[1];
        assert_eq!(item.url, "https://youtu.be/jNQXAC9IVRw");
        assert_eq!(
            item.title, None,
            "a failed lookup must leave the title absent"
        );
        assert_eq!(
            item.duration_secs, None,
            "a failed lookup must leave the duration absent"
        );
    }

    /// Regression test for `spawn_metadata_lookup`'s third concurrency
    /// hazard (see `headless_mpv`'s doc comment): before the fix, a queued
    /// YouTube URL's metadata lookup ran on an untracked, never-joined
    /// background thread even under `with_browser_and_ytdlp`, so a real
    /// headless mpv core created immediately afterward -- exactly this
    /// test's shape -- could initialize while that leftover thread was still
    /// forking/execing the stub `yt-dlp`, intermittently crashing the whole
    /// test binary with a bare SIGSEGV. `with_browser_and_ytdlp` now runs
    /// the lookup inline (no thread at all), so `play` resolving the title
    /// synchronously, with no polling needed, is itself proof the hazard is
    /// gone; spinning up a second real core straight afterward is what would
    /// have raced the old leftover thread.
    #[test]
    fn metadata_lookup_never_leaves_a_background_thread_racing_a_later_real_mpv_core() {
        let dir = scratch_dir("metadata-no-leftover-thread");
        let ytdlp = stub_ytdlp(
            &dir,
            "yt-dlp",
            r#"{"title": "A Charming Video", "duration": 212.5}"#,
            0,
        );
        let player =
            headless_player_with_ytdlp(Path::new("/nonexistent/castoff-test-browser"), &ytdlp);

        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        player.play(&first).expect("first play");
        wait_until(
            &player.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );

        let youtube = PlayMessage {
            url: Some("https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string()),
            ..Default::default()
        };
        player.play(&youtube).expect("youtube play enqueues");

        let state = player.queue_state();
        let item = state
            .items
            .get(1)
            .expect("the youtube item to be queued");
        assert_eq!(
            item.title.as_deref(),
            Some("A Charming Video"),
            "the inline lookup must have already resolved by the time play() returns"
        );

        // Immediately spin up a second real headless mpv core: this is the
        // shape that used to race the old leftover background thread.
        let _second = headless_player();
    }

    /// Regression test for two more untracked-background-thread hazards
    /// found investigating the same class of SIGSEGV as the test above:
    /// `IdleScreenController::show`'s ~1s idle-clock refresh thread and
    /// `PlaybackOverlay::spawn_spinner`'s loading-spinner thread were each
    /// spawned with their `JoinHandle` simply discarded, and each only
    /// exited on its own *generation* changing (a later `show`/`hide`, or a
    /// later `play`/`clear`/`reveal`) -- never on `Event::Shutdown`, and
    /// never joined by the old test-only `Player::Drop`. A test that drops
    /// `Player` immediately after `play()` (before either thread's
    /// generation is naturally invalidated by anything else) left both
    /// still genuinely alive and still due to wake on their own schedule and
    /// call into `mpv` again. `headless_player()` already starts the idle
    /// clock (so its refresh thread is always running by the time this
    /// function's `player` exists), and the `play` below starts the
    /// spinner; dropping `player` right after, with neither thread's
    /// generation touched by anything since, is exactly the shape that used
    /// to leave both racing a later real mpv core -- now
    /// `IdleScreenController::shutdown_refresh_threads` and
    /// `PlaybackOverlay::shutdown_spinner_threads` stop and join them before
    /// `Player::Drop` tears down the core itself. Spinning up a second real
    /// core straight afterward is what would have raced either leftover
    /// thread.
    #[test]
    fn idle_clock_and_spinner_threads_never_leave_a_background_thread_racing_a_later_real_mpv_core(
    ) {
        // Repeated, not a single drop-then-recreate: the leftover thread has
        // to actually wake and call into the old core's now-destroyed mpv
        // handle during the brief window the next core is being built, so
        // one iteration only wins this race sometimes. Looping (like
        // `concurrent_plays_leave_mpv_on_the_last_submitted_load` above
        // does for its own race) is what made this reliably reproduce the
        // SIGSEGV before the fix.
        for _ in 0..20 {
            let player = headless_player();
            let play = PlayMessage {
                url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
                ..Default::default()
            };
            player.play(&play).expect("play");
            drop(player);
        }

        let second = headless_player();
        second
            .show_idle_screen(IdleScreen::Clock)
            .expect("second core must still work");
    }

    /// The queue (its items and current position) must survive a server
    /// restart: `Player::build` reloads whatever `Queue::save` last wrote.
    /// Simulates the restart by dropping one `Player` and constructing a
    /// fresh one against the same state file, exactly as `main` would after
    /// a real process restart -- mpv itself always starts fresh and idle
    /// either way, so this also checks that a reload does not, by itself,
    /// resume playback.
    #[test]
    fn queue_persists_across_a_simulated_restart() {
        let dir = scratch_dir("queue-persistence");
        let state_path = dir.join("queue.json");
        let browser = "/nonexistent/castoff-test-browser";

        let before = Player::with_browser_and_state(headless_mpv(), browser, state_path.clone())
            .expect("create player");
        before
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");

        let first = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        let second = PlayMessage {
            url: Some("av://lavfi:testsrc=size=64x64:rate=10:duration=30".to_string()),
            ..Default::default()
        };
        before.play(&first).expect("first play");
        wait_until(
            &before.mpv,
            |mpv| mpv.get_property::<f64>("time-pos").unwrap_or(0.0) > 0.05,
            "the first clip to start playing",
        );
        before.play(&second).expect("second play enqueues");

        let state_before = before.queue_state();
        assert_eq!(state_before.items.len(), 2);
        assert_eq!(state_before.current_index, Some(0));
        drop(before);

        let after = Player::with_browser_and_state(headless_mpv(), browser, state_path)
            .expect("recreate player after simulated restart");
        after
            .show_idle_screen(IdleScreen::Clock)
            .expect("show initial idle screen");

        let state_after = after.queue_state();
        assert_eq!(
            state_after.items.len(),
            state_before.items.len(),
            "the reloaded queue must have the same items"
        );
        assert_eq!(
            state_after.current_index, state_before.current_index,
            "the reloaded queue must have the same current position"
        );
        for (before_item, after_item) in state_before.items.iter().zip(&state_after.items) {
            assert_eq!(before_item.url, after_item.url);
        }
        assert_eq!(
            after.idle_screen(),
            Some(IdleScreen::Clock),
            "a reload must not itself resume playback"
        );
    }
}
