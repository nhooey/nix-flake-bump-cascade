{
  description = "A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    # `agent-skills-nix` is the builder library, not a skill — it provides the
    # `flakeModules.devshellSkills` flake-parts module that wires the dev-shell
    # skill set in below. The skill sources live only in `skills-devshell/`'s
    # lock, invoked at runtime by the dev shell so this root flake carries zero
    # skill source inputs.
    agent-skills-nix = {
      url = "github:nhooey/agent-skills-nix";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        systems.follows = "systems";
        flake-parts.follows = "flake-parts";
        treefmt-nix.follows = "treefmt-nix";
        document-skills.inputs = {
          nixpkgs.follows = "nixpkgs";
          systems.follows = "systems";
          flake-parts.follows = "flake-parts";
          treefmt-nix.follows = "treefmt-nix";
          agent-skills-nix.follows = "agent-skills-nix";
        };
      };
    };

    cli-plugins = {
      url = "github:nhooey/cli-plugins";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        flake-parts.follows = "flake-parts";
        systems.follows = "systems";
      };
    };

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

      imports = [
        inputs.agent-skills-nix.flakeModules.devshellSkills
        inputs.treefmt-nix.flakeModule
      ];

      # numtide/devshell installs its launcher as $DEVSHELL_DIR/bin/<name>,
      # so the name must not shadow `nix-flake-bump-cascade`.
      agent-skills-nix.devshellSkills = {
        name = "nix-flake-bump-cascade-dev";
      };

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
          craneChecks = inputs.cli-plugins.lib.mkCraneChecks {
            inherit pkgs lib craneLib;
            root = ./.;
            pname = "nix-flake-bump-cascade";
            version = crateVersion;
            extraFilesets = [
              ./resources
              ./test/resources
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
          packages = {
            nix-flake-bump-cascade = craneChecks.package;
            default = craneChecks.package;
          };

          checks = {
            package = config.packages.default;

            package-runs = pkgs.testers.testVersion {
              package = config.packages.default;
              version = crateVersion;
            };

            crate-tests = craneChecks.nextest;

            crate-clippy = craneChecks.clippy;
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

          devshells.default = {
            packages = [
              pkgs.cargo
              pkgs.cargo-nextest
              pkgs.clippy
              pkgs.git
              pkgs.jq
              pkgs.nixfmt
              pkgs.rustc
              pkgs.rustfmt
              config.treefmt.build.wrapper
            ];
          };
        };
    };
}
