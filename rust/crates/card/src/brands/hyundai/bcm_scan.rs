//! `ClassicBcmDiagScan`: look for a body ECU that lets a tester drive the turn lamps.
//!
//! K5 2021 (classic CAN): forged CGW1 / 0x5B6 reach the cluster and the blind-spot display but
//! never the exterior lamps. A dealer tool lights them through the body ECU's actuation test
//! (UDS InputOutputControlByIdentifier `0x2F`, or KWP `0x30` on older units). This scan finds out
//! whether that ECU answers from comma's bus at all, and which outputs it lets a tester drive.
//!
//! Runs once at card start while pandad still holds the panda in ELM327 (diagnostic frames
//! 0x600-0x7FF allowed, relay passing the camera through), so it needs no panda change.
//! - Stage 1, read only: TesterPresent to every physical 0x700-0x7F7, then F100/F187 of the
//!   ECUs that answered.
//! - Stage 2, nothing moves: extended session, then `2F <did> 00` / `30 <lid> 00`
//!   (returnControlToECU) per identifier. An ECU answers "out of range" for identifiers it does
//!   not have and accepts or refuses (security, conditions) the ones it has, without moving any
//!   output. Powertrain, ESC, airbag, MDPS, radar, camera and parking ECUs are never put into a
//!   session.
//!
//! Stops when a wheel moves. Results go to the car log (rlog) line by line, a summary to stdout
//! and `ClassicBcmDiagScanResult`.

use crate::{
    isotp,
    query::{DiagnosticLevel, QueryIo},
};
use openpilot_can::Frame;
use std::ops::RangeInclusive;

pub const KEY: &str = "ClassicBcmDiagScan";
pub const RESULT_KEY: &str = "ClassicBcmDiagScanResult";

const BUS: u8 = 0;
const RESPONSE_OFFSET: u32 = 8;
const TIMEOUT: f64 = 0.12;
const PENDING_TIMEOUT: f64 = 2.;
const STAGE1_CHUNK: usize = 32;
/// Full identifier scans run on at most this many ECUs at once (C-CAN load).
pub const MAX_TARGETS: usize = 3;
const WHL_SPD11: u32 = 0x386;
pub const STOP_KPH: f64 = 2.;
/// Silent answers in a row before the session is entered again, and before the ECU is dropped.
const SILENT_RESESSION: u32 = 8;
const SILENT_DROP: u32 = 24;
/// Wall clock cap for the identifier scan.
pub const MAX_SECONDS: f64 = 45. * 60.;
const PROGRESS_STEP: u32 = 0x1000;

const NRC_SERVICE_NOT_SUPPORTED: u8 = 0x11;
const NRC_OUT_OF_RANGE: u8 = 0x31;
const NRC_PENDING: u8 = 0x78;
const NRC_NOT_IN_SESSION: u8 = 0x7f;

/// ECUs that never get a session or an IO-control request: engine/TCU/hybrid, radar, ESC,
/// airbag, MDPS, front camera, parking ADAS, and the functional address.
pub fn denied(address: u32) -> bool {
    matches!(
        address,
        0x7e0..=0x7e7 | 0x7d0 | 0x7d1 | 0x7d2 | 0x7d4 | 0x7c4 | 0x7b1 | 0x7df
    )
}

