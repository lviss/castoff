# Developer notes

This file holds the implementation-level detail that used to live in `README.md`. See
[`README.md`](../README.md) for the user-facing overview, and [`AGENTS.md`](../AGENTS.md) for
sharp-edge/debugging notes discovered during development. This file assumes you've already read
both.

## What's here

- **`flake.nix` / `nix/castoff.nix`** -- a NixOS configuration (`nixosConfigurations.castoff`, for
  generic `x86_64-linux`) that boots directly into [Cage](https://github.com/cage-kiosk/cage) --
  a wlroots-based Wayland compositor that shows exactly one fullscreen client and nothing else, no
  desktop environment or display manager -- running Castoff Server as that one client. Cage
  stacks a second, newer client on top when there is one, which is how a cast web page takes the
  screen; see [How webpage (dashboard) display works](#how-webpage-dashboard-display-works).
  `nix/castoff.nix` holds this target-independent kiosk config; `nix/castoff-x86_64.nix` layers
  generic x86_64-linux placeholders on top of it for `nixosConfigurations.castoff`, and
  `nix/castoff-rpi.nix` layers real Raspberry Pi 4 hardware modules on top of it for
  `nixosConfigurations.castoff-rpi`.
- **`server/`** -- a Rust server (`castoff-server`) that embeds mpv via
  [libmpv2](https://crates.io/crates/libmpv2), spawns Chromium for web pages, and exposes a local
  control API modeled on the [FCast](https://fcast.org/) protocol.

### Why Rust

Rust was chosen over Go (the other candidate) mainly for the mpv binding: `libmpv2` links
directly against `libmpv.so` with no runtime beyond libc, which packages cleanly and
predictably with `pkgs.rustPlatform.buildRustPackage` + `pkgs.mpv-unwrapped` -- Nix just needs
`mpv-unwrapped` in `buildInputs` and the linker finds `-lmpv` on its own, no FFI/cgo wrapper
layer or extra libc shims. Rust also gives an async runtime (`tokio`) with no GC pauses and a
small static-ish footprint, which suits a box that is meant to idle for long stretches on battery
power.

### Why FCast, and what's implemented

Rather than invent a bespoke local control protocol, the server speaks a subset of
[FCast](https://fcast.org/) (protocol v2, see [docs.fcast.org/protocol/v2](https://docs.fcast.org/protocol/v2)
and the reference implementation at [github.com/futo-org/fcast](https://github.com/futo-org/fcast)):
an open, non-Google-controlled casting protocol built for exactly this problem (see
[TeamNewPipe/NewPipe#11403](https://github.com/TeamNewPipe/NewPipe/issues/11403) for the
motivating context).

Wire format: a TCP connection on port `46899`, each message framed as a 4-byte little-endian
length prefix + a 1-byte opcode + an optional UTF-8 JSON body (`length` = 1 + body size, max
32 KiB). See [`server/src/fcast.rs`](../server/src/fcast.rs) for the exact structs.

Implemented opcodes (all of FCast v2's playback-control surface):

| Opcode | Direction | Server behavior |
| --- | --- | --- |
| `Play` (1) | sender -> receiver | queues the `url` (media for mpv, or a web page for the browser engine -- the server decides which unless the sender's `container` MIME type says so explicitly, see [How the server decides between media and a web page](#how-the-server-decides-between-media-and-a-web-page)); if nothing is currently playing it starts immediately and becomes the queue's current item, otherwise it is only appended (see [Queueing (private extension)](#queueing-private-extension)). Inline `content` (e.g. a DASH manifest) is rejected -- not yet supported; replies with `PlaybackUpdate` |
| `Pause` (2) / `Resume` (3) | sender -> receiver | toggles mpv's `pause` property; replies with `PlaybackUpdate` |
| `Stop` (4) | sender -> receiver | stops the current item, taking a displayed web page down; mpv returns to idle; replies with `PlaybackUpdate`. Does not clear or move within the queue (see [Queueing (private extension)](#queueing-private-extension)) |
| `Seek` (5) | sender -> receiver | absolute seek; replies with `PlaybackUpdate` |
| `SetVolume` (8) | sender -> receiver | sets mpv volume (FCast's 0.0-1.0 scale, mapped to mpv's 0-100); replies with `VolumeUpdate` |
| `SetSpeed` (10) | sender -> receiver | sets mpv playback speed; replies with `PlaybackUpdate` |
| `Version` (11) | bidirectional | replies with the protocol version this server speaks (`2`) |
| `Ping` (12) | bidirectional | replies `Pong` |
| `RequestQueue` (14, private extension) | sender -> receiver | replies with `QueueState` (see [Queueing (private extension)](#queueing-private-extension)) |
| `QueueState` (15, private extension) | receiver -> sender | the full queue and the current position in it; sent both as `RequestQueue`'s reply and, unprompted, to every connected sender whenever the queue changes |
| `QueueJumpForward` (16, private extension) | sender -> receiver | moves to the next queue item, if any, and plays it; replies with `QueueState`. A no-op (still replies) at the last item |
| `QueueJumpBackward` (17, private extension) | sender -> receiver | moves to the previous queue item, if any, and plays it; replies with `QueueState`. A no-op (still replies) at the first item |
| `ClearQueue` (18, private extension) | sender -> receiver | empties the play queue, stopping playback first if its current item is actively playing; replies with `QueueState` |
| `QueueJumpToIndex` (19, private extension) | sender -> receiver | moves straight to an arbitrary queue index (`QueueJumpToIndexMessage`) and plays it; replies with `QueueState`. A no-op (still replies) for an out-of-range index |
| `SetImageWallpaper` (20, private extension) | sender -> receiver | tags or untags a previously-uploaded image (by the id the upload endpoint returned) for idle-screen wallpaper rotation; replies with `ImageWallpaperUpdate` (see [Image uploads (private extension)](#image-uploads-private-extension)) |
| `ImageWallpaperUpdate` (21, private extension) | receiver -> sender | confirms the wallpaper tag `SetImageWallpaper` just set |
| `RequestIdleSettings` (22, private extension) | sender -> receiver | replies with `IdleSettingsUpdate` (see [Idle-screen settings (private extension)](#idle-screen-settings-private-extension)) |
| `SetIdleSettings` (23, private extension) | sender -> receiver | sets the idle-screen clock format, picture-rotation duration, and zoom-to-fill setting (`SetIdleSettingsMessage`); replies with `IdleSettingsUpdate` |
| `IdleSettingsUpdate` (24, private extension) | receiver -> sender | the current idle-screen settings; sent as the reply to either `RequestIdleSettings` or `SetIdleSettings` |
| `RemoteCommand` (25, private extension) | sender -> receiver | sends a directional/select command (`MoveUp`/`MoveDown`/`MoveLeft`/`MoveRight`/`Select`/`Back`) to whichever source currently accepts one -- today, a displayed Jellyfin page (see [How Jellyfin control works](#how-jellyfin-control-works)); replies with `PlaybackUpdate`. Errors if no such source is displayed |

Every connected sender keeps its FCast TCP connection open (`server/src/main.rs`'s
`handle_connection` reads one persistent socket per sender, not a reconnect-per-command model),
and the server uses that for more than command replies: `PlaybackUpdate` is sent both as an
immediate reply to the command that caused it (unchanged) *and* pushed, unprompted, to every
other connected sender the moment playback state changes for any reason -- a command on a
different connection, or an async transition like mpv actually starting to render
(`PlaybackRestart`) or a clip reaching end-of-file on its own. While the last known state is
`Playing`, each connection also gets a `PlaybackUpdate` on a further ~1s tick, recomputed from
mpv at that moment so its `time`/`generationTime` advance and a sender's progress bar can track
playback live without polling the server; that tick stops entirely while
idle or paused (see [Design principles](#design-principles)). `VolumeUpdate` is unaffected: still
only an immediate reply to `SetVolume`, on no timer. Wire format is unchanged -- the push path
sends the same `PlaybackUpdateMessage` shape (`generationTime`/`state`/`time`/`duration`/`speed`)
as the synchronous reply, just possibly more than once and without an incoming command.

### Queueing (private extension)

FCast v2 itself has no queue concept, and this server only ever implements a subset of the
protocol for a single-user personal project (not aiming for interop with third-party FCast
senders) -- so queueing is a straightforward private extension: six new opcodes beyond FCast's
reserved `0`-`13` range (`RequestQueue` 14, `QueueState` 15, `QueueJumpForward` 16,
`QueueJumpBackward` 17, `ClearQueue` 18, `QueueJumpToIndex` 19), using the same
length-prefixed-opcode-plus-JSON-body framing as every other message. See
[`server/src/fcast.rs`](../server/src/fcast.rs) for the exact `QueueItemMessage`/`QueueStateMessage`/
`QueueJumpToIndexMessage` struct shapes (each field is documented there) and
[`server/src/queue.rs`](../server/src/queue.rs) for the queue itself.

- **Queueing instead of interrupting.** A `Play` (opcode 1) no longer always interrupts whatever
  is playing. `Player::play` (`server/src/player.rs`) appends every `Play` to the queue; if
  nothing is currently playing (the idle clock is up, or a load is still in flight with nothing
  rendering yet -- see `Player::is_idle`'s doc comment for exactly which states count), it also
  starts immediately and becomes the queue's current position. Otherwise it just waits its turn.
  A displayed web page counts as "currently playing" here too, so a queue can freely mix media and
  web-page items -- that mix is expected, not a special case.
- **Auto-advance on completion.** When the current item reaches genuine end-of-file (not a `Stop`
  -- see below), the server automatically starts the next queued item instead of falling back to
  the idle clock, if one exists (`auto_advance_queue` in `server/src/player.rs`, wired through
  `IdleScreenController`'s eof watcher in `server/src/idle_screen.rs`). A web page has no
  end-of-file of its own, so an item behind one only starts on an explicit jump.
- **`Stop` halts, it does not clear the queue.** `Stop` (opcode 4) stops the current item the same
  as before; the queue's contents and position are untouched, so the same item (or the next one)
  is still there to jump back to or resume from with a later `Play`/jump.
- **Jumping.** `QueueJumpForward`/`QueueJumpBackward` move to the next/previous item in the queue
  and play it, on demand -- not only on auto-advance. "Backward" means the previous *queue* item,
  not rewinding the current item's playback position (that's `Seek`, unrelated). Both are a no-op
  (but still reply with `QueueState`) at either edge of the queue. `QueueJumpToIndex` moves
  straight to an arbitrary index in one call instead of stepping one item at a time -- e.g. a tap
  on an item in the Android app's queue list -- and is a no-op (still replies) for an out-of-range
  index. Jumping to the already-current index is in range, so it replays that item rather than
  being treated as a no-op, the same as jumping anywhere else.
- **Clearing.** `ClearQueue` empties the queue and forgets its position. If the queue's current
  item is actively playing, it is stopped first (mpv returns to idle, the same visible effect as
  `Stop`) since clearing leaves nothing in the queue left to be "current."
- **The server remembers the queue.** The queue (its items and current position) is persisted to a
  small JSON file and reloaded at startup, so it survives a restart -- see
  `queue::default_state_path`'s doc comment in `server/src/queue.rs` for exactly where that file
  lives (`CASTOFF_STATE_DIR`, then systemd's `STATE_DIRECTORY`, then XDG's state-home convention).
  A restart does not by itself resume playback: mpv always starts fresh and idle, and only a
  client command (a `Play`, or a jump) starts anything playing again.
- **YouTube title/length/thumbnail lookup.** Queuing a YouTube URL (recognized by host, see
  `metadata::is_youtube_url` in `server/src/metadata.rs`) kicks off a background `yt-dlp -j`
  lookup for its title, length and thumbnail URL (`yt-dlp`'s own `thumbnail` field, an absolute URL
  already hosted on YouTube's CDN -- the server never fetches or proxies it);
  `QueueItemMessage.title`/`durationSecs`/`thumbnail` start absent and are filled in (via another
  unprompted `QueueState`) once that lookup resolves, each field independently, or stay absent if
  it fails -- queuing itself never waits on it, and a failed lookup never fails the enqueue. This is
  a separate concern from playback: mpv's own `ytdl_hook` still resolves and plays the URL
  independently (see [How YouTube playback works](#how-youtube-playback-works)). A queued uploaded
  image's `thumbnail` is resolved differently -- synchronously, at queue time, from this server's
  own `GET /images/<id>` route rather than an async lookup -- see
  [Image uploads (private extension)](#image-uploads-private-extension).
- **Seeing and being notified of the queue.** `RequestQueue` asks for the current queue on demand;
  `QueueState` is both that reply and, unprompted, pushed to every connected sender whenever the
  queue changes (an add, an auto-advance, or a jump) -- the same push-on-change model
  `PlaybackUpdate` already uses, and, like it, purely event-driven with no polling timer.
- **A failed item does not stick as "current."** Becoming the queue's current item happens as soon
  as a `Play`/jump/auto-advance is accepted, before the load is known to have succeeded. If that
  item's load then fails (including an async failure discovered only after the server has already
  moved on to showing the idle clock), the server reverts the queue's position to whatever it was
  before -- the failed item stays in the queue, just no longer marked current.

### Image uploads (private extension)

Images shared from the Android app (or any other sender) don't fit through the FCast TCP
connection at all: every FCast frame is capped at 32 KiB (see [Why FCast, and what's
implemented](#why-fcast-and-whats-implemented) above), nowhere near enough for a phone photo. So an
uploaded image travels over its own small local HTTP server instead of a new FCast frame format,
and only the resulting id/URL crosses FCast, in an ordinary `Play`:

- **Upload.** `POST /images` to the server on port `46900` (override with `CASTOFF_IMAGE_PORT`,
  same pattern as `CASTOFF_PORT`) with the raw image bytes as the body and an `image/*`
  `Content-Type` header -- one request per image; a multi-image share is one request per image, not
  a batch endpoint. See [`server/src/upload.rs`](../server/src/upload.rs). A non-`image/*` content
  type or a body over 32 MiB is rejected (`400`/`413`); a successful upload replies `200` with:
  ```json
  {"id": "<stable id>", "url": "file://<path>", "container": "image/<type>"}
  ```
  `url`/`container` are already shaped for the sender to drop straight into a `Play` message (see
  below); `id` is what a later `SetImageWallpaper` tags or a `GET /images/<id>` (below) fetches.
- **Listing and fetching stored images.** `GET /images` on the same port replies `200` with a JSON
  array of every stored image, for the Android app's wallpapers screen:
  ```json
  [{"id": "<stable id>", "contentType": "image/<type>", "wallpaper": true}, ...]
  ```
  `GET /images/<id>` replies with that image's raw bytes and its original upload `Content-Type`
  (`404` for an unknown id) -- the byte source for both that screen and a queue item's thumbnail
  (see below and [Queueing (private extension)](#queueing-private-extension)). The server never
  resizes, re-encodes or generates a thumbnail of its own: this serves back exactly the bytes that
  were uploaded, same as a browser fetching any other static image URL.
- **Deleting stored images.** `DELETE /images/<id>` deletes one stored image -- the Wallpapers
  screen's per-photo delete action -- replying `204` on success or `404` for an unknown id.
  `DELETE /images` deletes every stored image (the screen's "delete all" action), always replying
  `204`, including when nothing was stored. Either way, any play-queue entry that plays the deleted
  image directly (an uploaded image queued as a playable item, see below) is removed too, so the
  queue never holds an item pointing at a file that no longer exists; if the removed entry was the
  queue's current item, the server reacts exactly like an ordinary end-of-file auto-advance --
  playing whatever is now next, or returning to the idle clock if nothing is (see
  [Queueing (private extension)](#queueing-private-extension) and `Player::delete_image`/
  `delete_all_images` in [`server/src/player.rs`](../server/src/player.rs)). Deleting an image tagged
  for wallpaper rotation also untags it, since there is nothing left to rotate to.
- **Storage.** Each uploaded image is written under an `images/` subdirectory next to the queue's
  own persistence file, using the same state-directory resolution as
  `queue::default_state_path`/`Queue::save` (`CASTOFF_STATE_DIR`, then systemd's
  `STATE_DIRECTORY`, then XDG's state-home convention) -- see
  [`server/src/images.rs`](../server/src/images.rs). Which images are tagged for wallpaper rotation is
  tracked in a small JSON manifest (`images.json`) alongside them, following the same
  write-then-rename/missing-file-loads-as-empty pattern `queue.rs` uses for the play queue.
- **Displaying an uploaded image as a queue item.** The sender takes the upload response's `url`
  and `container` and sends an ordinary `Play` -- no new opcode needed. An `image/*` `container` is
  not a web MIME type, so it already routes to mpv like any other explicit media container (see
  [How the server decides between media and a web page](#how-the-server-decides-between-media-and-a-web-page));
  mpv displays it natively as a still image. The server sets mpv's `image-display-duration` to
  infinite, so an image queue item sits up indefinitely -- exactly like a web page -- until the
  queue is explicitly advanced, rather than auto-advancing on its own after mpv's unconfigured
  5-second default. Multiple shared images become multiple queue entries, played through one at a
  time like any other queue item (see [Queueing (private extension)](#queueing-private-extension)).
  Such an entry's `url` is a local `file://` path, useless to a remote Android app as a thumbnail
  image source, so `Player::play` resolves it to an HTTP path into the `GET /images/<id>` route
  above (`ImageStore::thumbnail_path_for_file_url`) and carries that in `QueueItemMessage.thumbnail`
  instead (see [Queueing (private extension)](#queueing-private-extension)).
- **Tagging an image for idle-screen wallpaper rotation.** `SetImageWallpaper` (opcode 20) tags or
  untags a previously-uploaded image (by its `id`) for wallpaper rotation, independent of the play
  queue; the server replies `ImageWallpaperUpdate` (opcode 21) confirming the tag. See
  [`server/src/fcast.rs`](../server/src/fcast.rs) for the exact `SetImageWallpaperMessage`/
  `ImageWallpaperUpdateMessage` shapes.
- **Idle-screen wallpaper rotation.** While idle (no active queue playback) and at least one image
  is tagged, the idle clock's existing redraw timer also rotates the on-screen background through
  the tagged images in random order (never immediately repeating the previous pick when more than
  one is tagged), on a cadence controlled by the `pictureDurationSecs` idle setting -- see [Idle-screen
  settings (private extension)](#idle-screen-settings-private-extension) -- rather than a fixed
  interval. The clock itself keeps drawing on top exactly as it does over the plain black idle
  background -- rotating in a wallpaper never removes or replaces the clock. mpv's own
  `idle-active` property goes false once a wallpaper image is loaded, but FCast clients still see
  `PlaybackUpdate.state = Idle`: this is the idle screen, not content anyone asked to play. See
  [`server/src/idle_screen.rs`](../server/src/idle_screen.rs).
- **Wallpaper photo capture date and location.** When a rotated-in wallpaper photo has a plausible
  EXIF capture date (`DateTimeOriginal`, or `DateTimeDigitized` as the closest equivalent) -- never
  the stored file's filesystem creation/modification time -- it is shown as a second, smaller line
  under the clock (e.g. "June 8, 2024"), a Chromecast-ambient-screen look. A missing, unparseable,
  or implausible value (a hardware-clock-reset placeholder like `1970:01:01`, an out-of-range
  calendar field, or a future date) shows nothing extra rather than a fallback date. When the photo
  also has GPS EXIF (`GPSLatitude`/`GPSLongitude`), that same line also carries the nearest big
  city (e.g. "June 8, 2024 · Monterey, CA"), resolved fully offline against a vendored GeoNames
  `cities15000` extract (no network lookup, no API key) -- see
  [`server/src/geocode.rs`](../server/src/geocode.rs). A missing GPS fix (including the common
  `(0, 0)` "no fix" placeholder) or a nearest city implausibly far from the coordinates shows no
  location, the same "show nothing rather than something misleading" contract the date half
  already follows. See [`server/src/photo_metadata.rs`](../server/src/photo_metadata.rs).

### Idle-screen settings (private extension)

Three idle-screen display settings are remotely get/settable, so the Android app (a separate,
not-yet-built follow-up task) can change them without any new server-side work: the idle clock's
display format, how long each idle-screen picture is shown before
[rotating to the next one](#image-uploads-private-extension), and whether a picture is zoomed to
fill the display or fit inside it with bars. Three new opcodes beyond
`SetImageWallpaper`/`ImageWallpaperUpdate`'s 20-21, following the same single-combined-message
pattern:

- **Getting the current settings.** `RequestIdleSettings` (opcode 22, no body) replies with
  `IdleSettingsUpdate` (opcode 24):
  ```json
  {"generationTime": 1699999999999, "twentyFourHourClock": true, "pictureDurationSecs": 60, "zoomToFill": false}
  ```
- **Setting all settings.** `SetIdleSettings` (opcode 23) carries every field at once -- there is
  no way to change just one without resending the others' current values:
  ```json
  {"twentyFourHourClock": false, "pictureDurationSecs": 300, "zoomToFill": true}
  ```
  The server replies with the same `IdleSettingsUpdate` shape `RequestIdleSettings` does, confirming
  what was just set. See [`server/src/fcast.rs`](../server/src/fcast.rs) for the exact
  `SetIdleSettingsMessage`/`IdleSettingsUpdateMessage` shapes.
- **`twentyFourHourClock`.** `true` renders the idle clock in 24-hour time (`HH:MM`); `false`
  renders 12-hour time with an `AM`/`PM` suffix. Defaults to `true` (24-hour) -- the clock's
  original, pre-setting behavior was always 24-hour, so this default preserves that instead of
  silently changing existing behavior.
- **`pictureDurationSecs`.** How long, in seconds, each idle-screen picture is shown before the
  rotation above advances to the next tagged image. Defaults to `60` (1 minute). The Android app's
  own UI (the follow-up task) is expected to offer a fixed set of choices -- 10s, 30s, 1m, 5m, 10m,
  30m -- but the server itself accepts any value, the same way `SetVolume`/`SetSpeed` accept any
  number rather than enforcing a fixed set of levels.
- **`zoomToFill`.** `true` zooms/crops each idle-screen wallpaper image to fill the display with no
  black bars; `false` fits the whole image inside the canvas, letterboxed/pillarboxed when its
  aspect ratio doesn't match the display. Defaults to `false` (fit-with-bars) -- the wallpaper's
  original, pre-setting behavior always fit the image with bars, so this default preserves that
  instead of silently changing existing behavior. Implemented by setting mpv's own `panscan`
  property (`1` zoomed, `0` fit), the standard mpv mechanism for this, rather than daemon-side
  scaling/cropping logic -- applied both before each wallpaper `loadfile`
  (`idle_screen.rs`'s `maybe_rotate_wallpaper`) and on every subsequent ~1s redraw tick while that
  wallpaper stays on screen (`apply_zoom_to_fill`), so a remote change takes effect on the image
  already displayed rather than only at the next rotation. `panscan` persists across `loadfile`
  calls on the shared mpv instance, so `player.rs`'s `play_media` explicitly resets it to `0`
  before loading real video/media -- without that reset, a prior wallpaper rotation with
  `zoomToFill` on would leak its zoom into the next real cast. Scoped to the idle-screen wallpaper
  path only: real video/media playback (`Player::play`) is never zoomed, regardless of this
  setting.
- **Persistence.** All three settings are written to `idle_settings.json`, next to the play queue's
  own persistence file, using the same state-directory resolution and write-then-rename/
  missing-file-loads-as-defaults pattern `queue.rs` uses for the play queue -- see
  [`server/src/settings.rs`](../server/src/settings.rs). A change takes effect immediately (the idle
  screen's own ~1s redraw timer reads the current settings live) and survives a server restart.

### How YouTube playback works

A `Play` message's `url` can be a `youtube.com`/`youtu.be` watch URL, not just a direct media
URL -- no new opcode or protocol change, and no bespoke YouTube API integration or Cast-protocol
emulation. This works because mpv (and therefore `libmpv2`, since it's the same core) ships a
built-in `ytdl_hook` Lua script that automatically shells out to
[`yt-dlp`](https://github.com/yt-dlp/yt-dlp) to resolve a direct, playable stream URL whenever it's
given a URL it doesn't recognize as directly playable media. This is unconditional for playback:
no server-side code detects YouTube URLs, spawns `yt-dlp`, or parses its output in order to play
one -- `Player::play` (`server/src/player.rs`) just hands `url` to mpv's `loadfile` exactly as it
already did for a direct remote mp4, and mpv/`ytdl_hook` do the rest, as verified by a real
(non-mocked) test against a real public YouTube URL
(`real_youtube_url_resolves_and_plays_via_ytdl_hook`, gated `#[ignore]` since it needs network
access and `yt-dlp` on `PATH` -- see that test's doc comment to run it). The server does run
`yt-dlp` itself for one unrelated purpose -- a background title/length lookup for the queue, see
[Queueing (private extension)](#queueing-private-extension) -- which is independent of and never
blocks this playback path.
No Google login is needed for public videos, matching `yt-dlp`'s own no-auth-required default for
public content. `yt-dlp` is declared as a runtime dependency of the `castoff-server` Nix package
(`flake.nix`): the built binary is wrapped (`makeWrapper`) to prepend `yt-dlp`'s Nix store path to
`PATH`, so this works regardless of the caller's environment (e.g. the `cage` kiosk session, which
execs the binary directly with no shell) -- not merely assumed present on some machine's `PATH`.
`devShells.default` also lists `yt-dlp` directly (see [Dev shell](#dev-shell)): `inputsFrom` alone
doesn't carry over that wrapping, so a plain `cargo build`/`cargo run` in `nix develop` would
otherwise silently lack `yt-dlp` on `PATH`.

`yt-dlp` is deliberately taken from the flake's `nixpkgs-unstable` input rather than the
`nixos-25.11` pin used for everything else: the stable pin's yt-dlp (2026.06.09) auto-selects
YouTube's `android_vr` player client for some videos and the CDN then answers the resolved stream
URL with HTTP 403 (mpv reports "nothing to play"), while unstable's (2026.08.19) selects the
working `visionos` client. Everything else -- mpv/`libmpv2` and the Rust toolchain -- stays on
`nixos-25.11`.

If playback still fails (private or removed video, an extractor regression, a CDN rejection), the
server does not fail silently: it turns on mpv's own `terminal` logging (`msg-level=all=warn`), so
mpv's concrete error line (e.g. `[ffmpeg] https: HTTP error 403 Forbidden` or
`[ytdl_hook] youtube-dl failed: ...`) is written to the server's stderr/journal, and the
async-error listener (`server/src/player.rs`) logs the URL of the failed load together with a
plain-language reason (libmpv2's own error display is only `Raw(<int>)`). Each `loadfile`
submission is tracked by the `playlist_entry_id` mpv assigned it (read back from `playlist/0/id`),
and mpv reports that same id on its `EndFile`/`StartFile` events, so only the newest submission's
own error is attributed to its own URL. An event that matches no tracked submission -- a load a
newer `Play` superseded, or an extra entry mpv expanded a playlist URL into -- is not attributed
to a newer request at all: it is logged at `debug` by entry id alone, never as a playback failure
of the URL the server is currently on.

### Display-aware video format and hardware decode

mpv's own default `ytdl-format` (`bestvideo+bestaudio/best`, unconditional when the server doesn't
set the property) has no resolution ceiling and, at matched resolutions, actively prefers AV1 over
H.264 even where H.264 is available at far higher bitrate. On a board whose hardware decoder has no
AV1 support, that decodes entirely in software and can saturate a weak CPU -- confirmed live on an
Odroid C2, where a 4K AV1 YouTube stream saturated ~325% of a quad Cortex-A53 running `dav1d`
while the board's own H.264/H.265-only hardware decoder (`meson-vdec`, via V4L2 M2M) sat idle.
`server/src/video_format.rs` sets `ytdl-format`
before every media `loadfile` (`server/src/player.rs`'s `play_media`) to cap two independent
things, each skipped when there's nothing to cap to:

- **Resolution**, capped to the display actually in use: mpv's own `osd-width`/`osd-height`
  properties, the same runtime signal `server/src/overlay.rs` already uses for "the real output
  size" (including a live resize, e.g. the NixOS VM's `wlr-randr` follow-resize -- see
  `AGENTS.md`). Read fresh on every load, not cached. Unknown (reads back `0`, e.g. before the
  window is mapped) means no resolution cap, never a guessed one.
- **Codec**, capped to what this board's hardware decoder can actually decode, detected once per
  process by probing the V4L2 M2M decoder devices under `/dev/video*`
  (`VIDIOC_QUERYCAP`/`VIDIOC_ENUM_FMT` -- the kernel's standard interface for embedded-SoC hardware
  video decode blocks) for which compressed formats they advertise on their output queue. A board
  whose decoder lists AV1 or VP9 support gets those codecs allowed, not force-limited to H.264 --
  this is what lets the mechanism generalize to a future board with real AV1/VP9 hardware decode
  instead of hardcoding this fix to the Odroid C2's specific codec. A board with no V4L2 M2M
  decoder device at all (a desktop/VM using VAAPI/NVDEC instead, or this project's own CI sandbox)
  reports no codecs found, which is read as "nothing is known" and leaves `ytdl-format`'s codec
  choice alone -- never as "assume H.264-only".

Both caps are overridable per the existing `CASTOFF_MPV_*` troubleshooting-knob precedent
(`vo`/`gpu-context`/`hwdec`, below): `CASTOFF_MPV_HW_CODECS` (a comma-separated codec-name list,
e.g. `h264,hevc`) overrides the V4L2 probe outright, and `CASTOFF_MPV_YTDL_FORMAT` overrides the
whole constructed selector verbatim, bypassing both caps -- for a host this module's heuristics get
wrong, or content that isn't YouTube at all. The format-construction logic itself
(`video_format::build_ytdl_format`) is unit-tested directly against a given display-height cap and
codec list, and the ioctl-number computation is checked against the long-published
`VIDIOC_QUERYCAP`/`VIDIOC_ENUM_FMT` literal values -- see that module's own doc comment for why
**none of the V4L2 probing has run against real hardware**; it fails safe (any ioctl error on a
given device just drops that device from consideration, never a crash, never a restriction tighter
than today's unconstrained default).

`CASTOFF_MPV_HWDEC`'s shipped default stays plain `auto-safe`, *not* `auto-safe,v4l2m2m-copy`
(mpv's `hwdec` accepts a comma-separated try-list; `v4l2m2m-copy` is the V4L2 memory-to-memory
candidate this project's ARM-SoC targets' hardware decoders use, which `auto-safe`'s own
nvdec/vaapi/vulkan/vdpau-flavored candidate list never tries). Appending it looked like a clean
win in isolation -- confirmed on the Odroid C2, it dropped mpv's CPU use ~20x once `ytdl-format`
was also constrained to H.264 -- but shipping it as the *default*, deployed to the real Odroid C2
appliance, wedged the entire server on an ordinary YouTube cast: the loading spinner froze forever
with no error and no recovery short of restarting the service. A `gdb` backtrace of the stuck
process showed mpv's single `core` thread parked inside ffmpeg's v4l2m2m decoder, in a `poll()`
that never returned -- the board's `meson-vdec` driver (kernel-logged as "from the staging
directory, the quality is unknown") stopped producing decoded buffers, and every mpv client call
serializes through that one core thread, so the hang took the whole server down with it. A bare
CLI `mpv` given the exact same URL and `--hwdec=v4l2m2m-copy` could *not* reproduce the hang across
repeated manual trials -- consistent with genuine real-world flakiness independently reported for
Mali/lima-based Odroid boards, not a deterministic bug worth special-casing around (see
`AGENTS.md`). The resolution/codec cap above stays enabled by default -- avoiding AV1 is still a
large, hang-free CPU win on its own (~117% for H.264 in software vs. ~300-350% for AV1) -- but
`hwdec` no longer engages this driver unless `CASTOFF_MPV_HWDEC=auto-safe,v4l2m2m-copy` is set
explicitly, for a board (or a future, fixed driver) confirmed not to have this problem.

### How the server decides between media and a web page

A client only has to know a URL; the server decides what it is. The rules, in order
(`Player::play` in `server/src/player.rs`):

1. **The sender said so.** FCast's `container` MIME type is an explicit override:
   `text/html` or `application/xhtml+xml` (case-insensitive, MIME parameters ignored) means the
   browser engine; any other MIME type means mpv, including `image/*` -- an uploaded image (see
   [Image uploads (private extension)](#image-uploads-private-extension)) is just another explicit
   media container; mpv displays it natively as a still image, no separate code path. Nothing is
   guessed and nothing falls back -- a sender that classifies its URL keeps control either way (a
   `video/mp4` or `image/png` URL that fails is an error, not a page).
2. **Otherwise the server tries media first, and falls back to the web page.** The URL goes to
   mpv, which is what makes YouTube, every other yt-dlp-supported source, and plain media work
   with no client help. If mpv reports the load failed *before it loaded the file* (an HTTP
   error, an unsupported format -- which is what an ordinary HTML page is to it), the same URL is
   handed to the browser engine instead, and the console says so at `warn`. Once mpv reports the
   file loaded, that URL is media: a failure later -- even before the first frame -- is a playback
   error, never re-routed.

What that costs the viewer, measured on the development box (`server/tests/webpage_display.rs`
prints these numbers on every run):

| Cast | Time to content |
| --- | --- |
| A local web page | ~2.0-2.4s for the media attempt to fail, ~3.0-3.4s until the page's pixels are on screen |
| An ordinary public web page (`example.com`) | the same media-first path, the same cost |
| A local media file over HTTP | ~1s to playback |
| A YouTube watch URL | ~3s to playback (`yt-dlp` resolution), unaffected by the fallback |

If the browser engine cannot be started either (no browser installed, an unsupported URL scheme),
the server logs an error naming both failures and the screen goes back to the idle clock -- never
a silent black screen and never an endless spinner. `CASTOFF_BROWSER` chooses the browser program
(the packaged server puts `chromium` on `PATH`).

Why media-first, rather than probing the response's Content-Type or listing media extensions:
YouTube watch URLs *are* `text/html`, so a probe misroutes every one of them unless a yt-dlp host
list is maintained alongside it; an extension list misses streams that have no extension; and both
need an HTTP client inside the server with its own failure modes (redirects, servers without
`HEAD`, bot-blocking). Asking the real player "can this be played?" answers the actual question on
exactly the code path that will play it, and costs nothing at all for media. The price is the
media attempt's failure time before a page appears, which is the trade for a routing decision no
client has to make.

### How webpage (dashboard) display works

A `Play` that the server routes to the browser -- either because the sender set `container` to a
web MIME type, or because the media attempt failed (see
[the routing rules above](#how-the-server-decides-between-media-and-a-web-page)) -- puts the page
on the TV. The `url` may be `http://`, `https://` or `file://`; anything else is refused before a
process is started. (For reference, `container` is FCast's own MIME-type field --
[docs.fcast.org/protocol/v2](https://docs.fcast.org/protocol/v2) documents it as "The MIME type
(video/mp4)" -- so this fits the existing message shape exactly: no new opcode, no new field and
no protocol version bump.)

The page is rendered by a **real browser engine** -- Chromium, a runtime dependency of the server
-- running fullscreen as a **second client of the same Cage session**. The alternatives were
considered and rejected on purpose:

- **Embedding an engine in the server.** mpv cannot render HTML, and there is no maintained Rust
  embedding for WebKit/WPE/CEF/Servo that fits this box; every one of them would still need its
  own GL context and composed surface *inside* the server, plus an in-process handoff between two
  renderers. Running the engine as an ordinary Wayland client does the same work through the
  compositor, with the engine's full feature set -- which is what later authenticated
  Jellyfin/Netflix/Grafana pages will need.
- **Screenshotting the page into mpv.** No refresh cadence can make a screenshot a live page, and
  it would have to re-fetch and re-render everything on a timer.
- **Nesting a second compositor under Cage.** That is a second display stack to configure, update
  and keep alive on battery power, doing work Cage already does.

The handoff rides on the compositor's own view ordering: Cage stacks views in the order they are
mapped (`cage/view.c` appends each new surface's scene node; `view_unmap` destroys it), so the
browser simply maps over mpv's window, and taking it down reveals whatever mpv was showing. The
server keeps mpv on its idle screen (`server/src/idle_screen.rs`) the whole time a page is
displayed -- playback stopped, decode pipeline dormant -- so the screen Cage reveals again is
already the clock. No compositor switching, no window juggling of ours, no second display stack.

The server supervises the engine (`server/src/webpage.rs`):

- `Stop`, a new media `Play`, or a new page `Play` terminates the engine's whole process group
  (SIGTERM, escalating to SIGKILL) and waits for it to be gone, so nothing keeps painting or
  decoding off-screen. Because every page shares one persistent browser profile -- what later
  authenticated pages need -- a replacement engine is spawned only after the previous one has
  actually exited, so swapping pages has a brief idle gap by design.
- If the engine exits by itself (a crash), the server notices without any incoming command, logs
  it at error level, and the screen is back to the idle clock that was behind it all along.
- A `Play` that cannot be started is reported to the sender as a `PlaybackError`. A bad `url` (an
  unsupported scheme, or none at all) is refused before anything changes, so the current page
  stays up; a missing browser is only discovered at spawn time, after the incumbent has been
  taken down, so that failure leaves the idle clock on screen rather than a stale page pretending
  to be the new one.
- `PlaybackUpdate` reports `Playing` while a page is displayed: mpv itself is idle (it is only
  carrying the clock behind the page), but the content the sender asked for is live. A page has no
  mpv timeline, so `time`/`duration` are absent. `Pause`/`Resume`/`Seek`/`SetSpeed` do not apply to
  a page -- interactive control is out of scope for v1 -- except for a Jellyfin page, which routes
  `Pause`/`Resume`/`Seek`/`SetVolume` to Jellyfin's own Session REST API instead of mpv; see
  [How Jellyfin control works](#how-jellyfin-control-works). `SetSpeed` still does not apply even
  to a Jellyfin page -- there is no Jellyfin `GeneralCommand` this client sends for it -- so its
  `PlaybackUpdate`'s `speed` is absent too, rather than reporting mpv's own unrelated idle speed.

The server never re-fetches or re-renders the page on a timer: the engine keeps it live, and any
refresh cadence belongs to the page itself (Grafana's auto-refresh, say), which is both the
data-efficient and the correct behavior. The engine's profile and its `TMPDIR` both live under a
*fixed* short root (`/tmp`, tmpfs on the appliance; `CASTOFF_BROWSER_PROFILE_DIR` moves it), not
under whatever `TMPDIR` the server inherited: Chromium builds its process-singleton unix socket at
`<TMPDIR>/org.chromium.Chromium.<random>/SingletonSocket`, and a deep ambient `TMPDIR` made that
path exceed the kernel's limit, aborting the engine with `FATAL ... Socket path too long` before
the page appeared (seen on real hardware). Browsing state therefore never spins up the disk, and
the server refuses a root without room for that socket with a plain-language console error instead
of letting Chromium die cryptically; while a page is up, mpv's decode pipeline is stopped, so
nothing plays or decodes behind it.

Not supported: pages behind a login (there is no general credential flow -- Jellyfin is the one
exception, see below), DRM-protected video, and any interaction -- no clicking, typing, scrolling
or remote control, again except for Jellyfin, which has its own server-mediated remote-control
channel. Chromium is launched as a kiosk (`--kiosk --app=<url>`): no tabs, no omnibox, no window
controls. As everywhere else in this server, an async engine failure is never silent -- Chromium's
own diagnostics go to the server's stderr/journal, the same way mpv's do.

### How Jellyfin control works

A Jellyfin page is displayed the same way any other web page is -- there is no second mpv process
and no server-owned WebSocket client talking Jellyfin's own session protocol. What makes it
different is that once that page is logged in, jellyfin-web registers a normal,
remote-controllable Jellyfin session (`SupportsMediaControl: true`) with its own open WebSocket to
the server, and the server becomes an authenticated REST client *of that same session*
(`server/src/jellyfin.rs`), driven by FCast's existing opcodes:

- **Playback control.** `Pause`/`Resume`/`Seek`/`SetVolume` route to `POST
  /Sessions/{id}/Playing/{command}` / `POST /Sessions/{id}/Command` instead of mpv, whenever the
  displayed page's origin matches a server the server is logged into (`JellyfinSession::controls`)
  -- a displayed page from any other origin, or no Jellyfin login at all, falls through to mpv
  exactly as before.
- **Now-playing/queue display.** `status`/`RequestQueue` poll `GET /Sessions` for the real
  currently-playing item and report it as `PlaybackUpdate`'s `time`/`duration` and one evolving
  `QueueState` entry -- not a mirrored per-item queue, since Jellyfin's own session has a separate
  playlist the server does not control. While that one-item placeholder is shown,
  `QueueJumpForward`/`QueueJumpBackward`/`QueueJumpToIndex` are a no-op (still reply with
  `QueueState`) rather than acting on castoff's own queue underneath it; they jump normally again
  once nothing is yet playing in the Jellyfin session (e.g. still browsing its library), when
  `QueueState` is reporting the real queue too.
- **Directional/select remote navigation.** A new private-extension FCast opcode,
  `RemoteCommand` (`MoveUp`/`MoveDown`/`MoveLeft`/`MoveRight`/`Select`/`Back`), dispatches
  Jellyfin's own `GeneralCommand` vocabulary -- the same mechanism a real remote's D-pad drives --
  so browsing the library before anything is playing doesn't need the general "remote control an
  arbitrary page" capability this server doesn't have. This only visibly moves anything because the
  Jellyfin tab is launched with a TV-flavored `--user-agent` (`webpage.rs`'s
  `JELLYFIN_TV_USER_AGENT`) -- without it, jellyfin-web never auto-focuses an element on load, and a
  `GeneralCommand` has no focused element to move.

The `--autoplay-policy=no-user-gesture-required` Chromium flag (`webpage.rs`'s `Browser::args`) is
what makes a server-issued command actually start playback in the tab: without it, Chromium
rejects a `play()` call that didn't originate from a user gesture, which is the "stuck at splash
screen" failure [jellyfin-web#4901](https://github.com/jellyfin/jellyfin-web/issues/4901)
describes.

**How the login itself happens.** The server never calls Jellyfin's Quick Connect REST endpoints
itself. jellyfin-web's login stores its session in `localStorage`, which is strictly
origin-scoped: no page served from the server's own origin could write it for the Jellyfin
server's, so the only way to get the *displayed tab's own* session logged in is to let
jellyfin-web run its *own* Quick Connect flow inside itself. Whenever a displayed web page's
origin answers `GET /System/Info/Public` the way a Jellyfin server does
(`jellyfin::probe_server`) and the server isn't already logged into it, `jellyfin::maybe_start_login`
drives that page via a minimal Chrome DevTools Protocol client (`server/src/cdp.rs`, over a
`--remote-debugging-port=0` Chromium already launches with): it clicks the login page's own Quick
Connect button -- which runs jellyfin-web's *own* Initiate/poll/Authenticate dance and shows the
code in its own dialog, so the server never needs to display one itself -- waits (up to ten
minutes, matching the server's own secret lifetime) for a human to approve it elsewhere, then
reads back the token/user/device/server id that flow already obtained via `window.ApiClient`, which
jellyfin-web deliberately exposes globally. This all runs on its own background thread, off any
`Player` operation's lock, since waiting on a human can take minutes; a page that is not a
Jellyfin server, or one the server is already logged into, never spawns that thread at all.

**Surviving a server restart.** The login above persists durably in `jellyfin.json`, but the
*browser's* own session does not -- its profile lives under `/tmp`, keyed by the server's own
process id, so a restart gives it an empty one even though `jellyfin.json` still has a valid
token. `jellyfin::maybe_restore_session` covers exactly that gap: whenever the server is already
logged into a displayed page's origin but that page's own `window.ApiClient` is unset (a fresh
profile, not an active session), it writes jellyfin-web's own `jellyfin_credentials` entry
straight into that page's `localStorage` via the same CDP connection and reloads, so jellyfin-web's
own startup bootstrap picks the token back up itself -- the same mechanism a real browser's
session-restore-on-reload already is, just seeded by the server. No Quick Connect dance repeats
unless Jellyfin has actually revoked the token server-side.

### On-screen feedback: loading indicator and start/stop fade

A `Play` that has been accepted but has not started rendering yet does not leave the screen
unchanged: the server fades whatever is on screen to black and shows a rotating spinner over it,
so a slow network or a cold `yt-dlp` resolution reads as "working on it" instead of "nothing
happened". Both are drawn through mpv's own OSD (`osd-overlay` ASS events) -- the same surface as
the idle clock, in `server/src/overlay.rs`, not a compositor or a second window. The spinner goes
up *before* `loadfile` is submitted and comes down the moment mpv reports `PlaybackRestart` (the
first frame is actually rendering), not merely when the load was queued. It redraws at ~30
frames/s (12 degrees per frame, one revolution per ~1s) and stops completely as soon as the load
ends, errors, or is superseded. If the load fails, the spinner is torn down and the idle clock
returns; the failure itself is still reported on the console by the error logger described above,
never hidden behind the spinner.

**What the fade covers.** A transition is two ~400ms fades through black (20 opacity steps at
20ms each), so each direction is long enough to read on a TV as a fade rather than a cut:

- **Play.** (1) The old content -- the idle clock, or a previous video -- fades to black. (2) The
  spinner appears on the black and rotates until mpv reports the first frame is rendering. (3) The
  spinner is removed and the black fades away to the new video.
- **Stop.** (1) The video fades to black. (2) The idle clock fades in over that black while the
  black backdrop stays up (so a not-yet-cleared video frame can't flash through). (3) The backdrop
  is dropped once the clock's own opaque background covers the canvas. A `Stop` that arrives after
  a clip already ended on its own is a no-op instead: the eof watcher has already restored the
  clock, so there is nothing to fade and the screen does not blink.

So a fade runs on *both* boundaries of a Play (old content to black, black to new video) and
*both* boundaries of a Stop (video to black, black to idle clock). The spinner does not mask
either fade: it is drawn only after the fade to black finishes and is cleared before the fade
away begins.

**Testing affordance: slowing the animations.** Set
`CASTOFF_ANIMATION_SLOWDOWN=<factor>` (e.g. `10`) in the server's environment to scale *both*
the fade's per-step duration and the spinner's step interval by that factor, so the sequence can
be watched frame by frame. It is read once at startup, applies to both animations (so a slowed
run shows the whole sequence in proportion, rather than a slow fade next to a full-speed
spinner), and changes only the duration of an already-bounded animation: the spinner still stops
redrawing the instant a load ends, errors, or is superseded. Unset, empty, malformed,
non-finite, or below `1` all mean `1` (the shipping behavior), and large values are clamped, so a
typo can't stretch a transition indefinitely. This is an operator/testing affordance, not a user
setting, so it is deliberately an environment variable rather than a control-protocol option.

Per-frame cost: a spinner frame is a single `osd-overlay` command, measured at ~11µs headless
(`vo=null`), i.e. ~0.03% of one core at 30 redraws/s just to submit the frame -- trivial next to
video decode, and it stops entirely once the load ends. The opaque fade rect underneath is not
re-issued while the spinner turns, since it does not change.

A fade through black was chosen over a crossfade between the new and old content because it is
one mechanism that covers every combination -- idle clock to video and video to video, in both
directions -- whereas a true crossfade would require compositing two decode/render pipelines at
once, i.e. the second rendering stack and extra power draw the design principles rule out. Both
the spinner and the fades are bounded animations that stop redrawing once settled; see
[Design principles](#design-principles).

Measured in the `.md`-documented Xvfb capture harness: the spinner redraw loop runs at 30.3
redraws/s (one `osd-overlay` command every 33ms, 12 degrees each, so one revolution per second),
and setting `CASTOFF_ANIMATION_SLOWDOWN=10` drops it to 3.03/s for a ~10s revolution -- exactly
one tenth, applied to both animations. `mpv`'s own present rate under the software renderer used
for the capture (a few frames/s) coalesces those redraws, so a real GPU presents every step;
what is measured here is the server's redraw cadence, which is what the animation controls.

## Manual protocol test

For lower-level debugging than `scripts/cast.sh` -- or if it's the thing that's broken -- send raw
FCast frames by hand. A `Ping` (opcode `12`, no body -> length 1):

```sh
printf '\x01\x00\x00\x00\x0c' | socat - TCP:127.0.0.1:46899 | xxd
# -> 01 00 00 00 0d   (length=1, opcode=13 = Pong)
```

or a `SetVolume`:

```sh
perl -e '
  my $body = q({"volume":0.5});
  print pack("V", length($body) + 1), chr(8), $body;
' | socat - TCP:127.0.0.1:46899 | xxd
# -> VolumeUpdate reply: {"generationTime":...,"volume":0.5}
```

`scripts/cast.sh`'s own framing (`scripts/lib/fcast-client.pl`) follows this exact same
perl-packs-the-frame, socket-sends-it convention, just via Perl's `IO::Socket::INET` directly
rather than piping through `socat` -- needed so it can read an arbitrary number of reply frames
per command (the `QueueState`-after-`PlaybackUpdate` case above) without bash's binary-unsafe
`read` builtin in the way.

## Whole-system checks

```sh
nix flake check   # builds and tests the server package (via `checks`), and evaluates
                   # the castoff NixOS configuration (which includes the `castoff-vm`
                   # package) and the dev shell
```

This builds and evaluates the `x86_64-linux` outputs. `nix flake check --all-systems` also
evaluates the `aarch64-linux` outputs (`castoff-rpi`, `castoff-rpi-image`) but does not build them
on a machine that can't execute `aarch64-linux` derivations -- see
[Raspberry Pi 4 image internals](#raspberry-pi-4-image-internals) below.

The package's tests include the end-to-end webpage/routing test (see
[How webpage (dashboard) display works](#how-webpage-dashboard-display-works)): it starts a real
headless Cage session with the real Chromium engine and asserts on compositor pixels. The Nix
build sandbox has no GPU, where mpv has no way to present frames, and no network; that run
therefore skips mpv's own pixel assertions (`CASTOFF_E2E_SKIP_MPV_PIXELS=1`) and the two cases
that need a public URL (`example.com`, YouTube), saying so in its output, while still asserting
the locally served page's pixels.

## End-to-end webpage/routing test

The tests in `server/tests/webpage_display.rs` are `#[ignore]`d because they need a compositor and
a browser, which few environments have (`nix flake check` runs them anyway, via the package's Nix
`postCheck`). On a machine with a GPU context for mpv -- the dev shell lists `cage`, `chromium`
and `grim` for exactly this -- run the full-strength version manually:

```sh
nix develop -c cargo test -p castoff-server --test webpage_display -- --ignored --nocapture
```

They serve real pages and a real video file over loopback, cast them with real FCast `Play`
frames, and capture what the compositor actually composites (`wlr-screencopy`, via `grim`) to
assert: the server's own routing (an unclassified page is fetched by the browser after the media
attempt fails; an unclassified media file stays with mpv; a YouTube URL plays as video rather
than being mistaken for a page; `example.com` displays in the browser), the page/media/Stop
lifecycle, and that a URL nothing can render is reported on the console. They print the fallback
and start-up timings they measure. The two cases that need the public internet check for it and
report that they are being skipped when it is absent. On a host without a working GPU context for
mpv, add `CASTOFF_E2E_SKIP_MPV_PIXELS=1` (the page's pixels are still asserted) and, if
Chromium's own sandbox is unavailable (a container without user namespaces),
`CASTOFF_E2E_BROWSER_FLAGS="--no-sandbox --disable-gpu"`.

## NixOS VM, no TV hardware required

Two equivalent ways to boot the whole appliance (Cage + castoff-server, as the real box's kiosk
session) in a throwaway VM:

```sh
# Either:
nixos-rebuild build-vm --flake .#castoff
./result/bin/run-*-vm

# Or, without nixos-rebuild (e.g. in a sandbox/CI with no nixos-rebuild):
nix build .#castoff-vm
./result/bin/run-*-vm
```

Both build the *same* thing: `.#castoff-vm` is the `castoff` configuration's `system.build.vm`,
which is NixOS's `virtualisation.vmVariant` (see `nix/castoff.nix`) with nixpkgs' qemu-vm module
folded in -- so a VM-only fix cannot accidentally land on one of the two commands and not the
other. None of the VM-only settings apply to the appliance on real hardware.

**What you should see.** A QEMU window, ~10-20 seconds of boot messages, then the appliance's
idle screen: a white clock in the bottom-right corner of a black screen. That is the kiosk session
(Cage running the server) up and drawing. It is not the desktop, and there is no menu, panel or
cursor: the appliance is one fullscreen client, exactly as on the TV.

**Resizing the QEMU window resizes the guest's picture, not just the window frame around it.**
Growing or shrinking the window changes the actual resolution Cage renders at -- drag a corner and
the clock (or whatever's on screen) redraws crisp at the new size, it doesn't just get stretched or
letterboxed. See "Why the resize needs a nudge" below for what makes this work and its one sharp
edge (a resize sent before Cage itself is up is a harmless no-op, not an error).

Cast something to it to check playback. The VM forwards FCast's port to the host, so the
server inside the VM is reachable at **`127.0.0.1:46899`** (SLiRP's host side binds
`0.0.0.0:46899`, i.e. every host interface, so another machine on the same LAN can also reach
it at the host's LAN address and port -- useful for trying the Android app; to keep it to the
host alone, set `host.address = "127.0.0.1"` on the `forwardPorts` entry in `nix/castoff.nix`).
From the host:

```sh
# Serve something for the VM to play. The guest reaches the *host's* loopback as
# 10.0.2.2, so the URL to cast is http://10.0.2.2:<port>/... -- anything else
# (a file: URL, a LAN address, a public URL) works too, as long as the VM can
# reach it.
mkdir -p /tmp/castoff-vm-media && cd /tmp/castoff-vm-media
printf '<html><body style="background:#123;color:#0ff;font:48px sans-serif">dashboard</body></html>' > dashboard.html
nix run nixpkgs#python3 -- -m http.server 8000 &

# Send an FCast Play (opcode 1): 4-byte little-endian length, 1-byte opcode, JSON body.
perl -e '
  my $body = q({"url":"http://10.0.2.2:8000/dashboard.html","container":"text/html"});
  use IO::Socket::INET;
  my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1", PeerPort => 46899,
                                Proto => "tcp", Timeout => 5) or die "connect: $!";
  syswrite($s, pack("V", length($body) + 1) . chr(1) . $body);
  my $buf; sysread($s, $buf, 4096); print unpack("H*", $buf), "\n";
'
```

The page replaces the clock (Chromium maps over mpv), a media URL plays instead, and `Stop`
(opcode `4`, no body) brings the clock back. `printf '\x01\x00\x00\x00\x0c' | nc 127.0.0.1 46899`
is a `Ping`, if you just want to check the port is live.

**SSH also works against the VM**, the same as the Pi 4 image's SSH access (see the Raspberry Pi
4 section in [README.md](../README.md)): the VM forwards its guest's sshd to host port **2222**,
so `ssh -p 2222 kiosk@127.0.0.1` reaches it once the VM is up (same `kiosk` user, initial
password, and passwordless sudo as every other target).

**"I see a black screen but no clock."** Press **Ctrl+Alt+3** in the QEMU window (or use its
**View** menu to select the serial console), or SSH in as above: the VM autologins **root** on the
serial console, so a blank screen always comes with a shell rather than a dead rectangle. Then:

```sh
systemctl status cage-tty1          # the kiosk session
journalctl -b -u cage-tty1          # cage's and the server's own output
ss -ltnp | grep 46899               # the server's control listener
```

Things that legitimately stop the VM from coming up, and what they look like:

- **The host already uses port 46899.** QEMU then refuses to start at all, before any boot:
  `Could not set up host forwarding rule 'tcp::46899-:46899'`. Stop whatever holds the port (or
  change `host.port` in `nix/castoff.nix`). The server running on the host itself is the usual
  cause.
- **No GPU, on purpose.** The VM has no hardware GPU, so everything -- the clock, video, web
  pages -- is drawn by Mesa's llvmpipe software renderer (`nix/castoff.nix` gives the VM a virtio
  GPU so that renderer has something to draw through, and lets Cage and mpv use it).
  Hardware-accelerated video decode is genuinely unavailable here; playback is software-decoded
  and so is choppier and more CPU-hungry than on the real box. That is the one capability the VM
  cannot preview. On a slower host, expect the clock and playback to be visibly heavy.
- **A first boot creates the disk image.** That's a one-time few extra seconds on the very first
  run; every boot after that reuses the same `nixos.qcow2`.

If the kiosk session is up (`cage-tty1` active) but nothing is drawn, check the console output
for mpv's concrete error line -- the server turns on mpv's own logging precisely so a failed load
says why (see [How YouTube playback works](#how-youtube-playback-works)); the same reasoning
applies to a load that fails in the VM. A `journalctl -b -u cage-tty1 | grep -i assertion` that
shows `xwayland/xwm.c` means the VM's X11-avoiding settings above have been lost -- that assertion
is what a GPU-less Xwayland does to the kiosk session.

Three environment variables in `nix/castoff.nix`'s `virtualisation.vmVariant` are worth knowing
about when debugging the VM's rendering, because all three are VM-only settings for a GPU-less
machine:

- `WLR_RENDERER_ALLOW_SOFTWARE=1` lets wlroots' DRM backend use Mesa's software GL renderer
  instead of refusing it and falling back to pixman (which advertises no dma-buf, leaving mpv
  with nothing to present into).
- `CASTOFF_MPV_GPU_CONTEXT=wayland` and `CASTOFF_MPV_HWDEC=no` (`server/src/player.rs`) keep mpv
  off X11. Left alone, mpv's context probing and its `hwdec=auto-safe` default's VDPAU
  probe both open the X display Cage advertises, which makes wlroots start its lazily-spawned
  Xwayland -- and
  Xwayland cannot bring up a screen without a GPU, so it aborts and takes the kiosk session down
  with it (`cage: xwayland/xwm.c:592: ... Assertion ... failed`), typically a few seconds after
  the boot or after the first `Play`. On the x86_64 appliance mpv's auto-detection reaches the
  same Wayland/EGL context first and its hwdec probes find real hardware, so neither setting is
  used there. The Raspberry Pi 4 target does pin `CASTOFF_MPV_GPU_CONTEXT=wayland` permanently,
  but for an unrelated reason -- see [Raspberry Pi 4 image internals](#raspberry-pi-4-image-internals).

**Give it enough CPU.** `virtualisation.cores` defaults to 1 in nixpkgs' qemu-vm module, and 1
core is nowhere near enough for this VM's all-software stack (Cage, mpv and Chromium all draw
through Mesa's llvmpipe, and llvmpipe itself wants several cores). `nix/castoff.nix` raises it to 4
(and memory to 4096 MiB) for exactly that reason -- measured on a 16-core host, that took boot
(fresh disk) to the point where the server answers FCast, plus casting a Chromium page and having
it render, from **over five minutes total down to about 33 seconds**. Lower it if the host can't
spare 4 cores; raise it if the host has room and casting still feels heavy.

**Why the resize needs a nudge.** QEMU's virtio-gpu already forwards a host window resize to the
guest for free -- no config needed beyond the `-vga virtio` from above -- but Cage's compositor
doesn't act on it by itself: wlroots only re-reads a connector's modes when it connects or
disconnects, never for a same-connector resize, and Cage only ever picks a mode once, when its
output first appears. `nix/castoff.nix` closes that gap with a udev rule (`ACTION=="change"` on the
DRM device) that re-reads the guest kernel's live mode -- the first line of
`/sys/class/drm/card*-Virtual-1/modes`, which does track the resize -- and pushes it to Cage
through `wlr-randr --custom-mode` (Cage accepts external mode changes via
`wlr-output-management-v1`; this is what `wlr-randr` speaks). It runs as the `kiosk` user because
only that user can reach Cage's Wayland socket. One consequence: a resize that lands *before* the
kiosk session itself is up (early in boot) is a no-op -- `wlr-randr` can't reach a Wayland socket
that doesn't exist yet, the helper unit exits without changing anything, and the very next resize
after Cage starts works normally. This is entirely VM-only tooling (`wlr-randr` and the udev rule
are not part of the appliance's runtime closure); the real box has no virtio-gpu resize event to
react to in the first place.

## Raspberry Pi 4 image internals

`nixosConfigurations.castoff-rpi` (`nix/castoff.nix` plus `nix/castoff-rpi.nix`) is the same
appliance config as `castoff`, but layered onto real Raspberry Pi 4 hardware modules from
[nixos-raspberrypi](https://github.com/nvmd/nixos-raspberrypi) (kernel, firmware, `vc4-kms-v3d`
display, Bluetooth) instead of `castoff`'s generic x86_64 placeholders.
`packages.aarch64-linux.castoff-rpi-image` builds it with `nixos-raspberrypi.lib.nixosSystemFull`
plus that flake's `sd-image` module (imported directly by `nix/castoff-rpi.nix`, rather than
through nixos-raspberrypi's own `nixosInstaller` helper, which also pulls in an installation-*media*
profile with side effects -- forced documentation, a passwordless "nixos"/root account, console
autologin -- that don't belong on a deployed, SSH-reachable appliance; see `flake.nix`'s comment on
`castoff-rpi-system`). `sd-image` alone is what makes the result a single image that's both
flashable installation media *and* a ready-to-use booted system -- the partition table auto-expands
to fill the SD card on first boot, so there's no separate `nixos-anywhere`/`disko` install step.
`nix/castoff-rpi.nix` also pins mpv to `CASTOFF_MPV_GPU_CONTEXT=wayland` permanently, working
around a Vulkan swapchain allocation failure on this board's GPU driver -- see that file's comment
on the setting for the root cause. It also declares a persistent 4GB swap file (this board has 2GB
RAM and no binary cache for castoff-daemon's Rust dependencies, so an on-device `nixos-rebuild
switch` compiles them locally) and raises `vc4-kms-v3d`'s CMA reservation to 192MiB (the default
512MiB reservation fails outright on this board's memory layout and falls back to a 32MiB pool too
small for GPU DMA, producing a black screen) -- see that file's own comments on each setting for
the root cause.

The `castoff-daemon` -> `castoff-server` rename changed this package's attribute name, output
name and binary name; an appliance already deployed from an older checkout of this flake keeps
running the old `castoff-daemon` binary until it is actually redeployed (`nixos-rebuild switch
--flake .#<target>` for an in-place NixOS host, or a fresh re-flash per README.md for the Pi 4
SD-image path) -- pulling the renamed source alone has no effect on a running system.

The server's own test suite (`cargo test`, including the Cage/Chromium end-to-end test) is skipped
for the `aarch64-linux` build specifically -- `x86_64-linux` still runs its full test suite
unchanged. Running that test binary under QEMU user-mode emulation is unreliable for verification
(it can segfault the emulator itself on some tests, unrelated to actual code correctness), so
verification for the Raspberry Pi 4 target happens on real Pi 4 hardware instead, not under
emulation.

**If you see `warning: ignoring untrusted substituter ... you are not a trusted user`, or
`warning: ignoring the client-specified setting '"system"', because it is a restricted setting and
you are not a trusted user`**: both come from the same cause -- a Nix daemon only honors
client-specified overrides to *restricted* settings (substituters, trusted public keys, and
`system` among them) from a `trusted-users` member; everything else silently falls back to the
daemon's own configuration. `--accept-flake-config` only *offers* trust in nixos-raspberrypi's
binary cache, it doesn't grant it, so the first warning's effect is just a slower build (it
compiles the Raspberry Pi kernel from source instead of fetching a prebuilt one). The second
warning is not merely slower and easy to miss: it means the daemon silently dropped
`--system aarch64-linux` entirely and built for its own actual system instead -- on the common case
of an `x86_64-linux` build machine, that's a **wrong, non-Pi output**, not the intended
`aarch64-linux` image, even though the command otherwise appears to succeed. On NixOS, add yourself
and rebuild:

```nix
nix.settings.trusted-users = [ "root" "your-username" ];
```

(non-NixOS: add the same to `trusted-users` in `/etc/nix/nix.conf` and restart the `nix-daemon`
service).

An established broadcast-own-AP-plus-phone captive-portal provisioning flow (the kind consumer IoT
devices use) was considered as an alternative to the Wi-Fi credentials file described in
[README.md](../README.md), but no ready-made, well-documented NixOS module for one was found while
building this -- the file-based approach is what shipped. If a captive-portal flow would be
preferred instead, that's a follow-up someone can pick up separately.

### Boot-time diagnostic dump

Every boot, `castoff-debug-dump.service` (`nix/castoff-rpi.nix`, Pi 4 only) overwrites
`/var/log/castoff-debug.log` with a snapshot for real-hardware debugging: `nmcli`
general/device/connection status, `systemctl status`/`journalctl` for
`NetworkManager-ensure-profiles.service` and `cage-tty1.service`, `ip addr`, `rfkill list` (if
available), and `dmesg` lines matching `wifi`/`brcm`/`firmware`. It also dumps
`/etc/castoff/wifi-credentials.env` itself with the PSK value redacted to its length, so the SSID
and file format can be checked without exposing the password. Read it over SSH:
```sh
ssh kiosk@castoff-rpi.local cat /var/log/castoff-debug.log
```

**What was and wasn't verified here.** This sandbox has neither an `aarch64-linux` builder nor
`aarch64-linux` QEMU user-mode emulation configured (no `boot.binfmt.emulatedSystems`, no
`binfmt_misc` entries) -- `nix flake check --all-systems` and `nix eval` on every new output
resolve cleanly, and `nix build --dry-run .#packages.aarch64-linux.castoff-rpi-image` resolves the
entire ~430-derivation closure with no errors, but an actual build was never executed: a direct,
non-dry-run `nix build` attempt fails with a genuine `error: Cannot build ... Reason: platform
mismatch, Required system: 'aarch64-linux', Current system: 'x86_64-linux'`, confirming this is an
environment limitation, not a configuration error. Hardware playback performance (YouTube decode,
Cage/wlroots rendering) on real Pi 4 silicon is out of scope for what was tested here.

## Dev shell

```sh
nix develop   # cargo, rustc, rust-analyzer, clippy, yt-dlp, chromium, cage, grim,
              # perl, socat, jq, curl, with mpv already wired up for linking
cd server && cargo build && cargo clippy
```

## Design principles

These are project-wide, captain-stated non-functional requirements. Most don't fully apply to
this scaffold yet, but they should carry forward into every later task on this codebase:

- **Power efficiency.** This device runs on boat power (a battery bank, not shore mains), so the
  server must avoid busy-polling/wake loops, idle CPU spin, or keeping the display/decode
  pipeline active when nothing is playing. Concretely so far: the FCast TCP server is
  event-driven (`tokio`, no polling loop); `VolumeUpdate` replies are sent only in response to a
  command, never on a timer. `PlaybackUpdate` is the one exception, and deliberately so: each
  connected sender's push task (`server/src/main.rs`) ticks on a ~1s timer *only* while the last
  known state is `Playing`, using `tokio::select!` so that arm isn't even polled while idle/paused
  -- the timer itself only exists (and only costs anything) for the duration of active playback,
  not as a standing wake loop; mpv is configured with a display-size/hardware-codec-aware
  `ytdl-format` (see
  [Display-aware video format and hardware decode](#display-aware-video-format-and-hardware-decode))
  so decode avoids the costliest software-only codec even though `hwdec` itself stays off this
  project's V4L2 M2M hardware decoders by default (same section); and `stop`/idle leaves mpv's *decode* pipeline
  dormant rather than rendering a video. Displaying a web page follows the same rule: the browser
  engine keeps the page live, so the server polls nothing and re-fetches nothing on a timer (a
  dashboard refreshes itself or not at all), mpv stops playback for the duration, and only the
  engine is drawing. Idle is no longer fully dark, though: whenever there's
  no active playback (at startup, after `Stop`, or after a clip reaches end-of-file with nothing
  queued next -- see [`server/src/idle_screen.rs`](../server/src/idle_screen.rs)), the server shows
  an on-screen clock via mpv's own OSD instead of a black screen, redrawn on a ~1s
  `std::thread::sleep` timer rather than a busy loop or a second rendering stack. That same timer
  also rotates in an idle-screen wallpaper image when one is tagged (see
  [Image uploads (private extension)](#image-uploads-private-extension)), rather than a second
  timer of its own; web pages do not go through `IdleScreen` at all, because a real engine cannot be
  an mpv OSD overlay -- see [How webpage (dashboard) display works](#how-webpage-dashboard-display-works).
  The loading spinner and the start/stop
  fade live in `server/src/overlay.rs` and follow the same rule: the spinner redraws at ~30
  frames/s only while a `Play` is genuinely in flight, stops the moment playback starts or the
  load fails, and the fade is a fixed, bounded set of ~20 frames that then stops redrawing -- no
  always-on animation and no per-frame redraw once settled.
- **Data efficiency.** Avoid needless re-fetching over the network. This isn't exercised by the
  scaffold (there's no Immich integration yet), but it constrains that future work: when the
  Immich slideshow integration is built, it must cache each displayed image locally and only
  re-fetch an image if it isn't already cached or the source has changed -- never re-download an
  image on every pass through an album. Web pages already follow it: the server never reloads
  them on a cadence, the engine's own HTTP cache (in tmpfs on the appliance) does the caching, and
  a page is only ever loaded once per `Play`.
- **Selectable stream quality (long-term, not required for v1).** A future goal is letting the
  user pick a lower streaming quality/bitrate to save data and power. Not implemented now, but
  the `Play` message (`server/src/fcast.rs`) already has room to grow: a `quality`/`bitrate`
  field can be added there later as an additional optional field without breaking the existing
  `url`/`time`/`volume`/`speed` fields or requiring a protocol version bump.

## Credits / prior art

- [matthewbauer/nixos-kiosk](https://github.com/matthewbauer/nixos-kiosk) and
  [matthewbauer/nixiosk](https://github.com/matthewbauer/nixiosk) -- the NixOS + Cage kiosk
  pattern this repo's `nix/castoff.nix` is adapted from (dedicated kiosk user, avahi
  advertisement, trimmed-down desktop services), updated to use nixpkgs' upstream
  `services.cage` module.
- [FCast](https://fcast.org/) / [futo-org/fcast](https://github.com/futo-org/fcast) -- the local
  control protocol this server implements a subset of.
- City data (c) [GeoNames.org](https://www.geonames.org/), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)
  -- the `cities15000` extract vendored at [`server/assets/cities15000.tsv`](../server/assets/cities15000.tsv)
  for offline nearest-city lookup (see [`server/src/geocode.rs`](../server/src/geocode.rs)).
