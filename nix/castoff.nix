{ lib, pkgs, config, castoffServer, ... }:

# NixOS module for the castoff TV-box appliance: boots straight into Cage
# (a wlroots-based single-app Wayland kiosk compositor, no desktop
# environment or display manager) running Castoff Server as its client.
# The server embeds mpv to play media and spawns Chromium as a second client
# of the same Cage session to display web pages; Cage stacks the newer
# client on top, so a cast page covers mpv and taking it down reveals mpv's
# idle clock again.
#
# Adapted from the kiosk pattern in matthewbauer/nixos-kiosk and
# matthewbauer/nixiosk (both: NixOS + Cage, one dedicated "kiosk" user,
# avahi for LAN discovery, sshd for remote access, unneeded desktop
# services stripped out) but using nixpkgs' own `services.cage` module
# instead of hand-rolled `systemd.services."cage@"` units, since that
# module has since landed upstream.
#
# This module is the *target-independent* half of the appliance config --
# everything that doesn't care what's underneath it (Cage/kiosk setup, the
# Castoff Server, audio, firewall, avahi, power trimming). Each
# concrete target layers its own hardware/filesystem/bootloader glue on top
# of this: `nix/castoff-x86_64.nix` for the generic x86_64-linux placeholders
# (VM + installable-to-any-"nixos"-labeled-disk), `nix/castoff-rpi.nix` for
# the Raspberry Pi 4 hardware modules from `nixos-raspberrypi`. See
# `flake.nix` for how each target's module list is assembled.
{
  imports = [ ];

  nix.settings.experimental-features = [ "nix-command" "flakes" ];
  nix.settings.trusted-users = [ "root" "kiosk" ];

  environment.systemPackages = with pkgs; [
    git
    tmux
    curl
    btop
    nettools
  ];

  services.cage = {
    enable = true;
    user = "kiosk";
    program = "${castoffServer}/bin/castoff-server";
  };

  # The server persists its play queue (items + current position, see
  # `server/src/queue.rs`) so it survives a restart. `StateDirectory=` makes
  # systemd create `/var/lib/castoff` (owned by the `cage-tty1` service's own
  # user, i.e. `kiosk`) before the server starts and sets `STATE_DIRECTORY`
  # to it, which `queue::default_state_path` checks for exactly this --
  # without it the server falls back to `kiosk`'s `$HOME/.local/state`, which
  # works but isn't the dedicated, systemd-managed state path this appliance
  # otherwise uses for that purpose.
  systemd.services.cage-tty1.serviceConfig.StateDirectory = "castoff";

  # Upstream's `services.cage` module (`nixos/modules/services/wayland/cage.nix`)
  # sets no `Restart=` at all for `cage-tty1.service`, so once it stops for
  # any reason it just stays down -- confirmed to leave the appliance stuck
  # at a bare `login:` prompt on tty1 after a `nixos-rebuild switch` (manual,
  # or comin-driven): switching activates a new PAM/session environment for
  # every active login, which tears down and recreates the `kiosk` user's
  # session that `cage-tty1`'s own PAM session (`PAMName = "cage"`) is tied
  # to -- a *normal*, deliberately-requested stop from systemd's own point of
  # view, not a crash. (Before the `input-terminal` fix in
  # `server/src/player.rs`, that stop also hung long enough to hit systemd's
  # default `TimeoutStopSec` and get `SIGKILL`ed -- see that file's comment
  # for why -- but even a clean, fast stop would still leave this unmanaged.)
  # `Restart=always` (not `on-failure`, which by design excludes exactly this
  # kind of clean, requested stop) matches how this unit is meant to behave:
  # like a `getty@tty1`-style session that relaunches whenever it exits, for
  # any reason, not a service that should ever stay down on its own.
  systemd.services.cage-tty1.serviceConfig.Restart = "always";

  users.users.kiosk = {
    isNormalUser = true;
    description = "castoff kiosk session user";
    extraGroups = [ "video" "audio" "input" "wheel" ];
    # Captain's own explicit choice for this personal single-user device (no
    # keyboard/monitor once deployed, so this and SSH below are the only way
    # in to diagnose it) -- not a placeholder to be hardened later.
    initialPassword = "castoff";
  };

  # Remote access: this box has no keyboard/monitor once deployed (see the
  # Wi-Fi setup section), so SSH is the only way in to diagnose or fix it on
  # real hardware. `kiosk`'s `wheel` membership above plus
  # `wheelNeedsPassword = false` here gives it passwordless sudo, since a
  # second password prompt has nowhere to go once the operator is already in
  # over SSH with no other keyboard attached to the box itself.
  services.openssh.enable = true;
  security.sudo.wheelNeedsPassword = false;

  # Audio for mpv playback.
  security.rtkit.enable = true;
  services.pipewire = {
    enable = true;
    alsa.enable = true;
    pulse.enable = true;
  };

  services.tailscale = {
    enable = true;
  };

  # FCast control API (46899) and the image upload server (46900, see
  # `server/src/upload.rs`'s `DEFAULT_UPLOAD_PORT`).
  networking.firewall.allowedTCPPorts = [ 46899 46900 ];

  # LAN discovery, matching the nixiosk/nixos-kiosk precedent of advertising
  # the box over avahi/mDNS so a sender app can find it without static IPs.
  services.avahi = {
    enable = true;
    nssmdns4 = true;
    publish = {
      enable = true;
      userServices = true;
      addresses = true;
    };
  };

  # Boat power, not mains: this box should sit idle drawing as little power
  # as possible until something is cast to it, so anything that spins the
  # disk, polls hardware, or exists only for desktop-workstation ergonomics
  # is trimmed, matching nixos-kiosk's "shrink closure" approach.
  services.udisks2.enable = false;
  documentation.enable = false;
  documentation.nixos.enable = false;
  powerManagement.enable = true;
  programs.command-not-found.enable = false;
  boot.plymouth.enable = true;
  systemd.services."getty@tty1".enable = false;

  networking.networkmanager.enable = lib.mkDefault true;

  # GitOps auto-deploy: comin polls this public repo's `main` branch and
  # rebuild-switches to it automatically, so a deployed appliance stays
  # current without a manual `nixos-rebuild switch`. The repo is public, so
  # no `auth.access_token_path`/deploy key is needed to read it. Disabled in
  # the VM below -- see that block.
  services.comin = {
    enable = true;
    remotes = [{
      name = "origin";
      url = "https://github.com/lviss/castoff.git";
      branches.main.name = "main";
    }];
  };

  time.timeZone = lib.mkDefault "UTC";
  system.stateVersion = lib.mkDefault "24.11";

  # Everything below is the *VM-only* half of this module. NixOS's own
  # `virtualisation.vmVariant` (nixos/modules/virtualisation/build-vm.nix) is
  # the supported hook for "configuration that only applies to the VM built by
  # `nixos-rebuild build-vm`": the flake's `castoff-vm` package is
  # `config.system.build.vm`, which is `virtualisation.vmVariant`, so both
  # documented ways of booting the VM build this same configuration -- and
  # the appliance itself never even evaluates it. Nothing here changes what
  # the real box does.
  #
  # See docs/DEVELOPMENT.md's "NixOS VM, no TV hardware required" for what the VM looks
  # like from outside, and AGENTS.md for the measurements behind each knob.
  virtualisation.vmVariant = {
    # The VM preview is an ephemeral, throwaway dev/preview build, not a
    # deployed appliance -- auto-pulling and rebuild-switching inside it
    # doesn't make sense, and would make the preview depend on network
    # access it otherwise doesn't need.
    services.comin.enable = lib.mkForce false;

    virtualisation = {
      graphics = true;
      memorySize = 4096;

      # nixos-generators' qemu-vm module defaults `virtualisation.cores` to 1,
      # which is nowhere near enough for this appliance's software-rendered
      # stack: Cage, mpv and Chromium all draw through Mesa's llvmpipe (no
      # GPU in this VM -- see below), and llvmpipe is itself
      # multi-threaded and wants several cores to keep up. Measured on a
      # 16-core host: with 1 core, the VM took 3+ minutes just to reach the
      # point where the server's FCast port answers, and Chromium took
      # several more minutes on top of that to paint a cast page. With 4
      # cores, boot-to-FCast-ready and the same Chromium cast both land
      # in well under a minute (see docs/DEVELOPMENT.md's VM section for the measured
      # numbers). Pick a number that fits comfortably alongside whatever
      # else is running on the host; it can be higher than the host's own
      # core count; it just can't usefully exceed it.
      cores = 4;

      # QEMU's default x86 VGA adapter is `std` (bochs-drm), which has no
      # render node at all: `EGL device` enumeration finds nothing, so neither
      # cage nor mpv can create a GL context, and nothing can be drawn. The
      # virtio GPU gives the guest a `/dev/dri/renderD128` whose EGL works
      # through Mesa's software path (`kms_swrast`, llvmpipe) -- no host GPU or
      # host GL needed, since this is plain 2D virtio-gpu, not virgl. That is
      # what lets the kiosk draw at all in the VM.
      qemu.options = [
        "-vga"
        "virtio"
      ];

      # FCast's default port and the image upload server's default port
      # (46900, see `server/src/upload.rs`'s `DEFAULT_UPLOAD_PORT`), both
      # forwarded from the host so a sender running on the host -- the
      # Android app, a test script, `socat` -- reaches the server in the VM
      # with no manual qemu wiring. SLiRP's host side binds 0.0.0.0 (SLiRP
      # only does IPv4), i.e. every host interface, exactly like the
      # appliance's own listener; see docs/DEVELOPMENT.md for the address to send to and
      # how to restrict it to loopback.
      # 2222 -> the guest's sshd (port 22), since SLiRP's NAT never forwards a
      # guest port to the host without an explicit hostfwd rule like this one
      # (nixpkgs' qemu-vm module defaults `forwardPorts` to `[]`) --
      # `services.openssh.enable` above runs sshd in every target including
      # this VM, but without this entry the host has no route to it at all.
      forwardPorts = [
        {
          from = "host";
          host.port = 46899;
          guest.port = 46899;
        }
        {
          from = "host";
          host.port = 46900;
          guest.port = 46900;
        }
        {
          from = "host";
          host.port = 2222;
          guest.port = 22;
        }
      ];
    };

    # Plymouth's shutdown does not complete in this VM under the qemu-vm
    # module's default kernel command line: the boot stops at
    # `plymouth-quit.service` ("Terminate Plymouth Boot Screen"), and since
    # `cage-tty1.service` is ordered `After=plymouth-quit.service` and
    # `plymouth-quit-wait.service` ("Hold until boot process finishes up")
    # holds up `multi-user.target`, the kiosk compositor is *never started at
    # all* -- the screen just sits on a cleared VT with a blinking cursor,
    # which is exactly the blank-screen report this VM-only block exists to
    # fix. (The same image boots to `graphical.target` in ~11s and starts cage
    # with `plymouth.enable=0` on the kernel command line; with plymouth
    # enabled, neither `plymouth-quit` nor `plymouth-quit-wait` ever reaches a
    # `Finished` line, and changing which console `/dev/console` points at
    # changes that -- so what hangs is plymouth's own console handover.) A
    # boot splash buys an appliance-less VM nothing, so the VM doesn't run one.
    boot.plymouth.enable = lib.mkForce false;

    # Growing/shrinking the QEMU window resizes the *guest's* rendered
    # resolution -- but this needs an active push, not just a compatible
    # display device, because of a real gap in Cage/wlroots. Measured on
    # this exact VM:
    #   1. QEMU's virtio-gpu device (`-vga virtio`, unchanged from above)
    #      already forwards a host window resize to the guest for free: a
    #      `VIRTIO_GPU_EVENT_DISPLAY` config-change interrupt that shows up
    #      as a DRM `change` hotplug uevent (confirmed with `udevadm
    #      monitor --subsystem-match=drm` while resizing), and the guest
    #      kernel's own live connector state tracks it immediately -- the
    #      first line of `/sys/class/drm/card*-Virtual-1/modes` is always
    #      the most recently requested size.
    #   2. Cage's compositor never picks it up on its own. wlroots' generic
    #      DRM-backend hotplug handler (`scan_drm_connectors` in
    #      `backend/drm/drm.c`) only re-probes a connector across a
    #      connect/disconnect transition, never for a mode-only change
    #      while it stays connected; Cage's own output code (`output.c`)
    #      only ever picks a mode once, when the output is first created.
    #      So out of the box, resizing the window changes nothing on
    #      screen -- no choice of display device fixes that, since the gap
    #      is in the compositor, not the device.
    #   3. Cage *does* accept an externally-driven mode change, though: it
    #      implements `wlr-output-management-v1` (`output.c`'s
    #      `handle_output_manager_apply`), and `wlr-randr --custom-mode`
    #      against that protocol was verified end-to-end (screendumps at
    #      three different requested sizes each came back exactly that
    #      size).
    # This rule closes the gap by hand: on every DRM hotplug it re-reads the
    # live sysfs mode and pushes it to Cage's one output through
    # `wlr-randr`, running as the `kiosk` user (Cage's Wayland socket is
    # only reachable by its owner). Entirely VM-only -- the real appliance
    # has no virtio-gpu resize event to react to in the first place, and
    # `wlr-randr` is not part of its runtime closure.
    environment.systemPackages = [ pkgs.wlr-randr ];
    services.udev.extraRules =
      let
        followResize = pkgs.writeShellScript "castoff-vm-follow-resize" ''
          set -eu
          for modes in /sys/class/drm/card*-Virtual-1/modes; do
            [ -e "$modes" ] || continue
            wh=$(${pkgs.coreutils}/bin/head -n1 "$modes")
            [ -n "$wh" ] || continue
            uid=$(${pkgs.coreutils}/bin/id -u kiosk)
            wlr_randr() {
              ${pkgs.util-linux}/bin/runuser -u kiosk -- \
                ${pkgs.coreutils}/bin/env XDG_RUNTIME_DIR="/run/user/$uid" WAYLAND_DISPLAY=wayland-0 \
                ${pkgs.wlr-randr}/bin/wlr-randr "$@"
            }
            output=$(wlr_randr | ${pkgs.gawk}/bin/awk 'NR==1{print $1}')
            [ -n "$output" ] || continue
            wlr_randr --output "$output" --custom-mode "$wh"
          done
        '';
      in ''
        SUBSYSTEM=="drm", ACTION=="change", RUN+="${pkgs.systemd}/bin/systemd-run --quiet --no-block --collect --unit=castoff-vm-follow-resize ${followResize}"
      '';

    # Neither cage nor mpv can get a *hardware* GL context here, so both are
    # told to accept Mesa's software (llvmpipe) one: wlroots refuses software
    # EGL unless explicitly allowed, and its alternative -- the pixman
    # renderer -- advertises no dma-buf interface, which leaves mpv with no
    # surface it can present into. With this, cage runs its real DRM backend
    # and GLES2 renderer and mpv runs its real `vo=gpu`, just drawn by
    # llvmpipe. Hardware-accelerated rendering is the one capability the VM
    # genuinely cannot have; it degrades to software rendering, not to a
    # blank screen.
    services.cage.environment.WLR_RENDERER_ALLOW_SOFTWARE = "1";

    # mpv's automatic GPU-context probing tries its Vulkan and then X11
    # contexts before Wayland, and merely *connecting* to the X display cage
    # advertises is enough to make wlroots start its lazily-spawned Xwayland.
    # Xwayland cannot bring up a screen without a GPU (`Refusing to try glamor
    # on llvmpipe` -> `Fatal server error: Couldn't add screen` -> abort), and
    # wlroots asserts while tearing down its dead surface
    # (`xwayland/xwm.c:592`), killing cage and the whole kiosk session -- the
    # second blank-screen failure this VM-only block fixes. Pinning mpv to the
    # `wayland` context keeps it off X11 entirely (so Xwayland never starts)
    # and on the Wayland/EGL path it already uses on the x86_64 appliance,
    # where auto-detection reaches it first (the Pi 4 target pins the same
    # knob for an unrelated reason -- see `nix/castoff-rpi.nix`).
    services.cage.environment.CASTOFF_MPV_GPU_CONTEXT = "wayland";

    # The same X11 wakeup, one layer down: `hwdec=auto-safe` (the x86_64
    # appliance default) probes VDPAU, whose backend lookup opens an X
    # display -- so on the VM merely *playing* something started the same
    # doomed Xwayland, even with the context pinned above. `hwdec=no` is not a
    # loss here: this guest has no hardware decoder for any hwdec to find.
    # Both knobs are troubleshooting knobs in `server/src/player.rs`; the
    # x86_64 appliance leaves both unset (`gpu-context=auto`, `hwdec=auto-safe`).
    services.cage.environment.CASTOFF_MPV_HWDEC = "no";

    # A console that survives a broken kiosk session, so a blank screen comes
    # with a shell to inspect instead of a dead rectangle. The qemu-vm module
    # already puts `console=ttyS0` on the kernel command line (systemd's own
    # getty generator then runs `serial-getty@ttyS0`), so this only adds
    # autologin. The QEMU *window* shows the VGA console; the serial console
    # is the window's "Serial 0" tab (Ctrl-Alt-3) -- see docs/DEVELOPMENT.md.
    systemd.services."serial-getty@ttyS0" = {
      # `serial-getty@ttyS0` is an instance of systemd's `serial-getty@`
      # template, and systemd ignores unit *files* named after an instance --
      # a drop-in is the only thing that reaches it (this is what
      # `overrideStrategy = "asDropin"` is for; a plain
      # `systemd.services."serial-getty@ttyS0".serviceConfig` writes a file
      # systemd never reads and silently leaves the login prompt in place).
      overrideStrategy = "asDropin";
      serviceConfig.ExecStart = lib.mkForce [
        ""
        "${pkgs.util-linux}/bin/agetty --autologin root --login-program ${pkgs.shadow}/bin/login %I --keep-baud $TERM"
      ];
    };
  };
}
