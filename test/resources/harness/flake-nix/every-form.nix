# a flake
{
  description = "d";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs = { x = { url = "github:o/x?dir=sub"; flake = true; }; };
  /* y */ inputs.y.url = "git+ssh://git@github.com/o/y?ref=main";
  outputs = { self, ... }: let a = { b = 1; }; in { };
}
