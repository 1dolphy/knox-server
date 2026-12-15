//! Human-readable decoding of captured datagrams, for the recorder and for test failures.

use super::reliability::{read_frame, read_ranges, FLAG_ACK, FLAG_ACK_HAS_B_AND_AS, FLAG_NAK, FLAG_VALID};
use super::{control, id, offline};
use crate::wire::{hex, Reader};

fn short_hex(b: &[u8], max: usize) -> String {
    if b.len() <= max {
        hex(b)
    } else {
        format!("{}..(+{})", hex(&b[..max]), b.len() - max)
    }
}

/// Describes one message (the bytes a frame carries, or an offline message).
pub fn describe_message(m: &[u8], max_hex: usize) -> String {
    if m.is_empty() {
        return "empty".into();
    }
    match m[0] {
        id::USER_PACKET if m.len() >= 3 => {
            let t = u16::from_be_bytes([m[1], m[2]]);
            format!("PZ type={t} len={} body={}", m.len() - 3, short_hex(&m[3..], max_hex))
        }
        id::CONNECTION_REQUEST => match control::read_connection_request(m) {
            Ok(r) => format!(
                "CONNECTION_REQUEST guid={:016x} time={} password({})=\"{}\" hex={}",
                r.client_guid,
                r.time,
                r.password.len(),
                String::from_utf8_lossy(r.password),
                hex(r.password)
            ),
            Err(e) => format!("CONNECTION_REQUEST undecodable ({e}) {}", short_hex(m, max_hex)),
        },
        id::CONNECTION_REQUEST_ACCEPTED => match control::read_accepted(m) {
            Ok(a) => format!(
                "CONNECTION_REQUEST_ACCEPTED client={:?} index={} times={}/{} len={}",
                a.client_addr, a.system_index, a.request_time, a.server_time, m.len()
            ),
            Err(e) => format!("CONNECTION_REQUEST_ACCEPTED undecodable ({e}) len={} {}", m.len(), short_hex(m, max_hex)),
        },
        id::NEW_INCOMING_CONNECTION => match control::read_new_incoming(m) {
            Ok(n) => format!("NEW_INCOMING_CONNECTION server={:?} times={}/{} len={}", n.server, n.server_time, n.time, m.len()),
            Err(e) => format!("NEW_INCOMING_CONNECTION undecodable ({e}) len={} {}", m.len(), short_hex(m, max_hex)),
        },
        id::OPEN_CONNECTION_REQUEST_1 => match offline::read_request_1(m) {
            Ok((p, mtu)) => format!("OPEN_CONNECTION_REQUEST_1 protocol={p} mtu={mtu}"),
            Err(e) => format!("OPEN_CONNECTION_REQUEST_1 undecodable ({e})"),
        },
        id::OPEN_CONNECTION_REPLY_1 => match offline::read_reply_1(m) {
            Ok(r) => format!("OPEN_CONNECTION_REPLY_1 {r:?}"),
            Err(e) => format!("OPEN_CONNECTION_REPLY_1 undecodable ({e}) {}", short_hex(m, max_hex)),
        },
        id::OPEN_CONNECTION_REQUEST_2 => match offline::read_request_2(m) {
            Ok((a, mtu, g)) => format!("OPEN_CONNECTION_REQUEST_2 server={a:?} mtu={mtu} guid={g:016x} len={}", m.len()),
            Err(e) => format!("OPEN_CONNECTION_REQUEST_2 undecodable ({e}) {}", short_hex(m, max_hex)),
        },
        id::OPEN_CONNECTION_REPLY_2 => match offline::read_reply_2(m) {
            Ok(r) => format!("OPEN_CONNECTION_REPLY_2 {r:?} len={}", m.len()),
            Err(e) => format!("OPEN_CONNECTION_REPLY_2 undecodable ({e}) {}", short_hex(m, max_hex)),
        },
        other => format!("{} ({other}) len={} {}", id::name(other).to_uppercase(), m.len(), short_hex(m, max_hex)),
    }
}

/// Describes one UDP datagram: offline message, ACK, NAK or data with its frames.
pub fn describe_datagram(d: &[u8], max_hex: usize) -> String {
    if d.is_empty() {
        return "empty datagram".into();
    }
    if d[0] & FLAG_VALID == 0 {
        return format!("offline {}", describe_message(d, max_hex));
    }
    let mut r = Reader::new(d);
    let flags = r.u8().unwrap();
    let mut s = String::new();
    if flags & FLAG_ACK != 0 || flags & FLAG_NAK != 0 {
        let kind = if flags & FLAG_ACK != 0 { "ACK" } else { "NAK" };
        s.push_str(&format!("{kind} flags={flags:02x}"));
        if flags & FLAG_ACK != 0 && flags & FLAG_ACK_HAS_B_AND_AS != 0 {
            let _ = r.skip(4);
            s.push_str(" +AS");
        }
        let mut list = Vec::new();
        match read_ranges(&mut r, |a, b| list.push((a, b))) {
            Ok(()) => {
                for (a, b) in list {
                    if a == b {
                        s.push_str(&format!(" {a}"));
                    } else {
                        s.push_str(&format!(" {a}-{b}"));
                    }
                }
            }
            Err(e) => s.push_str(&format!(" undecodable ranges ({e})")),
        }
        if !r.is_empty() {
            s.push_str(&format!(" trailing={}", hex(r.rest())));
        }
        return s;
    }
    let num = match r.u24le() {
        Ok(n) => n,
        Err(_) => return format!("data flags={flags:02x} truncated"),
    };
    s.push_str(&format!("DATA flags={flags:02x} #{num}"));
    while !r.is_empty() {
        match read_frame(&mut r) {
            Ok((h, p)) => {
                s.push_str(&format!("\n    frame {:?}", h.reliability));
                if h.reliability.is_reliable() {
                    s.push_str(&format!(" msg={}", h.message_number));
                }
                if h.reliability.is_sequenced() {
                    s.push_str(&format!(" seq={}", h.sequencing_index));
                }
                if h.reliability.is_ordered_or_sequenced() {
                    s.push_str(&format!(" ord={} ch={}", h.ordering_index, h.ordering_channel));
                }
                if let Some(sp) = h.split {
                    s.push_str(&format!(" split={}/{} id={}", sp.index, sp.count, sp.id));
                    s.push_str(&format!(" len={} {}", p.len(), short_hex(p, max_hex.min(16))));
                } else {
                    s.push_str(&format!(": {}", describe_message(p, max_hex)));
                }
            }
            Err(e) => {
                s.push_str(&format!("\n    undecodable frame ({e}) rest={}", short_hex(r.rest(), max_hex)));
                break;
            }
        }
    }
    s
}
