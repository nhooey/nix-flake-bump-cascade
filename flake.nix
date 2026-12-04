{
  description = "A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    crane.url = "github:ipetkov/crane";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{
      flake-parts,
      systems,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      imports = [ inputs.treefmt-nix.flakeModule ];

      perSystem =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          craneLib = inputs.crane.mkLib pkgs;
          crateVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

          # Include `resources/` and `test/resources/` alongside Cargo sources so
          # `include_str!` and offline integration tests have their fixtures.
          src = lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              (craneLib.filterCargoSources path type)
              || (builtins.match ".*/resources/.*" path != null)
              || (builtins.match ".*/resources$" path != null)
              || (builtins.match ".*/test/resources/.*" path != null)
              || (builtins.match ".*/test/resources$" path != null)
              || (builtins.match ".*/test$" path != null);
          };

          commonArgs = {
            pname = "nix-flake-bump-cascade";
            version = crateVersion;
            inherit src;
            strictDeps = true;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          package = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              doCheck = false;
              meta = {
                description = "Flake-input bump cascade DAG orchestrator across Nix repositories";
                license = lib.licenses.mit;
                mainProgram = "nix-flake-bump-cascade";
              };
            }
          );
        in
        {
          packages = {
            nix-flake-bump-cascade = package;
            default = package;
          };

          checks = {
            package = config.packages.default;

            package-runs = pkgs.testers.testVersion {
              package = config.packages.default;
              version = crateVersion;
            };

            crate-tests = craneLib.cargoTest (
              commonArgs
              // {
                inherit cargoArtifacts;
                nativeCheckInputs = [
                  pkgs.git
                  (pkgs.lib.getBin pkgs.nix)
                ];
              }
            );

            crate-clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );
          };

          treefmt = {
            projectRootFile = "flake.nix";
            programs = {
              nixfmt.enable = true;
              rustfmt.enable = true;
              prettier.enable = true;
            };
            # Test fixtures are compared byte for byte, and some are malformed
            # on purpose.
            settings.global.excludes = [
              ".agents/**"
              ".claude/**"
              "test/resources/**"
            ];
          };

          devShells.default = pkgs.mkShell {
            name = "nix-flake-bump-cascade-devshell";
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.git
              pkgs.nixfmt
              pkgs.rustc
              pkgs.rustfmt
              config.treefmt.build.wrapper
            ];
          };
        };
    };
}
