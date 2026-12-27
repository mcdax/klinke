{
  description = "Klinke: stream PC audio to Sonos speakers";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
      appId = "io.github.mcdax.klinke";
    in
    {
      packages = forAllSystems (pkgs:
        let
          inherit (pkgs) lib;
          meta = {
            description = manifest.description;
            license = lib.licenses.mit;
            mainProgram = "klinke";
            platforms = lib.platforms.linux;
          };

          # The window the control panel is shown in, a program of its own.
          window = pkgs.rustPlatform.buildRustPackage {
            pname = "klinke-window";
            version = manifest.version;
            src = lib.cleanSourceWith {
              src = ./window;
              filter = path: type: !(type == "directory" && baseNameOf path == "target");
            };
            cargoLock.lockFile = ./window/Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config pkgs.wrapGAppsHook4 ];
            buildInputs = [ pkgs.gtk4 pkgs.libadwaita pkgs.webkitgtk_6_0 ];
            # The entry in the menu comes from `klinke install`. This one is
            # hidden: Wayland desktops look up a window's name and icon by it.
            postInstall = ''
              install -Dm644 ${./assets/klinke.svg} $out/share/icons/hicolor/scalable/apps/${appId}.svg
              install -Dm644 ${./packaging/klinke.desktop} $out/share/applications/${appId}.desktop
              sed -i -e 's|^Exec=.*|Exec=klinke open|' -e 's|^Icon=.*|Icon=${appId}|' $out/share/applications/${appId}.desktop
              echo NoDisplay=true >> $out/share/applications/${appId}.desktop
            '';
            meta = meta // { mainProgram = "klinke-window"; };
          };
        in
        rec {
          # Klinke alone, with its control panel in the browser: a small
          # download, and all that a PC without a screen needs.
          without-window = pkgs.rustPlatform.buildRustPackage {
            pname = manifest.name;
            version = manifest.version;
            src = lib.cleanSourceWith {
              src = ./.;
              filter = path: type: !(type == "directory" && builtins.elem (baseNameOf path) [ "target" "window" ]);
            };
            cargoLock.lockFile = ./Cargo.lock;
            inherit meta;
          };

          # The program and its window. It uses the ffmpeg and pactl it finds
          # on the PATH, which is what you want on a distribution that has them.
          # Copied, not linked: Klinke looks for the window next to itself.
          klinke = pkgs.runCommand "klinke-${manifest.version}"
            {
              pname = manifest.name;
              inherit (manifest) version;
              inherit meta;
              nativeBuildInputs = [ pkgs.makeWrapper ];
            } ''
            mkdir -p $out/bin
            cp ${without-window}/bin/klinke $out/bin/
            ln -s ${window}/share $out/share
            makeWrapper ${window}/bin/klinke-window $out/bin/klinke-window --suffix PATH : $out/bin
          '';

          # With ffmpeg, pactl and the PipeWire tools behind it, for systems
          # that do not provide them (NixOS). What is on the PATH still wins.
          full = pkgs.symlinkJoin {
            name = "klinke-full-${manifest.version}";
            paths = [ klinke ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram $out/bin/klinke \
                --suffix PATH : ${lib.makeBinPath [ pkgs.ffmpeg pkgs.pulseaudio pkgs.pipewire ]}
            '';
            inherit meta;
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
        # For the program in window/.
        window = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc clippy pkg-config gtk4 libadwaita webkitgtk_6_0 ];
        };
      });
    };
}
