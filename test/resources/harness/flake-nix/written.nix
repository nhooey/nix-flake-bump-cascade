{
  description = "o/n";
  inputs = {
    "a".url = "git+ssh://git@github.com/o/a";
    "b".url = "git+ssh://git@github.com/o/b?ref=main&dir=nix%2Fsub";
    "b".flake = false;
    "base".follows = "mid/base";
    "mid".url = "git+ssh://git@github.com/o/mid";
    "mid".inputs."base".follows = "a";
  };
  outputs = _: { };
}
