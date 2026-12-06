//! Centurion: the protocol of Logitech's newer headsets and their dongles
//! (the PRO X 2 LIGHTSPEED, 046D:0AF7).
//!
//! It carries HID++ 2.0's ideas (features found by id through feature 0,
//! ROOT; requests naming a feature *index*, a function and a software id)
//! in an envelope of its own, on the dongle's vendor collection 0xFFA0
//! (report 0x51, 64 bytes):
//!
//! ```text
//! [51, length, flags, payload ..., zero padding to 64]
//! length = payload bytes + 1 (it counts the flags byte)
//! flags  = fragment number << 1 | 1 if more fragments follow
//! ```
//!
//! A payload to the dongle itself is `[feature index, function << 4 | swid,
//! params ...]`, and so is its reply. The headset sits behind the dongle's
//! bridge feature (0x0003): a request to it is wrapped as
//!
//! ```text
//! [bridge, 0x10 | swid, length hi (4 bits), length lo,   0x00, feature index, function << 4 | swid, params ...]
//!  \------- bridge function 1, "send" -------------/   \---------- the message, `length` bytes ----------/
//! ```
//!
//! The dongle acknowledges with `[bridge, 0x10 | swid]`, and the headset's
//! answer arrives as a bridge event, `[bridge, 0x10, length hi, length lo,
//! 0x00, feature index, function << 4 | swid, data ...]`. Errors: `[FF,
//! feature index, function << 4 | swid, code]` from the dongle (code 0x0B
//! when the headset is off), and a message whose feature index is FF from
//! the headset. `[bridge, 0x00, 0x00, n]` arrives by itself when the headset
//! connects (n > 0) or goes (n = 0).
//!
//! Worked out from what HeadsetControl and Solaar found on this headset
//! (their findings, not their code); what the device itself confirmed is
//! in `docs/protocol-pro-x-2.md`.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::HANDLE;

use crate::hid::{self, HidInfo, OwnedHandle, Report, StopEvent};

pub const REPORT_ID: u8 = 0x51;
pub const FRAME_LEN: usize = 64;
/// The vendor collection Centurion runs on.
pub const USAGE_PAGE: u16 = 0xFFA0;
/// Payload bytes in one frame: what HeadsetControl and G HUB send (64 less
/// the report id, length and flags would be 61).
const CHUNK: usize = 60;
/// blu-ghub's software id, as on HID++. Others seen on this protocol: G HUB
/// 0x0D, OpenRGB 0x07, HeadsetControl 0x01, Solaar 0x0B.
pub const SWID: u8 = 0x09;

/// The dongle answers for the headset with this error when it is off.
pub const ERR_HEADSET_OFF: u8 = 0x0B;

pub mod feature {
    pub const ROOT: u16 = 0x0000;
    pub const FEATURE_SET: u16 = 0x0001;
    pub const BRIDGE: u16 = 0x0003;
    pub const DEVICE_INFO: u16 = 0x0100;
    pub const DEVICE_NAME: u16 = 0x0101;
    pub const BATTERY: u16 = 0x0104;
    pub const AUTO_SLEEP: u16 = 0x0108;
    pub const DFU: u16 = 0x010A;
    pub const MIC_MUTE: u16 = 0x0601;
    pub const MIC_SNR: u16 = 0x0602;
    pub const SIDETONE: u16 = 0x0604;
    pub const ONBOARD_EQ: u16 = 0x0636;

    pub fn name(id: u16) -> &'static str {
        match id {
            ROOT => "ROOT",
            FEATURE_SET => "FEATURE_SET",
            BRIDGE => "BRIDGE",
            DEVICE_INFO => "DEVICE_INFO",
            DEVICE_NAME => "DEVICE_NAME",
            BATTERY => "BATTERY",
            AUTO_SLEEP => "AUTO_SLEEP",
            DFU => "DFU",
            MIC_MUTE => "MIC_MUTE",
            MIC_SNR => "MIC_SNR",
            SIDETONE => "SIDETONE",
            ONBOARD_EQ => "ONBOARD_EQ",
            _ => "?",
        }
    }
}

/// The frames that carry `payload`.
pub fn frames(payload: &[u8]) -> Vec<[u8; FRAME_LEN]> {
    let chunks: Vec<&[u8]> =
        if payload.is_empty() { vec![&[][..]] } else { payload.chunks(CHUNK).collect() };
    let n = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let mut f = [0u8; FRAME_LEN];
            f[0] = REPORT_ID;
            f[1] = c.len() as u8 + 1;
            f[2] = ((i as u8) << 1) | u8::from(i + 1 < n);
            f[3..3 + c.len()].copy_from_slice(c);
            f
        })
        .collect()
}

