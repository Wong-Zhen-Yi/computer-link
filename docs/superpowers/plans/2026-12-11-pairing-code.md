# Pairing code: a second way to authenticate

## Goal

Let a computer on the same LAN pair with a host without either one having
Tailscale. The user reads a code off the host and types it on the viewer. The
result is the same saved pairing a Tailscale `LanPair` produces today, so
sessions, previews, file send, sync, clipboard and load use the existing LAN
paths.

**Out of scope:** connections over the internet, automatic discovery,
following a changed host address, and Tailscale-only requests (folder
browsing, power, phone panel, launch, display arrangement).

## How it works

1. On the host, `cl pair` asks the running host to open a pairing window. It
   prints an 8-digit code and the host's LAN addresses.
2. On the viewer, `cl pair 192.168.1.20` asks for the code.
3. The viewer connects over QUIC without verifying the certificate yet.
4. Both sides run SPAKE2 using the code, then exchange confirmation MACs over
   the SPAKE2 key **and** TLS exported keying material from this connection.
   Someone relaying between two TLS connections gets different material on
   each side, so confirmation fails.
5. The host issues a LAN key. The viewer saves it with the addresses and the
   certificate it saw on this connection.

Limits: the window lasts 2 minutes, allows 3 attempts and one exchange at a
time, and closes after success. The exchange has its own 10 s timeout. With
no window open, the host refuses before doing any SPAKE2 work.

## Decisions to check

- **A paired computer gets the same access as one paired over Tailscale.**
  That includes writing files to any folder the host user can write and
  stopping processes. Limited access is a separate feature.
- **Pairing is one way.** A can control B. For both directions, pair twice.
- **New dependency:** the RustCrypto `spake2` crate. As far as I know it has
  had no independent audit. Check its current state before adding it. Don't
  replace it with a hash of the code: a short code could then be guessed
  offline.
- **Windows opens only through the local control channel**, never through a
  network request.

## Tasks

Each task ends with `cargo fmt && cargo clippy --release --all-targets` and
`cargo test --release`, then a commit. Write the failing tests first.

### 1. Keys that don't depend on Tailscale (`src/lan/saved.rs`)

Without this, the host deletes code-paired keys as soon as it sees Tailscale.

- Add `by_code: bool` (`#[serde(default)]`) to `DeviceKeys`.
- Add `HostKeys::issue_by_code(device)`, `list()` and `remove(device)`.
- `adopt` and `revoke_departed` keep `by_code` entries.
- `issue` (Tailscale) never merges into a `by_code` entry with the same name.
- `remember_host` on the viewer must not replace a pairing for a *different*
  certificate just because the names match.

Tests: a code entry survives a user change and a revocation pass; a same-named
tailnet device gets its own entry; `remove` invalidates the key.

### 2. The exchange (new `src/lan/pairing.rs`)

- `Window`: code, expiry, attempts left, in-progress flag.
- Host and viewer SPAKE2 steps and confirmation MACs as plain functions with
  no networking. Compare MACs in constant time. Zeroize the code and keys.

Tests: matching codes agree; wrong code fails; different TLS material fails;
expired, used-up and busy windows refuse.

### 3. Wire protocol (`src/proto.rs`, `src/net.rs`)

- Append `Request::CodePair { message }` and `Reply::CodePair { message }` /
  `Reply::Paired { .. }`. Append only: postcard encodes variants by index.
  `proto::VERSION` stays the same.
- Add a client endpoint used only for pairing that accepts any certificate,
  and returns the certificate seen. Normal LAN connections keep pinning.

Tests: round trips, and existing variant tags unchanged.

### 4. Host side (`src/host/mod.rs`, `src/hosting/`)

- Handle `CodePair` only for `Source::Lan`, counting failures in
  `redeem_limit`.
- Add control operations to open a window, list paired computers and remove
  one. This touches `control.rs` and the Linux, Windows and macOS servers.
- Removal goes through the running host, which holds the keys in memory, and
  ends that computer's live session.
- Report the OS host name when the host has never had a Tailscale name.
- Don't run the route exchange (`routes::exchange`) for code-paired devices,
  so one can't change settings for a same-named tailnet computer.
