{
  inputs,
  ...
}:
{
  imports = [
    inputs.devshell.flakeModule
    inputs.treefmt-nix.flakeModule
    inputs.nix-dev-modules.flakeModules.default
  ];

  perSystem =
    {
      config,
      pkgs,
      cargoWorkspace,
      ...
    }:
    {
      nixDevModules = {
        analysisShell = {
          enable = true;
          name = "nix-flake-bump-cascade-analysis";
          languages = [ "rust" ];
          extraPackages = [
            pkgs.cargo
            pkgs.rustc
          ];
        };

        treefmtPresets = {
          enable = true;
          rust = true;
        };
      };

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
        # Test fixtures are compared byte for byte, and some are malformed
        # on purpose.
        settings.global.excludes = [
          ".agents/**"
          ".claude/**"
          "tests/fixtures/**"
        ];
      };

      devshells.default = {
        name = "nix-flake-bump-cascade-dev";
        motd = "Entered nix-flake-bump-cascade-dev (run 'menu' for commands).";
        packages = [
          pkgs.babashka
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
}
