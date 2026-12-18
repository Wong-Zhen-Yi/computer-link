//! Wired gamepad interface and reports from MS-XUSBI, sections 2.2 and 3.2.
//! Only the gamepad function is exposed. No headset or wireless receiver.
use crate::proto::{GamepadRumble, GamepadState};
use crate::usbip::{Setup, UsbDevice};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(super) struct Pad {
    pub id: u8,
    pub state: Arc<Mutex<GamepadState>>,
    pub rumble: mpsc::UnboundedSender<GamepadRumble>,
}

impl UsbDevice for Pad {
    fn descriptor(&self) -> [u8; 18] {
        [
            18, 1, 0, 2, 0xff, 0xff, 0xff, 64, 9, 0x12, 2, 0, 0, 1, 1, 2, 3, 1,
        ]
    }
    fn configuration(&self) -> &'static [u8] {
        &[
            9, 2, 49, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 2, 0xff, 0x5d, 1, 0, 17, 0x21, 0, 1, 1,
            0x25, 0x81, 20, 0, 0, 0, 0, 0x13, 2, 8, 0, 0, 7, 5, 0x81, 3, 32, 0, 4, 7, 5, 2, 3, 32,
            0, 8,
        ]
    }
    fn product(&self) -> &'static str {
        super::VIRTUAL_NAME_PREFIX
    }
    fn serial(&self) -> String {
        format!("CL-PAD-{}", self.id + 1)
    }
    fn interrupt(&self) -> bool {
        true
    }
    fn class_control(&self, setup: Setup, data: &[u8]) -> Option<Vec<u8>> {
        match (setup.kind, setup.request, setup.value, setup.index) {
            (0x80, 6, 0x03ee, _) => Some(b"\x12\x03M\0S\0F\0T\x001\x000\x000\0\x20\0".to_vec()),
            (0xc0, 0x20, 0, 4) => {
                let mut id = vec![0; 40];
                id[..9].copy_from_slice(&[40, 0, 0, 0, 0, 1, 4, 0, 1]);
                id[17] = 1;
                id[18..24].copy_from_slice(b"XUSB10");
                Some(id)
            }
            (0xc0, 1, 0, 0) => Some(vec![self.id + 1, 0, 0, 0]),
            (0xa1, 1, 0x100, 0) => Some(self.input(1)),
            (0x21, 9, 0x200, 0) => {
                self.output(data);
                Some(vec![])
            }
            _ => None,
        }
    }
    fn input(&self, _: usize) -> Vec<u8> {
        let state = *self.state.lock().unwrap();
        let mut report = vec![0, 20];
        report.extend(state.buttons.to_le_bytes());
        report.extend([state.left_trigger, state.right_trigger]);
        for axis in [state.left_x, state.left_y, state.right_x, state.right_y] {
            report.extend(axis.to_le_bytes());
        }
        report.resize(20, 0);
        report
    }
    fn output(&self, data: &[u8]) {
        if let &[0, 8, 0, large_motor, small_motor, _, _, _] = data {
            let _ = self.rumble.send(GamepadRumble {
                id: self.id,
                large_motor,
                small_motor,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wired_controller_advertises_xusb_and_transfers_both_motors() {
        let (rumble, mut rx) = mpsc::unbounded_channel();
        let pad = Pad {
            id: 2,
            rumble,
            state: Arc::new(Mutex::new(GamepadState {
                buttons: 0x1001,
                left_x: -256,
                right_y: 32767,
                left_trigger: 42,
                ..Default::default()
            })),
        };
        let config = pad.configuration();
        assert_eq!(config.len(), config[2] as usize);
        let control = |kind, request, value, index| {
            pad.class_control(
                Setup {
                    kind,
                    request,
                    value,
                    index,
                },
                &[],
            )
            .unwrap()
        };
        assert_eq!(control(0x80, 6, 0x3ee, 0).len(), 18);
        assert_eq!(&control(0xc0, 0x20, 0, 4)[18..26], b"XUSB10\0\0");
        assert_eq!(
            pad.input(1),
            [
                0, 20, 1, 16, 42, 0, 0, 255, 0, 0, 0, 0, 255, 127, 0, 0, 0, 0, 0, 0
            ]
        );
        pad.output(&[1, 3, 0]);
        pad.output(&[0, 8, 0, 120, 90, 0, 0, 0]);
        let r = rx.try_recv().unwrap();
        assert_eq!((r.id, r.large_motor, r.small_motor), (2, 120, 90));
    }

    #[tokio::test]
    async fn usbip_interrupt_polls_and_rumble_share_one_connection() -> anyhow::Result<()> {
        use bytes::BufMut;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        let (rumble, mut received) = mpsc::unbounded_channel();
        let state = GamepadState {
            buttons: 0x2000,
            ..Default::default()
        };
        let pad = Pad {
            id: 1,
            rumble,
            state: Arc::new(Mutex::new(state)),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (socket, _) = listener.accept().await?;
        let probe = async {
            for (seq, direction, endpoint, size) in [(1, 1, 1, 32), (2, 0, 2, 8)] {
                let mut request = Vec::new();
                for field in [1, seq, 65537, direction, endpoint, 0, size, 0, 0, 0, 0, 0] {
                    request.put_u32(field);
                }
                if direction == 0 {
                    request.extend([0, 8, 0, 70, 100, 0, 0, 0]);
                }
                client.write_all(&request).await?;
                let mut reply = [0; 48];
                client.read_exact(&mut reply).await?;
                assert_eq!(reply[7], seq as u8);
                assert_eq!(&reply[20..24], &[0; 4]);
                if direction == 1 {
                    assert_eq!(reply[27], 20);
                    let mut input = [0; 20];
                    client.read_exact(&mut input).await?;
                    assert_eq!(&input[..4], &[0, 20, 0, 32]);
                } else {
                    assert_eq!(reply[27], 8);
                    let r = received.recv().await.unwrap();
                    assert_eq!((r.id, r.large_motor, r.small_motor), (1, 70, 100));
                }
            }
            anyhow::Ok(())
        };
        tokio::select! {
            result=crate::usbip::serve(socket,pad)=>result,
            result=tokio::time::timeout(std::time::Duration::from_secs(3),probe)=>result?,
        }
    }
}