- Reword the "computers paired before" and "pair over Tailscale" messages.

Test: an in-process host and viewer pair, then `LanProbe` succeeds; after
removal it is refused.

### 5. Command line (`src/lib.rs`, `src/client.rs`, `src/peer.rs`)

- `cl pair` (host), `cl pair <address>` (viewer), `cl pair list`,
  `cl pair remove <name>`.
- Read the code from a prompt, not an argument, so it stays out of shell
  history and the process list.
- A saved host with no Tailscale address always uses the LAN. Today the
  default route is `tailscale`, so `cl connect` would fail.
- `locate` accepts the saved LAN address as well as the name.

Tests: route selection with no tailnet; the new subcommands in
`tests/linux_cli.rs`.

### 6. Launcher (`src/gui.rs`, new `src/gui/pairing.rs`)

Pairing needs no terminal. The dialogs live in `src/gui/pairing.rs` and use
the existing `widgets` and `theme`.

**On the host: show a code.** In **Settings → This computer**, the host card
gets **Pair a computer…**.

```text
┌ Pair a computer ───────────────────────── ✕ ┐
│ On the other computer, choose               │
│ "Pair with a code" and enter:               │
│                                             │
│   Address   192.168.1.20            [Copy]  │
│   Code      4821 7306                       │
│                                             │
│ Expires in 1:42                             │
│ A paired computer can control this one and  │
│ read and write your files.                  │
│                                   [Cancel]  │
└─────────────────────────────────────────────┘
```

- It ends as **Paired with _name_** and **Done**, or as expired or too many
  wrong codes, with **New code**.
- Closing the dialog closes the pairing window on the host.
- With hosting stopped, the button reads **Start hosting to pair** and is
  disabled. With several LAN addresses, list all of them.

**On the viewer: enter the code.** **Pair with a code…** appears under
**Not listed?** on the Computers page, in **Settings → Network**, and beside
**Connect Tailscale** when the list is empty.

```text
┌ Pair with a code ──────────────────────── ✕ ┐
│ Address   [ 192.168.1.20                  ] │
│ Code      [ 4821 7306                     ] │
│                                             │
│ Wrong code. Check it and try again.         │
│                          [Cancel]  [Pair]   │
└─────────────────────────────────────────────┘
```

- **Pair** is enabled once both fields are valid. Enter submits.
- The exchange runs off the UI thread and shows **Pairing…**.
- Errors say what to do: no answer (check the address and firewall), no
  window open (choose **Pair a computer** on the host), wrong code, expired,
  or a host too old to pair.
- On success the dialog closes, the list refreshes and the computer is
  selected.

**Managing pairings.**

- Host: **Settings → This computer** lists **Paired by code**, each with
  **Remove**, which asks first and says it ends that computer's session.
- Viewer: the selected computer's panel gets **Forget pairing**.

**Existing screens without Tailscale.**

- A code-paired computer is a normal tile marked **Local network only**, with
  Tailscale-only controls hidden.
- With code pairings and no Tailscale, the header chip is neutral rather than
  an error, and the host card doesn't say **Waiting for Tailscale**.

This adds to earlier tasks: the control channel also reports the window's
state (open, paired, expired, locked) and can cancel it (task 4), and
`lan::saved` gets `forget_host` (task 1).

Tests, in the style of the existing launcher tests: **Pair** stays disabled on
bad input; each result shows its message; Tailscale-only controls are absent
for a code-paired computer. Then run the two-computer check below from the
launcher alone, and look at both dialogs at a narrow window width.

### 7. Setup and docs

- `cl config` lets you skip Tailscale and still adds the LAN firewall rule and
  background hosting.
- Update `README.md` ("Without Tailscale"), `docs/design.md` (code table and
  connection design) and the LAN credential rule in `CLAUDE.md`.

## Manual check

On two computers with Tailscale stopped: pair, connect, send a file, sync a
folder, restart the host and reconnect, then remove the pairing and confirm
the connection is refused. Ask before restarting an installed host, since that
ends live sessions. Say so if Windows or macOS go untested.

## Order

Tasks 1 to 5 give a working command-line feature and can be one PR. Tasks 6
and 7 follow in a second, with the README and design updates for the CLI
included in the first.
