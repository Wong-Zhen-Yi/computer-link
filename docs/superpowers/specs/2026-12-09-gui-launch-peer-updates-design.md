# GUI launch and peer update reliability

## Goal

1. Let agents launch GUI apps on another computer without Windows SSH session tricks when Computer Link is hosting, with an SSH interactive trampoline as fallback.
2. Keep owned Tailscale peers on the same upstream Computer Link commit by fixing auto-propagate so transient update failures retry instead of giving up.

## Out of scope

- On-demand `cl update --device` / MCP update tool (deferred)
- General remote shell over QUIC
- Changing update source selection (still each host’s configured upstream)

## Architecture

### Peer update reliability

`host::propagate_updates` already probes peers and sends `Request::Update`. Today `probe_and_update_peer` returns `PeerUpdateResult::Done` even when `request_update` fails, so `PeerUpdateTracker` marks the peer finished for that upstream and will not retry until the upstream commit changes. That matches the observed stuck peers and “another copy is updating” warnings.

Changes:

- On `request_update` error, return `ProbeFailed` so the existing 5-minute backoff retries the peer.
- On success (`Installed` / `Current` / `RestartPending`), keep `Done`.
- In `install_for_host`, wait for `update.lock` (same `wait_for_lock` budget used elsewhere) instead of failing immediately with “another copy is updating”, so concurrent self-update and peer requests serialize instead of fail-and-abandon.

### GUI launch

Append wire variants (postcard index order preserved for existing tags):

- `Request::Launch { program: String, args: Vec<String> }` — Tailscale only, same owner check as `Update` / `StopProcess`.
- `Reply::Launched` — process was started; no wait for exit.

Host behavior:

- Resolve `program` as an absolute path, or via PATH when it has no separator.
- Spawn detached in the host process environment (already the interactive desktop session on Windows/Linux/macOS hosting).
- Refuse empty program, NUL bytes, and overly long argument lists.
- Do not invoke a shell for the host path.

Client / MCP:

- New MCP tool `launch_app` (`device`, `program`, optional `args`, optional `port`).
- Prefer hosting: probe the device’s Computer Link port; if hosting and reachable, send `Request::Launch`.
- Fallback: SSH. On Windows, run an interactive-session trampoline (scheduled task `/IT` or equivalent). On Linux/macOS, `nohup`/`open`-style detached start over SSH.

`run_command` (Windows only enhancement):

- When the remote OS is Windows and the command looks like a GUI start (`Start-Process`, `cmd /c start`, or a `.exe` path without an explicit wait), wrap it in the same interactive trampoline before SSH so agents that keep using `run_command` still land on the desktop.

## Security

- Launch and update remain Tailscale same-owner only (no LAN Launch variant in v1).
- Host Launch takes program + argv only (no shell string).
- SSH fallback inherits existing SSH trust; trampoline does not weaken host-key or BatchMode requirements.

## Docs and tests

- Update `docs/design.md` (Updating another computer; MCP tools) and README MCP table.
- Unit tests: peer tracker Done-vs-Failed behavior via `probe_and_update_peer` outcome mapping (or tracker helpers); protocol round-trip for `Launch` / `Launched`; Windows trampoline command shaping; Launch argument validation.
