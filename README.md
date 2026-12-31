# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

`nix-flake-bump-cascade` is a compiled Rust CLI packaged with `crane` and `flake-parts`.
It derives the Nix flake lock dependency graph across repositories, detects outdated direct inputs and unreachable transitive nodes, schedules leaves-first waves, and records each step in an append-only JSONL journal so a coding agent can fix a failed step and resume.
It also synchronizes matching Clojure `deps.edn` (`:git/sha`) and `deps-lock.json` (`git-deps[].{rev,hash}`) coordinates alongside `flake.lock` updates, both during cascade runs and via the standalone `sync-clojure-deps` subcommand.
Pull request creation and commit-mirrored body syncing delegate to `git-marshal sync`, and wave merging delegates to `git-merge-train` (or any configured merge command).
[AGENTS.md](AGENTS.md) holds the design and module layout.

## License

MIT; see [LICENSE](LICENSE).
