//! Messages exchanged between client and host over QUIC.
//!
//! Streams, all opened per connection:
//! - control (bidirectional, client opens): `Hello` then `Reply`, then
//!   `ClientControl` messages. An optional `HostControl` offer and client
//!   opt-in can switch this stream to bidirectional clipboard text.
//! - video (unidirectional, host opens): `VideoHeader` + H.264 access unit,
//!   repeated.
//! - cursor (unidirectional, host opens right after video, only when the viewer
//!   set `Viewer::cursor` and the host can read its pointer): `Cursor`
//!   messages. The host then leaves its pointer out of the video unless the
//!   viewer sends `Input::DrawPointer`.
//! - input (unidirectional, client opens): `Input` messages.
//! - files (bidirectional, client opens one per file): `Upload`, the file's
//!   bytes, then `UploadReply` from the host (with a `FileDigest` extension on
//!   `Saved`). A sender that may resume appends `UploadResume` and waits for
//!   `UploadReply::Resume` first. A compression flag can follow the resume
//!   extension, or a sync put/get request. The host echoes the flag on `Resume`
//!   to select framed DEFLATE.
//! - preview (the control stream of a `Preview` or `LanPreview` connection):
//!   after `Reply::Preview`, a JPEG of the host's screen about once a second.
//! - load (the control stream of a `Load` or `LanLoad` connection): after
//!   `Reply::Load`, a `HostLoad` about every two seconds, with an optional
//!   `HostHardware` extension for memory, disks, network, power and per-GPU
//!   detail, then an optional `HostActivity` extension listing busy processes.
//! - sync (bidirectional, client opens one per operation, on a `Sync` or
//!   `LanSync` connection): a `SyncOp`, then what that operation describes.
//!
//! Some messages carry an optional extension after their postcard body, inside
//! the same length-prefixed frame (`write_msg_with`), exposed through paired
//! typed codecs (`write_session_hello` / `read_hello`, `write_accepted_reply` /
//! `read_accepted_reply`, `write_files_reply` / `read_files_reply`,
//! `write_folders_reply` / `read_folders_reply`, `write_upload_header` /
//! `read_upload_header`, `write_resume_reply` / `read_resume_reply`,
//! `write_sync_op` / `read_sync_op`, `write_probe_hello` / `write_probe_reply` /
//! `read_probe_reply`). Older peers stop reading at the end of the message they
//! know, and newer readers default absent trailing slots.
//! The `Hello` of a probe carries `Viewer` then `RouteNote`, and the probe's
//! `Reply::Info` carries `HostBuild`, `RouteNote`, an optional remote update
//! capability flag (false when missing), then `HostDisplays`, then a
//! retired virtual-display flag (always false), then a Choose Monitor
//! topology capability flag (false when missing). `Reply::Accepted` carries `FileFeatures`, then
//! `InputFeatures`, then `MediaFeatures`, then `GamepadFeatures`. A desktop session's `Hello` carries
//! `Viewer`, an empty `RouteNote`, then `MediaFeatures`, then empty `Stages`
//! and `TelemetryDetails` slots, then `LinkHint`, then `DisplayChoice`, then microphone support. A forwarded
//! performance sample's `Hello` carries empty ones of the first three, then the
//! sample's `Stages` (`HelloExtensions`).
//!
//! Audio travels as QUIC datagrams: an 8-byte timestamp followed by one Opus
//! packet.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use winit::keyboard::KeyCode;

use crate::profile::Profile;

/// Desktop protocol version. New requests use appended variants.
pub const VERSION: u32 = 2;
pub const ALPN: &[u8] = b"ord/1";
pub const DEFAULT_PORT: u16 = 47820;
/// The QUIC close code a host ends a desktop session with when another viewer
/// takes the desktop over or disconnects it. The close reason names that viewer.
pub const TAKEN_OVER: u32 = 2;
pub(crate) const MAX_MESSAGE: usize = 64 * 1024;
/// Generous upper bound for one encoded video or preview frame.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub request: Request,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Ask whether the host is running and free, then disconnect.
    Probe,
    Session {
        profile: Profile,
    },
    /// Retired media-library request. Kept so later variants keep their wire tags.
    Library(Retired),
    /// Replaced by `LanPair`. Kept so later variants keep their wire tags.
    EthernetPair,
    /// Redeems a `LanPair` ticket, or a saved LAN key (`LanAccess`), on the
    /// direct LAN connection.
    LanSession {
        profile: Profile,
        ticket: LanTicket,
    },
    /// Asks, over Tailscale, for a ticket to start a session on the LAN.
    LanPair,
    /// Opens a connection for sending files to the host (see `Upload`),
    /// saved in the host's received-files folder.
    Files,
    /// Like `Files`, saving into `folder` on the host when it is set. A
    /// relative folder or one starting with `~` is under the host's home.
    FilesTo {
        folder: Option<String>,
    },
    /// Redeems a `LanPair` ticket or a saved LAN key on the direct LAN
    /// connection to send files, like `FilesTo`.
    LanFiles {
        ticket: LanTicket,
        folder: Option<String>,
    },
    /// Lists the folders in `path` on the host (its home when unset), for
    /// choosing where sent files go.
    Folders {
        path: Option<String>,
    },
    /// Reserved so older viewers receive a refusal for the retired phone-link request.
    RetiredPhoneLink,
    Power(Power),
    /// Opens a connection for mirroring a folder to or from the host (see
    /// `SyncOp`). The folder is `subfolder` inside `folder`: `folder` must
    /// exist (the received-files folder when unset; `~` and relative paths
    /// start at the host's home), and `subfolder` is created by the first
    /// write when it is missing. Answered with `Reply::Files`, naming the
    /// whole folder.
    Sync {
        folder: Option<String>,
        subfolder: Option<String>,
    },
    /// Redeems a `LanPair` ticket or a saved LAN key on the direct LAN
    /// connection to sync a folder, like `Sync`.
    LanSync {
        ticket: LanTicket,
        folder: Option<String>,
        subfolder: Option<String>,
    },
    /// Like `Probe`, on a direct LAN connection, with a saved LAN key.
    LanProbe {
        key: LanTicket,
    },
    /// Opens a view-only preview of the host's screen. The host answers
    /// `Reply::Preview`, then sends a picture on the control stream about
    /// once a second until the viewer closes the connection: a little-endian
    /// `u32` length and that many bytes of JPEG, or a length of 0 when the
    /// screen hasn't changed. Screens wider than `max_width` are scaled down.
    Preview {
        max_width: u32,
    },
    /// Redeems a `LanPair` ticket or a saved LAN key on the direct LAN
    /// connection to open a preview, like `Preview`.
    LanPreview {
        ticket: LanTicket,
        max_width: u32,
    },
    /// Sends one performance sample over Tailscale to a configured master.
    Performance {
        build: String,
        sample: crate::performance::Sample,
    },
    /// Watches the host's hardware. The host answers `Reply::Load`, then sends
    /// a `HostLoad` (with a `HostHardware` extension) on the control stream
    /// about every two seconds until the viewer closes the connection.
    Load,
    /// Redeems a `LanPair` ticket or a saved LAN key on the direct LAN
    /// connection to watch the host's load, like `Load`.
    LanLoad {
        ticket: LanTicket,
    },
    /// Runs the host's own updater. Accepted only over Tailscale.
    Update,
    /// Retired linked-app request. Kept to reserve its wire tag; hosts refuse it.
    RetiredLinked {
        app: String,
    },
    /// Pushes plain-text clipboard contents from another device of the same user.
    Clipboard {
        text: String,
    },
    /// Like `Clipboard`, over a direct LAN connection with a saved LAN key.
    LanClipboard {
        ticket: LanTicket,
        text: String,
    },
    /// Asks the host to stop hosting. Accepted only over Tailscale.
    StopHosting,
    /// Ends the desktop session running on the host, if any, without starting
    /// one. The viewer is closed with `TAKEN_OVER`, so it doesn't reconnect.
    /// Accepted only over Tailscale.
    EndSession,
    /// Asks the host to stop a process from the hardware Activity list.
    /// `name` must still match, so a reused pid is refused.
    StopProcess {
        pid: u32,
        name: String,
    },
    /// Like `StopProcess`, on a direct LAN connection with a saved LAN key.
    LanStopProcess {
        ticket: LanTicket,
        pid: u32,
        name: String,
    },
    /// Starts a program on the host's interactive desktop. `program` is an
    /// absolute path, or a PATH lookup when it has no directory separator.
    /// Accepted only over Tailscale. Does not wait for the process to exit.
    Launch {
        program: String,
        args: Vec<String>,
    },
    /// Retired virtual-display request. Kept to reserve its wire tag; hosts refuse it.
    RetiredVirtualDisplay(Retired),
    /// Arrange Windows display topology (Choose Monitor). Accepted only over Tailscale.
    Displays(crate::display_topology::DisplayCommand),
    /// Asks for the coding agents connected through the host's `cl mcp` and
    /// the newest calls they made. Answered with `Reply::AgentActivity`.
    /// Accepted only over Tailscale.
    AgentActivity,
    /// Sets one fan's speed or mode on the host, or all controllable fans when
    /// `id` is `None`. Answered with `Reply::FanSet`.
    SetFan {
        id: Option<String>,
        target: FanTarget,
    },
    /// Like `SetFan`, on a direct LAN connection with a saved LAN key.
    LanSetFan {
        ticket: LanTicket,
        id: Option<String>,
        target: FanTarget,
    },
    /// Opens an interactive shell PTY on the host over this control stream.
    /// Answered with `Reply::Terminal`, after which client and host exchange
    /// framed `TerminalClientMsg` / `TerminalHostMsg` messages on the stream.
    /// Accepted only over Tailscale.
    Terminal {
        cols: u16,
        rows: u16,
    },
    /// Like `Terminal`, on a direct LAN connection with a saved LAN key.
    LanTerminal {
        ticket: LanTicket,
        cols: u16,
        rows: u16,
    },
    /// Read-only, authenticated Tailscale update status.
    UpdateHealth,
    /// Retired pool load-guard request (moved to Render Link). Kept to reserve its wire tag.
    RetiredPoolGuard,
    /// Lets a coding agent use one app at a time on the host, through Freefall.
    /// After `Reply::ComputerUse`, the stream carries the calls and answers of
    /// `computer_use::serve`. The host runs only apps its user allowed there.
    /// Accepted only over Tailscale.
    ComputerUse,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Info(HostInfo),
    Accepted(Session),
    Refused(String),
    /// See `Request::Library`.
    Library(Retired),
    /// Replaced by `LanPair`. Kept so later variants keep their wire tags.
    EthernetPair(EthernetPair),
    LanPair(LanPair),
    /// Accepts a `Files` connection: the host's name and where files are saved.
    Files {
        host: String,
        folder: String,
    },
    Folders(FolderList),
    /// Retired phone-link reply. Kept to reserve its wire tag.
    RetiredPhoneLink(Option<String>),
    PowerAccepted,
    /// Accepts a `Preview`: frames follow on the same stream.
    Preview,
    PerformanceSaved,
    /// Accepts a `Load`: `HostLoad` messages follow on the same stream.
    Load,
    /// The installed commit, or `None` when no build was needed. A trailing
    /// true flag means the installed program is waiting for the host to restart.
    Updated(Option<String>),
    /// Retired linked-app reply. Kept to reserve its wire tag.
    RetiredLinked,
    /// Accepts a `Clipboard` or `LanClipboard` push.
    Clipboard,
    /// Accepts a `StopHosting` request.
    HostingAccepted,
    /// Answers `EndSession`: true when a session was running and was ended.
    SessionEnded(bool),
    /// The process from `StopProcess` was asked to exit.
    ProcessStopped,
    /// The process from `Launch` was started.
    Launched,
    /// Retired virtual-display reply. Kept to reserve its wire tag.
    RetiredVirtualDisplay(Retired),
    /// Answers `Request::Displays` with the host's Choose Monitor topology state.
    DisplayState(crate::display_topology::DisplayState),
    /// Answers `Request::AgentActivity`.
    AgentActivity(AgentActivity),
    /// Answers `Request::SetFan` or `Request::LanSetFan` with refreshed fan states.
    FanSet(HostFans),
    /// Accepts a `Terminal` or `LanTerminal` request: framed terminal messages
    /// follow on the same bidirectional control stream.
    Terminal,
    UpdateHealth(crate::update::Health),
    /// Retired pool load-guard reply (moved to Render Link). Kept to reserve its wire tag.
    RetiredPoolGuard(String),
    /// Accepts a `ComputerUse` request.
    ComputerUse,
}

/// Client-to-host messages sent on a `Terminal` / `LanTerminal` stream after
/// `Reply::Terminal`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalClientMsg {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// Host-to-client messages sent on a `Terminal` / `LanTerminal` stream after
/// `Reply::Terminal`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalHostMsg {
    Output(Vec<u8>),
    Exited(Option<u32>),
}

