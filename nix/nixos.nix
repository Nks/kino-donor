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
  dnsDir = "kino-donor-dns";
  dnsCopy = "/run/${dnsDir}/resolv.conf";
  setting = name: toString (cfg.settings.${name} or "");
  readOnlyPaths = [
    cfg.moviesDir
    cfg.tvDir
  ]
  ++ lib.filter (path: path != "") [ (setting "HUB_CA_FILE") ]
  # A media server keeps its newest entries in a second file beside the database.
  ++ map dirOf (
    lib.filter (path: path != "") [
      (setting "PLEX_DB")
      (setting "JELLYFIN_DB")
    ]
  );
  # The Dockerfile holds the only value, and says why there has to be one.
  trimThreshold = lib.head (
    lib.splitString "\n" (
      lib.elemAt (lib.splitString "ENV MALLOC_TRIM_THRESHOLD_=" (lib.readFile ../Dockerfile)) 1
    )
  );
  quotePath = path: builtins.toJSON (lib.replaceStrings [ "%" ] [ "%%" ] path);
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
    webhookTokenFile = mkOption {
      type = types.nullOr types.externalPath;
      default = null;
      example = "/run/secrets/kino-donor-webhook";
      description = "Absolute path to the password for webhook calls, read by systemd at service startup.";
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
        TZ = "Europe/Berlin";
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
              "WEBHOOK_TOKEN"
              "WEBHOOK_TOKEN_FILE"
            ]
          ) == [ ];
        message = "services.kino-donor.settings must not contain a secret, because everybody on this machine can read it: use tokenFile and webhookTokenFile. It must not contain a variable that has an option of its own either.";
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

    # systemd-resolved and others replace /etc/resolv.conf with a new file. The service would keep
    # the old one until a restart, so it gets a copy that is always written in place.
    systemd.paths.kino-donor-dns = {
      description = "Watch the DNS settings for kino-donor";
      pathConfig.PathChanged = "/etc/resolv.conf";
    };
    systemd.services.kino-donor-dns = {
      description = "Copy the DNS settings for kino-donor";
      # After too many starts the path unit would stop watching.
      startLimitIntervalSec = 0;
      path = [ pkgs.diffutils ];
      # Early at boot the file can be missing: the path unit starts this again when it is there.
      # The path unit sees no change while this runs, so look again after each copy.
      script = ''
        touch ${dnsCopy}
        while [ -e /etc/resolv.conf ] && ! cmp -s /etc/resolv.conf ${dnsCopy}; do
          cat /etc/resolv.conf > ${dnsCopy}
          sleep 1
        done
      '';
      serviceConfig = {
        Type = "oneshot";
        RuntimeDirectory = dnsDir;
        RuntimeDirectoryPreserve = true;
        UMask = "0022";
        CapabilityBoundingSet = "";
        NoNewPrivileges = true;
        PrivateNetwork = true;
        ProtectHome = true;
        ProtectSystem = "strict";
      };
    };

    systemd.services.kino-donor = {
      description = "kino-donor media library agent";
      wantedBy = [ "multi-user.target" ];
      after = [
        "network-online.target"
        "kino-donor-dns.service"
      ];
      wants = [
        "network-online.target"
        "kino-donor-dns.path"
        "kino-donor-dns.service"
      ];
      # Files that only a rebuild changes, by pointing a link to a new one.
      restartTriggers = map (name: config.environment.etc.${name}.source or "") [
        "hosts"
        "resolv.conf"
      ];
      unitConfig.RequiresMountsFor = map quotePath (readOnlyPaths ++ [ tmpDir ]);
      environment = lib.mapAttrs (_: v: if builtins.isBool v then lib.boolToString v else toString v) (
        {
          CHILD_MEMORY_LIMIT_MB = 320;
          MALLOC_TRIM_THRESHOLD_ = trimThreshold;
        }
        // cfg.settings
        // managed
      );
      # The service sees an empty root with its package and the paths below.
      confinement = {
        enable = true;
        binSh = null;
      };
      serviceConfig = {
        User = "kino-donor";
        Group = "kino-donor";
        LoadCredential = [
          "token:${cfg.tokenFile}"
        ]
        ++ lib.optional (cfg.webhookTokenFile != null) "webhook-token:${cfg.webhookTokenFile}";
        Environment = [
          "DONOR_TOKEN_FILE=%d/token"
        ]
        ++ lib.optional (cfg.webhookTokenFile != null) "WEBHOOK_TOKEN_FILE=%d/webhook-token";
        ExecStart = "${lib.getExe cfg.package} run";

        Restart = "on-failure";
        # Exit code 2 is a wrong setting.
        RestartPreventExitStatus = 2;
        RestartSec = 10;
        RestartSteps = 5;
        RestartMaxDelaySec = "5min";
        RestartRandomizedDelaySec = 10;

        MemoryMax = mkDefault "448M";
        MemorySwapMax = mkDefault 0;
        CPUQuota = mkDefault "200%";
        TasksMax = mkDefault 128;
        # When the memory is full, the kernel kills ffmpeg first. The agent goes on without it.
        OOMPolicy = "continue";

        StateDirectory = "kino-donor";
        StateDirectoryMode = "0700";
        UMask = "0077";
        BindPaths = [ tmpDir ];
        BindReadOnlyPaths = [
          "/etc/hosts"
          "${dnsCopy}:/etc/resolv.conf"
        ]
        ++ map quotePath readOnlyPaths;
        ProtectSystem = "strict";
        # Not true: that would also hide a library below /home.
        ProtectHome = "tmpfs";
        PrivateTmp = "disconnected";
        # The + means inside the root of the service, which "confinement" makes.
        InaccessiblePaths = [
          "+/dev/shm"
          "+/dev/mqueue"
        ];

        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        PrivateIPC = true;
        RemoveIPC = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        ProtectKernelLogs = true;
        ProtectClock = true;
        ProtectHostname = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        # IPAddressDeny stays out: the hub and the DNS server can have any address.
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
        ];
        SocketBindDeny = "any";
        SocketBindAllow = lib.optional (setting "WEBHOOK_PORT" != "") "tcp:${setting "WEBHOOK_PORT"}";
        SystemCallArchitectures = "native";
        SystemCallErrorNumber = "EPERM";
        SystemCallFilter = [
          "@system-service"
          "~@privileged @resources"
          # The agent locks itself and its children in, and gives the children limits and a low priority.
          "@sandbox setpriority setrlimit"
        ];
      };
    };
  };
}