/// Hyundai/Kia body part numbers: 954xx (IBU/BCM/smart key), 919xx (junction box), or the unit
/// name in the F100 text.
pub fn looks_like_body(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    if ["IBU", "BCM", "ICU", "SJB", "SMK"]
        .iter()
        .any(|name| upper.contains(name))
    {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.windows(6).any(|w| {
        (w.starts_with(b"954") || w.starts_with(b"919"))
            && w[3].is_ascii_digit()
            && w[4].is_ascii_digit()
            && w[5] == b'-'
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Positive(Vec<u8>),
    Negative(u8),
    Silent,
}
impl Reply {
    fn parse(sid: u8, data: Vec<u8>) -> Option<Self> {
        if data.first() == Some(&sid.wrapping_add(0x40)) {
            Some(Self::Positive(data))
        } else if data.len() >= 3 && data[0] == 0x7f && data[1] == sid {
            Some(Self::Negative(data[2]))
        } else {
            None
        }
    }
    fn describe(&self) -> String {
        match self {
            Self::Positive(data) => format!("ok {}", hex(data)),
            Self::Negative(code) => format!("nrc {code:02x} {}", nrc_name(*code)),
            Self::Silent => "silent".into(),
        }
    }
}

pub fn nrc_name(code: u8) -> &'static str {
    match code {
        0x10 => "general reject",
        0x11 => "service not supported",
        0x12 => "sub-function not supported",
        0x13 => "length/format",
        0x14 => "response too long",
        0x22 => "conditions not correct",
        0x24 => "sequence error",
        0x31 => "out of range",
        0x33 => "security access denied",
        0x7e => "sub-function not in session",
        0x7f => "service not in session",
        _ => "",
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn printable(data: &[u8]) -> String {
    data.iter()
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                char::from(b)
            } else {
                '.'
            }
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Transport(#[from] isotp::Error),
    #[error("vehicle moving ({0:.1} km/h)")]
    Moving(f64),
}

/// ISO-TP receive state for one ECU (single, first and consecutive frames, no padding checks).
#[derive(Default)]
struct Rx {
    buf: Vec<u8>,
    len: usize,
    next_sn: u8,
}
impl Rx {
    /// Returns (completed payload, flow control needed).
    fn push(&mut self, data: &[u8]) -> (Option<Vec<u8>>, bool) {
        let Some(&pci) = data.first() else {
            return (None, false);
        };
        match pci >> 4 {
            0 => {
                let n = usize::from(pci & 0xf);
                self.len = 0;
                if n > 0 && n < data.len() {
                    (Some(data[1..=n].to_vec()), false)
                } else {
                    (None, false)
                }
            }
            1 if data.len() >= 3 => {
                self.len = (usize::from(pci & 0xf) << 8) | usize::from(data[1]);
                self.buf = data[2..].to_vec();
                self.next_sn = 1;
                (None, true)
            }
            2 if self.len > 0 && pci & 0xf == self.next_sn => {
                self.buf.extend_from_slice(&data[1..]);
                self.next_sn = (self.next_sn + 1) & 0xf;
                if self.buf.len() >= self.len {
                    self.buf.truncate(self.len);
                    self.len = 0;
                    (Some(std::mem::take(&mut self.buf)), false)
                } else {
                    (None, false)
                }
            }
            _ => (None, false),
        }
    }
}

fn frame(address: u32, payload: &[u8]) -> Frame {
    let mut data = Vec::with_capacity(8);
    data.push(payload.len() as u8);
    data.extend_from_slice(payload);
    data.resize(8, 0);
    Frame {
        address,
        data,
        bus: BUS,
    }
}

pub fn wheel_kph(data: &[u8]) -> f64 {
    data.chunks_exact(2)
        .take(4)
        .map(|w| f64::from(u16::from_le_bytes([w[0], w[1]]) & 0x3fff) * 0.03125)
        .fold(0., f64::max)
}

/// Single-frame UDS requests to several ECUs at once; one outstanding request per ECU.
pub struct Uds<'a, I> {
    io: &'a mut I,
}
impl<'a, I: QueryIo> Uds<'a, I> {
    pub fn new(io: &'a mut I) -> Self {
        Self { io }
    }

    pub fn log(&mut self, line: &str) {
        self.io.log(DiagnosticLevel::Info, line);
    }

    fn check_speed(frame: &Frame) -> Result<(), Error> {
        if frame.bus == BUS && frame.address == WHL_SPD11 {
            let kph = wheel_kph(&frame.data);
            if kph > STOP_KPH {
                return Err(Error::Moving(kph));
            }
        }
        Ok(())
    }

    pub fn exchange(&mut self, requests: &[(u32, Vec<u8>)]) -> Result<Vec<Reply>, Error> {
        for packet in self.io.receive(false)? {
            for frame in &packet {
                Self::check_speed(frame)?;
            }
        }
        let frames: Vec<Frame> = requests
            .iter()
            .map(|(address, payload)| frame(*address, payload))
            .collect();
        self.io.send(&frames)?;
        let start = self.io.now();
        let mut deadline = vec![start + TIMEOUT; requests.len()];
        let mut rx: Vec<Rx> = requests.iter().map(|_| Rx::default()).collect();
        let mut out: Vec<Option<Reply>> = vec![None; requests.len()];
        loop {
            for packet in self.io.receive(true)? {
                for frame in &packet {
                    Self::check_speed(frame)?;
                    if frame.bus != BUS {
                        continue;
                    }
                    for (i, (address, payload)) in requests.iter().enumerate() {
                        if out[i].is_some() || frame.address != address + RESPONSE_OFFSET {
                            continue;
                        }
                        let (done, flow) = rx[i].push(&frame.data);
                        if flow {
                            let mut fc = vec![0x30, 0, 0];
                            fc.resize(8, 0);
                            self.io.send(&[Frame {
                                address: *address,
                                data: fc,
                                bus: BUS,
                            }])?;
                            deadline[i] = self.io.now() + TIMEOUT;
                        }
                        if let Some(data) = done {
                            match Reply::parse(payload[0], data) {
                                Some(Reply::Negative(NRC_PENDING)) => {
                                    deadline[i] = self.io.now() + PENDING_TIMEOUT;
                                }
                                Some(reply) => out[i] = Some(reply),
                                None => {}
                            }
                        }
                    }
                }
            }
            let now = self.io.now();
            if out
                .iter()
                .zip(&deadline)
                .all(|(reply, deadline)| reply.is_some() || now > *deadline)
            {
                break;
            }
        }
        Ok(out
            .into_iter()
            .map(|reply| reply.unwrap_or(Reply::Silent))
            .collect())
    }
}

#[derive(Clone, Debug, Default)]
pub struct Ecu {
    pub address: u32,
    pub ident: String,
    pub session: Option<Reply>,
    pub uds_io: bool,
    pub kwp_io: bool,
    pub found: Vec<String>,
    pub scanned: u32,
    pub dropped: bool,
}

/// What the identifier scan covers; tests shrink it.
#[derive(Clone, Debug)]
pub struct Plan {
    pub addresses: RangeInclusive<u32>,
    pub dids: RangeInclusive<u16>,
    pub lids: RangeInclusive<u8>,
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            addresses: 0x700..=0x7f7,
            dids: 0x0000..=0xffff,
            lids: 0x00..=0xff,
        }
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub responders: Vec<Ecu>,
    pub targets: Vec<u32>,
    pub stopped: Option<String>,
}
impl Outcome {
    pub fn summary(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "bcmscan: {} ECUs answered: {}",
            self.responders.len(),
            self.responders
                .iter()
                .map(|ecu| format!("{:#x}", ecu.address))
                .collect::<Vec<_>>()
                .join(" ")
        )];
        for ecu in &self.responders {
            lines.push(format!(
                "bcmscan: {:#x} [{}] session={} uds_io={} kwp_io={}{}",
                ecu.address,
                ecu.ident,
                ecu.session
                    .as_ref()
                    .map_or_else(|| "-".into(), Reply::describe),
                ecu.uds_io,
                ecu.kwp_io,
                if self.targets.contains(&ecu.address) {
                    format!(
                        " SCANNED {} ids, {} found{}",
                        ecu.scanned,
                        ecu.found.len(),
                        if ecu.dropped {
                            " (stopped answering)"
                        } else {
                            ""
                        }
                    )
                } else {
                    String::new()
                }
            ));
            for found in ecu.found.iter().take(40) {
                lines.push(format!("bcmscan:   {:#x} {found}", ecu.address));
            }
        }
        if let Some(reason) = &self.stopped {
            lines.push(format!("bcmscan: stopped early: {reason}"));
        }
        lines
    }
}