/// The coding agents using `cl mcp` on one computer and what they asked it
/// to do, read from that computer's `mcp-commands.jsonl`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentActivity {
    /// Agent processes still running, newest first.
    pub sessions: Vec<AgentSession>,
    /// The newest tool calls, newest first.
    pub calls: Vec<AgentCall>,
}

/// One running `cl mcp` process and the agent that started it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSession {
    /// The agent's name and version from its `initialize`, such as `codex 0.88`.
    pub client: String,
    pub pid: u32,
    /// Unix milliseconds on the agent's computer.
    pub started_ms: u64,
}

/// One tool call an agent made.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCall {
    /// Unix milliseconds on the agent's computer.
    pub at_ms: u64,
    pub client: String,
    pub tool: String,
    /// The `device` argument: the computer the call acts on. Empty for tools
    /// such as `list_devices` that name none.
    pub device: String,
    /// The arguments as JSON, cut short when long.
    pub arguments: String,
    pub outcome: AgentOutcome,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentOutcome {
    /// No answer yet and the agent's `cl mcp` is still running.
    #[default]
    Running,
    Done {
        ms: u64,
    },
    Failed {
        ms: u64,
        exit_code: Option<i64>,
        error: String,
    },
    /// The `cl mcp` process ended without answering.
    NoAnswer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Power {
    Sleep,
    Shutdown,
    Wake { mac: [u8; 6] },
    Restart,
}

/// One folder on the host and the folders inside it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderList {
    /// The folder, as an absolute path on the host.
    pub path: String,
    pub parent: Option<String>,
    /// Names of the folders inside, sorted. Cut short in very large folders.
    pub folders: Vec<String>,
    /// The host's home, Downloads, received-files folder, and mounted drives,
    /// as shortcuts.
    pub places: Vec<String>,
}

/// One file inside a listed host folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFile {
    pub name: String,
    pub bytes: u64,
}

/// Extension appended to `Reply::Folders`: the files inside the listed folder.
/// Older hosts send none, and older viewers ignore it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderFiles {
    pub files: Vec<RemoteFile>,
}

/// Modification times in Unix seconds, in the order of the associated folder
/// and file lists. Zero means unknown; older hosts omit this extension.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FolderDates {
    pub folders: Vec<i64>,
    pub files: Vec<i64>,
}

/// A one-time LAN ticket or long-lived saved LAN key. Debug output is
/// redacted so logs never print the secret bytes.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, zeroize::Zeroize)]
pub struct LanTicket(pub [u8; 32]);

impl LanTicket {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for LanTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanTicket([redacted])")
    }
}

impl AsRef<[u8]> for LanTicket {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<[u8; 32]> for LanTicket {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EthernetPair {
    pub ip: Ipv4Addr,
    pub certificate: Vec<u8>,
    pub ticket: LanTicket,
}

/// The host's LAN addresses and certificate, and a single-use ticket.
#[derive(Debug, Serialize, Deserialize)]
pub struct LanPair {
    pub addresses: Vec<Ipv4Addr>,
    pub certificate: Vec<u8>,
    pub ticket: LanTicket,
}

/// The extension a host appends to `Reply::LanPair`: a key the viewer saves
/// to connect over the LAN later without Tailscale (`lan::saved`). The host
/// keeps its certificate across restarts, so the saved pairing stays valid.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LanAccess {
    /// `None` from older hosts, or when the host could not save a key.
    pub key: Option<LanTicket>,
    pub name: String,
    pub os: String,
}

/// The second extension a host appends to `Reply::LanPair` (after `LanAccess`):
/// which of its LAN addresses belong to wired Ethernet vs Wi-Fi adapters so
/// viewers prefer wired LAN over Wi-Fi even on a shared subnet. Older hosts
/// send none, which decodes as empty vectors.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanMedia {
    pub wired: Vec<Ipv4Addr>,
    pub wifi: Vec<Ipv4Addr>,
}

/// The extension a viewer appends to the `Hello` that starts a desktop
/// session. Older viewers send none, and older hosts ignore it.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct Viewer {
    /// The highest frame rate this viewer wants. The host captures at up to
    /// this rate when its encoder can (`media::session_fps`); 0 means the
    /// profile's rate.
    pub max_fps: u32,
    /// The viewer draws the host's pointer itself from `Cursor` shapes, so it
    /// moves without waiting for video. View-only viewers leave it unset.
    pub cursor: bool,
}

/// The host's pointer shape, on the cursor stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Cursor {
    /// A shape the host hasn't sent before on this connection, in straight
    /// RGBA, `width * height * 4` bytes. Every pixel transparent means the
    /// pointer is hidden.
    Shape {
        id: u64,
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        rgba: Vec<u8>,
    },
    /// Switches back to a shape sent earlier.
    Show { id: u64 },
}

/// The extension a host appends to `Reply::Info`: the git commit its build
/// came from, so viewers can show it and notice when two computers run
/// different versions. Older hosts send none.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct HostBuild {
    /// The full commit hash, or `None` for a build that doesn't know it.
    pub commit: Option<String>,
}

/// The second extension on a probe's `Hello` and on its `Reply::Info`: the
/// "Connect over" choice the sender holds for the other computer (`routes`).
/// Both sides keep the newer one. Older peers send none.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct RouteNote {
    pub choice: Option<crate::routes::Choice>,
}

/// How busy and how hot the host is, on a `Load` stream. Each reading is
/// `None` when the host can't measure it, such as the GPU on a computer
/// without a supported one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostLoad {
    /// Busy time across all cores since the last reading, in percent.
    pub cpu_percent: Option<u8>,
    /// The CPU package temperature, in degrees Celsius.
    pub cpu_celsius: Option<u8>,
    /// The busiest GPU's utilization, in percent.
    pub gpu_percent: Option<u8>,
    /// The hottest GPU's temperature, in degrees Celsius.
    pub gpu_celsius: Option<u8>,
}

/// The extension after each `HostLoad`: memory, disks, network, power and
/// per-GPU detail for the launcher's hardware dashboard. Older hosts omit it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostHardware {
    pub cpu_ghz: Option<f32>,
    pub load_1: Option<f32>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    pub gpus: Vec<HostGpu>,
    pub drives: Vec<HostDrive>,
    /// Bytes a second arriving on the host's physical adapters.
    pub net_down: Option<f64>,
    /// Bytes a second leaving on the host's physical adapters.
    pub net_up: Option<f64>,
    pub power_watts: Option<f64>,
    /// Short label under the power figure, such as `Whole PC · estimate`.
    pub power_note: String,
    /// What the power figure includes, for the tooltip.
    pub power_detail: String,
    pub fans: Vec<HostFan>,
    pub uptime_secs: Option<u64>,
}

/// The second extension after each `HostLoad`, following `HostHardware`:
/// processes using CPU or memory. Older viewers ignore it. Older hosts omit it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostActivity {
    pub processes: Vec<HostProcess>,
}

/// One process in [`HostActivity`].
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostProcess {
    pub pid: u32,
    pub name: String,
    /// Share of the whole computer's CPU. Absent until a second sample.
    pub cpu_percent: Option<u8>,
    pub memory: u64,
    /// This is the Computer Link process that measured the reading.
    pub own: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostGpu {
    pub name: String,
    pub percent: Option<u8>,
    pub celsius: Option<u8>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    pub watts: Option<f64>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostDrive {
    pub mount: String,
    pub disk: String,
    pub used: u64,
    pub total: u64,
    pub celsius: Option<u8>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostFan {
    pub label: String,
    pub rpm: u32,
}

/// The fourth extension after each `HostLoad`, following `HostFans`:
/// tenths-of-a-percent CPU shares (`0..=1000` for `0.0%..=100.0%`) aligned
/// with [`HostActivity::processes`]. Older viewers ignore it. Older hosts omit it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostActivityPrecision {
    pub cpu_tenths: Vec<Option<u16>>,
}

/// The fifth extension after each `HostLoad`, following `HostActivityPrecision`:
/// named active jobs registered on the host (e.g. offloaded renders, sweeps,
/// encodes, or builds). Older viewers ignore it. Older hosts omit it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostJobs {
    pub jobs: Vec<HostJob>,
}

/// One registered job in [`HostJobs`].
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostJob {
    pub pid: u32,
    pub name: String,
    pub kind: String,
    pub lane: String,
    pub elapsed_secs: u64,
}

/// The third extension after each `HostLoad`, following `HostActivity`:
/// detailed fan telemetry and control state. Older viewers ignore it. Older
/// hosts omit it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostFans {
    pub fans: Vec<HostFanControl>,
}

/// One fan in [`HostFans`], with optional speed-control metadata.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostFanControl {
    /// Stable host-local identifier, e.g. `hwmon:nct6775:0:pwm1`, `nvml:0:0`, `smc:0`.
    pub id: String,
    pub label: String,
    /// Current speed in RPM, when reported.
    pub rpm: Option<u32>,
    /// Current duty cycle or speed percentage (`0..=100`), when known.
    pub percent: Option<u8>,
    /// Target speed percentage (`0..=100`) when set manually, when known.
    pub target_percent: Option<u8>,
    /// Minimum controllable RPM, when known (e.g. macOS SMC).
    pub min_rpm: Option<u32>,
    /// Maximum controllable RPM, when known (e.g. macOS SMC).
    pub max_rpm: Option<u32>,
    pub mode: FanMode,
    /// Whether the host can change this fan's speed or mode.
    pub controllable: bool,
}

/// Current control mode of one fan.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanMode {
    #[default]
    Auto,
    Manual,
    Full,
}

/// Desired state sent by `Request::SetFan` / `Request::LanSetFan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanTarget {
    /// Return to automatic firmware/driver fan curve.
    Auto,
    /// Set manual speed percentage (`0..=100`).
    Percent(u8),
    /// Set full speed (`100%`).
    Full,
}

/// A placeholder for a removed message. It reads any payload an older peer
/// sends after the variant tag and writes none.
#[derive(Debug, Serialize, Deserialize)]
pub struct Retired;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub name: String,
    pub os: String,
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub host: HostInfo,
    pub profile: Profile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder: String,
    pub audio: bool,
}

/// Starts each file stream: a bidirectional stream the client opens on a
/// `Files` or desktop session connection. The client sends `bytes` of file
/// content, finishes the stream, and the host answers `UploadReply`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Upload {
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum UploadReply {
    /// Saved under this name, which differs when a file already had the name.
    Saved {
        name: String,
    },
    Failed(String),
    /// Answers an `Upload` with `UploadResume` before any bytes: send the
    /// file from `offset`, which is 0 unless an earlier attempt left part of it.
    Resume {
        offset: u64,
    },
}

/// The extension a host appends to `UploadReply::Saved` to confirm the
/// SHA-256 digest of the saved file at its destination. Older hosts omit it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigest {
    /// SHA-256 of the complete saved file on disk, when computed by the host.
    pub sha256: Option<[u8; 32]>,
}

/// The extension a host appends to `Reply::Files` and `Reply::Accepted` to
/// say which file-transfer features it supports.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct FileFeatures {
    /// The host keeps interrupted uploads and accepts `UploadResume`.
    pub resume: bool,
}

/// The second extension on `Reply::Files`, after `FileFeatures`: whether the
/// host accepts striped multi-path file uploads across simultaneous LAN and
/// Wi-Fi connections. Older hosts send none.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipathFeatures {
    /// The host accepts `UploadMultipath::Primary` and `UploadMultipath::Lane`
    /// streams on `Files`/`LanFiles` and `Sync`/`LanSync` connections.
    pub striped: bool,
}

/// Extension appended to `Upload` (as the 4th extension) or `SyncOp::Put` (as
/// the 2nd extension) for striped multi-path uploads across multiple
/// simultaneous connections (such as wired Ethernet + Wi-Fi).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadMultipath {
    /// Control stream that opens/reserves the part file, registers
    /// `transfer_id`, replies `UploadReply::Resume`, waits for the sender's
    /// commit byte once all lanes finish, hashes the assembled file, and
    /// replies `UploadReply::Saved` with `FileDigest`.
    Primary { transfer_id: [u8; 16] },
    /// Worker lane stream opened on any of the peer's connections, sending
    /// `(offset: u64, len: u32, payload)` blocks for `transfer_id` until a
    /// `len == 0` sentinel.
    Lane { transfer_id: [u8; 16] },
}

/// The second extension on `Reply::Accepted`, after `FileFeatures`: which
/// input features the host supports. Older hosts send none.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct InputFeatures {
    /// The host types `Input::Text`.
    pub text: bool,
}

/// The third extension on a desktop session's `Hello` (after `Viewer` and an
/// empty `RouteNote`) and on `Reply::Accepted` (after `InputFeatures`). The
/// viewer asks for `timings`, and the host answers whether it appends
/// `HostTimings` to every video frame header. Older peers send none.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct MediaFeatures {
    pub timings: bool,
}

