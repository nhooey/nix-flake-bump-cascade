{
  description = "A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    systems.url = "github:nix-systems/default";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { flake-parts, ... }@inputs:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import inputs.systems;
      imports = [ inputs.treefmt-nix.flakeModule ];

      perSystem =
        { config, pkgs, ... }:
        {
          devShells.default = pkgs.mkShell {
            name = "nix-flake-bump-cascade-devshell";
            packages = [
              pkgs.babashka
              pkgs.gh
              pkgs.git
              pkgs.jq
              pkgs.nixfmt
              config.treefmt.build.wrapper
            ];
          };

          # `nix/run-tests.sh` runs `bb test`, every test namespace under
          # `test/`, with no network, in a writable copy of `src`; git and
          # jq serve the test harness's bare repositories and stubs, and
          # Nix, without a daemon, its store under `$TMPDIR`, locks the
          # harness's flakes.
          checks.tests = pkgs.runCommand "nix-flake-bump-cascade-tests" {
            src = ./.;
            nativeBuildInputs = [
              pkgs.babashka
              pkgs.git
              pkgs.jq
              (pkgs.lib.getBin pkgs.nix)
            ];
          } (builtins.readFile ./nix/run-tests.sh);

          # `nix fmt` formats the tree, and `nix flake check` fails on an
          # unformatted file through treefmt-nix's `checks.treefmt`.
          treefmt = {
            projectRootFile = "flake.nix";
            programs.nixfmt.enable = true;
            programs.prettier.enable = true;
            # The tests' fixtures are compared byte for byte, and some
            # are malformed on purpose.
            settings.global.excludes = [
              ".agents/**"
              ".claude/**"
              "test/resources/**"
            ];
          };
        };
    };
}
