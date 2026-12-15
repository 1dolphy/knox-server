//! What a relay capture (knox-udp-recorder) shows about voice, row by row as knox-voip's
//! `NOTE-voip-request-2-capture.md` judges it. Every number here is read from the capture; the
//! expected values are knox-voip's (read from the binaries) and are printed beside them, not
//! assumed.
//!
//! Rows: 1 the open-channel request (0x2c), 2 its reply (0x2d), 3 the voice header (0x2f),
//! 4 the rate and spacing, 5 the Opus TOC byte, 6 payload sizes, 7 SyncRadioData (type 297)
//! from the client, 8 voice bytes forwarded to other clients of the capture.

use crate::pz;
use crate::raknet::id;
use crate::raknet::reliability::{Session, FLAG_VALID};
use crate::raknet::Reliability;
use crate::replay::Datagram;
use crate::wire::hex;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// One whole message with the class it travelled in.
pub struct Msg {
    pub ms: u64,
    pub c2s: bool,
    pub client: usize,
    pub rel: Reliability,
    pub ch: u8,
    pub bytes: Vec<u8>,
}

/// Reassembles every connected message of the capture with its reliability and channel.
pub fn messages(dgs: &[Datagram]) -> Vec<Msg> {
    let mut sessions: BTreeMap<(usize, bool), Session> = BTreeMap::new();
    let mut out = Vec::new();
    for d in dgs {
        if d.data.is_empty() || d.data[0] & FLAG_VALID == 0 {
            continue;
        }
        let s = sessions.entry((d.client, d.c2s)).or_insert_with(|| Session::new(1492, d.ms));
        s.on_datagram_with(d.ms, &d.data, &mut |rel, ch, m| {
            out.push(Msg { ms: d.ms, c2s: d.c2s, client: d.client, rel, ch, bytes: m.to_vec() })
        });
        s.poll_transmit(d.ms, &mut |_| {});
    }
    out
}

/// Opus TOC byte (RFC 6716 section 3.1): mode, bandwidth and frame length of its config, the
/// stereo bit and the frame-count code.
pub fn toc_name(toc: u8) -> String {
    let config = toc >> 3;
    let (mode, bw, ms): (&str, &str, &[f32]) = match config {
        0..=3 => ("SILK", "NB", &[10.0, 20.0, 40.0, 60.0]),
        4..=7 => ("SILK", "MB", &[10.0, 20.0, 40.0, 60.0]),
        8..=11 => ("SILK", "WB", &[10.0, 20.0, 40.0, 60.0]),
        12..=13 => ("Hybrid", "SWB", &[10.0, 20.0]),
        14..=15 => ("Hybrid", "FB", &[10.0, 20.0]),
        16..=19 => ("CELT", "NB", &[2.5, 5.0, 10.0, 20.0]),
        20..=23 => ("CELT", "WB", &[2.5, 5.0, 10.0, 20.0]),
        24..=27 => ("CELT", "SWB", &[2.5, 5.0, 10.0, 20.0]),
        _ => ("CELT", "FB", &[2.5, 5.0, 10.0, 20.0]),
    };
    let first = match config {
        0..=11 => config % 4,
        12..=15 => config % 2,
        _ => config % 4,
    };
    let frames = ["1 frame", "2 equal frames", "2 frames", "N frames"][(toc & 3) as usize];
    format!(
        "0x{toc:02x}=config {config} {mode} {bw} {} ms {} {frames}",
        ms[first as usize],
        if toc & 4 != 0 { "stereo" } else { "mono" }
    )
}

