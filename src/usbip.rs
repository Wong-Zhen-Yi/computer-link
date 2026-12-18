//! One loopback USB/IP import per activation. Unlike a general USB/IP server,
//! this never lists devices or accepts additional clients after attachment.
//! https://docs.kernel.org/usb/usbip_protocol.html
use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Result, ensure};
use bytes::BufMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep_until};

#[derive(Clone, Copy)]
pub struct Setup {
    pub kind: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
}

pub trait UsbDevice: Send + Sync {
    fn descriptor(&self) -> [u8; 18];
    fn configuration(&self) -> &'static [u8];
    fn product(&self) -> &'static str;
    fn serial(&self) -> String;
    fn class_control(&self, setup: Setup, data: &[u8]) -> Option<Vec<u8>>;
    fn input(&self, packets: usize) -> Vec<u8>;
    fn interrupt(&self) -> bool {
        false
    }
    fn output(&self, _data: &[u8]) {}
}

fn string(text: &str) -> Vec<u8> {
    let mut s = vec![0, 3];
    for unit in text.encode_utf16().take(126) {
        s.put_u16_le(unit);
    }
    s[0] = s.len() as u8;
    s
}

#[derive(Default)]
struct Control {
    config: u8,
    alt: [u8; 2],
}

impl Control {
    fn handle(&mut self, d: &impl UsbDevice, s: Setup, body: &[u8]) -> Option<Vec<u8>> {
        let idx = s.index as usize;
        match (s.kind, s.request) {
            (0x80, 6) => match s.value {
                0x100 => Some(d.descriptor().to_vec()),
                0x200 => Some(d.configuration().to_vec()),
                0x300 => Some(vec![4, 3, 9, 4]),
                0x301 => Some(string("Computer Link")),
                0x302 => Some(string(d.product())),
                0x303 => Some(string(&d.serial())),
                0x600 if !d.interrupt() => Some(vec![10, 6, 0, 2, 0xef, 2, 1, 64, 1, 0]),
                _ => d.class_control(s, body),
            },
            (0, 5) | (2, 1) => Some(vec![]),
            (0, 9) if s.value <= 1 => {
                self.config = s.value as u8;
                self.alt = [0; 2];
                Some(vec![])
            }
            (0x80, 8) => Some(vec![self.config]),
            (1, 11) if idx < d.configuration()[4] as usize && s.value <= u16::from(idx == 1) => {
                self.alt[idx] = s.value as u8;
                Some(vec![])
            }
            (0x81, 10) if idx < d.configuration()[4] as usize => Some(vec![self.alt[idx]]),
            (0x80..=0x82, 0) => Some(vec![0; 2]),
            _ => d.class_control(s, body),
        }
    }
}

const IMPORT: [u8; 8] = [1, 17, 128, 3, 0, 0, 0, 0];
const MICROFRAME: Duration = Duration::from_micros(125);

pub async fn import(listener: TcpListener, id: &str, device: &impl UsbDevice) -> Result<TcpStream> {
    let (mut socket, _) = listener.accept().await?;
    drop(listener);
    socket.set_nodelay(true)?;
    let mut request = [0; 40];
    socket.read_exact(&mut request).await?;
    let mut bus = [0; 32];
    bus[..id.len()].copy_from_slice(id.as_bytes());
    ensure!(
        request[..8] == IMPORT && request[8..] == bus,
        "invalid USB/IP import"
    );

    let desc = device.descriptor();
    let mut reply = vec![1, 17, 0, 3, 0, 0, 0, 0];
    reply.extend_from_slice(b"/virtual/computer-link/device");
    reply.resize(8 + 256, 0);
    reply.extend_from_slice(&bus);
    reply.put_u32(1); // bus
    reply.put_u32(1); // device
    reply.put_u32(if device.interrupt() { 2 } else { 3 });
    for field in desc[8..14].as_chunks::<2>().0 {
        reply.put_u16(u16::from_le_bytes(*field));
    }
    reply.extend_from_slice(&desc[4..7]);
    reply.extend_from_slice(&[1, 1, device.configuration()[4]]);
    socket.write_all(&reply).await?;
    Ok(socket)
}