/// A frame's flags and payload, if it is one.
pub fn unframe(data: &[u8]) -> Option<(u8, &[u8])> {
    if data.len() < 3 || data[0] != REPORT_ID || data[1] == 0 {
        return None;
    }
    let len = (data[1] - 1) as usize;
    data.get(3..3 + len).map(|p| (data[2], p))
}

/// A request to one of the dongle's own features.
pub fn direct(feat: u8, func: u8, params: &[u8]) -> Vec<u8> {
    let mut p = vec![feat, (func << 4) | SWID];
    p.extend_from_slice(params);
    p
}

/// A request to the headset's feature `feat`, through the bridge at index
/// `bridge`.
pub fn bridged(bridge: u8, feat: u8, func: u8, params: &[u8]) -> Vec<u8> {
    let len = 3 + params.len();
    let mut p = vec![bridge, 0x10 | SWID, ((len >> 8) & 0x0F) as u8, len as u8, 0x00, feat];
    p.push((func << 4) | SWID);
    p.extend_from_slice(params);
    p
}

/// What an incoming payload is, for a request to (`target`, `feat`, `func`).
#[derive(Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    /// The answer, its data after the echoed function byte.
    Data(&'a [u8]),
    /// An error code from the feature asked: the dongle's, or the
    /// headset's own.
    Error(u8),
    /// The dongle would not pass a request on to the headset (0x0B: it is
    /// off or out of range).
    Refused(u8),
    /// The dongle passed a bridged request on; the answer follows.
    Ack,
    /// Not about this request.
    Other,
}

/// Where a request went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Dongle,
    /// The headset, through the bridge at this index.
    Headset(u8),
}

pub fn classify(p: &[u8], target: Target, feat: u8, func: u8) -> Reply<'_> {
    let fb = (func << 4) | SWID;
    match target {
        Target::Dongle => {
            if p.len() >= 2 && p[0] == feat && p[1] == fb {
                Reply::Data(&p[2..])
            } else if p.len() >= 4 && p[0] == 0xFF && p[1] == feat && p[2] == fb {
                Reply::Error(p[3])
            } else {
                Reply::Other
            }
        }
        Target::Headset(bridge) => {
            let send = 0x10 | SWID;
            if p.len() == 2 && p[0] == bridge && p[1] == send {
                return Reply::Ack;
            }
            if p.len() >= 4 && p[0] == 0xFF && p[1] == bridge && p[2] == send {
                return Reply::Refused(p[3]);
            }
            // A bridge event: function 1, software id 0.
            if p.len() < 7 || p[0] != bridge || p[1] != 0x10 || p[4] != 0x00 {
                return Reply::Other;
            }
            let len = (((p[2] & 0x0F) as usize) << 8) | p[3] as usize;
            let msg = &p[4..(4 + len).min(p.len())];
            if msg.len() >= 3 && msg[1] == feat && msg[2] == fb {
                Reply::Data(&msg[3..])
            } else if msg.len() >= 5 && msg[1] == 0xFF && msg[2] == feat && msg[3] == fb {
                Reply::Error(msg[4])
            } else {
                Reply::Other
            }
        }
    }
}

/// A message the headset sent by itself (software id 0) through the
/// bridge: (feature index, function, data).
pub fn headset_event(p: &[u8], bridge: u8) -> Option<(u8, u8, &[u8])> {
    if p.len() < 7 || p[0] != bridge || p[1] != 0x10 || p[4] != 0x00 {
        return None;
    }
    let len = (((p[2] & 0x0F) as usize) << 8) | p[3] as usize;
    let msg = &p[4..(4 + len).min(p.len())];
    (msg.len() >= 3 && msg[1] != 0xFF && msg[2] & 0x0F == 0)
        .then(|| (msg[1], msg[2] >> 4, &msg[3..]))
}

/// `[bridge, 00, n hi, n lo]`: the headset came (n > 0) or went.
pub fn connection_event(p: &[u8], bridge: u8) -> Option<bool> {
    (p.len() >= 4 && p[0] == bridge && p[1] == 0x00).then(|| p[2] & 0x0F != 0 || p[3] != 0)
}

#[derive(Debug)]
pub enum CentError {
    /// The headset is off or out of range (the dongle said so).
    HeadsetOff,
    /// An error code from the dongle or the headset.
    Code(u8),
    /// The dongle refused to pass the request on, with this code.
    Refused(u8),
    Timeout,
    Io(String),
}