/// The sixth extension on a desktop session's `Hello`, after `Stages` and
/// `TelemetryDetails`. The viewer says its own hop is Wi-Fi. Older viewers
/// send none, and the host also checks its own interface.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkHint {
    pub wireless: bool,
}

/// One monitor the host can capture, in the order it lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDisplay {
    pub index: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// The fourth extension on a probe's `Reply::Info`, after the remote-update
/// flag. Older hosts send none, which reads as no list.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDisplays {
    pub screens: Vec<HostDisplay>,
    /// The host can capture every screen as one picture (the X virtual screen).
    pub whole: bool,
}

/// The seventh extension on a desktop session's `Hello`, after `LinkHint`,
/// and on a preview `Hello` when the viewer has chosen a monitor. Older
/// viewers send none, and older hosts ignore it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayChoice {
    /// `None` keeps the host's current capture: the whole X screen, or the
    /// capture element's default monitor. `Some(index)` captures that screen
    /// from [`HostDisplays`].
    pub index: Option<u32>,
}

/// The fourth extension on `Reply::Accepted`, after `MediaFeatures`: whether
/// the host can emulate virtual game controllers for Game sessions and return
/// rumble feedback. Older hosts send none.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadFeatures {
    /// The host accepts `Input::Gamepad*` messages and creates virtual controllers.
    pub supported: bool,
    /// The host sends `GamepadRumble` messages on the gamepad-rumble stream (`framelink`).
    pub rumble: bool,
}

/// The extension a sender appends to `Upload` when the host supports resuming.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct UploadResume {
    /// Identifies this version of the file on the sender (its path, length and
    /// modification time), so a changed file never continues an old part.
    /// All zeros means the sender can't resume and only wants the handshake.
    pub key: [u8; 16],
}

/// Starts each stream on a sync connection. Paths are relative to the synced
/// folder, with `/` between names, and never contain `.` or `..`.
#[derive(Debug, Serialize, Deserialize)]
pub enum SyncOp {
    /// List everything under the folder, leaving out names that match
    /// `exclude` (`*` and `?` are wildcards). The host answers with
    /// `SyncListing` messages, ending with `Done` or `Failed`. A missing
    /// folder lists as empty.
    List { exclude: Vec<String> },
    /// Write a file, replacing what is at `path`. The host answers
    /// `UploadReply::Resume`, the client sends the bytes from that offset and
    /// finishes, and the host answers `Saved` or `Failed`.
    Put(SyncPut),
    /// Read a file the listing described, from `offset`. The host answers
    /// `UploadReply::Resume`, then the bytes from there, and finishes; or
    /// `Failed` when the file is gone or changed.
    Get {
        path: String,
        bytes: u64,
        modified: i64,
        offset: u64,
    },
    /// Create a folder and any missing folders above it. Answered `Saved` or
    /// `Failed`.
    MakeDir { path: String },
    /// Delete a file, or an empty folder when `dir` is set. Answered `Saved`
    /// or `Failed`.
    Delete { path: String, dir: bool },
    /// Inspect one file or folder under the synced root. Answered with a
    /// single-entry `SyncListing::Entries`, or `SyncListing::Failed`.
    Stat { path: String },
    /// Compute the SHA-256 digest of one file under the synced root. Answered
    /// with `UploadReply::Saved` carrying a `FileDigest` extension, or
    /// `UploadReply::Failed`.
    Hash { path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPut {
    pub path: String,
    pub bytes: u64,
    /// Modification time, in milliseconds since 1970, which the copy gets.
    pub modified: i64,
    /// Identifies this version of the file, as `UploadResume::key` does.
    pub key: [u8; 16],
}

/// Answers `SyncOp::List`.
#[derive(Debug, Serialize, Deserialize)]
pub enum SyncListing {
    /// Some of the entries, as many as fit in one message.
    Entries(Vec<SyncEntry>),
    /// The end of the listing. `incomplete` when some folders couldn't be
    /// read, so the listing must not be used to decide what to delete.
    Done {
        incomplete: bool,
    },
    Failed(String),
}

/// One file or folder in a `SyncOp::List` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEntry {
    pub path: String,
    /// Folders have no length or time.
    pub dir: bool,
    pub bytes: u64,
    /// Milliseconds since 1970.
    pub modified: i64,
}

/// Optional per-entry file identity stamps following `SyncListing::Entries`
/// (`write_msg_with`), in the same order as `entries` (all zeros for folders).
/// Older hosts omit this extension and older clients ignore it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SyncListingStamps {
    pub stamps: Vec<[u8; 16]>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientControl {
    RequestKeyframe,
    EnableClipboard,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum HostControl {
    ClipboardAvailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Standard Xbox 360 button bit positions used in [`GamepadState::buttons`].
pub mod gamepad_buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const SOUTH: u16 = 0x1000;
    pub const EAST: u16 = 0x2000;
    pub const WEST: u16 = 0x4000;
    pub const NORTH: u16 = 0x8000;
}

/// Snapshot of a standard Xbox-layout game controller.
///
/// Stick axes are signed 16-bit (`0` = center; right and up are positive).
/// Triggers are `0` (released) to `255` (fully pressed).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

/// Rumble motor strengths sent from the host to the viewer on the
/// gamepad-rumble stream (`framelink`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadRumble {
    pub id: u8,
    /// Low-frequency (heavy) motor, `0..=255`.
    pub large_motor: u8,
    /// High-frequency (light) motor, `0..=255`.
    pub small_motor: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Input {
    /// Pointer position as a fraction of the host screen, 0.0 to 1.0.
    MouseAbs {
        x: f32,
        y: f32,
    },
    /// Pointer movement in host pixels, used while the mouse is captured.
    MouseRel {
        dx: i32,
        dy: i32,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    /// Wheel movement in notches. Positive `dy` scrolls down, positive `dx` right.
    Scroll {
        dx: i32,
        dy: i32,
    },
    /// A physical key, so games and keyboard layouts behave like a local keyboard.
    Key {
        code: KeyCode,
        down: bool,
    },
    /// Release everything held, e.g. when the client window loses focus.
    ReleaseAll,
    /// Asks a host that sends `Cursor` shapes to draw its pointer into the
    /// video (while the viewer's mouse is captured and its own pointer is
    /// hidden) or to leave it out again. Never sent to other hosts.
    DrawPointer {
        on: bool,
    },
    /// Types text on the host, independent of its keyboard layout. Only sent
    /// to hosts whose `InputFeatures` allow it.
    Text {
        text: String,
    },
    /// Connects a virtual game controller in slot `id` (`0..4`). Only sent
    /// to hosts whose `GamepadFeatures::supported` is true.
    GamepadConnect {
        id: u8,
    },
    /// Disconnects the virtual game controller in slot `id`.
    GamepadDisconnect {
        id: u8,
    },
    /// Full state snapshot for the virtual game controller in slot `id`.
    GamepadState {
        id: u8,
        state: GamepadState,
    },
}

/// A complete H.264 access unit on the desktop video stream.
pub struct VideoFrame {
    /// Microseconds on the host's session clock when the frame left the encoder.
    pub timestamp_us: u64,
    pub keyframe: bool,
    pub data: bytes::Bytes,
    /// How long the frame spent on the host, sent only when both sides
    /// agreed on `MediaFeatures::timings`.
    pub host: Option<HostTimings>,
    /// On the viewer: how long the frame's bytes took to arrive once its
    /// header had, about the time it spent crossing the network.
    pub transfer: Duration,
}

/// A frame's host-side stage times, appended to its header when negotiated.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HostTimings {
    /// From screen capture until the encoder handed the frame over.
    /// `0` (`UNKNOWN_ENCODE_US`) marks a frame whose capture PTS did not match,
    /// keeping the 8-byte wire header intact without poisoning older viewers.
    pub encode_us: u32,
    /// From the encoder until the frame was handed to QUIC for transmission.
    pub queue_us: u32,
}

impl HostTimings {
    const SIZE: usize = 8;

    /// Wire sentinel for an unmatched capture PTS when `MediaFeatures::timings`
    /// is negotiated. Measured values are clamped to `>= 1` microsecond.
    pub const UNKNOWN_ENCODE_US: u32 = 0;

    /// Measured capture-to-encoder duration, or `None` when the host sent the
    /// unknown-PTS sentinel (`0`).
    pub fn encode_duration(self) -> Option<Duration> {
        (self.encode_us != Self::UNKNOWN_ENCODE_US)
            .then(|| Duration::from_micros(self.encode_us.into()))
    }

    pub fn queue_duration(self) -> Duration {
        Duration::from_micros(self.queue_us.into())
    }
}

impl VideoFrame {
    /// Reads the next frame. `timings` says whether the host agreed to append
    /// `HostTimings` to each header.
    pub async fn read(recv: &mut quinn::RecvStream, timings: bool) -> Result<Option<Self>> {
        use tokio::io::AsyncReadExt as _;
        let head_len = VideoHeader::SIZE + usize::from(timings) * HostTimings::SIZE;
        let mut head = [0u8; VideoHeader::SIZE + HostTimings::SIZE];
        match recv.read_exact(&mut head[..head_len]).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let header = VideoHeader::decode(&head[..VideoHeader::SIZE].try_into().unwrap());
        if header.len as usize > MAX_FRAME {
            bail!("video frame too large ({} bytes)", header.len);
        }
        let host = if timings {
            let b = &head[VideoHeader::SIZE..head_len];
            Some(HostTimings {
                encode_us: u32::from_le_bytes(b[0..4].try_into().unwrap()),
                queue_us: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            })
        } else {
            None
        };
        let started = Instant::now();
        let target = header.len as usize;
        // Read directly into uninitialized spare capacity instead of
        // zero-filling 50-250 KB per frame before overwriting every byte.
        let mut data = bytes::BytesMut::with_capacity(target);
        while data.len() < target {
            let remaining = target - data.len();
            let mut limited = recv.take(remaining as u64);
            let n = limited.read_buf(&mut data).await?;
            if n == 0 {
                return Err(quinn::ReadExactError::FinishedEarly(data.len()).into());
            }
        }
        Ok(Some(Self {
            timestamp_us: header.timestamp_us,
            keyframe: header.keyframe,
            data: data.freeze(),
            host,
            transfer: started.elapsed(),
        }))
    }

    #[cfg(test)]
    pub async fn write(self, timings: bool, send: &mut quinn::SendStream) -> Result<()> {
        self.write_prefixed(&[], timings, send).await
    }

    /// Writes `prefix`, the frame header, and the frame payload in a single
    /// chunked QUIC write so small headers are never split into separate packets.
    /// `timings` governs whether the 8-byte `HostTimings` suffix is emitted,
    /// matching `VideoFrame::read(..., timings)` even if `self.host` is `None`.
    pub async fn write_prefixed(
        self,
        prefix: &[u8],
        timings: bool,
        send: &mut quinn::SendStream,
    ) -> Result<()> {
        if self.data.len() > MAX_FRAME {
            bail!("video frame too large ({} bytes)", self.data.len());
        }
        let header = VideoHeader {
            len: self.data.len() as u32,
            timestamp_us: self.timestamp_us,
            keyframe: self.keyframe,
        };
        // Hand ownership of the payload to Quinn's send buffer. Writing a
        // borrowed slice would copy it while holding the connection lock.
        let mut head = Vec::with_capacity(
            prefix.len() + VideoHeader::SIZE + usize::from(timings) * HostTimings::SIZE,
        );
        head.extend_from_slice(prefix);
        head.extend_from_slice(&header.encode());
        if timings {
            let t = self.host.unwrap_or_default();
            head.extend_from_slice(&t.encode_us.to_le_bytes());
            head.extend_from_slice(&t.queue_us.to_le_bytes());
        }
        let mut chunks = [bytes::Bytes::from(head), self.data];
        send.write_all_chunks(&mut chunks).await?;
        Ok(())
    }
}

struct VideoHeader {
    len: u32,
    timestamp_us: u64,
    keyframe: bool,
}

impl VideoHeader {
    const SIZE: usize = 13;

    fn encode(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.len.to_le_bytes());
        b[4..12].copy_from_slice(&self.timestamp_us.to_le_bytes());
        b[12] = self.keyframe as u8;
        b
    }

    fn decode(b: &[u8; Self::SIZE]) -> Self {
        Self {
            len: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            timestamp_us: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            keyframe: b[12] & 1 != 0,
        }
    }
}

pub fn encode_audio(timestamp_us: u64, opus: &[u8]) -> bytes::Bytes {
    let mut b = Vec::with_capacity(8 + opus.len());
    b.extend_from_slice(&timestamp_us.to_le_bytes());
    b.extend_from_slice(opus);
    b.into()
}

pub fn decode_audio(b: &[u8]) -> Option<(u64, &[u8])> {
    let ts = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
    Some((ts, &b[8..]))
}

fn append_frame<T: Serialize>(buf: &mut Vec<u8>, msg: &T) -> Result<()> {
    let header_pos = buf.len();
    buf.extend_from_slice(&[0u8; 4]);
    let taken = std::mem::take(buf);
    let written = postcard::to_extend(msg, taken)?;
    *buf = written;
    let body_len = buf.len() - header_pos - 4;
    if body_len > MAX_MESSAGE {
        bail!("message too large ({body_len} bytes)");
    }
    buf[header_pos..header_pos + 4].copy_from_slice(&(body_len as u32).to_le_bytes());
    Ok(())
}

pub async fn write_msg<T: Serialize>(send: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let mut buf = Vec::with_capacity(64);
    append_frame(&mut buf, msg)?;
    send.write_all(&buf).await?;
    Ok(())
}

/// Writes several messages in one length-prefixed write, keeping the exact same
/// wire framing as repeated `write_msg` calls without per-message stream writes.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn write_msgs<T: Serialize>(send: &mut quinn::SendStream, msgs: &[T]) -> Result<()> {
    let mut buf = Vec::with_capacity(msgs.len() * 16);
    write_msgs_into(send, msgs, &mut buf).await
}

