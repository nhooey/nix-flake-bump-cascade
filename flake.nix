{
  description = "A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    cli-plugins = {
      url = "github:nhooey/cli-plugins";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        flake-parts.follows = "flake-parts";
        systems.follows = "systems";
      };
    };

    crane.url = "github:ipetkov/crane";
  };

  outputs =
    inputs@{
      flake-parts,
      systems,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      # Partition development-only outputs (`checks`, `devShells`, `formatter`)
      # into `./dev`, keeping `treefmt-nix` out of the root `flake.lock` for
      # downstream consumers.
      imports = [
        inputs.flake-parts.flakeModules.partitions
      ];

      partitionedAttrs = {
        checks = "dev";
        devShells = "dev";
        formatter = "dev";
      };

      partitions.dev = {
        extraInputsFlake = ./dev;
        module = {
          imports = [ ./dev/flake-module.nix ];
        };
      };

      perSystem =
        {
          lib,
          pkgs,
          ...
        }:
        let
          craneLib = inputs.crane.mkLib pkgs;
          crateVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

          # Include `config/` and `tests/fixtures/` alongside Cargo sources so
          # `include_str!` and offline integration tests have their fixtures.
          craneChecks = inputs.cli-plugins.lib.mkCraneChecks {
            inherit pkgs lib craneLib;
            root = ./.;
            pname = "nix-flake-bump-cascade";
            version = crateVersion;
            extraFilesets = [
              ./config
              ./tests/fixtures
            ];
            extraPackageArgs = {
              meta = {
                description = "Flake-input bump cascade DAG orchestrator across Nix repositories";
                license = lib.licenses.mit;
                mainProgram = "nix-flake-bump-cascade";
              };
            };
            extraNextestArgs = {
              nativeCheckInputs = [
                pkgs.git
                pkgs.jq
                (pkgs.lib.getBin pkgs.nix)
              ];
            };
          };
        in
        {
          _module.args.cargoWorkspace = {
            inherit crateVersion craneChecks;
          };

          packages = {
            nix-flake-bump-cascade = craneChecks.package;
            default = craneChecks.package;
          };
        };
    };
}