/// Runs both stages. Transport errors end the scan; the outcome so far is still returned.
pub fn run(io: &mut impl QueryIo, plan: &Plan, mut progress: impl FnMut(&str)) -> Outcome {
    let mut outcome = Outcome::default();
    let mut uds = Uds::new(io);
    uds.log("bcmscan: start (stage 1 read-only, stage 2 returnControlToECU only)");
    let result = scan(&mut uds, plan, &mut outcome, &mut progress);
    // Leave every session we opened, whatever happened.
    let opened: Vec<(u32, Vec<u8>)> = outcome
        .responders
        .iter()
        .filter(|ecu| matches!(ecu.session, Some(Reply::Positive(_))))
        .map(|ecu| (ecu.address, vec![0x10, 0x01]))
        .collect();
    if !opened.is_empty() {
        let _ = uds.exchange(&opened);
    }
    if let Err(error) = result {
        outcome.stopped = Some(error.to_string());
    }
    for line in outcome.summary() {
        uds.log(&line);
    }
    outcome
}

fn scan(
    uds: &mut Uds<'_, impl QueryIo>,
    plan: &Plan,
    outcome: &mut Outcome,
    progress: &mut impl FnMut(&str),
) -> Result<(), Error> {
    // Stage 1: who answers TesterPresent.
    let addresses: Vec<u32> = plan
        .addresses
        .clone()
        .filter(|address| *address != 0x7df)
        .collect();
    for chunk in addresses.chunks(STAGE1_CHUNK) {
        let requests: Vec<(u32, Vec<u8>)> = chunk
            .iter()
            .map(|address| (*address, vec![0x3e, 0x00]))
            .collect();
        for ((address, _), reply) in requests.iter().zip(uds.exchange(&requests)?) {
            if reply != Reply::Silent {
                uds.log(&format!(
                    "bcmscan: {address:#x} tester present {}",
                    reply.describe()
                ));
                outcome.responders.push(Ecu {
                    address: *address,
                    ..Ecu::default()
                });
            }
        }
    }
    progress(&format!("stage 1: {} ECUs", outcome.responders.len()));
    for did in [[0xf1, 0x00], [0xf1, 0x87]] {
        let requests: Vec<(u32, Vec<u8>)> = outcome
            .responders
            .iter()
            .map(|ecu| (ecu.address, vec![0x22, did[0], did[1]]))
            .collect();
        if requests.is_empty() {
            break;
        }
        let replies = uds.exchange(&requests)?;
        for (ecu, reply) in outcome.responders.iter_mut().zip(replies) {
            if let Reply::Positive(data) = reply {
                let text = printable(data.get(3..).unwrap_or_default());
                let text = text.trim_matches('.').trim();
                if !ecu.ident.is_empty() {
                    ecu.ident.push_str(" | ");
                }
                ecu.ident.push_str(text);
            }
        }
    }
    for ecu in &outcome.responders {
        let line = format!("bcmscan: {:#x} ident [{}]", ecu.address, ecu.ident);
        uds.log(&line);
    }

    // Stage 2a: extended session and which IO-control service exists (no identifier is touched:
    // DID/LID 0 with returnControlToECU).
    let candidates: Vec<usize> = (0..outcome.responders.len())
        .filter(|&i| !denied(outcome.responders[i].address))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let session: Vec<(u32, Vec<u8>)> = candidates
        .iter()
        .map(|&i| (outcome.responders[i].address, vec![0x10, 0x03]))
        .collect();
    for (&i, reply) in candidates.iter().zip(uds.exchange(&session)?) {
        outcome.responders[i].session = Some(reply);
    }
    let probes = [
        (vec![0x2f, 0x00, 0x00, 0x00], true),
        (vec![0x30, 0x00, 0x00], false),
    ];
    for (probe, is_uds) in probes {
        let requests: Vec<(u32, Vec<u8>)> = candidates
            .iter()
            .map(|&i| (outcome.responders[i].address, probe.clone()))
            .collect();
        for (&i, reply) in candidates.iter().zip(uds.exchange(&requests)?) {
            let ecu = &mut outcome.responders[i];
            let exists = matches!(reply, Reply::Positive(_))
                || matches!(reply, Reply::Negative(code) if code != NRC_SERVICE_NOT_SUPPORTED);
            if is_uds {
                ecu.uds_io = exists;
            } else {
                ecu.kwp_io = exists;
            }
            uds.log(&format!(
                "bcmscan: {:#x} session {} / {:02x} probe {}",
                ecu.address,
                ecu.session
                    .as_ref()
                    .map_or_else(String::new, Reply::describe),
                probe[0],
                reply.describe()
            ));
        }
    }

    // Body ECUs first; without one, any other ECU that has an IO-control service.
    let capable = |ecu: &Ecu| ecu.uds_io || ecu.kwp_io;
    let mut targets: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&i| {
            capable(&outcome.responders[i]) && looks_like_body(&outcome.responders[i].ident)
        })
        .collect();
    if targets.is_empty() {
        targets = candidates
            .iter()
            .copied()
            .filter(|&i| capable(&outcome.responders[i]))
            .collect();
    }
    targets.truncate(MAX_TARGETS);
    outcome.targets = targets
        .iter()
        .map(|&i| outcome.responders[i].address)
        .collect();
    uds.log(&format!(
        "bcmscan: stage 2 targets {:?}",
        outcome
            .targets
            .iter()
            .map(|address| format!("{address:#x}"))
            .collect::<Vec<_>>()
    ));
    if targets.is_empty() {
        return Ok(());
    }

    let start = uds.io.now();
    let mut silent = vec![0_u32; outcome.responders.len()];
    // KWP local identifiers.
    for lid in plan.lids.clone() {
        let active: Vec<usize> = targets
            .iter()
            .copied()
            .filter(|&i| outcome.responders[i].kwp_io && !outcome.responders[i].dropped)
            .collect();
        if active.is_empty() {
            break;
        }
        step(
            uds,
            outcome,
            &mut silent,
            &active,
            vec![0x30, lid, 0x00],
            None,
        )?;
    }
    // UDS data identifiers.
    for did in plan.dids.clone() {
        let active: Vec<usize> = targets
            .iter()
            .copied()
            .filter(|&i| outcome.responders[i].uds_io && !outcome.responders[i].dropped)
            .collect();
        if active.is_empty() {
            break;
        }
        let [hi, lo] = did.to_be_bytes();
        step(
            uds,
            outcome,
            &mut silent,
            &active,
            vec![0x2f, hi, lo, 0x00],
            Some(vec![0x22, hi, lo]),
        )?;
        if (u32::from(did) + 1).is_multiple_of(PROGRESS_STEP) {
            let found: usize = targets
                .iter()
                .map(|&i| outcome.responders[i].found.len())
                .sum();
            let line = format!("did {did:04x}/ffff, {found} found");
            uds.log(&format!("bcmscan: {line}"));
            progress(&line);
            if uds.io.now() - start > MAX_SECONDS {
                outcome.stopped = Some(format!("time cap at did {did:04x}"));
                break;
            }
        }
    }
    Ok(())
}