/// Same as [`write_msgs`], reusing `buf` across calls to avoid per-batch allocations.
pub async fn write_msgs_into<T: Serialize>(
    send: &mut quinn::SendStream,
    msgs: &[T],
    buf: &mut Vec<u8>,
) -> Result<()> {
    if msgs.is_empty() {
        return Ok(());
    }
    buf.clear();
    for msg in msgs {
        append_frame(buf, msg)?;
    }
    send.write_all(buf).await?;
    Ok(())
}

/// Writes `msg` with `ext` appended in the same frame. Older readers ignore `ext`.
pub async fn write_msg_with<T: Serialize, E: Serialize>(
    send: &mut quinn::SendStream,
    msg: &T,
    ext: &E,
) -> Result<()> {
    let mut buf = vec![0u8; 4];
    buf = postcard::to_extend(msg, buf)?;
    buf = postcard::to_extend(ext, buf)?;
    finish_and_write_frame(send, &mut buf).await
}

/// Writes `msg` with two trailing extensions (`ext1`, then `ext2`) in the same
/// frame. Older readers decode only the extensions they know about.
pub async fn write_msg_with2<T: Serialize, E1: Serialize, E2: Serialize>(
    send: &mut quinn::SendStream,
    msg: &T,
    ext1: &E1,
    ext2: &E2,
) -> Result<()> {
    let mut buf = vec![0u8; 4];
    buf = postcard::to_extend(msg, buf)?;
    buf = postcard::to_extend(ext1, buf)?;
    buf = postcard::to_extend(ext2, buf)?;
    finish_and_write_frame(send, &mut buf).await
}

/// Writes one load reading: `HostLoad`, then `HostHardware`, then `HostActivity`,
/// then `HostFans`, then `HostActivityPrecision`, then `HostJobs`.
pub async fn write_load(
    send: &mut quinn::SendStream,
    load: &HostLoad,
    hardware: &HostHardware,
    activity: &HostActivity,
    fans: &HostFans,
    activity_precision: &HostActivityPrecision,
    jobs: &HostJobs,
) -> Result<()> {
    let mut buf = vec![0u8; 4];
    buf = postcard::to_extend(load, buf)?;
    buf = postcard::to_extend(hardware, buf)?;
    buf = postcard::to_extend(activity, buf)?;
    buf = postcard::to_extend(fans, buf)?;
    buf = postcard::to_extend(activity_precision, buf)?;
    buf = postcard::to_extend(jobs, buf)?;
    finish_and_write_frame(send, &mut buf).await
}

async fn finish_and_write_frame(send: &mut quinn::SendStream, buf: &mut [u8]) -> Result<()> {
    let body_len = buf.len() - 4;
    if body_len > MAX_MESSAGE {
        bail!("message too large ({body_len} bytes)");
    }
    buf[..4].copy_from_slice(&(body_len as u32).to_le_bytes());
    send.write_all(buf).await?;
    Ok(())
}

/// Reads one load reading. Missing extensions, from older hosts, are empty.
pub async fn read_load(
    recv: &mut quinn::RecvStream,
) -> Result<
    Option<(
        HostLoad,
        HostHardware,
        HostActivity,
        HostFans,
        HostActivityPrecision,
        HostJobs,
    )>,
> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    Ok(Some(split_load(&body)?))
}

pub(crate) fn split_load(
    body: &[u8],
) -> Result<(
    HostLoad,
    HostHardware,
    HostActivity,
    HostFans,
    HostActivityPrecision,
    HostJobs,
)> {
    let (load, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (hardware, rest) = take_extension(rest);
    let (activity, rest) = take_extension(rest);
    let (fans, rest) = take_extension(rest);
    let (activity_precision, rest) = take_extension(rest);
    let (jobs, _) = take_extension(rest);
    Ok((load, hardware, activity, fans, activity_precision, jobs))
}

/// Reads one message. Returns `None` when the peer closed the stream cleanly.
pub async fn read_msg<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<Option<T>> {
    let mut body = Vec::new();
    read_msg_into(recv, &mut body).await
}

/// Reads one message reusing `buf`'s allocation across calls on hot streams
/// such as high-rate mouse and gamepad input.
pub async fn read_msg_into<T: DeserializeOwned>(
    recv: &mut quinn::RecvStream,
    buf: &mut Vec<u8>,
) -> Result<Option<T>> {
    if !read_frame_into(recv, buf).await? {
        return Ok(None);
    }
    Ok(Some(
        postcard::from_bytes(buf).context("malformed message")?,
    ))
}

/// Reads one message and the extension after it (see `write_msg_with`), or
/// the extension's default when an older peer sent none.
pub async fn read_msg_with<T: DeserializeOwned, E: DeserializeOwned + Default>(
    recv: &mut quinn::RecvStream,
) -> Result<Option<(T, E)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    Ok(Some(split_ext(&body)?))
}

/// Reads one message and two trailing extensions (see `write_msg_with2`),
/// defaulting any extension an older peer omitted.
pub async fn read_msg_with2<
    T: DeserializeOwned,
    E1: DeserializeOwned + Default,
    E2: DeserializeOwned + Default,
>(
    recv: &mut quinn::RecvStream,
) -> Result<Option<(T, E1, E2)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    Ok(Some(split_ext2(&body)?))
}

