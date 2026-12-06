{
  description = "Klinke: stream PC audio to Sonos speakers";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
    in
    {
      packages = forAllSystems (pkgs: rec {
        # The program alone. It uses the ffmpeg and pactl it finds on the PATH,
        # which is what you want on a distribution that has them.
        klinke = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.name;
          version = manifest.version;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type: !(type == "directory" && baseNameOf path == "target");
          };
          cargoLock.lockFile = ./Cargo.lock;
          meta = {
            description = manifest.description;
            license = pkgs.lib.licenses.mit;
            mainProgram = "klinke";
            platforms = pkgs.lib.platforms.linux;
          };
        };

        # With ffmpeg, pactl and the PipeWire tools behind it, for systems
        # that do not provide them (NixOS). What is on the PATH still wins.
        full = pkgs.symlinkJoin {
          name = "klinke-full-${manifest.version}";
          paths = [ klinke ];
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postBuild = ''
            wrapProgram $out/bin/klinke \
              --suffix PATH : ${pkgs.lib.makeBinPath [ pkgs.ffmpeg pkgs.pulseaudio pkgs.pipewire ]}
          '';
          meta.mainProgram = "klinke";
        };

        default = klinke;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          # mkShell's stdenv supplies the C compiler and linker Rust needs.
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            ffmpeg # runtime: capture and encoding
            pulseaudio # runtime: pactl (talks to PipeWire through pipewire-pulse)
          ];
        };
      });
    };
}