/// One request to every active target; records identifiers that exist and keeps sessions alive.
fn step(
    uds: &mut Uds<'_, impl QueryIo>,
    outcome: &mut Outcome,
    silent: &mut [u32],
    active: &[usize],
    request: Vec<u8>,
    read: Option<Vec<u8>>,
) -> Result<(), Error> {
    let requests: Vec<(u32, Vec<u8>)> = active
        .iter()
        .map(|&i| (outcome.responders[i].address, request.clone()))
        .collect();
    let mut replies = uds.exchange(&requests)?;
    // A dropped session answers "not in session" (or goes quiet): enter it again, ask once more.
    let mut retry = Vec::new();
    for (k, &i) in active.iter().enumerate() {
        let lost = replies[k] == Reply::Negative(NRC_NOT_IN_SESSION)
            || (replies[k] == Reply::Silent && silent[i] + 1 == SILENT_RESESSION);
        if lost {
            retry.push(k);
        }
    }
    if !retry.is_empty() {
        let session: Vec<(u32, Vec<u8>)> = retry
            .iter()
            .map(|&k| (outcome.responders[active[k]].address, vec![0x10, 0x03]))
            .collect();
        uds.exchange(&session)?;
        let again: Vec<(u32, Vec<u8>)> = retry
            .iter()
            .map(|&k| (outcome.responders[active[k]].address, request.clone()))
            .collect();
        for (&k, reply) in retry.iter().zip(uds.exchange(&again)?) {
            replies[k] = reply;
        }
    }
    for (k, &i) in active.iter().enumerate() {
        let address = outcome.responders[i].address;
        outcome.responders[i].scanned += 1;
        match replies[k].clone() {
            Reply::Silent => {
                silent[i] += 1;
                if silent[i] >= SILENT_DROP && !outcome.responders[i].dropped {
                    outcome.responders[i].dropped = true;
                    uds.log(&format!(
                        "bcmscan: {address:#x} stopped answering at {}",
                        hex(&request)
                    ));
                }
            }
            Reply::Negative(NRC_OUT_OF_RANGE) => silent[i] = 0,
            reply => {
                silent[i] = 0;
                let mut line = format!("{} -> {}", hex(&request), reply.describe());
                if let (Reply::Positive(_), Some(read)) = (&reply, &read) {
                    let value = uds.exchange(&[(address, read.clone())])?;
                    line.push_str(&format!(" | read {}", value[0].describe()));
                }
                uds.log(&format!("bcmscan: {address:#x} {line}"));
                outcome.responders[i].found.push(line);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};

    type Handler = Box<dyn FnMut(&[u8]) -> Option<Vec<u8>>>;

    /// Fake C-CAN: ECUs answer on the next receive; long answers wait for flow control.
    struct Bus {
        now: f64,
        ecus: BTreeMap<u32, Handler>,
        queue: VecDeque<Frame>,
        held: BTreeMap<u32, Vec<Vec<u8>>>,
        sent: Vec<Frame>,
        background: Vec<Frame>,
    }
    impl Bus {
        fn new() -> Self {
            Self {
                now: 0.,
                ecus: BTreeMap::new(),
                queue: VecDeque::new(),
                held: BTreeMap::new(),
                sent: Vec::new(),
                background: Vec::new(),
            }
        }
        fn ecu(
            mut self,
            address: u32,
            handler: impl FnMut(&[u8]) -> Option<Vec<u8>> + 'static,
        ) -> Self {
            self.ecus.insert(address, Box::new(handler));
            self
        }
        fn requests(&self, address: u32) -> Vec<Vec<u8>> {
            self.sent
                .iter()
                .filter(|f| f.address == address && f.data[0] >> 4 == 0)
                .map(|f| f.data[1..=usize::from(f.data[0])].to_vec())
                .collect()
        }
    }
    impl QueryIo for Bus {
        fn receive(&mut self, wait: bool) -> Result<Vec<Vec<Frame>>, isotp::Error> {
            if wait {
                self.now += 0.01;
            }
            let mut frames: Vec<Frame> = self.queue.drain(..).collect();
            frames.extend(self.background.iter().cloned());
            Ok(vec![frames])
        }
        fn send(&mut self, frames: &[Frame]) -> Result<(), isotp::Error> {
            for f in frames {
                self.sent.push(f.clone());
                if f.data[0] == 0x30 {
                    for data in self.held.remove(&f.address).unwrap_or_default() {
                        self.queue.push_back(Frame {
                            address: f.address + 8,
                            data,
                            bus: 0,
                        });
                    }
                    continue;
                }
                let n = usize::from(f.data[0]);
                let request = f.data[1..=n].to_vec();
                let Some(handler) = self.ecus.get_mut(&f.address) else {
                    continue;
                };
                let Some(response) = handler(&request) else {
                    continue;
                };
                if response.len() <= 7 {
                    let mut data = vec![response.len() as u8];
                    data.extend_from_slice(&response);
                    data.resize(8, 0);
                    self.queue.push_back(Frame {
                        address: f.address + 8,
                        data,
                        bus: 0,
                    });
                } else {
                    let mut first = vec![0x10 | (response.len() >> 8) as u8, response.len() as u8];
                    first.extend_from_slice(&response[..6]);
                    self.queue.push_back(Frame {
                        address: f.address + 8,
                        data: first,
                        bus: 0,
                    });
                    let mut rest = Vec::new();
                    for (k, chunk) in response[6..].chunks(7).enumerate() {
                        let mut data = vec![0x20 | ((k + 1) & 0xf) as u8];
                        data.extend_from_slice(chunk);
                        data.resize(8, 0);
                        rest.push(data);
                    }
                    self.held.insert(f.address, rest);
                }
            }
            Ok(())
        }
        fn sleep(&mut self, seconds: f64) -> Result<(), isotp::Error> {
            self.now += seconds;
            Ok(())
        }
        fn now(&mut self) -> f64 {
            self.now
        }
    }

    /// A body ECU: F100 text with a 954xx part number, extended session, UDS IO control with
    /// one free output (b00a) and one behind security (b00b).
    fn body(request: &[u8]) -> Option<Vec<u8>> {
        match request {
            [0x3e, 0x00] => Some(vec![0x7e, 0x00]),
            [0x22, 0xf1, 0x00] => {
                let mut r = vec![0x62, 0xf1, 0x00];
                r.extend_from_slice(b"DL3 IBU 1.00 95400-L1010");
                Some(r)
            }
            [0x22, 0xf1, 0x87] => Some(vec![0x7f, 0x22, 0x31]),
            [0x10, 0x03] => Some(vec![0x50, 0x03, 0x00, 0x32, 0x01, 0xf4]),
            [0x10, 0x01] => Some(vec![0x50, 0x01]),
            [0x2f, 0xb0, 0x0a, 0x00] => Some(vec![0x6f, 0xb0, 0x0a, 0x00, 0x00]),
            [0x2f, 0xb0, 0x0b, 0x00] => Some(vec![0x7f, 0x2f, 0x33]),
            [0x2f, ..] => Some(vec![0x7f, 0x2f, 0x31]),
            [0x22, 0xb0, 0x0a] => Some(vec![0x62, 0xb0, 0x0a, 0x00]),
            [0x30, ..] => Some(vec![0x7f, 0x30, 0x11]),
            _ => Some(vec![0x7f, request[0], 0x11]),
        }
    }

    fn engine(request: &[u8]) -> Option<Vec<u8>> {
        match request {
            [0x3e, 0x00] => Some(vec![0x7e, 0x00]),
            [0x22, 0xf1, 0x00] => Some(vec![0x62, 0xf1, 0x00, b'E', b'M', b'S']),
            _ => Some(vec![0x7f, request[0], 0x11]),
        }
    }

    fn plan() -> Plan {
        Plan {
            addresses: 0x7a0..=0x7e8,
            dids: 0xb000..=0xb0ff,
            lids: 0..=3,
        }
    }

    #[test]
    fn rx_reassembles_multi_frame() {
        let mut rx = Rx::default();
        assert_eq!(rx.push(&[0x10, 0x09, 1, 2, 3, 4, 5, 6]), (None, true));
        assert_eq!(
            rx.push(&[0x21, 7, 8, 9, 0, 0, 0, 0]),
            (Some(vec![1, 2, 3, 4, 5, 6, 7, 8, 9]), false)
        );
        assert_eq!(
            rx.push(&[0x02, 0x7e, 0x00, 0, 0, 0, 0, 0]),
            (Some(vec![0x7e, 0x00]), false)
        );
    }

    #[test]
    fn body_detection() {
        assert!(looks_like_body("DL3 IBU 1.00"));
        assert!(looks_like_body("xx 95400-L1010"));
        assert!(looks_like_body("91950-L1000"));
        assert!(!looks_like_body("DL3 MFC AT 99211-L2000"));
        assert!(!looks_like_body("ESC 58910-L1000"));
    }

    #[test]
    fn wheel_speed_decode() {
        // 10 km/h = 320 counts on every wheel.
        let raw = 320_u16.to_le_bytes();
        let data = [
            raw[0], raw[1], raw[0], raw[1], raw[0], raw[1], raw[0], raw[1],
        ];
        assert!((wheel_kph(&data) - 10.).abs() < 1e-9);
    }

    #[test]
    fn finds_body_outputs_without_touching_denied_ecus() {
        let mut bus = Bus::new().ecu(0x7a0, body).ecu(0x7e0, engine);
        let outcome = run(&mut bus, &plan(), |_| {});
        assert_eq!(outcome.stopped, None);
        let addresses: Vec<u32> = outcome.responders.iter().map(|e| e.address).collect();
        assert_eq!(addresses, vec![0x7a0, 0x7e0]);
        assert_eq!(outcome.targets, vec![0x7a0]);
        let bcm = &outcome.responders[0];
        assert!(bcm.ident.contains("95400-L1010"), "{}", bcm.ident);
        assert!(bcm.uds_io && !bcm.kwp_io);
        assert_eq!(bcm.found.len(), 2, "{:?}", bcm.found);
        assert!(
            bcm.found[0].starts_with("2fb00a00 -> ok") && bcm.found[0].contains("read ok 62b00a00")
        );
        assert!(bcm.found[1].contains("nrc 33"));
        assert_eq!(bcm.scanned, 0x100);
        // Engine: identification only, no session and no IO control.
        let engine_requests = bus.requests(0x7e0);
        assert!(
            engine_requests.iter().all(|r| r[0] == 0x3e || r[0] == 0x22),
            "{engine_requests:?}"
        );
        // Body: left the session at the end, never sent a control option other than 00.
        let body_requests = bus.requests(0x7a0);
        assert_eq!(body_requests.last(), Some(&vec![0x10, 0x01]));
        assert!(body_requests
            .iter()
            .filter(|r| r[0] == 0x2f)
            .all(|r| r[3] == 0x00));
        assert!(outcome
            .summary()
            .iter()
            .any(|l| l.contains("SCANNED 256 ids, 2 found")));
    }

    #[test]
    fn stops_when_a_wheel_moves() {
        let mut bus = Bus::new().ecu(0x7a0, body);
        let raw = 320_u16.to_le_bytes();
        bus.background.push(Frame {
            address: WHL_SPD11,
            data: vec![raw[0], raw[1], 0, 0, 0, 0, 0, 0],
            bus: 0,
        });
        let outcome = run(&mut bus, &plan(), |_| {});
        assert!(
            outcome.stopped.as_deref().unwrap_or("").contains("moving"),
            "{:?}",
            outcome.stopped
        );
        assert!(bus.requests(0x7a0).iter().all(|r| r[0] != 0x2f));
    }

    #[test]
    fn re_enters_a_dropped_session() {
        let mut in_session = true;
        let mut dropped_once = false;
        let mut bus = Bus::new().ecu(0x7a0, move |request: &[u8]| {
            match request {
                [0x10, 0x03] => {
                    in_session = true;
                    return Some(vec![0x50, 0x03]);
                }
                [0x2f, 0xb0, 0x40, 0x00] if !dropped_once => {
                    dropped_once = true;
                    in_session = false;
                }
                _ => {}
            }
            if request[0] == 0x2f && !in_session {
                return Some(vec![0x7f, 0x2f, 0x7f]);
            }
            body(request)
        });
        let outcome = run(&mut bus, &plan(), |_| {});
        let bcm = &outcome.responders[0];
        assert_eq!(bcm.found.len(), 2, "{:?}", bcm.found);
        let sessions = bus
            .requests(0x7a0)
            .iter()
            .filter(|r| r.as_slice() == [0x10, 0x03])
            .count();
        assert_eq!(sessions, 2);
    }

    #[test]
    fn silent_ecu_is_dropped_not_waited_on_forever() {
        let mut answered = 0;
        let mut bus = Bus::new().ecu(0x7a0, move |request: &[u8]| {
            if request[0] == 0x2f {
                answered += 1;
                if answered > 3 {
                    return None;
                }
            }
            body(request)
        });
        let outcome = run(&mut bus, &plan(), |_| {});
        let bcm = &outcome.responders[0];
        assert!(bcm.dropped);
        assert!(bcm.scanned < 0x40, "{}", bcm.scanned);
    }
}
