flake: {
  name = "kino-donor";
  nodes.machine = {
    imports = [ flake.nixosModules.default ];
    users.groups.media = { };
    systemd.tmpfiles.rules = [
      "d /srv/movies 0770 root media -"
      "d /srv/tv 0770 root media -"
      "f /run/donor-token 0400 root root - test-token"
    ];
    systemd.services.kino-donor.preStart = ''
      for dir in /srv/movies /srv/tv; do
        test -r "$dir" && test -x "$dir" || exit 1
        if touch "$dir/write-test"; then exit 1; fi
      done
    '';
    services.kino-donor = {
      enable = true;
      tokenFile = "/run/donor-token";
      moviesDir = "/srv/movies";
      tvDir = "/srv/tv";
      extraGroups = [ "media" ];
      pledgedMbps = 42;
      maxActiveTransfers = 3;
      settings = {
        HUB_URL = "https://127.0.0.1";
        SCAN_YIELD_TO_STREAMS = false;
      };
    };
  };

  testScript = ''
    machine.wait_for_unit("kino-donor.service")
    machine.wait_until_succeeds("journalctl -u kino-donor | grep 'limit=42.0 Mbps.*max_transfers=3'")
    machine.wait_for_file("/var/lib/kino-donor/catalog.v1.jsonl")
    machine.succeed("sudo -u kino-donor touch /srv/movies/host-write")
    machine.fail("sudo -u nobody cat /run/credentials/kino-donor.service/token")
    machine.succeed("sudo -u kino-donor env STATE_DIR=/var/lib/kino-donor TMPDIR=/run/kino-donor kino-donor pause")
    machine.wait_for_file("/var/lib/kino-donor/paused")
  '';
}
