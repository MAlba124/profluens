{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    # x86_64 Linux only: intel-media-driver exists nowhere else, and profluens-libav-sys has
    # a committed FFmpeg config for that target alone.
    flake-utils.lib.eachSystem [ "x86_64-linux" ] (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs { inherit system overlays; };

        rustToolchain = pkgs.rust-bin.nightly."2026-12-01".default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        };
      in
      {
        devShells.default = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.pkg-config
            pkgs.cargo-nextest
            pkgs.cargo-fuzz
            pkgs.mold
            pkgs.clang
            pkgs.libva-utils
            pkgs.nasm
            pkgs.meson
            pkgs.ninja
            # profluens-libav's test streams and oracles, with libx264, libx265, libvpx, libtheora,
            # libspeex and libmp3lame (plugins/libav/tests/support).
            pkgs.ffmpeg-headless
          ];

          buildInputs = [ pkgs.libva pkgs.pipewire ];

          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER = "cc";
          RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          # The test binaries load libva and libpipewire at run time and carry no rpath to the store.
          LD_LIBRARY_PATH = "${pkgs.lib.makeLibraryPath [ pkgs.libva pkgs.pipewire ]}";
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          LIBVA_DRIVERS_PATH = "${pkgs.intel-media-driver}/lib/dri:${pkgs.mesa}/lib/dri";
        };

        apps.ci = {
          type = "app";
          meta.description = "Run scripts/ci.sh (fmt, full tests, feature-gated builds, strict clippy)";
          program = toString (pkgs.writeShellScript "profluens-ci" ''
            set -euo pipefail
            export PATH="${pkgs.lib.makeBinPath [ rustToolchain pkgs.cargo-nextest pkgs.pkg-config pkgs.mold pkgs.clang pkgs.nasm pkgs.meson pkgs.ninja pkgs.ffmpeg-headless pkgs.pipewire ]}:$PATH"
            export PKG_CONFIG_PATH="${pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" [ pkgs.libva pkgs.pipewire ]}"
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath [ pkgs.libva pkgs.pipewire ]}"
            export LIBCLANG_PATH="${pkgs.llvmPackages.libclang.lib}/lib"
            export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="cc"
            export RUSTFLAGS="-C link-arg=-fuse-ld=mold"
            exec bash ./scripts/ci.sh "$@"
          '');
        };

        checks = {
          flake-format = pkgs.runCommand "check-flake-format"
            {
              nativeBuildInputs = [ pkgs.nixpkgs-fmt ];
            } ''
            nixpkgs-fmt --check ${./flake.nix}
            touch $out
          '';

          ci-script = pkgs.runCommand "check-ci-script"
            {
              nativeBuildInputs = [ pkgs.bash ];
            } ''
            bash -n ${./scripts/ci.sh}
            touch $out
          '';

          rust-format =
            let
              fs = pkgs.lib.fileset;
              rustFormatSrc = fs.toSource {
                root = ./.;
                fileset = fs.unions [
                  ./rustfmt.toml
                  ./scripts/ci-crates.txt
                  (fs.fileFilter (file: file.hasExt "rs") ./.)
                ];
              };
            in
            pkgs.runCommand "check-rust-format"
              {
                nativeBuildInputs = [ rustToolchain pkgs.findutils ];
              } ''
              while IFS= read -r line || [ -n "$line" ]; do
                line="''${line#"''${line%%[![:space:]]*}"}"
                [ -z "$line" ] && continue
                case "$line" in \#*) continue ;; esac
                read -r crate dir <<< "$line"
                if [ -z "''${crate:-}" ] || [ -z "''${dir:-}" ]; then
                  echo "Invalid ci-crates.txt line: $line" >&2
                  exit 1
                fi
                find "${rustFormatSrc}/$dir" -name '*.rs' -print0 \
                  | xargs -0 -r rustfmt --edition 2024 --check --config-path ${rustFormatSrc}/rustfmt.toml
              done < ${rustFormatSrc}/scripts/ci-crates.txt
              touch $out
            '';
        };

        formatter = pkgs.nixpkgs-fmt;
      });
}