fn percentile(v: &mut [u64], q: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// The report, one `VOICE CAPTURE | ...` line per finding.
pub fn report(msgs: &[Msg]) -> String {
    let mut o = String::new();
    let mut clients: Vec<usize> = msgs.iter().map(|m| m.client).collect();
    clients.sort_unstable();
    clients.dedup();
    // Each client's online id, from the ConnectedPlayer reply the server sent it.
    let mut online: HashMap<usize, i16> = HashMap::new();
    for m in msgs.iter().filter(|m| !m.c2s) {
        if let Some((pz::id::CONNECTED_PLAYER, body)) = pz::split(&m.bytes)
            && let Ok(Some(c)) = pz::recv::connected_player(body) {
                online.entry(m.client).or_insert(c.online_id);
            }
    }
    let _ = writeln!(o, "VOICE CAPTURE | {} messages, clients {:?}, online ids {:?}", msgs.len(), clients, {
        let mut v: Vec<(usize, i16)> = online.iter().map(|(k, v)| (*k, *v)).collect();
        v.sort_unstable();
        v
    });
    for &c in &clients {
        let mine: Vec<&Msg> = msgs.iter().filter(|m| m.client == c).collect();
        let c2s: Vec<&&Msg> = mine.iter().filter(|m| m.c2s).collect();
        let s2c: Vec<&&Msg> = mine.iter().filter(|m| !m.c2s).collect();
        let tag = format!("client {c} (online id {})", online.get(&c).map(|v| v.to_string()).unwrap_or("-".into()));
        // Order by the messages' sequence in the capture, not their times (often the same ms).
        let login_at = c2s.iter().position(|m| pz::split(&m.bytes).is_some_and(|(t, _)| t == pz::id::LOGIN));
        let req_at = c2s.iter().position(|m| m.bytes[0] == id::VOICE_OPEN_REQUEST);
        let first_ms = mine.first().map(|m| m.ms).unwrap_or(0);

        // Row 1: the open-channel request.
        let req: Vec<&&&Msg> = c2s.iter().filter(|m| m.bytes[0] == id::VOICE_OPEN_REQUEST).collect();
        match req.first() {
            Some(m) => {
                let _ = writeln!(
                    o,
                    "VOICE CAPTURE | row 1 | {tag} | 0x2c sent {} times; first: {} ({} bytes) {:?} channel {} at +{} ms, {} the client's Login | expected: 2c + 4 bytes, ReliableOrdered",
                    req.len(),
                    hex(&m.bytes),
                    m.bytes.len(),
                    m.rel,
                    m.ch,
                    m.ms - first_ms,
                    match (login_at, req_at) {
                        (Some(l), Some(r)) if r > l => format!("{} messages after", r - l),
                        (Some(l), Some(r)) => format!("{} messages before", l - r),
                        _ => "no".into(),
                    }
                );
            }
            None => {
                let _ = writeln!(o, "VOICE CAPTURE | row 1 | {tag} | no 0x2c sent");
            }
        }
        // Row 2: the reply.
        let rep: Vec<&&&Msg> = s2c.iter().filter(|m| m.bytes[0] == id::VOICE_OPEN_REPLY).collect();
        if let Some(m) = rep.first() {
            let stock = m.bytes[..] == crate::pz::mock::VOICE_REPLY[..];
            let _ = writeln!(
                o,
                "VOICE CAPTURE | row 2 | {tag} | 0x2d received {} times; first: {} ({} bytes) {:?} channel {} | {} the expected stock reply",
                rep.len(),
                hex(&m.bytes),
                m.bytes.len(),
                m.rel,
                m.ch,
                if stock { "SAME AS" } else { "DIFFERS FROM" }
            );
        } else if !req.is_empty() {
            let _ = writeln!(o, "VOICE CAPTURE | row 2 | {tag} | no 0x2d received");
        }
        for m in mine.iter().filter(|m| m.bytes[0] == id::VOICE_CLOSE) {
            let _ = writeln!(o, "VOICE CAPTURE | close | {tag} | 0x2e {} at +{} ms", if m.c2s { "sent" } else { "received" }, m.ms - first_ms);
        }

        // Rows 3 to 6: the voice this client sent.
        let v: Vec<&&&Msg> = c2s.iter().filter(|m| m.bytes[0] == id::VOICE_DATA && m.bytes.len() >= 7).collect();
        if !v.is_empty() {
            let mut rels: BTreeMap<String, u64> = BTreeMap::new();
            let mut ids: BTreeMap<i32, u64> = BTreeMap::new();
            let (mut steps_ok, mut steps_other) = (0u64, 0u64);
            let mut tocs: BTreeMap<u8, u64> = BTreeMap::new();
            let mut sizes: Vec<u64> = Vec::new();
            let mut gaps: Vec<u64> = Vec::new();
            let mut prev: Option<(u16, u64)> = None;
            for m in &v {
                *rels.entry(format!("{:?} ch {}", m.rel, m.ch)).or_default() += 1;
                let seq = u16::from_le_bytes([m.bytes[1], m.bytes[2]]);
                *ids.entry(i32::from_le_bytes([m.bytes[3], m.bytes[4], m.bytes[5], m.bytes[6]])).or_default() += 1;
                if let Some((p, pm)) = prev {
                    if seq == p.wrapping_add(1) {
                        steps_ok += 1;
                    } else {
                        steps_other += 1;
                    }
                    gaps.push(m.ms - pm);
                }
                prev = Some((seq, m.ms));
                if let Some(&t) = m.bytes.get(7) {
                    *tocs.entry(t).or_default() += 1;
                }
                sizes.push(m.bytes.len() as u64 - 7);
            }
            let (t0, t1) = (v[0].ms, v[v.len() - 1].ms);
            let first_seq = u16::from_le_bytes([v[0].bytes[1], v[0].bytes[2]]);
            let _ = writeln!(
                o,
                "VOICE CAPTURE | row 3 | {tag} | 0x2f sent {}: classes {:?}; talker ids (LE) {:?}; sequence (LE) from {first_seq}: +1 steps {steps_ok}, other steps {steps_other}; header of the first: {} | expected: Unreliable, the client's online id, +1 each",
                v.len(),
                rels,
                ids,
                hex(&v[0].bytes[..7])
            );
            let span_s = (t1 - t0) as f64 / 1000.0;
            let mut hist = [0u64; 6];
            for &g in &gaps {
                hist[match g {
                    0 => 0,
                    1..=4 => 1,
                    5..=14 => 2,
                    15..=25 => 3,
                    26..=50 => 4,
                    _ => 5,
                }] += 1;
            }
            let _ = writeln!(
                o,
                "VOICE CAPTURE | row 4 | {tag} | from +{} to +{} ms: {:.1} packets/s; spacing of consecutive packets (relay clock) 0 ms {} | 1-4 {} | 5-14 {} | 15-25 {} | 26-50 {} | >50 {}; median {} ms | expected: about 100/s, in pairs about 20 ms apart",
                t0 - first_ms,
                t1 - first_ms,
                if span_s > 0.0 { (v.len() - 1) as f64 / span_s } else { 0.0 },
                hist[0],
                hist[1],
                hist[2],
                hist[3],
                hist[4],
                hist[5],
                percentile(&mut gaps.clone(), 0.5)
            );
            let toc_list: Vec<String> = tocs.iter().map(|(t, n)| format!("{} x{n}", toc_name(*t))).collect();
            let _ = writeln!(o, "VOICE CAPTURE | row 5 | {tag} | TOC bytes: {} | expected: 10 ms, mono, 1 frame", toc_list.join("; "));
            let mut hs: BTreeMap<u64, u64> = BTreeMap::new();
            for &s in &sizes {
                *hs.entry(s / 10 * 10).or_default() += 1;
            }
            let _ = writeln!(
                o,
                "VOICE CAPTURE | row 6 | {tag} | payload bytes after the 7-byte header: min {} p50 {} p90 {} max {}; by tens {:?} | expected: near 60, less for silence",
                sizes.iter().min().unwrap(),
                percentile(&mut sizes.clone(), 0.5),
                percentile(&mut sizes.clone(), 0.9),
                sizes.iter().max().unwrap(),
                hs
            );
        }

        // Row 7: SyncRadioData from this client.
        let radio: Vec<(u64, &[u8])> = c2s
            .iter()
            .filter_map(|m| pz::split(&m.bytes).filter(|(t, _)| *t == pz::id::SYNC_RADIO_DATA).map(|(_, b)| (m.ms, b)))
            .collect();
        if let Some((_, b)) = radio.first() {
            let periods: Vec<u64> = radio.windows(2).map(|w| w[1].0 - w[0].0).collect();
            let entry = |b: &[u8]| -> String {
                if b.len() < 21 {
                    return "short".into();
                }
                let i = |k: usize| i32::from_be_bytes(b[k..k + 4].try_into().unwrap());
                format!("can_hear_all={} n={} first entry freq={} range={} x={} y={}", b[0], i(1), i(5), i(9), i(13), i(17))
            };
            let last = radio.last().unwrap().1;
            let _ = writeln!(
                o,
                "VOICE CAPTURE | row 7 | {tag} | SyncRadioData sent {}: period median {} ms (min {} max {}); first {} [{}]; last [{}] | expected: every 3,010 ms, 00 00000004, first entry 0, 100, x, y",
                radio.len(),
                percentile(&mut periods.clone(), 0.5),
                periods.iter().min().copied().unwrap_or(0),
                periods.iter().max().copied().unwrap_or(0),
                hex(b),
                entry(b),
                entry(last)
            );
        }
    }

    // Row 8: voice the server forwarded to clients of this capture, byte for byte.
    let sent: HashMap<&[u8], usize> = msgs.iter().filter(|m| m.c2s && m.bytes[0] == id::VOICE_DATA).map(|m| (&m.bytes[..], m.client)).collect();
    let mut by_listener: BTreeMap<usize, (u64, u64, u64)> = BTreeMap::new();
    for m in msgs.iter().filter(|m| !m.c2s && m.bytes[0] == id::VOICE_DATA) {
        let e = by_listener.entry(m.client).or_default();
        e.0 += 1;
        match sent.get(&m.bytes[..]) {
            Some(&from) if from != m.client => e.1 += 1,
            _ => e.2 += 1,
        }
    }
    if by_listener.is_empty() {
        let _ = writeln!(o, "VOICE CAPTURE | row 8 | no voice was forwarded to any client of this capture");
    }
    for (c, (n, same, other)) in by_listener {
        let _ = writeln!(
            o,
            "VOICE CAPTURE | row 8 | client {c} received 0x2f {n}: {same} byte for byte as another client of the capture sent it, {other} not seen sent here"
        );
    }
    o
}

/// Opus's largest packet (RFC 6716, 3.4: 1,275 bytes); a frame longer than this is not Opus.
pub const MAX_FRAME: usize = 1275;
/// The most frames a frames file may hold (16 minutes at 100 a second).
pub const MAX_FRAMES: usize = 100_000;

/// The voice frames one client sent (each 0x2f message's bytes after its 7-byte header), in
/// capture order, for talkers that send a real encoder's frames (`--talk-frames`). The talker
/// is `talker`, or else the id that sent the most. Also returns its id, its first and last
/// sequence numbers and how many steps were not +1.
/// With `to`, the frames the server forwarded to the relay's client `to` instead: what that
/// client received of the talker's voice (the talker then defaults to the one it got most of).
/// One talker's frames: (its online id, the frames in order, first and last sequence, gaps).
pub type Frames = (i32, Vec<Vec<u8>>, u16, u16, usize);

pub fn frames(msgs: &[Msg], talker: Option<i32>, to: Option<usize>) -> Result<Frames, String> {
    frames_and_seqs(msgs, talker, to, None)
}

/// `frames`, and with `seqs` each message's (sequence, capture ms) in the same order, for a
/// judge of bursts (`voice-frames --seqs`).
pub fn frames_and_seqs(msgs: &[Msg], talker: Option<i32>, to: Option<usize>, seqs: Option<&mut Vec<(u16, u64)>>) -> Result<Frames, String> {
    let side = |m: &Msg| match to {
        None => m.c2s,
        Some(c) => !m.c2s && m.client == c,
    };
    let voice = |m: &&Msg| side(m) && m.bytes.len() > 7 && m.bytes[0] == crate::raknet::id::VOICE_DATA;
    let id_of = |m: &Msg| i32::from_le_bytes([m.bytes[3], m.bytes[4], m.bytes[5], m.bytes[6]]);
    let id = match talker {
        Some(t) => t,
        None => {
            let mut n: BTreeMap<i32, usize> = BTreeMap::new();
            for m in msgs.iter().filter(voice) {
                *n.entry(id_of(m)).or_default() += 1;
            }
            *n.iter().max_by_key(|(_, c)| **c).ok_or("no voice data in this capture on that side")?.0
        }
    };
    let mine: Vec<&Msg> = msgs.iter().filter(voice).filter(|m| id_of(m) == id).collect();
    if mine.is_empty() {
        return Err(format!("no voice data from talker {id} in this capture on that side"));
    }
    if let Some(out) = seqs {
        out.extend(mine.iter().map(|m| (u16::from_le_bytes([m.bytes[1], m.bytes[2]]), m.ms)));
    }
    let seq = |m: &Msg| u16::from_le_bytes([m.bytes[1], m.bytes[2]]);
    let gaps = mine.windows(2).filter(|w| seq(w[1]) != seq(w[0]).wrapping_add(1)).count();
    let out: Vec<Vec<u8>> = mine.iter().map(|m| m.bytes[7..].to_vec()).collect();
    if let Some(f) = out.iter().find(|f| f.len() > MAX_FRAME) {
        return Err(format!("a frame of {} bytes is longer than Opus allows", f.len()));
    }
    Ok((id, out, seq(mine[0]), seq(mine[mine.len() - 1]), gaps))
}

/// Reads a frames file (`voice-frames`' output): one frame in hex a line, `#` lines and blank
/// lines skipped. Every frame must be 1 to 1,275 bytes; 1 to 100,000 frames.
pub fn parse_frames(text: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let f = crate::wire::unhex(l).ok_or_else(|| format!("line {}: not hex", i + 1))?;
        if f.is_empty() || f.len() > MAX_FRAME {
            return Err(format!("line {}: a frame of {} bytes (1 to {MAX_FRAME})", i + 1, f.len()));
        }
        out.push(f);
        if out.len() > MAX_FRAMES {
            return Err(format!("more than {MAX_FRAMES} frames"));
        }
    }
    if out.is_empty() {
        return Err("no frames".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(c2s: bool, seq: u16, id: i32, payload: &[u8]) -> Msg {
        let mut bytes = vec![crate::raknet::id::VOICE_DATA];
        bytes.extend_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(payload);
        Msg { ms: 0, c2s, client: 0, rel: Reliability::Unreliable, ch: 0, bytes }
    }

    #[test]
    fn frames_are_one_talkers_payloads_in_order_and_round_trip_through_the_file() {
        let msgs = vec![
            voice(true, 7, 16, &[0x40, 1, 2]),
            voice(true, 0, 4, &[0x40, 9]),
            voice(false, 8, 16, &[0x40, 3]), // relayed to a listener: not what was sent
            voice(true, 8, 16, &[0x40, 3, 4, 5]),
            voice(true, 10, 16, &[0x40, 6]),
        ];
        let (id, f, a, b, gaps) = frames(&msgs, None, None).unwrap();
        assert_eq!((id, a, b, gaps), (16, 7, 10, 1), "the talker with the most, one step of 2");
        assert_eq!(f, vec![vec![0x40, 1, 2], vec![0x40, 3, 4, 5], vec![0x40, 6]]);
        assert_eq!(frames(&msgs, Some(4), None).unwrap().1, vec![vec![0x40, 9]]);
        assert!(frames(&msgs, Some(5), None).is_err());
        // What the relay's client 0 received: only the relayed message (the voice() helper's
        // messages are all on client 0); client 1 received nothing.
        assert_eq!(frames(&msgs, None, Some(0)).unwrap(), (16, vec![vec![0x40, 3]], 8, 8, 0));
        assert!(frames(&msgs, None, Some(1)).is_err());
        let mut sq = Vec::new();
        frames_and_seqs(&msgs, None, None, Some(&mut sq)).unwrap();
        assert_eq!(sq, vec![(7, 0), (8, 0), (10, 0)], "each message's sequence, in order");
        let text = format!("# header\n\n{}\n", f.iter().map(|x| crate::wire::hex(x)).collect::<Vec<_>>().join("\n"));
        assert_eq!(parse_frames(&text).unwrap(), f);
        assert!(parse_frames("# nothing\n").is_err());
        assert!(parse_frames("40zz\n").is_err());
        assert!(parse_frames(&"00".repeat(MAX_FRAME + 1)).is_err(), "longer than Opus allows");
    }

    #[test]
    fn toc_names() {
        assert_eq!(toc_name(0x40), "0x40=config 8 SILK WB 10 ms mono 1 frame");
        assert_eq!(toc_name(0x48), "0x48=config 9 SILK WB 20 ms mono 1 frame");
        assert_eq!(toc_name(0xd1), "0xd1=config 26 CELT SWB 10 ms mono 2 equal frames");
        assert_eq!(toc_name(0x64), "0x64=config 12 Hybrid SWB 10 ms stereo 1 frame");
        assert_eq!(toc_name(0x7b), "0x7b=config 15 Hybrid FB 20 ms mono N frames");
        assert_eq!(toc_name(0x80), "0x80=config 16 CELT NB 2.5 ms mono 1 frame");
    }
}
