{
  inputs,
  ...
}:
{
  imports = [
    inputs.treefmt-nix.flakeModule
  ];

  perSystem =
    {
      config,
      pkgs,
      cargoWorkspace,
      ...
    }:
    {
      checks = {
        package = config.packages.default;

        package-runs = pkgs.testers.testVersion {
          package = config.packages.default;
          version = cargoWorkspace.crateVersion;
        };

        crate-tests = cargoWorkspace.craneChecks.nextest;

        crate-clippy = cargoWorkspace.craneChecks.clippy;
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
          "tests/fixtures/**"
        ];
      };

      devShells = {
        default = pkgs.mkShell {
          name = "nix-flake-bump-cascade-dev";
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

        # Opt-in structural analysis shell kept separate from devShells.default
        # so routine direnv activation stays lean.
        analysis = pkgs.mkShell {
          name = "nix-flake-bump-cascade-analysis";
          packages = [
            pkgs.ast-grep
            pkgs.cargo
            pkgs.cargo-machete
            pkgs.cargo-modules
            pkgs.nix-tree
            pkgs.rustc
          ];
        };
      };
    };
}
