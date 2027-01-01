# Castoff

Castoff turns a TV-connected computer/development board into an appliance-like Chromecast/Roku alternative
: it boots straight into a fullscreen player, and you cast to it from your phone or computer --
no remote, no on-screen menus to navigate.

![The idle screen: a clock and wallpaper](docs/images/idle-screen.png)

A native Android control app (including handling a phone's "Share" intent)
is available here: [castoff-android](https://github.com/lviss/castoff-android) 

This repo is the software that runs on a TV or display you want to cast things to. It could be
a raspberry pi, a computer connected to a TV, a laptop turned into a photo frame.

## What you can cast to it today

Cast a URL and it figures out what to do with it:

- **A video or media file** -- a direct link to an mp4 (or similar), played fullscreen.
- **A YouTube link** -- any `youtube.com`/`youtu.be` watch URL. This get's streamed by yt-dlp,
so no login is required, and there are no ads.
- **A web page** -- a dashboard or any other page, displayed fullscreen in a
  real browser. There's no way to scroll or select links, this just shows the top of any webpage.
- **A photo** -- shared from your phone, shown fullscreen, and optionally set to rotate through as
wallpaper on the idle screen. Note that unlike a video, a photo has no view duration so the queue
is not automatically advanced to the next queue item when viewing a photo. Press "next" or select
another queue item once you are done viewing a photo.
- **Jellyfin** -- There's special handling to start the login flow to display the Quck Connect Code
in Jellyfin so you can login. After that, you can control Jellyfin using the Jellyfin Android app,
and you have minimal controls (play/pause, volume etc) from Castoff.

![A web page displayed fullscreen on the box](docs/images/webpage-display.png)

When nothing is playing, we rotate through any uploaded photos for which "wallpaper" was selected.

## Build and run on Linux

Needs [Nix](https://nixos.org/download) -- no NixOS or special hardware required, it runs on any
Linux machine with Nix installed:

```sh
nix build .#castoff-server
./result/bin/castoff-server
```

Castoff Server listens for cast commands on `46899` and image uploads on `46900`. It opens its own
window via whatever display is available (a Wayland session, as on the real appliance, or a
desktop X11/Wayland session for trying it out on a regular machine).

**Updates.** A deployed appliance updates itself: [comin](https://github.com/nlewo/comin) polls
this repo's `main` branch and rebuild-switches automatically, so new releases reach it with no
manual `nixos-rebuild switch`.

**Updating an already-deployed appliance (one-time, pre-comin boxes only)?** The
`castoff-daemon` -> `castoff-server` package/binary/flake-attribute rename, and comin itself, are
not picked up by a `git pull` alone -- a box deployed before comin existed needs one manual
redeploy (`nixos-rebuild switch --flake .#<target>`, or a re-flash per below) to start running
comin and the renamed `castoff-server` binary; after that, it keeps itself current.

## Flash a Raspberry Pi 4

This builds a complete, ready-to-boot SD card image -- flash it and the Pi boots straight into the
appliance, no separate install step:

```sh
nix build --accept-flake-config --system aarch64-linux .#packages.aarch64-linux.castoff-rpi-image
```

(Building this on an `x86_64-linux` machine, the common case, needs `aarch64-linux` build support
enabled first -- see [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) if the build fails with a
platform-mismatch error.)

That produces `./result/sd-image/nixos-image-rpi4-uboot.img.zst`. Decompress and write it straight
to the SD card -- **this overwrites the entire card**, so double-check the device path:

```sh
zstd -d --stdout ./result/sd-image/nixos-image-rpi4-uboot.img.zst | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync
```

(Or, with the Raspberry Pi Imager app, choose "Use custom" and point it at that same `.img.zst`
file.)

**Wi-Fi, before first boot.** The Pi has no keyboard or screen once deployed, so Wi-Fi credentials
need to go on the card before it ever boots. After flashing, re-mount the card's larger (root, ext4)
partition on your computer and edit `/etc/castoff/wifi-credentials.env`:

```
WIFI_SSID=YourNetworkName
WIFI_PSK=YourNetworkPassword
```

Skipping this is fine too -- the OS still boots and works over Ethernet, it just won't join Wi-Fi.

**First boot.** Put the card in the Pi, connect it to power and a network, and boot it.
The box advertises itself
as `castoff-rpi.local` and is reachable over SSH (`ssh kiosk@castoff-rpi.local`, password
`castoff` -- change it after logging in).

## Casting from a computer

`scripts/cast.sh` sends cast commands from the command line, handy for trying the box out or for
everyday control without the phone app:

```sh
scripts/cast.sh ping
scripts/cast.sh play 'https://www.youtube.com/watch?v=dQw4w9WgXcQ'
scripts/cast.sh volume 0.5
scripts/cast.sh --help   # full command list
```

Run it from `nix develop` in this repo (or install `perl`/`jq`/`curl` yourself); it defaults to
`127.0.0.1`, or point it at a real box with `CASTOFF_HOST=castoff-rpi.local scripts/cast.sh ...`.

## Casting from a phone

A native Android app -- see [castoff-android](https://github.com/lviss/castoff-android)

## More

This README covers using Castoff Server. For how it's built -- the wire protocol, the NixOS packaging
internals, running a throwaway NixOS VM preview, and the rest of the implementation detail -- see
[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) and [`AGENTS.md`](AGENTS.md).

## Credits / prior art

- [matthewbauer/nixos-kiosk](https://github.com/matthewbauer/nixos-kiosk) and
  [matthewbauer/nixiosk](https://github.com/matthewbauer/nixiosk) -- the NixOS + Cage kiosk
  pattern this repo's `nix/castoff.nix` is adapted from.
- [FCast](https://fcast.org/) / [futo-org/fcast](https://github.com/futo-org/fcast) -- the local
  control protocol Castoff Server implements a subset of.
- City data (c) [GeoNames.org](https://www.geonames.org/), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)
  -- used for offline nearest-city lookup on photo wallpapers.
