# nix-flake-bump-cascade

A flake-input bump cascade across repositories, run from a declared plan and supervised by an agent.

The repository is to hold a babashka program that updates the flake inputs that are behind in each repository a plan names, leaves first, one pull request a step, and records each step in an append-only journal, so a coding agent can fix a failed step and run it again.
The program merges nothing itself: it hands the opened pull requests to a merge command the plan names.
[AGENTS.md](AGENTS.md) holds the design.

## License

MIT; see [LICENSE](LICENSE).
