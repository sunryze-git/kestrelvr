# Contributing

KestrelVR is early. The plan is in [docs/architecture.md](docs/architecture.md); open an issue before starting on anything it does not cover.

## Rules

- You are the author of what you submit. AI tools are welcome, but you must understand, test and be able to explain every line.
- Contributions are licensed GPL-3.0-or-later, and you keep your copyright. Code copied from another GPL project keeps its copyright header, and the commit names where it came from.
- Follow [AGENTS.md](AGENTS.md). It applies to people as much as to agents: code style, comments, writing and UI.
- Keep pull requests to one logical change, with a description of what changed and how you tested it.

## Releases

Versions are the year and month, such as `26.11`, with a third number for a bugfix release in the same month, such as `26.11.1`. Every user-visible change adds a line under Unreleased in [CHANGELOG.md](CHANGELOG.md).

To release, run `cargo xtask release 26.11` on an up-to-date `main` with no uncommitted changes. It moves the Unreleased entries under a dated `26.11` heading, sets the workspace version to `26.11.0`, commits and tags `v26.11`. Pushing the tag with `git push origin HEAD v26.11` starts the release workflow, which builds the packages and publishes a GitHub release with that section of the changelog as its notes.
