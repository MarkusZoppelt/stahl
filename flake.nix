{
  description = "Stahl Capital — native desktop app for portfolio_rs, built on Rune, runs on macOS, Linux, and NixOS";

  nixConfig = {
    extra-substituters = [
      "https://nix-community.cachix.org"
    ];
    extra-trusted-public-keys = [
      "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    crane,
    flake-utils,
    rust-overlay,
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [(import rust-overlay)];
        };

        # Rune needs a newer compiler than nixpkgs ships. rust-toolchain.toml
        # is the single pin, shared with rustup and the release workflow.
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        isLinux = pkgs.stdenv.isLinux;

        # Rune links xkbcommon and wayland. winit and wgpu dlopen the rest at
        # runtime, so linking alone does not find them.
        linuxRuntimeLibs = with pkgs; [
          libxkbcommon
          vulkan-loader
          wayland
          libx11
          libxcursor
          libxi
          libxrandr
          libxcb
        ];

        # The app embeds its fonts and its mark.
        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          name = "source";
          filter = path: type:
            (craneLib.filterCargoSources path type)
            || (pkgs.lib.hasInfix "/assets/" path
              && (type == "directory" || builtins.match ".*\\.(ttf|png)" path != null))
            # The intake tests read sample broker files.
            || pkgs.lib.hasInfix "/tests/intake" path;
        };

        # Rune's crates read files from their siblings by relative path (`../../rune/src/*.wgsl`,
        # `../../../rune/assets/*.ttf`), but crane vendors each crate of a git checkout on its own,
        # as `<name>-<version>`. So in Rune's checkout, give every crate's files a second home under
        # its bare name, without the manifest, where those paths look.
        cargoVendorDir = let
          vendored = craneLib.vendorCargoDeps {
            inherit src;
            # Rune keeps patched copies of published crates in `vendor/`, each with the
            # `Cargo.toml.orig` its package shipped. `cargo package`, which crane uses to list a
            # crate's files, refuses that reserved name in a source, and nothing reads it.
            overrideVendorGitCheckout = _: drv:
              drv.overrideAttrs (old: {
                preInstall =
                  (old.preInstall or "")
                  + ''
                    find . -name Cargo.toml.orig -delete
                  '';
              });
          };
        in
          pkgs.runCommand "vendor-cargo-deps-rune-shaders" {} ''
            cp -rL ${vendored} $out
            chmod -R u+w $out
            substituteInPlace $out/config.toml --replace-quiet ${vendored} $out
            for rune in $out/*/rune-[0-9]*; do
              checkout=$(dirname "$rune")
              for crate in "$checkout"/*-[0-9]*; do
                name=$(basename "$crate")
                name=''${name%-[0-9]*}
                [ -e "$checkout/$name" ] && continue
                mkdir "$checkout/$name"
                find "$crate" -mindepth 1 -maxdepth 1 \
                  ! -name Cargo.toml ! -name .cargo-checksum.json \
                  -exec cp -r {} "$checkout/$name/" \;
              done
            done
          '';

        commonArgs = {
          inherit src cargoVendorDir;
          strictDeps = true;

          nativeBuildInputs = with pkgs;
            [
              pkg-config
              # aws-lc-sys, behind the TLS stack, builds C with it.
              cmake
            ]
            ++ pkgs.lib.optionals isLinux [
              makeWrapper
            ];

          buildInputs =
            pkgs.lib.optionals isLinux linuxRuntimeLibs
            # stdenv's default apple-sdk provides the frameworks on macOS.
            ++ pkgs.lib.optionals pkgs.stdenv.isDarwin (with pkgs; [
              libiconv
            ]);
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        stahl = craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            # Tests run in the `stahl-test` check.
            doCheck = false;

            postFixup = pkgs.lib.optionalString isLinux ''
              wrapProgram $out/bin/stahl \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath linuxRuntimeLibs}
            '';

            meta = with pkgs.lib; {
              description = "Stahl Capital — native desktop app for portfolio_rs";
              homepage = "https://github.com/MarkusZoppelt/stahl";
              license = licenses.mit;
              mainProgram = "stahl";
              maintainers = [maintainers.MarkusZoppelt];
              platforms = platforms.linux ++ platforms.darwin;
            };
          }
        );
      in {
        packages = {
          default = stahl;
          stahl = stahl;
        };

        apps.default = flake-utils.lib.mkApp {
          drv = stahl;
        };

        devShells =
          {
            default = craneLib.devShell {
              inputsFrom = [stahl];
              packages = with pkgs; [
                cargo-watch
                alejandra
              ];
              LD_LIBRARY_PATH = pkgs.lib.optionalString isLinux (pkgs.lib.makeLibraryPath linuxRuntimeLibs);
            };
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.isDarwin {
            # The iOS app (ios/build-sim.sh): the pinned toolchain with the iOS targets. Nix's
            # clang only knows macOS, so iOS code compiles and links with Xcode's.
            ios = pkgs.mkShellNoCC {
              packages = [
                (rustToolchain.override {
                  targets = ["aarch64-apple-ios" "aarch64-apple-ios-sim"];
                })
                pkgs.cmake
              ];
              CC_aarch64_apple_ios = "/usr/bin/clang";
              CC_aarch64_apple_ios_sim = "/usr/bin/clang";
              CARGO_TARGET_AARCH64_APPLE_IOS_LINKER = "/usr/bin/clang";
              CARGO_TARGET_AARCH64_APPLE_IOS_SIM_LINKER = "/usr/bin/clang";
            };
          };

        checks = {
          inherit stahl;

          stahl-clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );

          stahl-fmt = craneLib.cargoFmt commonArgs;

          # Includes tests/e2e.rs: Rune's headless runtime needs no display or GPU.
          stahl-test = craneLib.cargoTest (
            commonArgs
            // {
              inherit cargoArtifacts;
              # reqwest's TLS reads the system's CA certificates when a client is built, and the
              # Linux sandbox has none; the provider tests build one.
              SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            }
          );
        };

        formatter = pkgs.alejandra;
      }
    )
    // {
      overlays.default = final: prev: {
        stahl = self.packages.${final.system}.stahl;
      };
    };
}