fn split_ext2<T, E1, E2>(body: &[u8]) -> Result<(T, E1, E2)>
where
    T: DeserializeOwned,
    E1: DeserializeOwned + Default,
    E2: DeserializeOwned + Default,
{
    let (msg, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (first, rest) = take_extension(rest);
    let (second, _) = take_extension(rest);
    Ok((msg, first, second))
}

#[cfg(test)]
fn split_ext3<T, E1, E2, E3>(body: &[u8]) -> Result<(T, E1, E2, E3)>
where
    T: DeserializeOwned,
    E1: DeserializeOwned + Default,
    E2: DeserializeOwned + Default,
    E3: DeserializeOwned + Default,
{
    let (msg, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (first, rest) = take_extension(rest);
    let (second, rest) = take_extension(rest);
    let (third, _) = take_extension(rest);
    Ok((msg, first, second, third))
}

#[cfg(test)]
fn split_ext4<T, E1, E2, E3, E4>(body: &[u8]) -> Result<(T, E1, E2, E3, E4)>
where
    T: DeserializeOwned,
    E1: DeserializeOwned + Default,
    E2: DeserializeOwned + Default,
    E3: DeserializeOwned + Default,
    E4: DeserializeOwned + Default,
{
    let (msg, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (first, rest) = take_extension(rest);
    let (second, rest) = take_extension(rest);
    let (third, rest) = take_extension(rest);
    let (fourth, _) = take_extension(rest);
    Ok((msg, first, second, third, fourth))
}

/// Writes a desktop session `Hello` with `Viewer`, `MediaFeatures`,
/// `LinkHint`, and `DisplayChoice` in their wire slots. `RouteNote`, `Stages`,
/// and `TelemetryDetails` stay empty between them so each extension keeps the
/// slot an older peer already reads.
pub async fn write_session_hello(
    send: &mut quinn::SendStream,
    request: Request,
    viewer: Viewer,
    media: MediaFeatures,
    link: LinkHint,
    display: DisplayChoice,
    microphone: bool,
) -> Result<()> {
    write_msg_with(
        send,
        &Hello {
            version: VERSION,
            request,
        },
        &(
            viewer,
            RouteNote::default(),
            media,
            crate::performance::Stages::default(),
            Option::<crate::performance::TelemetryDetails>::None,
            link,
            display,
            microphone,
        ),
    )
    .await
}

/// Decoded `Reply::Accepted` (or `Reply::Refused`) with its four extension slots.
pub(crate) struct AcceptedReply {
    pub reply: Reply,
    pub files: FileFeatures,
    pub input: InputFeatures,
    pub media: MediaFeatures,
    pub gamepad: GamepadFeatures,
}

/// Writes a desktop session `Reply::Accepted` and its four capability extensions.
pub async fn write_accepted_reply(
    send: &mut quinn::SendStream,
    session: Session,
    files: FileFeatures,
    input: InputFeatures,
    media: MediaFeatures,
    gamepad: GamepadFeatures,
) -> Result<()> {
    write_msg_with(
        send,
        &Reply::Accepted(session),
        &(files, input, media, gamepad),
    )
    .await
}

/// Reads a desktop session reply and its four capability extensions.
pub(crate) async fn read_accepted_reply(
    recv: &mut quinn::RecvStream,
) -> Result<Option<AcceptedReply>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (reply, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (files, rest) = take_extension(rest);
    let (input, rest) = take_extension(rest);
    let (media, rest) = take_extension(rest);
    let (gamepad, _) = take_extension(rest);
    Ok(Some(AcceptedReply {
        reply,
        files,
        input,
        media,
        gamepad,
    }))
}

/// Decoded `Reply::Files` (or `Reply::Refused`) with its file and multipath extensions.
pub(crate) struct FilesReply {
    pub reply: Reply,
    pub files: FileFeatures,
    pub multipath: MultipathFeatures,
}

/// Writes `Reply::Files` with its `FileFeatures` and `MultipathFeatures` extensions.
pub async fn write_files_reply(
    send: &mut quinn::SendStream,
    host: String,
    folder: String,
    files: FileFeatures,
    multipath: MultipathFeatures,
) -> Result<()> {
    write_msg_with(send, &Reply::Files { host, folder }, &(files, multipath)).await
}

/// Reads `Reply::Files` with its `FileFeatures` and `MultipathFeatures` extensions.
pub(crate) async fn read_files_reply(recv: &mut quinn::RecvStream) -> Result<Option<FilesReply>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (reply, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (files, rest) = take_extension(rest);
    let (multipath, _) = take_extension(rest);
    Ok(Some(FilesReply {
        reply,
        files,
        multipath,
    }))
}

/// Decoded `Reply::Folders` (or `Reply::Refused`) with its `FolderFiles` and `FolderDates` extensions.
pub(crate) struct FoldersReply {
    pub reply: Reply,
    pub files: FolderFiles,
    pub dates: FolderDates,
}

/// Writes `Reply::Folders` with `FolderFiles` and (when it fits inside
/// `MAX_MESSAGE`) `FolderDates`.
pub async fn write_folders_reply(
    send: &mut quinn::SendStream,
    listing: FolderList,
    files: FolderFiles,
    dates: FolderDates,
) -> Result<()> {
    let reply = Reply::Folders(listing);
    let mut buf = vec![0u8; 4];
    buf = postcard::to_extend(&reply, buf)?;
    buf = postcard::to_extend(&files, buf)?;
    let without_dates = buf.len();
    buf = postcard::to_extend(&dates, buf)?;
    if buf.len() - 4 > MAX_MESSAGE {
        buf.truncate(without_dates);
    }
    finish_and_write_frame(send, &mut buf).await
}

/// Reads `Reply::Folders` with its `FolderFiles` and optional `FolderDates` extensions.
pub(crate) async fn read_folders_reply(
    recv: &mut quinn::RecvStream,
) -> Result<Option<FoldersReply>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (reply, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (files, rest) = take_extension(rest);
    let (dates, _) = take_extension(rest);
    Ok(Some(FoldersReply {
        reply,
        files,
        dates,
    }))
}

/// Trailing extensions on `Upload`: resume key, compression flag, skip-identical
/// flag, and optional multipath coordination role.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct UploadExtensions {
    pub resume: Option<UploadResume>,
    pub compress: bool,
    pub can_skip: bool,
    pub multipath: Option<UploadMultipath>,
}

/// Writes an `Upload` header with its trailing extensions.
pub(crate) async fn write_upload_header(
    send: &mut quinn::SendStream,
    upload: &Upload,
    ext: UploadExtensions,
) -> Result<()> {
    write_msg_with(
        send,
        upload,
        &(ext.resume, ext.compress, ext.can_skip, ext.multipath),
    )
    .await
}

/// Reads an `Upload` header and its four trailing extensions.
pub(crate) async fn read_upload_header(
    recv: &mut quinn::RecvStream,
) -> Result<Option<(Upload, UploadExtensions)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (upload, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (resume, rest) = take_extension(rest);
    let (compress, rest) = take_extension(rest);
    let (can_skip, rest) = take_extension(rest);
    let (multipath, _) = take_extension(rest);
    Ok(Some((
        upload,
        UploadExtensions {
            resume,
            compress,
            can_skip,
            multipath,
        },
    )))
}

/// Writes `UploadReply::Resume` with compression agreement and optional existing-file digest.
pub(crate) async fn write_resume_reply(
    send: &mut quinn::SendStream,
    offset: u64,
    compress: bool,
    existing: Option<FileDigest>,
) -> Result<()> {
    match existing {
        Some(digest) => {
            write_msg_with(send, &UploadReply::Resume { offset }, &(compress, digest)).await
        }
        None => write_msg_with(send, &UploadReply::Resume { offset }, &compress).await,
    }
}

/// Reads `UploadReply` with its optional compression flag and existing-file digest.
pub(crate) async fn read_resume_reply(
    recv: &mut quinn::RecvStream,
) -> Result<Option<(UploadReply, bool, FileDigest)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (reply, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (compress, rest) = take_extension(rest);
    let (digest, _) = take_extension(rest);
    Ok(Some((reply, compress, digest)))
}

/// Writes a `SyncOp` with optional compression and multipath extensions.
pub(crate) async fn write_sync_op(
    send: &mut quinn::SendStream,
    op: &SyncOp,
    compress: bool,
    multipath: Option<UploadMultipath>,
) -> Result<()> {
    match multipath {
        Some(mp) => write_msg_with(send, op, &(compress, Some(mp))).await,
        None => write_msg_with(send, op, &compress).await,
    }
}

/// Reads a `SyncOp` and its optional compression and multipath extensions.
pub(crate) async fn read_sync_op(
    recv: &mut quinn::RecvStream,
) -> Result<Option<(SyncOp, bool, Option<UploadMultipath>)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    let (op, rest) = postcard::take_from_bytes(&body).context("malformed message")?;
    let (compress, rest) = take_extension(rest);
    let (multipath, _) = take_extension(rest);
    Ok(Some((op, compress, multipath)))
}

/// Writes a `Probe` or `LanProbe` `Hello` with an optional `RouteNote` in slot 2.
pub(crate) async fn write_probe_hello(
    send: &mut quinn::SendStream,
    request: Request,
    route_note: Option<RouteNote>,
) -> Result<()> {
    let hello = Hello {
        version: VERSION,
        request,
    };
    match route_note {
        Some(note) => write_msg_with(send, &hello, &(Viewer::default(), note)).await,
        None => write_msg(send, &hello).await,
    }
}

/// Writes `Reply::Info` with `HostBuild`, `RouteNote`, and (for Tailscale probes)
/// the remote-update capability flag, monitors, and Choose Monitor topology
/// support.
pub(crate) async fn write_probe_reply(
    send: &mut quinn::SendStream,
    info: HostInfo,
    build: HostBuild,
    route_note: RouteNote,
    can_update: Option<bool>,
    displays: HostDisplays,
    choose_monitor: bool,
) -> Result<()> {
    // Always write the update flag so `HostDisplays` stays in the next slot. A
    // missing flag used to read as false, which is what an omitted one still means.
    let flag = can_update.unwrap_or(false);
    write_msg_with(
        send,
        &Reply::Info(info),
        &(
            build,
            route_note,
            flag,
            displays,
            // The slot of the retired virtual-display flag.
            false,
            choose_monitor,
            // The slot of the retired capabilities, an `Option` some hosts still
            // fill. Append after it.
            false,
        ),
    )
    .await
}

/// Everything a `Hello` can carry after its body, each falling back to its
/// default when the peer sent none: `Viewer`, `RouteNote`, `MediaFeatures`,
/// a forwarded performance sample's `Stages`, optional `TelemetryDetails`,
/// then `LinkHint`, `DisplayChoice` and microphone support.
#[derive(Debug, Default, Clone)]
pub struct HelloExtensions {
    pub viewer: Viewer,
    pub route_note: RouteNote,
    pub media: MediaFeatures,
    pub stages: crate::performance::Stages,
    pub details: Option<crate::performance::TelemetryDetails>,
    pub link: LinkHint,
    pub display: DisplayChoice,
    /// Can accept the host's microphone control stream. Does not enable capture.
    pub microphone: bool,
}

/// Reads a connection's `Hello` and its extensions.
pub async fn read_hello(recv: &mut quinn::RecvStream) -> Result<Option<(Hello, HelloExtensions)>> {
    let Some(body) = read_frame(recv).await? else {
        return Ok(None);
    };
    Ok(Some(split_hello(&body)?))
}

fn split_hello(body: &[u8]) -> Result<(Hello, HelloExtensions)> {
    let (hello, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (viewer, rest) = take_extension(rest);
    let (route_note, rest) = take_extension(rest);
    let (media, rest) = take_extension(rest);
    let (stages, rest) = take_extension(rest);
    let (details, rest) = take_extension(rest);
    let (link, rest) = take_extension(rest);
    let (display, rest) = take_extension(rest);
    let (microphone, _) = take_extension(rest);
    Ok((
        hello,
        HelloExtensions {
            viewer,
            route_note,
            media,
            stages,
            details,
            link,
            display,
            microphone,
        },
    ))
}

/// The extensions a performance forwarder appends to its `Hello`: the slots
/// before `Stages` left empty, followed by optional `TelemetryDetails`.
pub fn performance_extensions(
    stages: crate::performance::Stages,
    details: Option<crate::performance::TelemetryDetails>,
) -> (
    Viewer,
    RouteNote,
    MediaFeatures,
    crate::performance::Stages,
    Option<crate::performance::TelemetryDetails>,
) {
    (
        Viewer::default(),
        RouteNote::default(),
        MediaFeatures::default(),
        stages,
        details,
    )
}

pub(crate) struct ProbeReply {
    pub reply: Reply,
    pub build: HostBuild,
    pub route_note: RouteNote,
    pub can_update: bool,
    pub displays: HostDisplays,
    /// Host can arrange display topology (Choose Monitor). False on older hosts.
    pub choose_monitor: bool,
}

pub(crate) async fn read_probe_reply(recv: &mut quinn::RecvStream) -> Result<Option<ProbeReply>> {
    read_frame(recv)
        .await?
        .as_deref()
        .map(split_probe_reply)
        .transpose()
}

fn split_probe_reply(body: &[u8]) -> Result<ProbeReply> {
    let (reply, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    let (build, rest) = take_extension(rest);
    let (route_note, rest) = take_extension(rest);
    let (can_update, rest) = take_extension(rest);
    // Hosts that ran linked apps append their names after the flag. That
    // payload doesn't decode as `HostDisplays`, so it reads as no list.
    let (displays, rest) = take_extension(rest);
    // Hosts that had virtual displays say here whether they could add them.
    let (_, rest) = take_extension::<bool>(rest);
    let (choose_monitor, _) = take_extension(rest);
    Ok(ProbeReply {
        reply,
        build,
        route_note,
        can_update,
        displays,
        choose_monitor,
    })
}

fn take_extension<E: DeserializeOwned + Default>(rest: &[u8]) -> (E, &[u8]) {
    postcard::take_from_bytes(rest).unwrap_or((E::default(), &[]))
}

fn split_ext<T: DeserializeOwned, E: DeserializeOwned + Default>(body: &[u8]) -> Result<(T, E)> {
    let (msg, rest) = postcard::take_from_bytes(body).context("malformed message")?;
    // A newer peer may append fields this side doesn't know; they're ignored.
    // `take_from_bytes` keeps a valid prefix when trailing bytes remain;
    // `from_bytes` would reject the whole extension and wipe it to Default.
    let (ext, _) = take_extension(rest);
    Ok((msg, ext))
}

async fn read_frame(recv: &mut quinn::RecvStream) -> Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    if !read_frame_into(recv, &mut body).await? {
        return Ok(None);
    }
    Ok(Some(body))
}

async fn read_frame_into(recv: &mut quinn::RecvStream, buf: &mut Vec<u8>) -> Result<bool> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        bail!("message too large ({len} bytes)");
    }
    buf.resize(len, 0);
    recv.read_exact(buf).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_ticket_debug_is_redacted_and_wire_matches_raw_bytes() {
        let ticket = LanTicket([9; 32]);
        assert_eq!(format!("{ticket:?}"), "LanTicket([redacted])");
        assert!(!format!("{ticket:?}").contains('9'));
        let wrapped = postcard::to_stdvec(&ticket).unwrap();
        let raw = postcard::to_stdvec(&[9u8; 32]).unwrap();
        assert_eq!(
            wrapped, raw,
            "newtype must stay wire-compatible with [u8; 32]"
        );
        let hello = Hello {
            version: VERSION,
            request: Request::LanLoad { ticket },
        };
        assert!(!format!("{hello:?}").contains("9, 9"));
    }

    /// Sends `frames` over a real QUIC stream and reads them back, reading
    /// stage timings only when `timings` was negotiated.
    async fn video_round_trip(frames: Vec<VideoFrame>, timings: bool) -> Vec<VideoFrame> {
        let (server, _) = crate::net::test_server("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut out = conn.open_uni().await.unwrap();
            for frame in frames {
                frame.write(timings, &mut out).await.unwrap();
            }
            out.finish().unwrap();
            conn.closed().await;
        });
        let client = crate::net::client().unwrap();
        let conn = client
            .connect(addr, crate::net::CERT_NAME)
            .unwrap()
            .await
            .unwrap();
        let mut recv = conn.accept_uni().await.unwrap();
        let mut got = Vec::new();
        while let Some(frame) = VideoFrame::read(&mut recv, timings).await.unwrap() {
            got.push(frame);
        }
        conn.close(0u32.into(), b"");
        let _ = host.await;
        got
    }

    fn frame(timestamp_us: u64, host: Option<HostTimings>) -> VideoFrame {
        VideoFrame {
            timestamp_us,
            keyframe: timestamp_us == 0,
            data: bytes::Bytes::from(vec![7; 3000]),
            host,
            transfer: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn video_frames_keep_wire_framing_aligned_when_host_timings_are_missing() {
        // Even if a frame arrives with `host: None` (unmatched PTS) while
        // `timings` was negotiated, the writer still emits the 8-byte sentinel
        // header so the viewer never misreads H.264 bytes as `HostTimings`.
        let matched = HostTimings {
            encode_us: 4_200,
            queue_us: 150,
        };
        let got = video_round_trip(vec![frame(0, None), frame(16_667, Some(matched))], true).await;
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].host, Some(HostTimings::default()));
        assert_eq!(got[0].host.unwrap().encode_duration(), None);
        assert_eq!(got[0].data, vec![7; 3000]);
        assert_eq!(got[1].host, Some(matched));
        assert_eq!(got[1].timestamp_us, 16_667);
        assert!(got[0].keyframe && !got[1].keyframe);
        assert_eq!(got[1].data, vec![7; 3000]);

        // Conversely, when `timings` is false, populated `host` metadata never
        // leaks onto the wire.
        let got_plain = video_round_trip(vec![frame(16_667, Some(matched))], false).await;
        assert_eq!(got_plain.len(), 1);
        assert_eq!(got_plain[0].host, None);
        assert_eq!(got_plain[0].data, vec![7; 3000]);
    }

    #[tokio::test]
    async fn video_frames_without_timings_keep_the_old_13_byte_header() {
        let got = video_round_trip(vec![frame(16_667, None)], false).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].timestamp_us, 16_667);
        assert_eq!(got[0].host, None);

        // An older viewer reads exactly this layout: length, timestamp,
        // keyframe flag, then the payload.
        let (server, _) = crate::net::test_server("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut out = conn.open_uni().await.unwrap();
            frame(16_667, None).write(false, &mut out).await.unwrap();
            out.finish().unwrap();
            conn.closed().await;
        });
        let client = crate::net::client().unwrap();
        let conn = client
            .connect(addr, crate::net::CERT_NAME)
            .unwrap()
            .await
            .unwrap();
        let bytes = conn
            .accept_uni()
            .await
            .unwrap()
            .read_to_end(1 << 20)
            .await
            .unwrap();
        conn.close(0u32.into(), b"");
        let _ = host.await;
        let mut header = vec![0xb8, 0x0b, 0, 0]; // 3000
        header.extend([0x1b, 0x41, 0, 0, 0, 0, 0, 0]); // 16667
        header.push(0); // delta frame
        assert_eq!(&bytes[..13], header.as_slice());
        assert_eq!(bytes.len(), 13 + 3000);
    }

    fn session_hello() -> Hello {
        Hello {
            version: VERSION,
            request: Request::Session {
                profile: Profile::Game,
            },
        }
    }

    fn body<T: Serialize, E: Serialize>(msg: &T, ext: &E) -> Vec<u8> {
        let mut body = postcard::to_stdvec(msg).unwrap();
        body.extend(postcard::to_stdvec(ext).unwrap());
        body
    }

    #[test]
    fn forwarded_samples_carry_stage_times_without_changing_the_sample() {
        let sample = crate::performance::Sample {
            received_fps: 60.0,
            video_mbit_per_sec: 30.0,
            rtt_ms: 2.0,
            frame_jitter_avg_ms: 0.2,
            frame_jitter_max_ms: 0.5,
            stages: crate::performance::Stages {
                encode_ms: Some(3.4),
                decode_avg_ms: Some(2.5),
                ..Default::default()
            },
            details: None,
        };
        let stages = sample.stages;
        let hello = Hello {
            version: VERSION,
            request: Request::Performance {
                build: "0.1.0".into(),
                sample,
            },
        };
        // The sample's own bytes are what older builds send and expect:
        // five f64s, with the stage times in an extension.
        let old = postcard::to_stdvec(&hello).unwrap();
        assert_eq!(old.len(), 1 + 1 + 1 + 5 + 5 * 8);
        let details = Some(crate::performance::TelemetryDetails {
            frame_jitter_p95_ms: Some(0.4),
            context: crate::performance::SessionContext {
                profile: Some("game".into()),
                route: Some("Ethernet".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let new = body(&hello, &performance_extensions(stages, details.clone()));

        let (_, ext) = split_hello(&new).unwrap();
        assert_eq!(ext.stages, stages);
        assert_eq!(ext.details, details);
        let (read, ext) = split_hello(&old).unwrap();
        assert_eq!(ext.stages, crate::performance::Stages::default());
        assert_eq!(ext.details, None);
        assert!(matches!(read.request, Request::Performance { .. }));
        // An older master still reads the request.
        let (read, _, _): (Hello, Viewer, RouteNote) = split_ext2(&new).unwrap();
        assert!(matches!(
            read.request,
            Request::Performance { sample, .. } if sample.rtt_ms == 2.0
        ));
    }

    #[test]
    fn stage_timings_are_used_only_when_both_sides_ask() {
        let viewer = Viewer {
            max_fps: 60,
            cursor: true,
        };
        let new_hello = body(
            &session_hello(),
            &(
                viewer,
                RouteNote::default(),
                MediaFeatures { timings: true },
            ),
        );
        let old_hello = body(&session_hello(), &viewer);

        // A new host sees which viewers ask for timings.
        let (_, seen, _, media): (Hello, Viewer, RouteNote, MediaFeatures) =
            split_ext3(&new_hello).unwrap();
        assert!(media.timings);
        assert_eq!(seen.max_fps, 60);
        let (_, seen, _, media): (Hello, Viewer, RouteNote, MediaFeatures) =
            split_ext3(&old_hello).unwrap();
        assert!(!media.timings);
        assert!(seen.cursor);

        // An older host still reads the viewer's frame-rate and pointer wishes.
        let (_, seen, _): (Hello, Viewer, RouteNote) = split_ext2(&new_hello).unwrap();
        assert_eq!(seen.max_fps, 60);
        assert!(seen.cursor);

        // The viewer learns from `Accepted` whether the host appends them.
        let reply = Reply::Refused(String::new());
        let features = (FileFeatures { resume: true }, InputFeatures { text: true });
        let new_reply = body(
            &reply,
            &(features.0, features.1, MediaFeatures { timings: true }),
        );
        let old_reply = body(&reply, &features);
        let (_, _, input, media): (Reply, FileFeatures, InputFeatures, MediaFeatures) =
            split_ext3(&new_reply).unwrap();
        assert!(media.timings && input.text);
        let (_, _, _, media): (Reply, FileFeatures, InputFeatures, MediaFeatures) =
            split_ext3(&old_reply).unwrap();
        assert!(!media.timings);
        // An older viewer still sees the host's file and input features.
        let (_, files, input): (Reply, FileFeatures, InputFeatures) =
            split_ext2(&new_reply).unwrap();
        assert!(files.resume && input.text);
    }

    #[test]
    fn link_hint_is_optional_and_does_not_move_earlier_hello_slots() {
        let viewer = Viewer {
            max_fps: 60,
            cursor: true,
        };
        let old_hello = body(
            &session_hello(),
            &(
                viewer,
                RouteNote::default(),
                MediaFeatures { timings: true },
            ),
        );
        let new_hello = body(
            &session_hello(),
            &(
                viewer,
                RouteNote::default(),
                MediaFeatures { timings: true },
                crate::performance::Stages::default(),
                Option::<crate::performance::TelemetryDetails>::None,
                LinkHint { wireless: true },
            ),
        );

        let (_, ext) = split_hello(&new_hello).unwrap();
        assert!(ext.link.wireless);
        assert!(ext.media.timings);
        assert_eq!(ext.viewer.max_fps, 60);
        let (_, ext) = split_hello(&old_hello).unwrap();
        assert!(!ext.link.wireless);
        assert!(ext.media.timings);

        // An older host still reads the viewer's frame rate and timing ask.
        let (_, seen, _, media): (Hello, Viewer, RouteNote, MediaFeatures) =
            split_ext3(&new_hello).unwrap();
        assert_eq!(seen.max_fps, 60);
        assert!(seen.cursor && media.timings);
    }

    #[test]
    fn desktop_profile_wire_values_are_unchanged() {
        for (value, profile) in [Profile::Work, Profile::Game, Profile::Video]
            .into_iter()
            .enumerate()
        {
            let hello = Hello {
                version: VERSION,
                request: Request::Session { profile },
            };
            assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 1, value as u8]);
        }
        // An older viewer's library request still reads as `Library`.
        let old: Hello = postcard::from_bytes(&[1, 2, 0]).unwrap();
        assert!(matches!(old.request, Request::Library(Retired)));
        let hello = Hello {
            version: VERSION,
            request: Request::Files,
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 6]);
        let hello = Hello {
            version: VERSION,
            request: Request::FilesTo { folder: None },
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 7, 0]);
        assert_eq!(Profile::Work.client_request(), Profile::Work);
        assert_eq!(Profile::Game.client_request(), Profile::Game);
        for profile in [Profile::Work, Profile::Game] {
            assert_eq!(profile.fps(), 60);
            assert_eq!(profile.audio_bitrate(), 128_000);
            assert_eq!(profile.playback_policy().playout_delay_ms, 0);
        }
        assert!(Profile::Game.max_send_age_ms() < Profile::Work.max_send_age_ms());
        assert!(Profile::Work.bitrate_kbps() > Profile::Game.bitrate_kbps());
    }

    #[test]
    fn retired_phone_link_preserves_power_wire_tags() {
        let hello: Hello = postcard::from_bytes(&[1, 10]).unwrap();
        assert!(matches!(hello.request, Request::RetiredPhoneLink));
        let hello = Hello {
            version: VERSION,
            request: Request::Power(Power::Sleep),
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 11, 0]);
        let hello = Hello {
            version: VERSION,
            request: Request::Power(Power::Restart),
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 11, 3]);
        assert_eq!(postcard::to_stdvec(&Reply::PowerAccepted).unwrap(), [9]);
        let hello = Hello {
            version: VERSION,
            request: Request::Sync {
                folder: None,
                subfolder: None,
            },
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 12, 0, 0]);
        let hello = Hello {
            version: VERSION,
            request: Request::Preview { max_width: 5 },
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 15, 5]);
        assert_eq!(postcard::to_stdvec(&Reply::Preview).unwrap(), [10]);
        let hello = Hello {
            version: VERSION,
            request: Request::Load,
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 18]);
        let hello = Hello {
            version: VERSION,
            request: Request::LanLoad {
                ticket: LanTicket([7; 32]),
            },
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap()[..3], [2, 19, 7]);
        assert_eq!(postcard::to_stdvec(&Reply::Load).unwrap(), [12]);
    }

    #[test]
    fn wake_request_preserves_mac_bytes_on_the_wire() {
        let hello = Hello {
            version: VERSION,
            request: Request::Power(Power::Wake {
                mac: [2, 17, 34, 51, 68, 85],
            }),
        };
        assert_eq!(
            postcard::to_stdvec(&hello).unwrap(),
            [2, 11, 2, 2, 17, 34, 51, 68, 85]
        );
    }

    #[test]
    fn hardware_extension_survives_trailing_bytes() {
        let load = HostLoad {
            cpu_percent: Some(40),
            cpu_celsius: Some(55),
            gpu_percent: None,
            gpu_celsius: None,
        };
        let hardware = HostHardware {
            memory_total: Some(8 << 30),
            memory_used: Some(2 << 30),
            power_note: "Whole PC".into(),
            ..HostHardware::default()
        };
        let mut body = postcard::to_stdvec(&load).unwrap();
        body.extend(postcard::to_stdvec(&hardware).unwrap());
        body.extend([0xAB, 0xCD]);
        let (decoded, ext): (HostLoad, HostHardware) = split_ext(&body).unwrap();
        assert_eq!(decoded, load);
        assert_eq!(ext.memory_total, Some(8 << 30));
        assert_eq!(ext.memory_used, Some(2 << 30));
        assert_eq!(ext.power_note, "Whole PC");
    }

    #[test]
    fn activity_follows_hardware_and_older_readers_skip_it() {
        let load = HostLoad {
            cpu_percent: Some(40),
            ..HostLoad::default()
        };
        let hardware = HostHardware {
            memory_total: Some(8 << 30),
            ..HostHardware::default()
        };
        let activity = HostActivity {
            processes: vec![HostProcess {
                pid: 42,
                name: "ffmpeg".into(),
                cpu_percent: Some(80),
                memory: 1 << 30,
                own: false,
            }],
        };
        let mut body = postcard::to_stdvec(&load).unwrap();
        body.extend(postcard::to_stdvec(&hardware).unwrap());
        body.extend(postcard::to_stdvec(&activity).unwrap());

        let (decoded, hw, got, fans, precision, jobs) = split_load(&body).unwrap();
        assert_eq!(decoded, load);
        assert_eq!(hw.memory_total, Some(8 << 30));
        assert_eq!(got, activity);
        assert!(fans.fans.is_empty());
        assert!(precision.cpu_tenths.is_empty());
        assert!(jobs.jobs.is_empty());

        let fan_ext = HostFans {
            fans: vec![HostFanControl {
                id: "hwmon:nct6775:0:pwm1".into(),
                label: "CPU Fan".into(),
                rpm: Some(1200),
                percent: Some(50),
                target_percent: Some(50),
                min_rpm: None,
                max_rpm: None,
                mode: FanMode::Manual,
                controllable: true,
            }],
        };
        let mut with_fans = body.clone();
        with_fans.extend(postcard::to_stdvec(&fan_ext).unwrap());
        let (decoded2, hw2, got2, got_fans, got_precision, got_jobs) =
            split_load(&with_fans).unwrap();
        assert_eq!(decoded2, load);
        assert_eq!(hw2.memory_total, Some(8 << 30));
        assert_eq!(got2, activity);
        assert_eq!(got_fans, fan_ext);
        assert!(got_precision.cpu_tenths.is_empty());
        assert!(got_jobs.jobs.is_empty());

        let precision_ext = HostActivityPrecision {
            cpu_tenths: vec![Some(804)],
        };
        let mut with_precision = with_fans.clone();
        with_precision.extend(postcard::to_stdvec(&precision_ext).unwrap());
        let (_, _, _, _, decoded_precision, missing_jobs) = split_load(&with_precision).unwrap();
        assert_eq!(decoded_precision, precision_ext);
        assert!(missing_jobs.jobs.is_empty());

        let jobs_ext = HostJobs {
            jobs: vec![HostJob {
                pid: 42,
                name: "shrike-packshots".into(),
                kind: "render".into(),
                lane: "heavy".into(),
                elapsed_secs: 95,
            }],
        };
        let mut with_jobs = with_precision.clone();
        with_jobs.extend(postcard::to_stdvec(&jobs_ext).unwrap());
        let (_, _, _, _, _, decoded_jobs) = split_load(&with_jobs).unwrap();
        assert_eq!(decoded_jobs, jobs_ext);

        let (decoded, hw): (HostLoad, HostHardware) = split_ext(&body).unwrap();
        assert_eq!(decoded.cpu_percent, Some(40));
        assert_eq!(hw.memory_total, Some(8 << 30));

        let mut plain = postcard::to_stdvec(&load).unwrap();
        plain.extend(postcard::to_stdvec(&hardware).unwrap());
        let (_, _, missing, missing_fans, missing_precision, missing_jobs2) =
            split_load(&plain).unwrap();
        assert!(missing.processes.is_empty());
        assert!(missing_fans.fans.is_empty());
        assert!(missing_precision.cpu_tenths.is_empty());
        assert!(missing_jobs2.jobs.is_empty());

        assert_eq!(
            postcard::to_stdvec(&Request::StopHosting).unwrap(),
            vec![24]
        );
        assert_eq!(postcard::to_stdvec(&Request::EndSession).unwrap(), vec![25]);
        let stop = postcard::to_stdvec(&Request::StopProcess {
            pid: 42,
            name: "ffmpeg".into(),
        })
        .unwrap();
        assert_eq!(stop[0], 26);
        assert!(matches!(
            postcard::from_bytes::<Request>(&stop).unwrap(),
            Request::StopProcess { pid: 42, .. }
        ));
        assert_eq!(
            postcard::to_stdvec(&Reply::ProcessStopped).unwrap(),
            vec![18]
        );
        let launch = postcard::to_stdvec(&Request::Launch {
            program: "/usr/bin/xcalc".into(),
            args: vec!["-geometry".into(), "200x200".into()],
        })
        .unwrap();
        assert_eq!(launch[0], 28);
        assert!(matches!(
            postcard::from_bytes::<Request>(&launch).unwrap(),
            Request::Launch { program, args }
                if program == "/usr/bin/xcalc" && args == ["-geometry", "200x200"]
        ));
        assert_eq!(postcard::to_stdvec(&Reply::Launched).unwrap(), vec![19]);
        assert_eq!(
            postcard::to_stdvec(&Request::RetiredVirtualDisplay(Retired)).unwrap(),
            vec![29]
        );
        assert_eq!(
            postcard::to_stdvec(&Reply::RetiredVirtualDisplay(Retired)).unwrap(),
            vec![20]
        );
        // An older launcher's `SetCount { count: 2 }` still reads, to be refused.
        assert!(matches!(
            postcard::take_from_bytes::<Request>(&[29, 2, 2]).unwrap().0,
            Request::RetiredVirtualDisplay(Retired)
        ));
        let displays = postcard::to_stdvec(&Request::Displays(
            crate::display_topology::DisplayCommand::State,
        ))
        .unwrap();
        assert_eq!(displays[0], 30);
        assert_eq!(
            postcard::to_stdvec(&Request::AgentActivity).unwrap(),
            vec![31]
        );
        assert_eq!(
            postcard::to_stdvec(&Reply::AgentActivity(AgentActivity::default())).unwrap()[0],
            22
        );
        assert_eq!(
            postcard::to_stdvec(&Reply::DisplayState(
                crate::display_topology::DisplayState::default()
            ))
            .unwrap()[0],
            21
        );
    }

    #[test]
    fn probe_replies_carry_the_commit() {
        let info = Reply::Info(HostInfo {
            name: "h".into(),
            os: "linux".into(),
            busy: false,
        });
        let plain = postcard::to_stdvec(&info).unwrap();
        let mut body = plain.clone();
        let build = HostBuild {
            commit: Some("d556341".into()),
        };
        body.extend(postcard::to_stdvec(&build).unwrap());
        // An older viewer still reads the reply.
        assert!(matches!(
            postcard::from_bytes::<Reply>(&body).unwrap(),
            Reply::Info(_)
        ));
        let (_, build): (Reply, HostBuild) = split_ext(&body).unwrap();
        assert_eq!(build.commit.as_deref(), Some("d556341"));
        // An older host sends no commit.
        let (_, build): (Reply, HostBuild) = split_ext(&plain).unwrap();
        assert_eq!(build.commit, None);
    }

    #[test]
    fn route_note_follows_the_first_extension() {
        use crate::lan::Route;
        let choice = crate::routes::Choice {
            route: Route::Lan,
            changed_ms: 1_700_000_000_000,
        };
        let build = HostBuild {
            commit: Some("af5f0b8".into()),
        };
        let note = RouteNote {
            choice: Some(choice),
        };
        let plain = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        let mut body = plain.clone();
        body.extend(postcard::to_stdvec(&(&build, note)).unwrap());

        // An older viewer reads the build and ignores the note.
        let (_, old): (Reply, HostBuild) = split_ext(&body).unwrap();
        assert_eq!(old.commit.as_deref(), Some("af5f0b8"));
        let (_, build, note): (Reply, HostBuild, RouteNote) = split_ext2(&body).unwrap();
        assert_eq!(build.commit.as_deref(), Some("af5f0b8"));
        assert_eq!(note.choice, Some(choice));

        // An older host sends the build only, or nothing at all.
        let mut build_only = plain.clone();
        build_only.extend(postcard::to_stdvec(&build).unwrap());
        let (_, build, note): (Reply, HostBuild, RouteNote) = split_ext2(&build_only).unwrap();
        assert_eq!(build.commit.as_deref(), Some("af5f0b8"));
        assert_eq!(note.choice, None);
        let (_, build, note): (Reply, HostBuild, RouteNote) = split_ext2(&plain).unwrap();
        assert_eq!(build.commit, None);
        assert_eq!(note.choice, None);
    }

    #[test]
    fn probe_update_capability_preserves_build_and_route_for_older_peers() {
        let build = HostBuild {
            commit: Some("af5f0b8".into()),
        };
        let choice = crate::routes::Choice {
            route: crate::lan::Route::Lan,
            changed_ms: 1_700_000_000_000,
        };
        let note = RouteNote {
            choice: Some(choice),
        };
        let mut body = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        body.extend(postcard::to_stdvec(&(&build, note)).unwrap());
        let old = split_probe_reply(&body).unwrap();
        assert_eq!(old.route_note.choice, Some(choice));
        assert!(!old.can_update);

        body.extend(postcard::to_stdvec(&true).unwrap());
        let (_, old_build, old_note): (Reply, HostBuild, RouteNote) = split_ext2(&body).unwrap();
        assert_eq!(old_build.commit, build.commit);
        assert_eq!(old_note.choice, Some(choice));
        let new = split_probe_reply(&body).unwrap();
        assert_eq!(new.build.commit, build.commit);
        assert_eq!(new.route_note.choice, Some(choice));
        assert!(new.can_update);
    }

    #[test]
    fn retired_linked_messages_keep_their_wire_tags() {
        let hello = Hello {
            version: VERSION,
            request: Request::RetiredLinked { app: "w".into() },
        };
        assert_eq!(postcard::to_stdvec(&hello).unwrap(), [2, 21, 1, b'w']);
        assert_eq!(postcard::to_stdvec(&Reply::RetiredLinked).unwrap(), [14]);
        let text = Input::Text { text: "hi".into() };
        assert_eq!(postcard::to_stdvec(&text).unwrap(), [7, 2, b'h', b'i']);
        // Earlier input variants keep their tags.
        let release = postcard::to_stdvec(&Input::ReleaseAll).unwrap();
        assert_eq!(release, [5]);
    }

    #[test]
    fn probe_ignores_linked_apps_from_older_hosts() {
        let build = HostBuild {
            commit: Some("af5f0b8".into()),
        };
        let note = RouteNote { choice: None };
        let mut body = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        body.extend(postcard::to_stdvec(&(&build, note, true)).unwrap());
        assert!(split_probe_reply(&body).unwrap().can_update);
        body.extend(postcard::to_stdvec(&vec!["app".to_string()]).unwrap());
        let older = split_probe_reply(&body).unwrap();
        assert!(older.can_update);
        assert_eq!(older.build.commit, build.commit);
        assert!(older.displays.screens.is_empty());
        assert!(!older.displays.whole);
    }

    #[test]
    fn probe_replies_list_monitors_without_moving_earlier_slots() {
        let build = HostBuild {
            commit: Some("af5f0b8".into()),
        };
        let note = RouteNote { choice: None };
        let displays = HostDisplays {
            whole: true,
            screens: vec![HostDisplay {
                index: 1,
                name: "HDMI-0".into(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                primary: false,
            }],
        };
        let mut body = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        body.extend(postcard::to_stdvec(&(&build, note, true, &displays)).unwrap());
        let reply = split_probe_reply(&body).unwrap();
        assert!(reply.can_update);
        assert_eq!(reply.build.commit.as_deref(), Some("af5f0b8"));
        assert!(reply.displays.whole);
        assert_eq!(reply.displays.screens[0].name, "HDMI-0");
        assert_eq!(reply.displays.screens[0].index, 1);

        // An older host sends no list.
        let mut older = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        older.extend(postcard::to_stdvec(&(&build, note, true)).unwrap());
        let older = split_probe_reply(&older).unwrap();
        assert!(older.displays.screens.is_empty());
        assert!(older.can_update);
        assert!(!older.choose_monitor);
    }

    #[test]
    fn probe_replies_carry_choose_monitor_after_the_retired_flag() {
        let build = HostBuild {
            commit: Some("af5f0b8".into()),
        };
        let note = RouteNote { choice: None };
        let displays = HostDisplays {
            whole: false,
            screens: Vec::new(),
        };
        let mut body = postcard::to_stdvec(&Reply::Refused("x".into())).unwrap();
        body.extend(postcard::to_stdvec(&(&build, note, true, &displays, true)).unwrap());
        let without_topology = split_probe_reply(&body).unwrap();
        assert!(!without_topology.choose_monitor);

        body.extend(postcard::to_stdvec(&true).unwrap());
        let with_topology = split_probe_reply(&body).unwrap();
        assert!(with_topology.choose_monitor);
        assert_eq!(with_topology.build.commit.as_deref(), Some("af5f0b8"));
    }

    #[test]
    fn display_choice_follows_link_hint_and_is_optional() {
        let viewer = Viewer {
            max_fps: 60,
            cursor: true,
        };
        let old_hello = body(
            &session_hello(),
            &(
                viewer,
                RouteNote::default(),
                MediaFeatures { timings: true },
                crate::performance::Stages::default(),
                Option::<crate::performance::TelemetryDetails>::None,
                LinkHint { wireless: true },
            ),
        );
        let new_hello = body(
            &session_hello(),
            &(
                viewer,
                RouteNote::default(),
                MediaFeatures { timings: true },
                crate::performance::Stages::default(),
                Option::<crate::performance::TelemetryDetails>::None,
                LinkHint { wireless: true },
                DisplayChoice { index: Some(1) },
            ),
        );
        let (_, ext) = split_hello(&new_hello).unwrap();
        assert_eq!(ext.display.index, Some(1));
        assert!(!ext.microphone);
        let mut mic_hello = new_hello.clone();
        mic_hello.extend(postcard::to_stdvec(&true).unwrap());
        let (_, supported) = split_hello(&mic_hello).unwrap();
        assert!(supported.microphone);
        assert_eq!(supported.display.index, Some(1));
        assert!(ext.link.wireless);
        assert_eq!(ext.viewer.max_fps, 60);
        let (_, ext) = split_hello(&old_hello).unwrap();
        assert_eq!(ext.display.index, None);
        assert!(ext.link.wireless);
    }

    #[test]
    fn input_features_follow_file_features_on_accepted() {
        let accepted = Reply::Accepted(Session {
            host: HostInfo {
                name: "h".into(),
                os: "linux".into(),
                busy: false,
            },
            profile: Profile::Work,
            width: 1,
            height: 1,
            fps: 60,
            encoder: "x264enc".into(),
            audio: false,
        });
        let plain = postcard::to_stdvec(&accepted).unwrap();
        let mut older = plain.clone();
        older.extend(postcard::to_stdvec(&FileFeatures { resume: true }).unwrap());
        let mut body = older.clone();
        body.extend(postcard::to_stdvec(&InputFeatures { text: true }).unwrap());

        // An older viewer reads the file features and ignores the rest.
        let (_, files): (Reply, FileFeatures) = split_ext(&body).unwrap();
        assert!(files.resume);
        let (_, files, input): (Reply, FileFeatures, InputFeatures) = split_ext2(&body).unwrap();
        assert!(files.resume && input.text);
        // Older hosts send file features only, or nothing.
        let (_, files, input): (Reply, FileFeatures, InputFeatures) = split_ext2(&older).unwrap();
        assert!(files.resume && !input.text);
        let (_, files, input): (Reply, FileFeatures, InputFeatures) = split_ext2(&plain).unwrap();
        assert!(!files.resume && !input.text);
    }

    #[test]
    fn update_restart_flag_keeps_the_existing_reply_compatible() {
        let old_body = postcard::to_stdvec(&Reply::Updated(None)).unwrap();
        let (_, pending): (Reply, bool) = split_ext(&old_body).unwrap();
        assert!(!pending);

        let mut body = old_body;
        body.extend(postcard::to_stdvec(&true).unwrap());
        assert!(matches!(
            postcard::from_bytes(&body),
            Ok(Reply::Updated(None))
        ));
        let (_, pending): (Reply, bool) = split_ext(&body).unwrap();
        assert!(pending);
    }

    #[test]
    fn extensions_are_invisible_to_older_peers() {
        let upload = Upload {
            name: "a.bin".into(),
            bytes: 5,
        };
        let mut body = postcard::to_stdvec(&upload).unwrap();
        let plain = body.clone();
        body.extend(postcard::to_stdvec(&UploadResume { key: [7; 16] }).unwrap());
        // An older host reads the header and ignores the extension.
        let old: Upload = postcard::from_bytes(&body).unwrap();
        assert_eq!((old.name.as_str(), old.bytes), ("a.bin", 5));
        // A newer host reads both, and the default from an older sender.
        let (new, ext): (Upload, UploadResume) = split_ext(&body).unwrap();
        assert_eq!((new.bytes, ext.key), (5, [7; 16]));
        let (_, ext): (Upload, UploadResume) = split_ext(&plain).unwrap();
        assert_eq!(ext.key, [0; 16]);

        let reply = Reply::Files {
            host: "h".into(),
            folder: "f".into(),
        };
        let mut body = postcard::to_stdvec(&reply).unwrap();
        body.extend(postcard::to_stdvec(&FileFeatures { resume: true }).unwrap());
        assert!(matches!(
            postcard::from_bytes::<Reply>(&body).unwrap(),
            Reply::Files { .. }
        ));
        let (_, features): (Reply, FileFeatures) = split_ext(&body).unwrap();
        assert!(features.resume);
        // Upload replies keep their wire tags.
        assert_eq!(
            postcard::to_stdvec(&UploadReply::Resume { offset: 1 }).unwrap(),
            [2, 1]
        );
    }

    #[test]
    fn video_header_roundtrip() {
        let h = VideoHeader {
            len: 123_456,
            timestamp_us: 9_876_543_210,
            keyframe: true,
        };
        let d = VideoHeader::decode(&h.encode());
        assert_eq!(
            (d.len, d.timestamp_us, d.keyframe),
            (123_456, 9_876_543_210, true)
        );
    }

    #[tokio::test]
    async fn video_frames_keep_wire_format_across_partial_writes() -> Result<()> {
        use crate::net::{self, Traffic};

        let bind = "127.0.0.1:0".parse()?;
        let (server, cert) = net::test_server(bind)?;
        let client = net::lan_client(bind, cert.to_vec(), Traffic::Desktop)?;
        let connect = client.connect(server.local_addr()?, net::CERT_NAME)?;
        // Larger than the LAN desktop send window, so the payload can't be sent
        // in one write. Follow it with a small delta frame on the same stream.
        let data: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let writer = async {
            let conn = server.accept().await.context("test server closed")?.await?;
            conn.set_send_window(net::LAN_DESKTOP_SEND_WINDOW);
            let mut send = conn.open_uni().await?;
            VideoFrame {
                timestamp_us: 42,
                keyframe: true,
                data: bytes::Bytes::from(data.clone()),
                host: None,
                transfer: Duration::ZERO,
            }
            .write(false, &mut send)
            .await?;
            VideoFrame {
                timestamp_us: 43,
                keyframe: false,
                data: bytes::Bytes::from_static(&[7, 8]),
                host: None,
                transfer: Duration::ZERO,
            }
            .write(false, &mut send)
            .await?;
            send.finish()?;
            send.stopped().await?;
            anyhow::Ok(())
        };
        let reader = async {
            let conn = connect.await?;
            let mut recv = conn.accept_uni().await?;
            // Read the first frame as an older viewer would.
            let mut header = [0; VideoHeader::SIZE];
            recv.read_exact(&mut header).await?;
            assert_eq!(header, [0, 0, 32, 0, 42, 0, 0, 0, 0, 0, 0, 0, 1]);
            let mut received = vec![0; data.len()];
            recv.read_exact(&mut received).await?;
            assert_eq!(received, data);

            let frame = VideoFrame::read(&mut recv, false)
                .await?
                .context("missing delta frame")?;
            assert_eq!(
                (frame.timestamp_us, frame.keyframe, frame.data.as_ref()),
                (43, false, [7u8, 8].as_slice())
            );
            assert!(VideoFrame::read(&mut recv, false).await?.is_none());
            Ok(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::try_join!(writer, reader)?;
            anyhow::Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn write_msgs_matches_repeated_read_msg_framing() -> Result<()> {
        use crate::net;
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let client = net::client()?;
        let connect = client.connect(addr, net::CERT_NAME)?;

        let sent = vec![
            Input::MouseRel { dx: 12, dy: -5 },
            Input::Button {
                button: MouseButton::Left,
                down: true,
            },
            Input::Key {
                code: KeyCode::KeyW,
                down: true,
            },
        ];
        let expected = sent.clone();
        let writer = async {
            let conn = server.accept().await.context("test server closed")?.await?;
            let mut send = conn.open_uni().await?;
            write_msgs(&mut send, &sent).await?;
            send.finish()?;
            send.stopped().await?;
            anyhow::Ok(())
        };
        let reader = async {
            let conn = connect.await?;
            let mut recv = conn.accept_uni().await?;
            let mut got = Vec::new();
            while let Some(msg) = read_msg::<Input>(&mut recv).await? {
                got.push(msg);
            }
            assert_eq!(got, expected);
            anyhow::Ok(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(writer, reader)?;
            anyhow::Ok(())
        })
        .await?
    }

    #[test]
    fn audio_roundtrip() {
        let b = encode_audio(42, &[1, 2, 3]);
        assert_eq!(decode_audio(&b), Some((42, &[1u8, 2, 3][..])));
        assert_eq!(decode_audio(&[1, 2]), None);
    }

    #[test]
    fn gamepad_input_variants_preserve_existing_tags_and_roundtrip() {
        assert_eq!(postcard::to_stdvec(&Input::ReleaseAll).unwrap(), [5]);
        assert_eq!(
            postcard::to_stdvec(&Input::Text { text: "a".into() }).unwrap(),
            [7, 1, b'a']
        );
        assert_eq!(
            postcard::to_stdvec(&Input::GamepadConnect { id: 2 }).unwrap(),
            [8, 2]
        );
        assert_eq!(
            postcard::to_stdvec(&Input::GamepadDisconnect { id: 2 }).unwrap(),
            [9, 2]
        );
        let state = GamepadState {
            buttons: gamepad_buttons::SOUTH | gamepad_buttons::START,
            left_trigger: 120,
            right_trigger: 255,
            left_x: -32768,
            left_y: 32767,
            right_x: 1000,
            right_y: -2000,
        };
        let msg = Input::GamepadState { id: 1, state };
        let bytes = postcard::to_stdvec(&msg).unwrap();
        assert_eq!(bytes[0], 10);
        assert_eq!(postcard::from_bytes::<Input>(&bytes).unwrap(), msg);

        let rumble = GamepadRumble {
            id: 3,
            large_motor: 180,
            small_motor: 64,
        };
        let bytes = postcard::to_stdvec(&rumble).unwrap();
        assert_eq!(
            postcard::from_bytes::<GamepadRumble>(&bytes).unwrap(),
            rumble
        );
    }

    #[test]
    fn gamepad_features_follow_media_features_on_accepted() {
        let reply = Reply::Refused(String::new());
        let old_ext = (
            FileFeatures { resume: true },
            InputFeatures { text: true },
            MediaFeatures { timings: true },
        );
        let new_ext = (
            old_ext.0,
            old_ext.1,
            old_ext.2,
            GamepadFeatures {
                supported: true,
                rumble: true,
            },
        );
        let old_reply = body(&reply, &old_ext);
        let new_reply = body(&reply, &new_ext);

        // A new viewer reads gamepad features from a new host.
        let (_, files, input, media, gamepad): (
            Reply,
            FileFeatures,
            InputFeatures,
            MediaFeatures,
            GamepadFeatures,
        ) = split_ext4(&new_reply).unwrap();
        assert!(files.resume && input.text && media.timings);
        assert_eq!(
            gamepad,
            GamepadFeatures {
                supported: true,
                rumble: true
            }
        );

        // A new viewer gets default (unsupported) from an older host.
        let (_, files, input, media, gamepad): (
            Reply,
            FileFeatures,
            InputFeatures,
            MediaFeatures,
            GamepadFeatures,
        ) = split_ext4(&old_reply).unwrap();
        assert!(files.resume && input.text && media.timings);
        assert_eq!(gamepad, GamepadFeatures::default());

        // An older viewer still reads the first three extensions cleanly.
        let (_, files, input, media): (Reply, FileFeatures, InputFeatures, MediaFeatures) =
            split_ext3(&new_reply).unwrap();
        assert!(files.resume && input.text && media.timings);
    }

    #[test]
    fn folders_reply_extension_and_sync_stat_keep_wire_compatibility() {
        let reply = Reply::Folders(FolderList {
            path: "/home/me".into(),
            parent: Some("/home".into()),
            folders: vec!["Docs".into()],
            places: vec!["/home/me".into()],
        });
        let ext = FolderFiles {
            files: vec![RemoteFile {
                name: "notes.txt".into(),
                bytes: 42,
            }],
        };
        let mut framed = postcard::to_stdvec(&reply).unwrap();
        framed.extend(postcard::to_stdvec(&ext).unwrap());

        let (decoded, files): (Reply, FolderFiles) = split_ext(&framed).unwrap();
        assert!(matches!(decoded, Reply::Folders(list) if list.path == "/home/me"));
        assert_eq!(files, ext);

        // Older viewers read `Reply::Folders` without the extension.
        let old_view: Reply = postcard::from_bytes(&framed).unwrap();
        assert!(matches!(old_view, Reply::Folders(list) if list.folders == ["Docs"]));

        // New viewers get an empty file list from an older host.
        let plain = postcard::to_stdvec(&reply).unwrap();
        let (_, missing): (Reply, FolderFiles) = split_ext(&plain).unwrap();
        assert!(missing.files.is_empty());

        let (_, _, missing_dates): (Reply, FolderFiles, FolderDates) = split_ext2(&framed).unwrap();
        assert_eq!(missing_dates, FolderDates::default());
        let dates = FolderDates {
            folders: vec![1_784_545_150],
            files: vec![1_784_545_170],
        };
        framed.extend(postcard::to_stdvec(&dates).unwrap());
        let (_, files, decoded_dates): (Reply, FolderFiles, FolderDates) =
            split_ext2(&framed).unwrap();
        assert_eq!(files, ext);
        assert_eq!(decoded_dates, dates);
        let (_, files): (Reply, FolderFiles) = split_ext(&framed).unwrap();
        assert_eq!(files, ext, "older viewers still see files from a new host");

        // `SyncOp::Stat` is appended after `Delete` (index 4 -> index 5).
        assert_eq!(
            postcard::to_stdvec(&SyncOp::Delete {
                path: "a".into(),
                dir: false,
            })
            .unwrap()[0],
            4
        );
        assert_eq!(
            postcard::to_stdvec(&SyncOp::Stat { path: "a".into() }).unwrap()[0],
            5
        );
        assert_eq!(
            postcard::to_stdvec(&SyncOp::Hash { path: "a".into() }).unwrap()[0],
            6
        );
    }

    #[test]
    fn upload_reply_file_digest_keeps_wire_compatibility() {
        let reply = UploadReply::Saved {
            name: "report.pdf".into(),
        };
        let digest = FileDigest {
            sha256: Some([0xab; 32]),
        };
        let framed = body(&reply, &digest);

        let (decoded, got): (UploadReply, FileDigest) = split_ext(&framed).unwrap();
        assert!(matches!(decoded, UploadReply::Saved { name } if name == "report.pdf"));
        assert_eq!(got, digest);

        // Older senders ignore the trailing `FileDigest` extension.
        let old_view: UploadReply = postcard::from_bytes(&framed).unwrap();
        assert!(matches!(old_view, UploadReply::Saved { name } if name == "report.pdf"));

        // Newer senders get `sha256: None` from an older host.
        let plain = postcard::to_stdvec(&reply).unwrap();
        let (_, missing): (UploadReply, FileDigest) = split_ext(&plain).unwrap();
        assert_eq!(missing, FileDigest { sha256: None });
    }

    #[test]
    fn sync_listing_stamps_extension_keeps_wire_compatibility() {
        let listing = SyncListing::Entries(vec![
            SyncEntry {
                path: "docs".into(),
                dir: true,
                bytes: 0,
                modified: 0,
            },
            SyncEntry {
                path: "docs/a.txt".into(),
                dir: false,
                bytes: 42,
                modified: 1_700_000_000_123,
            },
        ]);
        let ext = SyncListingStamps {
            stamps: vec![[0u8; 16], [0x5a; 16]],
        };
        let framed = body(&listing, &ext);

        let (decoded, got): (SyncListing, SyncListingStamps) = split_ext(&framed).unwrap();
        assert!(matches!(decoded, SyncListing::Entries(entries) if entries.len() == 2));
        assert_eq!(got, ext);

        // Older clients ignore the trailing `SyncListingStamps` extension.
        let old_view: SyncListing = postcard::from_bytes(&framed).unwrap();
        assert!(matches!(old_view, SyncListing::Entries(entries) if entries.len() == 2));

        // Newer clients get an empty stamp list from an older host.
        let plain = postcard::to_stdvec(&listing).unwrap();
        let (_, missing): (SyncListing, SyncListingStamps) = split_ext(&plain).unwrap();
        assert!(missing.stamps.is_empty());
    }

    #[test]
    fn stop_hosting_messages_keep_their_wire_tags() {
        assert_eq!(postcard::to_stdvec(&Request::StopHosting).unwrap(), [24]);
        assert_eq!(postcard::to_stdvec(&Reply::HostingAccepted).unwrap(), [16]);
    }
}
