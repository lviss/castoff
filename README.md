# castoff

castoff turns a small TV-connected box into an appliance-like Chromecast/Roku alternative for a
boat: it boots straight into a fullscreen player, and you cast to it from your phone or computer --
no remote, no on-screen menus to navigate.

![The idle screen: a clock in the corner of an otherwise black TV](docs/images/idle-screen.png)

A native Android control app (including handling a phone's "Share" intent) is planned but not
built yet -- see the [castoff-android](https://github.com/lviss/castoff-android) repo for that
piece. This repo is the box itself: the daemon that runs on it, and the Nix packaging that turns a
Raspberry Pi (or any x86_64 machine) into one of these appliances.

## What you can cast to it today

Point the box at a URL and it figures out what to do with it:

- **A video or media file** -- a direct link to an mp4 (or similar), played fullscreen.
- **A YouTube link** -- any `youtube.com`/`youtu.be` watch URL.
- **A web page** -- a dashboard, a Jellyfin server, or any other page, displayed fullscreen in a
  real browser. A Jellyfin page additionally gets remote playback control and navigation once
  you've logged in through it once.
- **A photo** -- shared from your phone, shown fullscreen, and optionally set to rotate through as
  the idle-screen wallpaper.

![A web page displayed fullscreen on the box](docs/images/webpage-display.png)

When nothing is playing, the box shows a plain on-screen clock rather than a blank screen.

Not built yet: a photo slideshow pulled from Immich or a network folder, and general interaction
with (or login to) an arbitrary displayed web page -- Jellyfin is the one exception, see
[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) for how that works. The Android app itself (as
opposed to the daemon-side support for it) also doesn't exist yet.

## Build and run the daemon

Needs [Nix](https://nixos.org/download) -- no NixOS or special hardware required, it runs on any
Linux machine with Nix installed:

```sh
nix build .#castoff-daemon
./result/bin/castoff-daemon
```

The daemon listens for cast commands on `46899` and image uploads on `46900`. It opens its own
window via whatever display is available (a Wayland session, as on the real appliance, or a
desktop X11/Wayland session for trying it out on a regular machine).

## Flash a Raspberry Pi 4

This builds a complete, ready-to-boot SD card image -- flash it and the Pi boots straight into the
appliance, no separate install step:

```sh
nix build --accept-flake-config --system aarch64-linux .#packages.aarch64-linux.tv-box-rpi4-image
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

Skipping this is fine too -- the box still boots and works over Ethernet, it just won't join Wi-Fi.

**First boot.** Put the card in the Pi, connect it to power and a network, and boot it. An HDMI
display is optional, useful only to confirm the idle clock is showing. The box advertises itself
as `castoff-rpi4.local` and is reachable over SSH (`ssh kiosk@castoff-rpi4.local`, password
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
`127.0.0.1`, or point it at a real box with `CASTOFF_HOST=castoff-rpi4.local scripts/cast.sh ...`.

## Casting from a phone

A native Android app is planned -- see [castoff-android](https://github.com/lviss/castoff-android)
for that project. Until it exists, `scripts/cast.sh` above works from any computer on the same
network as the box.

## More

This README covers using the box. For how it's built -- the wire protocol, the NixOS packaging
internals, running a throwaway NixOS VM preview, and the rest of the implementation detail -- see
[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) and [`AGENTS.md`](AGENTS.md).

## Credits / prior art

- [matthewbauer/nixos-kiosk](https://github.com/matthewbauer/nixos-kiosk) and
  [matthewbauer/nixiosk](https://github.com/matthewbauer/nixiosk) -- the NixOS + Cage kiosk
  pattern this repo's `nix/tv-box.nix` is adapted from.
- [FCast](https://fcast.org/) / [futo-org/fcast](https://github.com/futo-org/fcast) -- the local
  control protocol this daemon implements a subset of.
- City data (c) [GeoNames.org](https://www.geonames.org/), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)
  -- used for offline nearest-city lookup on photo wallpapers.
