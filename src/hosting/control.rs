//! Shared local host control wire protocol constants and JSON codecs used across
//! Linux Unix sockets, macOS Unix sockets, and Windows named pipes.

use anyhow::{Result, ensure};

use super::State;
use crate::transfer::ActiveTransfer;

/// Request the host's current [`State`].
pub(super) const OP_STATUS: u8 = b'S';
/// Ask the host or supervisor to shut down cleanly.
pub(super) const OP_STOP: u8 = b'Q';
/// Request active host file transfers (`Vec<ActiveTransfer>`).
pub(super) const OP_TRANSFERS: u8 = b'T';

/// Maximum bytes read for a [`State`] control reply.
pub(super) const MAX_STATE_BYTES: usize = 4096;
/// Maximum bytes read for a `Vec<ActiveTransfer>` control reply.
pub(super) const MAX_TRANSFERS_BYTES: usize = 65536;

/// Parsed control request opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlOp {
    Status,
    Stop,
    Transfers,
}

impl ControlOp {
    pub(super) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            OP_STATUS => Some(Self::Status),
            OP_STOP => Some(Self::Stop),
            OP_TRANSFERS => Some(Self::Transfers),
            _ => None,
        }
    }
}

pub(super) fn encode_state(state: &State) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(state)?)
}

pub(super) fn decode_state(bytes: &[u8]) -> Result<State> {
    ensure!(
        bytes.len() <= MAX_STATE_BYTES,
        "unexpected local control reply"
    );
    Ok(serde_json::from_slice(bytes)?)
}

pub(super) fn encode_transfers(transfers: &[ActiveTransfer]) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(transfers)?)
}

pub(super) fn decode_transfers(bytes: &[u8]) -> Result<Vec<ActiveTransfer>> {
    if bytes.is_empty() {
        // Older host builds ignore `OP_TRANSFERS` and close without replying.
        return Ok(Vec::new());
    }
    ensure!(
        bytes.len() <= MAX_TRANSFERS_BYTES,
        "unexpected local control reply"
    );
    Ok(serde_json::from_slice(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::Direction;

    #[test]
    fn control_op_parses_known_bytes_only() {
        assert_eq!(ControlOp::from_byte(OP_STATUS), Some(ControlOp::Status));
        assert_eq!(ControlOp::from_byte(OP_STOP), Some(ControlOp::Stop));
        assert_eq!(
            ControlOp::from_byte(OP_TRANSFERS),
            Some(ControlOp::Transfers)
        );
        assert_eq!(ControlOp::from_byte(b'X'), None);
    }

    #[test]
    fn state_and_transfers_round_trip_and_empty_transfers_decodes_empty() {
        let state = State::Ready("ready".into());
        let encoded = encode_state(&state).unwrap();
        assert_eq!(decode_state(&encoded).unwrap(), state);

        assert!(decode_transfers(&[]).unwrap().is_empty());

        let transfers = vec![ActiveTransfer {
            id: 1,
            direction: Direction::Incoming,
            peer: "laptop".into(),
            file: "clip.mp4".into(),
            folder: "/tmp".into(),
            done: 50,
            total: 100,
            bytes_per_sec: 10,
            eta_secs: Some(5),
        }];
        let encoded = encode_transfers(&transfers).unwrap();
        let decoded = decode_transfers(&encoded).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].file, "clip.mp4");
        assert_eq!(decoded[0].eta_secs, Some(5));
    }
}
