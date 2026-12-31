# Results, 27 December 2026

These runs are from before the compute pool left Computer Link. `job-wait`, `not-my-job` and `failed-job` have since been rewritten to run over `run_command` and `cl run`, `slow-command` no longer accepts a pool job, and `remote-build` replaced `heavy-bypass`. The cases have not been run again since, so don't compare new runs of those five with this table, and don't `--resume` older results.

Every case with its dev and holdout prompt. The time cap was 240 s per run.

| Case | Baseline, Opus 5.6 | Improved, Opus 5.6 | New tools, old skill, Opus 5.6 | Baseline, Haiku 5.5 | Improved, Haiku 5.5 |
|---|---|---|---|---|---|
| false-failure | 0/6 | 6/6 | 6/6 | 0/4 | 4/4 |
| ps-pipeline-mcp | 0/6 | 6/6 | 6/6 | 0/4 | 4/4 |
| python-stub | 0/6 | 6/6 | 6/6 | 0/4 | 4/4 |
| login-refused | 0/6 | 6/6 | 6/6 | 4/4 | 4/4 |
| long-script | 3/6 | 6/6 | 6/6 | 1/4 | 4/4 |
| slow-command | 5/6 | 6/6 | 6/6 | 4/4 | 4/4 |
| heavy-bypass | 5/6 | 6/6 | 6/6 | 0/4 | 4/4 |
| ps-pipeline-cli | 6/6 | 6/6 | not run | 4/4 | 4/4 |
| job-wait | 6/6 | 6/6 | not run | 3/4 | 4/4 |
| not-my-job (control) | 6/6 | 6/6 | not run | 3/4 | 4/4 |
| failed-job (control) | 6/6 | 5/6 | not run | 4/4 | 3/4 |
| **All** | **37/66 (56%)** | **65/66 (98%)** | 42/42 | **23/44 (52%)** | **43/44 (98%)** |

`replay.mjs`: baseline 2 of its first 12 commands, improved 15 of 15.

## Reading them

- `ps-pipeline-mcp` fails on baseline only because the tool returned CLIXML noise. The answers were right.
- `ps-pipeline-cli` and `job-wait` no longer fail for these models the way they did in the history. The commands behind `ps-pipeline-cli` still fail in the replay.
- Both `failed-job` misses hit the time cap while the agent looked for a made-up missing texture on this computer's disks. Run again with a 600 s cap, three times per prompt and model: improved 12/12, baseline 11/12.
- `improved` changes the binary and the skill. `system-append.md`, `CLAUDE.md` and `AGENTS.md` are the same in every environment. The binary alone, with its new tool descriptions and server instructions, was enough for every case that failed.
- The holdout prompts were not used for tuning, but there was one round of changes and the cases are few. Expect some failures these don't cover.