struct Request {
    seq: u32,
    command: u32,
    direction: u32,
    endpoint: u32,
    length: u32,
    start: u32,
    count: u32,
    setup: Setup,
    body: Vec<u8>,
}

async fn read_request(
    stream: &mut tokio::net::tcp::ReadHalf<'_>,
    interrupt: bool,
) -> Result<Request> {
    let mut header = [0; 48];
    stream.read_exact(&mut header).await?;
    let word = |i: usize| u32::from_be_bytes(header[4 * i..4 * i + 4].try_into().unwrap());
    let mut r = Request {
        command: word(0),
        seq: word(1),
        direction: word(3),
        endpoint: word(4),
        length: word(6),
        start: word(7),
        count: word(8),
        setup: Setup {
            kind: header[40],
            request: header[41],
            value: u16::from_le_bytes([header[42], header[43]]),
            index: u16::from_le_bytes([header[44], header[45]]),
        },
        body: vec![],
    };
    if r.command == 2 {
        r.body.extend_from_slice(&header[20..24]); // sequence to unlink
        return Ok(r);
    }
    ensure!(r.command == 1 && r.direction <= 1, "bad USB/IP command");
    let bytes = if interrupt && r.endpoint != 0 {
        ensure!(
            matches!((r.direction, r.endpoint), (1, 1) | (0, 2))
                && r.length <= 4096
                && matches!(r.count, 0 | u32::MAX),
            "invalid controller transfer"
        );
        if r.direction == 0 {
            r.length as usize
        } else {
            0
        }
    } else if r.endpoint == 0 {
        ensure!(
            matches!(r.count, 0 | u32::MAX) && r.length <= 65536,
            "bad control request"
        );
        if r.direction == 0 {
            r.length as usize
        } else {
            0
        }
    } else {
        ensure!(
            r.direction == 1 && r.endpoint == 2 && (1..=1024).contains(&r.count),
            "bad capture request"
        );
        16 * r.count as usize
    };
    r.body.resize(bytes, 0);
    stream.read_exact(&mut r.body).await?;
    Ok(r)
}

impl Request {
    fn reply(&self, status: i32, length: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + length);
        out.put_u32(self.command + 2); // RET_SUBMIT or RET_UNLINK
        out.put_u32(self.seq);
        out.resize(20, 0);
        out.put_i32(status);
        if self.command == 1 {
            out.put_u32(length as u32);
            out.put_u32(self.start);
            out.put_u32(self.count);
        }
        out.resize(48, 0);
        out
    }

    fn control(&self, device: &impl UsbDevice, state: &mut Control) -> Vec<u8> {
        match state.handle(device, self.setup, &self.body) {
            None => self.reply(-32, 0),
            Some(_) if self.direction == 0 => self.reply(0, self.body.len()),
            Some(mut bytes) => {
                bytes.truncate(self.length as usize);
                let mut reply = self.reply(0, bytes.len());
                reply.extend(bytes);
                reply
            }
        }
    }

    fn capture(&self, device: &impl UsbDevice) -> Vec<u8> {
        if device.interrupt() {
            let mut data = device.input(1);
            data.truncate(self.length as usize);
            let mut reply = self.reply(0, data.len());
            reply.extend(data);
            return reply;
        }
        let audio = device.input(self.count as usize);
        let mut reply = self.reply(0, 0);
        let mut descriptors = self.body.clone();
        for (d, packet) in descriptors
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(audio.as_chunks::<24>().0)
        {
            let size = u32::from_be_bytes(d[4..8].try_into().unwrap()).min(24) & !3;
            reply.extend_from_slice(&packet[..size as usize]);
            d[8..12].copy_from_slice(&size.to_be_bytes());
            d[12..].fill(0);
        }
        let length = (reply.len() - 48) as u32;
        reply[24..28].copy_from_slice(&length.to_be_bytes());
        reply.extend(descriptors);
        reply
    }
}

