# A mirrored payload gives each device the same work. The rate in
# tests/repro/btrfs-scrub-limit-bounds-rate.py bounds both in parallel.
{
  name = "repro-btrfs-scrub-limit-bounds-rate";

  nodes.machine =
    { pkgs, ... }:
    {
      virtualisation.emptyDiskImages = [
        {
          size = 1024;
          driveConfig.deviceExtraOpts.serial = "disk1";
        }
        {
          size = 1024;
          driveConfig.deviceExtraOpts.serial = "disk2";
        }
      ];

      environment.systemPackages = [ pkgs.btrfs-progs ];
    };

  testScript = builtins.readFile ./btrfs-scrub-limit-bounds-rate.py;
}
