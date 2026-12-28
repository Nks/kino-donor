{
  description = "kino-donor media library agent";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
    in
    {
      nixosModules.default = import ./nix/nixos.nix self;
      checks = nixpkgs.lib.genAttrs systems (system: {
        service = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/test.nix self);
      });

      packages = nixpkgs.lib.genAttrs systems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;

          # The Dockerfile holds the only list of what ffmpeg may contain.
          afterConfigure = builtins.elemAt (pkgs.lib.splitString "RUN ./configure" (builtins.readFile ./Dockerfile)) 1;
          configureCommand = builtins.head (pkgs.lib.splitString "&& make" afterConfigure);
          ffmpegOptions = builtins.filter (
            word: builtins.isString word && builtins.match "--(enable|disable)-.*" word != null
          ) (builtins.split "[ \\\n]+" configureCommand);
          ffmpeg = pkgs.stdenv.mkDerivation {
            pname = "kino-donor-ffmpeg";
            inherit (pkgs.ffmpeg) version src;
            buildInputs = [
              pkgs.glibc.static
              pkgs.zlib.static
              pkgs.zlib.dev
            ];
            enableParallelBuilding = true;
            dontDisableStatic = true;
            configureFlags = ffmpegOptions ++ [
              "--extra-ldflags=-static-pie"
              "--host-ldflags=-static-pie"
            ];
            installTargets = [ "install-progs" ];
          };
        in
        rec {
          default = kino-donor;
          kino-donor = pkgs.rustPlatform.buildRustPackage {
            pname = manifest.name;
            inherit (manifest) version;
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;

            # Landlock confines both self-exec and the media helpers.
            env.RUSTFLAGS = "-C target-feature=+crt-static -L native=${pkgs.glibc.static}/lib";
            # Use the bundled SQLite selected by Cargo.toml.
            preBuild = "unset LIBSQLITE3_SYS_USE_PKG_CONFIG";
            postPatch = ''
              substituteInPlace src/config.rs \
                --replace-fail /usr/local/bin/ffmpeg ${ffmpeg}/bin/ffmpeg \
                --replace-fail /usr/local/bin/ffprobe ${ffmpeg}/bin/ffprobe
            '';

            cargoTestFlags = [ "--lib" ];
            meta = {
              inherit (manifest) description;
              license = pkgs.lib.licenses.mit;
              mainProgram = manifest.name;
              platforms = systems;
            };
          };
        }
      );
    };
}