pub async fn serve(mut socket: TcpStream, device: impl UsbDevice) -> Result<()> {
    let (mut reader, mut writer) = socket.split();
    let mut next = Instant::now();
    let mut control = Control::default();
    let mut queue = VecDeque::<(Instant, Request)>::new();
    loop {
        // Keep a partial header/body read alive while earlier transfers mature.
        let incoming = read_request(&mut reader, device.interrupt());
        tokio::pin!(incoming);
        let request = loop {
            let Some((due, _)) = queue.front() else {
                break incoming.await?;
            };
            tokio::select! {
                biased;
                _ = sleep_until(*due) => {
                    let (_, req) = queue.pop_front().unwrap();
                    writer.write_all(&req.capture(&device)).await?;
                }
                request = &mut incoming => break request?,
            }
        };
        if request.command == 2 {
            let cancel = u32::from_be_bytes(request.body[..4].try_into().unwrap());
            let status = if let Some(index) = queue.iter().position(|(_, r)| r.seq == cancel) {
                queue.remove(index);
                if queue.is_empty() {
                    next = Instant::now();
                }
                -104 // ECONNRESET
            } else {
                0
            };
            writer.write_all(&request.reply(status, 0)).await?;
        } else if request.endpoint == 0 {
            writer
                .write_all(&request.control(&device, &mut control))
                .await?;
        } else if request.direction == 0 {
            device.output(&request.body);
            writer
                .write_all(&request.reply(0, request.body.len()))
                .await?;
        } else {
            ensure!(queue.len() < 128, "too many pending USB transfers");
            let now = Instant::now();
            if now.saturating_duration_since(next) > Duration::from_millis(20) {
                next = now;
            }
            next += if device.interrupt() {
                Duration::from_millis(4)
            } else {
                MICROFRAME * request.count
            };
            queue.push_back((next, request));
        }
    }
}

#[cfg(windows)]
pub fn client() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("USBIP_EXE") {
        let path = std::path::PathBuf::from(path);
        return (path.is_absolute() && path.is_file()).then_some(path);
    }
    ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|p| std::path::PathBuf::from(p).join("USBip").join("usbip.exe"))
        .find(|p| p.is_file())
}

#[cfg(windows)]
pub struct Session<D> {
    socket: TcpStream,
    device: D,
    exe: std::path::PathBuf,
    slot: u32,
}

#[cfg(windows)]
pub async fn attach<D: UsbDevice>(exe: std::path::PathBuf, device: D) -> Result<Session<D>> {
    use anyhow::{Context, anyhow};
    use tokio::{process::Command, time::timeout};
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port().to_string();
    let nonce = ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
        .map_err(|_| anyhow!("cannot generate USB bus ID"))?
        .expose();
    let bus = format!("1-{:028x}", u128::from_le_bytes(nonce) >> 16);
    let attach = async {
        let output = Command::new(&exe)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .args([
                "--tcp-port",
                &port,
                "attach",
                "--remote",
                "127.0.0.1",
                "--bus-id",
                &bus,
                "--once",
                "--terse",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .context("running usbip-win2")?;
        ensure!(
            output.status.success(),
            "usbip-win2 attach failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let slot: u32 = String::from_utf8(output.stdout)?.trim().parse()?;
        ensure!(slot > 0, "invalid USB/IP port");
        anyhow::Ok(slot)
    };
    let (slot, socket) = timeout(Duration::from_secs(8), async {
        tokio::try_join!(attach, import(listener, &bus, &device))
    })
    .await
    .context("usbip-win2 did not attach the device")??;

    Ok(Session {
        socket,
        device,
        exe,
        slot,
    })
}

#[cfg(windows)]
impl<D: UsbDevice> Session<D> {
    pub async fn run(self, stopped: tokio::sync::oneshot::Receiver<()>) -> Result<()> {
        use tokio::{process::Command, time::timeout};
        let Session {
            device,
            exe,
            slot,
            socket,
        } = self;
        let running = serve(socket, device);
        tokio::pin!(running);
        tokio::select! {
            biased;
            result = &mut running => {
                return result;
            }
            _ = stopped => {
                // Detach our port while its connection is still open. A
                // port number could be reused after a socket disconnect.
                let mut cmd = Command::new(exe);
                cmd.creation_flags(crate::CREATE_NO_WINDOW).kill_on_drop(true)
                    .args(["detach", "--port", &slot.to_string()]);
                if !matches!(timeout(Duration::from_secs(3), cmd.output()).await, Ok(Ok(out)) if out.status.success()) {
                    log::warn!("could not detach USB/IP port {slot}");
                }
            }
        }

        Ok(())
    }
}
