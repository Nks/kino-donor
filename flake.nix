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

          # Match the container's restricted codec and protocol selection.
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
            configureFlags = [
              "--disable-everything"
              "--disable-network"
              "--disable-autodetect"
              "--disable-doc"
              "--disable-ffplay"
              "--disable-avdevice"
              "--disable-x86asm"
              "--disable-shared"
              "--enable-zlib"
              "--enable-protocol=fd,file"
              "--enable-demuxer=matroska,mov,avi,mpegts"
              "--enable-parser=h264,hevc,av1,vp9,vp8,mpeg4video,mpegvideo,aac,mpegaudio,ac3,dca"
              "--enable-decoder=movtext,text,subrip,srt"
              "--enable-encoder=subrip,srt"
              "--enable-muxer=srt,ass,webvtt"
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