impl std::fmt::Display for CentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CentError::HeadsetOff => write!(f, "the headset is off"),
            CentError::Code(c) => write!(f, "error {c:02X}"),
            CentError::Refused(c) => write!(f, "the dongle refused it (error {c:02X})"),
            CentError::Timeout => write!(f, "no answer"),
            CentError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CentError {}

/// One incoming payload, as received (fragments joined).
pub struct Incoming {
    pub at: Instant,
    /// Which collection: 0 is the Centurion one, others as added with
    /// [`Channel::listen`] (their whole report, unframed).
    pub endpoint: usize,
    pub data: Vec<u8>,
}

/// A reader announcing that the dongle went away (clear of
/// [`crate::hidpp::CONTROL`]).
const GONE: usize = usize::MAX - 1;

/// What [`Channel::wait_event`] returns.
pub enum Event {
    /// A payload (or another collection's report) that answered nothing.
    Incoming(Incoming),
    /// A control code sent through the channel's [`crate::hidpp::Waker`].
    Control(u8),
}

/// What [`Channel::next`] got.
enum Got {
    Incoming(Incoming),
    Control(u8),
}

/// A conversation with a Centurion dongle and the headset behind it: one
/// request in flight, everything else kept for the caller.
pub struct Channel {
    handle: std::sync::Arc<OwnedHandle>,
    out_len: usize,
    rx: Receiver<Report>,
    tx: Sender<Report>,
    stop: StopEvent,
    readers: Vec<JoinHandle<()>>,
    queued: VecDeque<Incoming>,
    controls: VecDeque<u8>,
    /// Fragments of a payload still arriving.
    partial: Vec<u8>,
    gone: bool,
    pub timeout: Duration,
}

impl Channel {
    pub fn open(info: &HidInfo) -> Result<Channel> {
        if info.output_len as usize != FRAME_LEN {
            bail!("{}: not a 64-byte Centurion collection", info.short());
        }
        let handle = std::sync::Arc::new(hid::open_rw(&info.path)?);
        let (tx, rx) = mpsc::channel();
        let mut ch = Channel {
            handle: handle.clone(),
            out_len: info.output_len as usize,
            rx,
            tx,
            stop: StopEvent::new()?,
            readers: Vec::new(),
            queued: VecDeque::new(),
            controls: VecDeque::new(),
            partial: Vec::new(),
            gone: false,
            timeout: Duration::from_secs(2),
        };
        ch.spawn_reader(0, handle, info.input_len as usize)?;
        Ok(ch)
    }

    /// Also read `info`, another collection of the device, read-only.
    pub fn listen(&mut self, info: &HidInfo) -> Result<()> {
        let handle = std::sync::Arc::new(hid::open_read(&info.path)?);
        let n = self.readers.len();
        self.spawn_reader(n, handle, info.input_len as usize)
    }

    fn spawn_reader(
        &mut self,
        n: usize,
        handle: std::sync::Arc<OwnedHandle>,
        len: usize,
    ) -> Result<()> {
        let stop_raw = self.stop.raw().0 as isize;
        let tx = self.tx.clone();
        let t = std::thread::Builder::new()
            .name(format!("centurion-read-{n}"))
            .spawn(move || {
                let stop = HANDLE(stop_raw as *mut _);
                if let hid::ReaderEnd::Gone(why) = hid::read_reports(n, &handle, len, stop, &tx) {
                    let _ = tx.send(Report {
                        endpoint: GONE,
                        at: Instant::now(),
                        data: why.into_bytes(),
                    });
                }
            })
            .context("starting a reader")?;
        self.readers.push(t);
        Ok(())
    }

    /// A handle another thread can use to wake [`Channel::wait_event`].
    pub fn waker(&self) -> crate::hidpp::Waker {
        crate::hidpp::Waker::new(self.tx.clone())
    }

