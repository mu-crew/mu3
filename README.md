# mu3

**Give complex tasks structure, verification gates, and durable history inside T3 Code — so multi-step, multi-model work actually lands cleanly instead of drifting in chat.**

<p align="center">
  <img src="docs/status-dashboard.png" alt="mu3 inline workstream status dashboard in T3 Code" width="728" />
</p>

T3 Code owns threads, `delegate_task`, primary worktrees, Linked Environments, and approvals. **`mu3`** adds the durable coordination layer underneath: a unit DAG, cross-family review gates, wave/tournament dispositions, git-verified 4-rung landing proof, a default-on Close Guard, managed fallback worktrees (`mu3 wt`) for nested/external repos, and progressive-disclosure status data for inline boards.

## Install

```sh
brew install martintrojer/tap/mu3
# or: npm i -g @mu-crew/mu3
# or: nix profile install github:mu-crew/mu3
```

See [docs/INSTALL.md](docs/INSTALL.md) for Debian/Ubuntu APT, Fedora/EPEL Copr, Arch Linux Pacman, mise, Cargo, and release tarballs.

Install the embedded Agent Skill and `/mu3-*` slash prompts, then check your setup:

```sh
mu3 init            # detected harnesses (use --harness all for all)
mu3 doctor --deep
```

Rerun `mu3 init` after upgrading. Run `mu3 guide` for the live CLI reference.

## Usage

In T3 Code, invoke `/mu3-ultracode <goal>` to drive a full DAG with parallel worktrees, cross-family review gates, and verified landing — or `/mu3-review`, `/mu3-status`, `/mu3-next`, `/mu3-catch-up`, `/mu3-cleanup` anytime.

```sh
mu3 ws init demo --repo .
mu3 unit add --ws demo goal "Ship it" --kind goal
mu3 unit add --ws demo a "Implement a" && mu3 unit edge --ws demo a goal
mu3 next --ws demo                          # follow next[] hints
```

## The `mu-crew` ecosystem

| Tool | Role |
|---|---|
| [**mu3**](https://github.com/mu-crew/mu3) | Durable coordination, verification gates, landing proof, and inline boards in T3 Code |
| [**mule**](https://github.com/mu-crew/mule) | Durable SSH jobs and remote workspaces (`remote_workspace` placement) |
| [**muzzle**](https://github.com/mu-crew/muzzle) | Per-host slot admission so parallel builds and tests don't melt your machine |
| [**museum**](https://github.com/mu-crew/museum) | Searchable session archive across all threads, harnesses, and machines |

## Docs

- **[Slash prompts & recipes](docs/prompts.md)** — all 6 `/mu3-*` slash prompts and 14 skill recipes
- **[Specification](docs/SPEC.md)** — 11-table SQLite schema, invariants, 4-rung landing verifier, and 3-seam plugin protocol
