//! What the host sends the Windows input helper: batches of ready-made mouse
//! and keyboard events, each batch a count followed by that many records.
//!
//! The helper compiles this file on its own, so it may only use `std`.

use std::io::{self, Read};

/// Raised when the format changes. Setup then asks to install the new helper,
/// and the host ignores the old one.
pub const VERSION: u32 = 1;

/// More events than this in one batch means the stream is broken.
const MAX_BATCH: u32 = 4096;
const RECORD: usize = 20;

/// The fields of a `SendInput` record that the host fills in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub keyboard: bool,
    pub dx: i32,
    pub dy: i32,
    /// The wheel or extra button data, or a key's scan code.
    pub data: u32,
    pub flags: u32,
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn encode(events: &[Event], out: &mut Vec<u8>) {
    out.clear();
    for batch in events.chunks(MAX_BATCH as usize) {
        out.extend((batch.len() as u32).to_le_bytes());
        for event in batch {
            out.extend(u32::from(event.keyboard).to_le_bytes());
            out.extend(event.dx.to_le_bytes());
            out.extend(event.dy.to_le_bytes());
            out.extend(event.data.to_le_bytes());
            out.extend(event.flags.to_le_bytes());
        }
    }
}

/// Reads one batch into `events`.
pub fn read(from: &mut impl Read, events: &mut Vec<Event>) -> io::Result<()> {
    events.clear();
    let mut count = [0; 4];
    from.read_exact(&mut count)?;
    let count = u32::from_le_bytes(count);
    if count > MAX_BATCH {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for _ in 0..count {
        let mut record = [0; RECORD];
        from.read_exact(&mut record)?;
        let field = |i: usize| {
            u32::from_le_bytes([
                record[i * 4],
                record[i * 4 + 1],
                record[i * 4 + 2],
                record[i * 4 + 3],
            ])
        };
        events.push(Event {
            keyboard: field(0) != 0,
            dx: field(1) as i32,
            dy: field(2) as i32,
            data: field(3),
            flags: field(4),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_arrive_in_order_and_unchanged() {
        let sent: Vec<Event> = (0..MAX_BATCH as i32 + 3)
            .map(|i| Event {
                keyboard: i % 2 == 0,
                dx: -i,
                dy: i,
                data: u32::MAX - i as u32,
                flags: 0x8001,
            })
            .collect();
        let mut bytes = Vec::new();
        encode(&sent, &mut bytes);
        let mut from = bytes.as_slice();
        let (mut got, mut batch) = (Vec::new(), Vec::new());
        while !from.is_empty() {
            read(&mut from, &mut batch).unwrap();
            got.extend_from_slice(&batch);
        }
        assert_eq!(got, sent);
    }

    #[test]
    fn a_broken_stream_is_an_error() {
        let mut events = Vec::new();
        assert!(read(&mut [0xff; 64].as_slice(), &mut events).is_err());
        let mut bytes = Vec::new();
        let event = Event {
            keyboard: false,
            dx: 1,
            dy: 1,
            data: 0,
            flags: 1,
        };
        encode(&[event], &mut bytes);
        bytes.pop();
        assert!(read(&mut bytes.as_slice(), &mut events).is_err());
    }
}
