# Remove jobs and agent remote work

Take out what #69 and #71 added, by reverting both. Checked on `cafbf28` with
`git merge-tree`: both reverts apply without conflicts, and the result differs
from `34029f0` (before #69) only by the phone redesign (#70).

## Goes

| Feature | Code |
| --- | --- |
| Jobs: `cl job`, the `start_job` family of MCP tools, the launcher's **Jobs…** window | `src/jobs.rs`, `src/jobs/`, `src/mcp/jobs.rs`, `src/gui/jobs.rs` |
| Port forwarding: `cl forward`, `start_forward`, `list_forwards`, `stop_forward` | `src/forward.rs`, `src/mcp/forward.rs` |
| MCP `power_device` | `src/mcp/power.rs` |
| `agent-policy.json` and the `confirm` arguments | `src/mcp/policy.rs` |
| `capabilities` in `list_devices` and `cl devices --json` | `src/capabilities.rs`, `proto::HostCapabilities` |

The reverts also remove their tests, `docs/agent-environments.md` and their
parts of `README.md`, `docs/design.md`, `GLOSSARY.md` and
`agent-harness/COMPUTER_LINK.md`.

## Stays

- Desktop sessions, including the phone and tablet desktop.
- `send_files`, `get_files`, `sync_folder`, `run_command`, `launch_app`,
  `cl run`, the `cl mcp` log and `cl devices --json` (#66 and earlier).
- Power controls: `cl power`, the **Power…** dialog and the phone panel.

## Steps

1. Look for `jobs` and `agent-policy.json` in Computer Link's data directory on
   each computer. Stop running jobs with `cl job stop` while it still exists.
   The Linux dev computer had neither on 2026-12-11.
2. `git revert -m 1 cafbf28`, then `git revert 865968b`.
3. In `proto::write_probe_reply`, write `false` after `choose_monitor`, with a
   comment that the slot is the retired capabilities. Hosts built between #69
   and this change send a value there, so a later extension must not read that
   slot as its own.
4. Run `cargo fmt --check`, `cargo clippy --release --all-targets` and
   `cargo test --release`.
5. Check that `cl --help` has no `job` or `forward`, that `cl mcp` lists none of
   the removed tools, and that the launcher has no **Jobs…** button.
6. Build on Windows and macOS, or say that it wasn't done.
7. Open a pull request. Don't restart the installed host: it moves to the new
   build once nobody is connected.

## Consequences

- With the policy gone, nothing limits which folders agents use or asks them to
  confirm a deleting sync. That was also true before #69.
- Job output and results already on other computers stay in `jobs` in their data
  directories until deleted by hand.
