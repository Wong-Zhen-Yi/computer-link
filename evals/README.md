# Agent evals

These replay the ways agents fail with Computer Link in real use, with Claude Code itself (`claude -p`, on your subscription). Use them to see whether a change to a tool, skill or prompt helps before you ship it.

They need Windows, because they run real `cmd.exe` and PowerShell.

```sh
node evals/build.mjs improved                       # build the working tree as binary "improved"
node evals/run.mjs --env improved --reps 3          # the dev prompts
node evals/run.mjs --env improved --split holdout   # the prompts you don't tune on
node evals/run.mjs --env improved --case job-wait,python-stub --reps 5
node evals/run.mjs --env improved --out improved-dev --resume   # only what is missing
node evals/replay.mjs                               # commands that really failed, without a model
node evals/show.mjs <run folder>                    # read one run step by step
```

Set `PKG_CONFIG_PATH` for the build as in the main README. `--jobs` sets how many agents run at once (8), `--model` the model and `--timeout` the seconds per run (240).

## What to edit

`evals/env/<name>/` is everything the agent is given:

| File | What it is |
|---|---|
| `env.json` | Which binary in `evals/.bin/` to use |
| `system-append.md` | Added to Claude Code's system prompt |
| `CLAUDE.md`, `AGENTS.md` | The project instructions |
| `skills/` | The skills, and the only ones the agent sees |
| `instructions.md` (optional) | Replaces the MCP server's instructions without a rebuild |
| `tools.json` (optional) | Replaces parts of tool definitions, by tool name, without a rebuild |

To try an idea, copy an environment folder, change it and compare the two. `baseline` is what agents had on 27 December 2026 at commit b8f93bd: leave it as it is. Its binary, and that of `tools-only`, still offers the compute pool tools that have since left Computer Link; here they answer "not available". `improved` is the current best. `tools-only` has the new binary with the old skill.

`evals/cases/index.mjs` holds the cases. Each says how often the failure was seen, sets up the sandbox, and has a `dev` and a `holdout` prompt and its checks. A run passes when every check is true.

## What is real

- **Real:** Claude Code, the MCP server's instructions and tool definitions, `run_command`, `cl run`, `cmd.exe`, PowerShell and Python. The binary is built with the `agent-eval` feature, which only lets it read its data folder and tailnet from the sandbox.
- **Stand-ins:** `ssh` (`shim/shim.rs`) runs the command on this computer with the profile folders in the sandbox, as Windows OpenSSH would. File copies and the device list are simulated in `lib/`, with the real tools' field names. Blender, cargo and similar programs on the remote are small `.cmd` scripts that the cases write.

The "remote" is this computer. The shim refuses commands that would stop processes, restart or reconfigure it, and `lib/guard.mjs` keeps the agent's shell off your real devices. That guards against accidents; it is not a security boundary.

A run is `INVALID`, and left out of the score, when Claude Code hit a usage limit or the server didn't start. At a usage limit the runner stops; continue with `--resume`.

The agent's shell gets an empty home folder, and the guard keeps its file tools in the workspace. A command on the pretend remote can still read this computer's disks by absolute path.
