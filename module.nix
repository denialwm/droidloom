{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.droidloom;
  package = pkgs.callPackage ./package.nix { inherit (cfg) gapps microg; };
  dmaHeap = config.boot.kernelPackages.callPackage ./dma-heap.nix { };
in
{
  options.programs.droidloom = {
    enable = lib.mkEnableOption "Droidloom, Android applications in native Wayland windows";
    gapps = lib.mkEnableOption "Google apps, chosen before Android first starts";
    microg = lib.mkEnableOption "microG services, chosen before Android first starts";
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !(cfg.gapps && cfg.microg);
        message = "programs.droidloom.gapps and programs.droidloom.microg cannot both be enabled";
      }
    ];
    environment.systemPackages = [
      package
      pkgs.android-tools
      pkgs.e2fsprogs
      pkgs.iproute2
      pkgs.iptables
      pkgs.nftables
    ];
    systemd.packages = [ package ];
    services.udev.packages = [ package ];
    security.polkit.enable = true;
    services.pipewire.enable = lib.mkDefault true;

    # Droidloom's paths are the same on every system.
    systemd.mounts = [
      {
        what = "${package}/lib/droidloom";
        where = "/usr/lib/droidloom";
        type = "none";
        options = "bind,ro";
        wantedBy = [ "local-fs.target" ];
        # A running Android keeps the files it started with.
        mountConfig.LazyUnmount = true;
      }
    ];
    systemd.tmpfiles.rules = [
      "L+ /usr/share/droidloom - - - - ${package}/share/droidloom"
    ]
    ++ map (name: "L+ /usr/bin/${name} - - - - ${package}/bin/${name}") [
      "droidloom-applications"
      "droidloom-supervisor"
      "droidloom-wayland"
      "droidloomctl"
    ];
    # Not wanted by every user's session: the greeter's and other users' would
    # start it too. The configured user's first start links it, as elsewhere.
    systemd.user.services.droidloom = {
      enableDefaultPath = false;
      restartIfChanged = false;
    };
    systemd.services.droidloomd = {
      # The programs above.
      path = [ "/run/current-system/sw" ];
      # An update applies at Droidloom's next start, as on every system.
      restartIfChanged = false;
    };
    systemd.services.droidloom-dma-heap =
      lib.mkIf (lib.elem "nvidia" config.services.xserver.videoDrivers)
        {
          description = "Buffers NVIDIA GPUs share with Android";
          wantedBy = [ "droidloomd.service" ];
          before = [ "droidloomd.service" ];
          unitConfig.ConditionPathExists = "!/dev/dma_heap/system";
          serviceConfig = {
            Type = "oneshot";
            ExecStart = "${pkgs.kmod}/bin/insmod ${dmaHeap}/droidloom_dma_heap.ko";
          };
        };
  };
}