    /// Wait up to `timeout` for the next whole payload, another
    /// collection's report, or a control code.
    fn next(&mut self, timeout: Duration) -> Result<Option<Got>, CentError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.gone {
                return Err(CentError::Io("the dongle went away".into()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let r = match self.rx.recv_timeout(left) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    self.gone = true;
                    continue;
                }
            };
            if r.endpoint == GONE {
                self.gone = true;
                continue;
            }
            if r.endpoint == crate::hidpp::CONTROL {
                if let Some(&c) = r.data.first() {
                    return Ok(Some(Got::Control(c)));
                }
                continue;
            }
            if r.endpoint != 0 {
                let i = Incoming { at: r.at, endpoint: r.endpoint, data: r.data };
                return Ok(Some(Got::Incoming(i)));
            }
            let Some((flags, p)) = unframe(&r.data) else { continue };
            self.partial.extend_from_slice(p);
            if flags & 1 == 0 {
                let data = std::mem::take(&mut self.partial);
                return Ok(Some(Got::Incoming(Incoming { at: r.at, endpoint: 0, data })));
            }
        }
    }

    fn send(&self, payload: &[u8]) -> Result<(), CentError> {
        for f in frames(payload) {
            hid::write_report(&self.handle, &f, self.out_len)
                .map_err(|e| CentError::Io(format!("{e:#}")))?;
        }
        Ok(())
    }

    /// Send a request and wait for its answer's data.
    pub fn request(
        &mut self,
        target: Target,
        feat: u8,
        func: u8,
        params: &[u8],
    ) -> Result<Vec<u8>, CentError> {
        let payload = match target {
            Target::Dongle => direct(feat, func, params),
            Target::Headset(b) => bridged(b, feat, func, params),
        };
        self.send(&payload)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let inc = match self.next(left)? {
                None => return Err(CentError::Timeout),
                Some(Got::Control(c)) => {
                    self.controls.push_back(c);
                    continue;
                }
                Some(Got::Incoming(i)) => i,
            };
            if inc.endpoint != 0 {
                self.queued.push_back(inc);
                continue;
            }
            match classify(&inc.data, target, feat, func) {
                Reply::Data(d) => return Ok(d.to_vec()),
                Reply::Refused(ERR_HEADSET_OFF) => return Err(CentError::HeadsetOff),
                Reply::Refused(c) => return Err(CentError::Refused(c)),
                Reply::Error(c) => return Err(CentError::Code(c)),
                Reply::Ack => {}
                Reply::Other => self.queued.push_back(inc),
            }
        }
    }

    /// The index of feature `id` on the dongle or the headset (ROOT
    /// function 0); `None` if it has none.
    pub fn feature_index(&mut self, target: Target, id: u16) -> Result<Option<u8>, CentError> {
        match self.request(target, 0, 0, &id.to_be_bytes()) {
            Ok(d) => Ok(d.first().copied().filter(|&i| i != 0 || id == feature::ROOT)),
            // Some firmware answers "not found" (05) instead of index 0.
            Err(CentError::Code(0x05)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The bridge to the headset, as a target.
    pub fn headset(&mut self) -> Result<Target> {
        match self.feature_index(Target::Dongle, feature::BRIDGE) {
            Ok(Some(b)) => Ok(Target::Headset(b)),
            Ok(None) => Err(anyhow!("the dongle has no bridge feature")),
            Err(e) => Err(anyhow!("finding the bridge: {e}")),
        }
    }

    /// Block until something happens: a control code, something that
    /// answered nothing, or `timeout` passing (`Ok(None)`; `None` waits for
    /// ever). An error means the dongle went away.
    pub fn wait_event(&mut self, timeout: Option<Duration>) -> Result<Option<Event>, CentError> {
        if let Some(c) = self.controls.pop_front() {
            return Ok(Some(Event::Control(c)));
        }
        if let Some(i) = self.queued.pop_front() {
            return Ok(Some(Event::Incoming(i)));
        }
        // "For ever" as day-long waits.
        let wait = timeout.unwrap_or(Duration::from_secs(86_400));
        Ok(match self.next(wait)? {
            None => None,
            Some(Got::Control(c)) => Some(Event::Control(c)),
            Some(Got::Incoming(i)) => Some(Event::Incoming(i)),
        })
    }

    /// What arrived unasked, and was not an answer to anything; waits up to
    /// `timeout` for the first. Control codes are kept for
    /// [`Channel::wait_event`].
    pub fn incoming(&mut self, timeout: Duration) -> Result<Vec<Incoming>, CentError> {
        let mut wait = if self.queued.is_empty() { timeout } else { Duration::ZERO };
        while let Some(g) = self.next(wait)? {
            match g {
                Got::Control(c) => self.controls.push_back(c),
                Got::Incoming(i) => self.queued.push_back(i),
            }
            wait = Duration::ZERO;
        }
        Ok(self.queued.drain(..).collect())
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.stop.set();
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
    }
}

/// The Centurion collection among `all` for product `pid`.
pub fn collection(all: &[HidInfo], pid: u16) -> Option<&HidInfo> {
    all.iter()
        .find(|i| i.pid == pid && i.usage_page == USAGE_PAGE && i.output_len as usize == FRAME_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_framed_and_split_into_60_byte_fragments() {
        let f = frames(&[0x02, 0x11, 0x99]);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0][..6], [0x51, 0x04, 0x00, 0x02, 0x11, 0x99]);
        assert!(f[0][6..].iter().all(|b| *b == 0));
        let long: Vec<u8> = (0..130).collect();
        let f = frames(&long);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0][..3], [0x51, 61, 0x01]);
        assert_eq!(f[1][..4], [0x51, 61, 0x03, 60]);
        assert_eq!(f[2][..4], [0x51, 11, 0x04, 120]);
        let (flags, p) = unframe(&f[2]).unwrap();
        assert_eq!((flags, p.len()), (0x04, 10));
    }

    #[test]
    fn bridged_requests_carry_their_length_and_software_id() {
        // The headset's ROOT asked for the battery feature (0x0104), the
        // bridge at index 3.
        assert_eq!(
            bridged(3, 0, 0, &[0x01, 0x04]),
            [0x03, 0x19, 0x00, 0x05, 0x00, 0x00, 0x09, 0x01, 0x04]
        );
        assert_eq!(direct(0, 0, &[0x00, 0x03]), [0x00, 0x09, 0x00, 0x03]);
    }

    #[test]
    fn answers_errors_acks_and_events_are_told_apart() {
        let h = Target::Headset(3);
        // The dongle's acknowledgement, then the headset's answer.
        assert_eq!(classify(&[0x03, 0x19], h, 2, 0), Reply::Ack);
        let answer = [0x03, 0x10, 0x00, 0x06, 0x00, 0x02, 0x09, 0x32, 0x32, 0x00];
        assert_eq!(classify(&answer, h, 2, 0), Reply::Data(&[0x32, 0x32, 0x00]));
        // The same answer to another program (software id 0x0A) is not ours.
        let theirs = [0x03, 0x10, 0x00, 0x06, 0x00, 0x02, 0x0A, 0x32, 0x32, 0x00];
        assert_eq!(classify(&theirs, h, 2, 0), Reply::Other);
        // The headset is off: the dongle refuses.
        assert_eq!(classify(&[0xFF, 0x03, 0x19, 0x0B], h, 2, 0), Reply::Refused(0x0B));
        // The headset's own error, even one with the same code.
        let own = [0x03, 0x10, 0x00, 0x05, 0x00, 0xFF, 0x02, 0x09, 0x0B];
        assert_eq!(classify(&own, h, 2, 0), Reply::Error(0x0B));
        let err = [0x03, 0x10, 0x00, 0x05, 0x00, 0xFF, 0x02, 0x19, 0x05];
        assert_eq!(classify(&err, h, 2, 1), Reply::Error(0x05));
        // The dongle's own features.
        assert_eq!(
            classify(&[0x00, 0x09, 0x03, 0x00, 0x01], Target::Dongle, 0, 0),
            Reply::Data(&[0x03, 0x00, 0x01])
        );
        assert_eq!(classify(&[0xFF, 0x01, 0x09, 0x02], Target::Dongle, 1, 0), Reply::Error(0x02));
        // The headset coming and going.
        assert_eq!(connection_event(&[0x03, 0x00, 0x00, 0x01], 3), Some(true));
        assert_eq!(connection_event(&[0x03, 0x00, 0x00, 0x00], 3), Some(false));
        assert_eq!(classify(&[0x03, 0x00, 0x00, 0x01], h, 2, 0), Reply::Other);
    }

    #[test]
    fn only_the_headsets_own_messages_are_events() {
        // Feature 4, function 0, software id 0: by itself.
        let ev = [0x03, 0x10, 0x00, 0x06, 0x00, 0x04, 0x00, 0x2A, 0x2A, 0x00];
        assert_eq!(headset_event(&ev, 3), Some((4, 0, &[0x2A, 0x2A, 0x00][..])));
        // An answer to our request (software id 9) is not.
        let reply = [0x03, 0x10, 0x00, 0x06, 0x00, 0x04, 0x09, 0x2A, 0x2A, 0x00];
        assert_eq!(headset_event(&reply, 3), None);
        // Nor an error, nor the connection event.
        let err = [0x03, 0x10, 0x00, 0x05, 0x00, 0xFF, 0x04, 0x09, 0x05];
        assert_eq!(headset_event(&err, 3), None);
        assert_eq!(headset_event(&[0x03, 0x00, 0x00, 0x01], 3), None);
    }
}
