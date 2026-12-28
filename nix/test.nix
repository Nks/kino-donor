flake:
{ pkgs, ... }:
let
  moviesDir = "/home/My 100% films";
  fixtures =
    pkgs.runCommand "fixtures"
      {
        nativeBuildInputs = [
          pkgs.ffmpeg-headless
          pkgs.sqlite
        ];
      }
      ''
        mkdir $out
        ffmpeg -loglevel error -f lavfi -i testsrc2=size=320x240:duration=2 -c:v mpeg4 $out/film.mkv
        # Smaller files are not published.
        truncate --size=2M $out/film.mkv
        sqlite3 $out/jellyfin.db "
          CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT);
          CREATE TABLE BaseItems (Id TEXT PRIMARY KEY, Type TEXT, Path TEXT, SeriesId TEXT, Size INTEGER,
            IsVirtualItem INTEGER, DateLastSaved TEXT);
          INSERT INTO BaseItems VALUES ('one', 'MediaBrowser.Controller.Entities.Movies.Movie',
            '${moviesDir}/film.mkv', NULL, 2097152, 0, '2026-01-01');
          INSERT INTO BaseItemProviders VALUES ('one', 'Imdb', 'tt0000001');"
      '';
in
{
  name = "kino-donor";
  globalTimeout = 1200;
  nodes.machine = {
    imports = [ flake.nixosModules.default ];
    users.groups.media = { };
    systemd.tmpfiles.rules = [
      "d '/home/My 100%% films' 0750 root media -"
      "C '/home/My 100%% films/film.mkv' 0640 root media - ${fixtures}/film.mkv"
      "d /srv/tv 0750 root media -"
      "d /var/lib/jellyfin/data 0750 root media -"
      "C /var/lib/jellyfin/data/jellyfin.db 0640 root media - ${fixtures}/jellyfin.db"
      "f /home/alice.txt 0644 root root - private"
      "f /run/donor-token 0400 root root - test-token"
    ];
    # Knows the address of the hub, but the machine does not ask it before the test says so.
    services.dnsmasq = {
      enable = true;
      resolveLocalQueries = false;
      settings = {
        no-resolv = true;
        address = "/hub.example/127.0.0.1";
        # The line above answers only for IPv4. Without this one, dnsmasq sends IPv6 questions elsewhere.
        local = "/hub.example/";
      };
    };
    specialisation.hosts.configuration.networking.hosts."127.0.0.7" = [ "new.example" ];
    services.kino-donor = {
      enable = true;
      tokenFile = "/run/donor-token";
      inherit moviesDir;
      tvDir = "/srv/tv";
      extraGroups = [ "media" ];
      pledgedMbps = 42;
      maxActiveTransfers = 3;
      settings = {
        HUB_URL = "https://hub.example";
        HEARTBEAT_INTERVAL_SEC = 10;
        JELLYFIN_DB = "/var/lib/jellyfin/data/jellyfin.db";
        LANDLOCK = "require";
      };
    };
  };

  testScript = ''
    unit = "kino-donor.service"
    catalog = "/var/lib/kino-donor/catalog.v1.jsonl"
    cgroup = f"/sys/fs/cgroup/system.slice/{unit}"
    command = "sudo -u kino-donor env STATE_DIR=/var/lib/kino-donor TMPDIR=/run/kino-donor kino-donor"

    def main_pid():
        return machine.succeed(f"systemctl show --value -p MainPID {unit}").strip()

    def wait_until(command):
        machine.wait_until_succeeds(command, timeout=120)

    machine.wait_for_unit(unit)

    with subtest("The agent reads the settings, the film and the database"):
        wait_until(f"journalctl -u {unit} | grep 'limit=42.0 Mbps.*max_transfers=3'")
        wait_until(f"grep '\"w\":320,\"h\":240' {catalog} | grep tt0000001")

    with subtest("The agent uses a new DNS server without a restart"):
        machine.wait_for_unit("dnsmasq.service")
        wait_until(f"journalctl -u {unit} | grep 'Heartbeat failed'")
        machine.fail(f"journalctl -u {unit} | grep 'Connection refused'")
        before = main_pid()
        # A new file in place of the old one, as systemd-resolved does it.
        machine.succeed("echo nameserver 127.0.0.1 > /etc/new", "mv /etc/new /etc/resolv.conf")
        # Nothing listens at the address of the hub, so this means that the agent has found it.
        wait_until(f"journalctl -u {unit} | grep 'Connection refused'")
        assert main_pid() == before

    with subtest("The service sees nothing else, and changes nothing"):
        root = f"/proc/{main_pid()}/root"
        assert machine.succeed(f"ls {root}/home") == "My 100% films\n"
        assert machine.succeed(f"ls {root}/var/lib").split() == ["jellyfin", "kino-donor"]
        machine.fail(f"touch '{root}${moviesDir}/new'")
        machine.fail(f"touch {root}/var/lib/jellyfin/data/new")
        for folder in ["shm", "mqueue"]:
            machine.succeed(f"test $(stat -c %a {root}/dev/{folder}) = 0")
        machine.fail("sudo -u nobody cat /run/credentials/kino-donor.service/token")
        machine.succeed(f"systemd-analyze security --threshold=20 {unit}")

    with subtest("The limits hold, and a child that needs too much memory does not end the agent"):
        limits = machine.succeed(f"cd {cgroup} && cat memory.max memory.swap.max cpu.max pids.max")
        assert limits.split() == [str(448 * 1024 * 1024), "0", "200000", "100000", "128"], limits
        machine.fail("sudo -u kino-donor dd if=/dev/zero of=/run/kino-donor/large bs=1M count=100")
        assert int(machine.succeed("stat -c %s /run/kino-donor/large")) <= 96 * 1024 * 1024
        # A test machine stops at the first process without memory, a real one does not.
        machine.succeed("rm /run/kino-donor/large", "sysctl vm.panic_on_oom=0")
        before = main_pid()
        machine.fail(
            f"sh -c 'echo $$ > {cgroup}/cgroup.procs; echo 1000 > /proc/self/oom_score_adj; exec tail /dev/zero'"
        )
        machine.succeed(f"grep 'oom_kill 1' {cgroup}/memory.events")
        assert main_pid() == before

    with subtest("The agent gives freed memory back"):
        machine.succeed(f"grep -zx MALLOC_TRIM_THRESHOLD_=131072 /proc/{main_pid()}/environ")

    with subtest("The owner can pause the agent"):
        machine.succeed(f"{command} pause")
        machine.succeed(f"{command} stats | grep owner")

    with subtest("The agent gets the names that a rebuild adds"):
        machine.succeed("/run/current-system/specialisation/hosts/bin/switch-to-configuration test")
        machine.succeed(f"grep new.example /proc/{main_pid()}/root/etc/hosts")

    with subtest("The agent comes back after a crash, but not with a wrong setting"):
        machine.succeed(f"systemctl kill --signal=KILL {unit}")
        wait_until(f"systemctl show -p NRestarts {unit} | grep =1")
        machine.wait_for_unit(unit)
        machine.succeed(
            f"mkdir -p /run/systemd/system/{unit}.d",
            f"printf '[Service]\\nEnvironment=TZ=Nowhere\\n' > /run/systemd/system/{unit}.d/wrong.conf",
            "systemctl daemon-reload",
            f"systemctl restart {unit}",
        )
        wait_until(f"systemctl is-failed {unit}")
        machine.succeed(f"systemctl show -p ExecMainStatus {unit} | grep =2")
  '';
}
