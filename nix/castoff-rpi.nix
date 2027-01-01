{ config, lib, pkgs, nixos-raspberrypi, ... }:

# The Raspberry Pi 4 half of the appliance config: real hardware modules
# from `nixos-raspberrypi` (github:nvmd/nixos-raspberrypi) layered under
# `nix/castoff.nix`'s target-independent kiosk config, the same way
# `nix/castoff-x86_64.nix` layers generic placeholders under it for the VM
# target. `flake.nix` builds this with `nixos-raspberrypi.lib.nixosSystemFull`
# (which auto-injects `nixos-raspberrypi` into every module's `specialArgs`,
# per its README, so this module doesn't need `flake.nix` to do that by
# hand) -- this module imports nixos-raspberrypi's `sd-image` module itself,
# rather than going through that flake's own `nixosInstaller` helper, which
# also pulls in `raspberrypi-installer.nix` and, through it, nixpkgs'
# `profiles/installation-device.nix`: the profile for installation *media*,
# not a deployed appliance (it force-enables `documentation.*`, creates a
# passwordless "nixos" account and a passwordless root account, autologins
# "nixos" at the console, and sets `PermitRootLogin = mkDefault "yes"` --
# confirmed by reading that profile directly; see `flake.nix`'s comment on
# `castoff-rpi-system` for the full list). Importing `sd-image` directly here
# keeps the actual flashability -- `config.system.build.sdImage`, the
# partition table auto-expanding to fill the SD card on first boot, no
# separate nixos-anywhere/disko install step -- without any of that.
{
  imports = with nixos-raspberrypi.nixosModules; [
    raspberry-pi-4.base
    raspberry-pi-4.display-vc4
    raspberry-pi-4.bluetooth
    sd-image
  ];

  # `raspberrypi-installer.nix` (not imported here -- see above) also carried
  # this real, unrelated-to-"installer media" boot fix: RPi's initrd fails
  # partway through writing itself when `boot.swraid`'s auto-assembly probing
  # is active ("/initrd.image: incomplete write (-28 != ...)", subsequently
  # failing to boot at all), so it's disabled the same way here.
  boot.swraid.enable = lib.mkForce false;

  # `nix/castoff.nix` sets this with `mkDefault "24.11"` for the x86_64
  # placeholder target; this config actually installs against
  # nixos-raspberrypi's own pinned nixpkgs (see `flake.nix`), so it needs its
  # own value rather than inheriting an unrelated default. Frozen to a
  # literal (the release `config.system.nixos.release` resolved to at the
  # time this was written) rather than tracking that expression live: the
  # `nixos-raspberrypi` input is unpinned, so a routine `nix flake update
  # nixos-raspberrypi` would otherwise silently advance stateVersion on an
  # already-deployed box.
  system.stateVersion = "26.05";

  # Matches the flake's `nixosConfigurations.castoff-rpi` attribute name:
  # comin's `services.comin.hostname` (nix/castoff.nix) defaults to this and
  # uses it to pick which flake output to evaluate/deploy
  # (`nixosConfigurations."${hostname}"`), so the two must stay in sync.
  networking.hostName = "castoff-rpi";

  # This board has 2GB RAM and, before this, no swap: deploying an
  # already-merged fix via `nixos-rebuild switch` compiles castoff-daemon's
  # ~60-crate Rust dependency graph locally on the Pi's own CPU (no binary
  # cache exists for it), which exhausted memory badly enough to freeze the
  # box solid -- twice needing a physical power-cycle, the second time even
  # with the Nix job count constrained to 1, with SSH timing out mid-banner
  # before sshd could even write its greeting. Manually creating a 4GB swap
  # file on the running box immediately before retrying let the exact same
  # rebuild complete cleanly (`free -h` showed close to 1GB of it in active
  # use during the build), so this makes that swap file a persistent part of
  # the system instead of a one-off manual fix. The root partition has tens
  # of GB free in practice, so 4GB costs nothing worth economizing here.
  # `nix/castoff.nix`'s x86_64 VM target has no such constraint and is
  # unaffected, so this stays local to the Pi 4 target.
  swapDevices = [
    {
      device = "/var/lib/swapfile";
      size = 4096;
    }
  ];

  # mpv's automatic GPU-context probing picks a Vulkan-backed Wayland context
  # (`waylandvk`/`libplacebo`) on this board, and its swapchain allocation
  # fails every time with `VK_ERROR_OUT_OF_DEVICE_MEMORY`: `vc4-kms-v3d`'s CMA
  # memory reservation falls back from a requested 512MiB to a default 32MiB
  # at boot, far too small for a 1920x1080 Vulkan swapchain -- a black screen
  # with only a mouse cursor, since cage's own compositor (GLES2, not Vulkan,
  # same GPU driver) still renders fine. Pinning mpv to the `wayland` context
  # (the same troubleshooting knob `nix/castoff.nix`'s VM-only block uses for
  # an unrelated Xwayland-probing issue) keeps it off the Vulkan path
  # entirely. Confirmed live on real hardware via `systemctl set-environment`
  # plus a `cage-tty1.service` restart before being made permanent here.
  services.cage.environment.CASTOFF_MPV_GPU_CONTEXT = "wayland";

  # `vc4-kms-v3d` (enabled by default via nixos-raspberrypi's generic
  # `dt-overlays.vc4-kms-v3d.enable = mkDefault true`) reserves config.txt's
  # default 512MiB of CMA (GPU-DMA) memory; this board's memory layout
  # can't satisfy that reservation, so the kernel silently falls back to
  # just 32MiB (confirmed via dmesg: "OF: reserved mem: failed to allocate
  # memory for node linux,cma: size 512 MiB" / "cma: Reserved 32 MiB", with
  # /proc/meminfo showing CmaFree near 0 at idle). That starved pool
  # intermittently fails GPU DMA/scanout setup on boot entirely (dmesg:
  # "vc4-drm gpu: swiotlb buffer is full"), producing a fully black screen
  # with no compositor cursor at all. Requesting 192MiB instead -- the
  # equivalent of config.txt's `dtoverlay=vc4-kms-v3d,cma-192` -- lets the
  # reservation actually succeed (dmesg: "Reserved memory: created CMA
  # memory pool ... size 192 MiB", CmaFree ~107MB) with zero further
  # swiotlb errors; confirmed live on real hardware via config.txt before
  # being made permanent here.
  hardware.raspberry-pi.config.all.dt-overlays.vc4-kms-v3d.params."cma-192".enable = true;

  # This board exposes three ALSA-backed PipeWire sinks (two HDMI outputs --
  # only one is physically connected on the deployed unit, and which one
  # varies by cabling -- plus the analog headphone jack), and WirePlumber's
  # usual single-default-sink selection picked the headphone jack (nothing
  # plugged into it) over the connected HDMI output, silently: mpv itself
  # reported no error, since the video path was unaffected. This box has no
  # keyboard/monitor once deployed and is meant to be plug-and-play, so no
  # single wrong default-sink pick should ever go on to silence it again.
  #
  # Fix: a `libpipewire-module-combine-stream` virtual sink that forwards to
  # every ALSA sink simultaneously, so there is no single "correct" default
  # to get wrong. Its `stream.rules` are deliberately left unset: with none
  # given, the module's own built-in default (confirmed by reading
  # `src/modules/module-combine-stream.c`'s `registry_event_global`) is
  # exactly `{ matches = [ { media.class = "Audio/Sink" } ] actions = {
  # create-stream = {} } }`, which the module evaluates against PipeWire's
  # registry `global`/`global_remove` events -- not just once at startup --
  # so a sink that appears or disappears later (an HDMI cable moved between
  # the two ports, a display power-cycled) is picked up or dropped live,
  # with no node names hardcoded here at all. The module also explicitly
  # skips its own node id in that same handler, so the combined sink can't
  # try to combine itself.
  #
  # Being a combine target is not the same as being the *default* sink,
  # though: WirePlumber picks whichever available sink has the highest
  # `priority.session` (`src/scripts/default-nodes/find-best-default-node.lua`),
  # and its ALSA monitor assigns every real sink a priority at or below 1609
  # (`src/scripts/monitors/alsa.lua`'s `1000` playback base plus at most
  # `+500` pro-audio, `+100` USB and `+9` analog-profile bonuses). Setting
  # this node's own `priority.session`/`priority.driver` to 2000 -- comfortably
  # above that ceiling -- makes it win that comparison unconditionally, so it
  # becomes the default with no `wpctl set-default` or other runtime step
  # needed on a freshly flashed card. A virtual combine node has no
  # `device.id`, so WirePlumber's "does this node have an available route"
  # gate (`src/scripts/lib/linking-utils.lua`'s `haveAvailableRoutes`) passes
  # it unconditionally too -- it is never excluded from being a default-sink
  # candidate for being virtual.
  #
  # One caveat worth noting, not fixed here: WirePlumber persists a manually
  # *configured* default (via `wpctl set-default`, e.g. the live headphone-
  # to-HDMI fix this change replaces) to its state file, and a stored
  # configured default outranks priority-based selection entirely
  # (`src/scripts/default-nodes/README.rst`). A freshly flashed card has no
  # such stored state, so this combine sink becomes the default purely on
  # priority with nothing further needed; the already-deployed unit's
  # existing stored preference may need clearing (or a one-time
  # `wpctl set-default` onto this combine sink) when this change is actually
  # deployed there -- deploying to that unit is explicitly out of scope here.
  services.pipewire.extraConfig.pipewire."51-combine-sink" = {
    "context.modules" = [
      {
        name = "libpipewire-module-combine-stream";
        args = {
          "combine.mode" = "sink";
          "combine.latency-compensate" = false;
          "node.name" = "castoff_combined_sink";
          "node.description" = "castoff combined output (all sinks)";
          "combine.props" = {
            "audio.position" = [ "FL" "FR" ];
            "priority.session" = 2000;
            "priority.driver" = 2000;
          };
        };
      }
    ];
  };

  # Unattended Wi-Fi join on first boot. This Pi has no keyboard, mouse or
  # monitor attached (see README's Wi-Fi setup instructions), so there is no
  # way to type credentials in after flashing -- they have to already be in
  # place before the SD card is ever booted.
  #
  # `nix/castoff.nix` already turns on NetworkManager for every target
  # (`networking.networkmanager.enable`); NetworkManager's own
  # `ensureProfiles` mechanism
  # (nixpkgs' `nixos/modules/services/networking/networkmanager.nix`) declares
  # a connection profile whose secret fields are `$VARIABLE` placeholders,
  # substituted (via `envsubst`) from a plain `KEY=value` file at service
  # start -- exactly the "read a secret from a file, not the Nix store" shape
  # this needs, and the pattern its own option documentation uses for this
  # exact case.
  networking.networkmanager.ensureProfiles = {
    environmentFiles = [ "/etc/castoff/wifi-credentials.env" ];
    profiles.castoff-wifi = {
      connection = {
        id = "castoff-wifi";
        type = "wifi";
      };
      wifi = {
        mode = "infrastructure";
        ssid = "$WIFI_SSID";
      };
      wifi-security = {
        key-mgmt = "wpa-psk";
        psk = "$WIFI_PSK";
      };
      ipv4.method = "auto";
      ipv6.method = "auto";
    };
  };

  # Bakes a template of that file directly into the *image's* root
  # filesystem at build time, so it already exists, pre-flash, at the exact
  # path NetworkManager reads on first boot. This deliberately does NOT go
  # through `environment.etc`: NixOS regenerates `/etc` from the Nix store on
  # *every* boot (not just on a `nixos-rebuild switch`), so a file declared
  # that way would silently clobber whatever the setup person wrote to the
  # card before the first boot ever ran -- the exact opposite of what's
  # needed here. `sdImage.populateRootCommands` (standard nixpkgs sd-image
  # option, reused by nixos-raspberrypi's own sd-image module, which already
  # assigns it once for `/boot/firmware` -- confirmed safe to append a second
  # definition with `lib.mkAfter` via a minimal `evalModules` check, since
  # neither assignment gives the option an explicit type) instead copies the
  # file straight into the image's `/etc` at build time, outside of and
  # invisible to the `/etc` regeneration that happens at boot.
  sdImage.populateRootCommands = lib.mkAfter ''
    install -D -m600 ${./wifi-credentials.env.example} \
      ./files/etc/castoff/wifi-credentials.env
  '';

  # Boot-time diagnostic dump for the real-hardware Wi-Fi/display issues this
  # target has actually hit -- overwritten every boot at
  # `/var/log/castoff-debug.log` (real ext4, on the box's own storage, not the
  # FAT firmware partition -- SSH plus a normal `cat`/`less` is how this gets
  # read, no special tooling needed). `RemainAfterExit = true` plus a plain
  # oneshot lets `systemctl status` show it as a simple pass/fail rather than
  # a service that's expected to keep running. Ordered after the units it's
  # actually diagnosing (not `network-online.target`: that target -- and the
  # `NetworkManager-wait-online` service backing it -- may never activate at
  # all when Wi-Fi is exactly what's failing, which would delay or hide the
  # dump precisely when it's most needed); a short fixed sleep stands in for
  # "networking has had a chance to settle" instead.
  systemd.services.castoff-debug-dump = {
    description = "Dump castoff/networking/display diagnostics for real-hardware debugging";
    wantedBy = [ "multi-user.target" ];
    after = [ "NetworkManager-ensure-profiles.service" "cage-tty1.service" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    # `rfkill` is not its own nixpkgs package here and isn't guaranteed to be
    # one of `util-linux`'s built binaries either -- the script below guards
    # its call with `command -v` instead of depending on it directly.
    path = [ pkgs.networkmanager pkgs.iproute2 pkgs.util-linux pkgs.gnugrep pkgs.gawk ];
    script = ''
      out=/var/log/castoff-debug.log
      sleep 20

      {
        echo "=== castoff-debug-dump: $(date -Is) ==="

        echo; echo "--- /etc/castoff/wifi-credentials.env (PSK redacted) ---"
        if [ -r /etc/castoff/wifi-credentials.env ]; then
          awk -F= '
            /^WIFI_PSK=/ { print "WIFI_PSK=<redacted, " length($0)-length("WIFI_PSK=") " chars>"; next }
            { print }
          ' /etc/castoff/wifi-credentials.env
        else
          echo "(not present or not readable)"
        fi

        echo; echo "--- nmcli general status ---"
        nmcli general status || true
        echo; echo "--- nmcli device status ---"
        nmcli device status || true
        echo; echo "--- nmcli connection show ---"
        nmcli connection show || true

        echo; echo "--- systemctl status NetworkManager-ensure-profiles.service ---"
        systemctl status --no-pager NetworkManager-ensure-profiles.service || true
        echo; echo "--- journalctl -u NetworkManager-ensure-profiles.service ---"
        journalctl --no-pager -u NetworkManager-ensure-profiles.service || true

        echo; echo "--- systemctl status cage-tty1.service ---"
        systemctl status --no-pager cage-tty1.service || true
        echo; echo "--- journalctl -b -u cage-tty1.service ---"
        journalctl --no-pager -b -u cage-tty1.service || true

        echo; echo "--- journalctl -b -u castoff-server (castoff-server runs as cage-tty1's own client process, not its own unit -- this is expected to be empty; its own log lines are in the cage-tty1 journal above) ---"
        journalctl --no-pager -b -u castoff-server || true

        echo; echo "--- ip addr ---"
        ip addr || true

        echo; echo "--- rfkill list ---"
        if command -v rfkill >/dev/null 2>&1; then
          rfkill list || true
        else
          echo "(rfkill not available on this system)"
        fi

        echo; echo "--- dmesg | grep -iE 'wifi|brcm|firmware' ---"
        dmesg | grep -iE 'wifi|brcm|firmware' || true
      } > "$out" 2>&1
    '';
  };
}
