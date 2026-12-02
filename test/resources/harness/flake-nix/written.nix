{
  description = "o/n";
  inputs = {
    "a".url = "github:o/a";
    "b".url = "git+ssh://git@github.com/o/b";
    "base".follows = "mid/base";
    "mid".url = "github:o/mid";
    "mid".inputs."base".follows = "a";
  };
  outputs = _: { };
}
