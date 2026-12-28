flake:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkDefault mkOption types;
  cfg = config.services.kino-donor;
  tmpDir = "/run/kino-donor";
  mediaDirs = [
    cfg.moviesDir
    cfg.tvDir
  ];
  limit =
    default: description:
    mkOption {
      type = types.addCheck types.number (n: n >= 0);
      inherit default description;
    };
  managed = {
    MOVIES_DIR = cfg.moviesDir;
    TV_DIR = cfg.tvDir;
    STATE_DIR = "/var/lib/kino-donor";
    TMPDIR = tmpDir;
    PLEDGED_MBPS = cfg.pledgedMbps;
    MAX_ACTIVE_TRANSFERS = cfg.maxActiveTransfers;
    DAILY_LIMIT_GB = cfg.dailyLimitGB;
    MONTHLY_LIMIT_GB = cfg.monthlyLimitGB;
  };
in
{
  options.services.kino-donor = {
    enable = lib.mkEnableOption "the kino-donor media library agent";
    package = lib.mkOption {
      type = types.package;
      default = flake.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "kino-donor.packages.${pkgs.stdenv.hostPlatform.system}.default";
      description = "The kino-donor package to run.";
    };
    tokenFile = mkOption {
      type = types.externalPath;
      example = "/run/secrets/kino-donor";
      description = "Absolute path to the donor token, read by systemd at service startup.";
    };
    moviesDir = mkOption {
      type = types.externalPath;
      default = "/media/movies";
      description = "Directory containing movies.";
    };
    tvDir = mkOption {
      type = types.externalPath;
      default = "/media/tv";
      description = "Directory containing TV series.";
    };
    extraGroups = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "media" ];
      description = "Supplementary groups granting the service read access to media.";
    };
    pledgedMbps = limit 300 "Pledged bandwidth in Mbps. Zero disables the speed limit.";
    maxActiveTransfers = mkOption {
      type = types.ints.positive;
      default = 8;
      description = "Maximum number of simultaneous video transfers.";
    };
    dailyLimitGB = limit 0 "Daily traffic limit in GB. Zero means unlimited.";
    monthlyLimitGB = limit 0 "Monthly traffic limit in GB. Zero means unlimited.";
    settings = mkOption {
      type = types.attrsOf (
        types.oneOf [
          types.str
          types.bool
          types.number
        ]
      );
      default = { };
      example = {
        TZ = "Asia/Yekaterinburg";
        LANDLOCK = "require";
      };
      description = "Additional non-secret environment variables for kino-donor.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          lib.intersectLists (builtins.attrNames cfg.settings) (
            builtins.attrNames managed
            ++ [
              "DONOR_TOKEN"
              "DONOR_TOKEN_FILE"
            ]
          ) == [ ];
        message = "Use services.kino-donor.tokenFile and the dedicated module options instead of overriding managed variables in settings.";
      }
    ];

    environment.systemPackages = [ cfg.package ];
    users.groups.kino-donor = { };
    users.users.kino-donor = {
      isSystemUser = true;
      group = "kino-donor";
      inherit (cfg) extraGroups;
    };

    # Temporary files count as memory, so they get a limit. A RuntimeDirectory cannot have one,
    # and a tmpfs inside the unit would be out of reach for the command stats.
    systemd.mounts = [
      {
        description = "Temporary files of kino-donor";
        what = "tmpfs";
        where = tmpDir;
        type = "tmpfs";
        options = "size=96m,nr_inodes=1024,mode=0700,uid=kino-donor,gid=kino-donor,noexec,nosuid,nodev";
      }
    ];

    systemd.services.kino-donor = {
      description = "kino-donor media library agent";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      unitConfig.RequiresMountsFor = map builtins.toJSON (mediaDirs ++ [ tmpDir ]);
      environment = lib.mapAttrs (_: v: if builtins.isBool v then lib.boolToString v else toString v) (
        { CHILD_MEMORY_LIMIT_MB = 320; } // cfg.settings // managed
      );
      serviceConfig = {
        User = "kino-donor";
        Group = "kino-donor";
        LoadCredential = "token:${cfg.tokenFile}";
        Environment = "DONOR_TOKEN_FILE=%d/token";
        ExecStart = "${lib.getExe cfg.package} run";
        Restart = "on-failure";
        RestartSec = 10;
        MemoryMax = mkDefault "448M";
        MemorySwapMax = mkDefault 0;
        CPUQuota = mkDefault "200%";
        TasksMax = mkDefault 128;
        # When the memory is full, the kernel kills ffmpeg first. The agent goes on without it.
        OOMPolicy = "continue";

        StateDirectory = "kino-donor";
        StateDirectoryMode = "0700";
        UMask = "0077";
        ProtectSystem = "strict";
        ReadWritePaths = [ tmpDir ];
        ReadOnlyPaths = map builtins.toJSON mediaDirs;
        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        PrivateDevices = true;
        PrivateTmp = true;
      };
    };
  };
}
