//! One worker thread per device connection, each owning its HID++ channel.
//!
//! A worker spends its life blocked in [`Channel::wait_event`]: it wakes when
//! the device sends something (a battery change, the keyboard waking or going
//! to sleep, the headset switching off or on), when the tray asks for a
//! refresh, or — only while the device is awake — when the fallback reading is
//! due. While a device is asleep or off the wait has no timeout at all:
//! nothing is sent to it until it announces itself.
//!
//! What a worker learns goes into the shared [`Status`]; then it posts
//! `WM_APP_STATE` so the tray redraws.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use anyhow::{Context, anyhow, bail};
use windows::core::GUID;

use crate::audio::{Com, Mic};
use crate::battery::{self, Battery, HeadsetPower};
use crate::centurion::{self, CentError, Target};
use crate::hid::HidInfo;
use crate::hidpp::{self, Channel, Event, HidppError, RECEIVER, Waker, feature};
use crate::input::ButtonAction;
use crate::lighting::{HeadsetLighting, Rgb};
use crate::onboard_eq;
use crate::perkey;

pub const WM_APP_STATE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;

/// Control codes for a worker.
pub const REFRESH: u8 = 1;
pub const QUIT: u8 = 2;
/// The keyboard's worker: the wanted preview changed.
const PREVIEW: u8 = 3;
/// The keyboard's worker: new settings wait in its update slot.
const UPDATE: u8 = 4;
/// The headset's worker: the wanted equaliser preview changed.
const EQ_PREVIEW: u8 = 5;

/// The equaliser the settings window wants heard while it is being edited,
/// and the headset worker to tell.
struct EqSlot {
    wanted: Option<Vec<f32>>,
    waker: Option<Waker>,
}

/// The G935's (Windows' equaliser for it) and the PRO X 2's (its own).
static EQ_SLOTS: [Mutex<EqSlot>; 2] = [
    Mutex::new(EqSlot { wanted: None, waker: None }),
    Mutex::new(EqSlot { wanted: None, waker: None }),
];

fn eq_slot_of(device: Device) -> std::sync::MutexGuard<'static, EqSlot> {
    let n = usize::from(device == Device::ProX2);
    EQ_SLOTS[n].lock().unwrap_or_else(|e| e.into_inner())
}

fn eq_slot() -> std::sync::MutexGuard<'static, EqSlot> {
    eq_slot_of(Device::Headset)
}

/// Have the headset play these gains, or (`None`) go back to the saved
/// equaliser, or the one found when none is saved. The G935's is Windows'
/// equaliser for it, heard from the next playback start; the PRO X 2's is
/// its own, heard at once. Sent only when it changes.
pub fn preview_eq(device: Device, gains: Option<Vec<f32>>) {
    let mut slot = eq_slot_of(device);
    if slot.wanted == gains {
        return;
    }
    slot.wanted = gains;
    if let Some(w) = &slot.waker {
        w.wake(EQ_PREVIEW);
    }
}

/// Unregisters a headset worker from equaliser previews when it ends.
struct EqWorker(Device);

impl Drop for EqWorker {
    fn drop(&mut self) {
        eq_slot_of(self.0).waker = None;
    }
}

/// New settings for a running keyboard worker.
type UpdateSlot = Arc<Mutex<Option<KeyboardSetup>>>;

/// A layout the settings window wants shown on the keyboard while it is
/// being edited, as (zone, colour), and the keyboard workers to tell (one
/// per link: the receiver's and the cable's).
struct PreviewSlot {
    wanted: Option<Vec<(u8, Rgb)>>,
    wakers: Vec<(u64, Waker)>,
    next_id: u64,
}

static PREVIEW_SLOT: Mutex<PreviewSlot> =
    Mutex::new(PreviewSlot { wanted: None, wakers: Vec::new(), next_id: 0 });

fn preview_slot() -> std::sync::MutexGuard<'static, PreviewSlot> {
    PREVIEW_SLOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Show `frame` on the keyboard, or stop showing it (`None`): the keyboard
/// then shows blu-ghub's layout if the settings say so, or its own again.
pub fn preview(frame: Option<Vec<(u8, Rgb)>>) {
    let mut slot = preview_slot();
    if slot.wanted == frame {
        return;
    }
    slot.wanted = frame;
    for (_, w) in &slot.wakers {
        w.wake(PREVIEW);
    }
}

/// 0x8071 fn5 set: software control of the RGB clusters on, or off. Never
/// the power-modes bit (0x02): the keyboard keeps its own sleep.
const CLAIM: [u8; 3] = [0x01, 0x01, 0x00];
const RELEASE: [u8; 3] = [0x01, 0x00, 0x00];

/// What the keyboard shows besides its own stored layout: the editor's
/// preview while one is up, else blu-ghub's layout if the settings say so.
///
/// Painted with the lighting claimed from the keyboard's own effects, which
/// otherwise draw over painted keys within a minute (verified), and into
/// its RAM only. The keyboard forgets the claim when it sleeps, so it is
/// claimed and painted again at every wake; with nothing to show, the claim
/// is handed back and the keyboard shows its stored layout at once.
struct Painter {
    own: Option<Vec<(u8, Rgb)>>,
    /// How bright blu-ghub's layout and overlay are shown (1 = as they
    /// are): below 1 while dimmed. With no layout of blu-ghub's, dimmed
    /// hands the lighting back, and the keyboard dims its own.
    level: f32,
    /// Keys painted over whatever else is shown: the bank on G1-G5.
    overlay: Option<Vec<(u8, Rgb)>>,
    feat: Option<u8>,
    effects: Option<u8>,
    /// Gave up: a feature missing, or the keyboard refused.
    failed: bool,
    claimed: bool,
    /// What was last painted since the claim.
    shown: std::collections::HashMap<u8, Rgb>,
}

impl Painter {
    fn new(own: Option<Vec<(u8, Rgb)>>) -> Self {
        Painter {
            own,
            level: 1.0,
            overlay: None,
            feat: None,
            effects: None,
            failed: false,
            claimed: false,
            shown: Default::default(),
        }
    }

    fn wanted(&self) -> Option<Vec<(u8, Rgb)>> {
        // A preview shows the layout being edited as it is, G-keys included.
        if let Some(p) = preview_slot().wanted.clone() {
            return Some(p);
        }
        let base = self.own.clone();
        if base.is_none() && (self.overlay.is_none() || self.level < 1.0) {
            return None;
        }
        let mut keys: std::collections::BTreeMap<u8, Rgb> =
            base.unwrap_or_default().into_iter().collect();
        keys.extend(self.overlay.iter().flatten().copied());
        let level = self.level.clamp(0.0, 1.0);
        Some(
            keys.into_iter()
                .map(|(z, c)| (z, Rgb(c.0.map(|v| (f32::from(v) * level).round() as u8))))
                .collect(),
        )
    }

    /// Does blu-ghub show anything (and so dims it)?
    fn shows(&self) -> bool {
        self.own.is_some() || self.overlay.is_some()
    }

    /// The keyboard went to sleep or away: the claim and what it showed are
    /// gone.
    fn forget(&mut self) {
        self.shown.clear();
        self.claimed = false;
    }

    fn features(&mut self, ch: &mut Channel, dev: u8, name: &str) -> Option<(u8, u8)> {
        let mut find = |id: u16, what: &str| match ch.feature_index(dev, id) {
            Ok(Some((f, _, _))) => Some(f),
            Ok(None) => {
                warn!("{name}: no {what} feature; no layout of blu-ghub's");
                None
            }
            Err(e) => {
                debug!("{name}: lighting: {e}");
                None
            }
        };
        if self.feat.is_none() {
            self.feat = find(feature::PER_KEY_LIGHTING_V2, "per-key lighting");
            self.failed |= self.feat.is_none();
        }
        if self.effects.is_none() && self.feat.is_some() {
            self.effects = find(feature::RGB_EFFECTS, "RGB effects");
            self.failed |= self.effects.is_none();
        }
        self.feat.zip(self.effects)
    }

    /// Hand the lighting back to the keyboard's own effects.
    fn release(&mut self, ch: &mut Channel, dev: u8, name: &str) {
        if self.claimed
            && let Some(fx) = self.effects
        {
            match ch.request(dev, fx, 5, &RELEASE) {
                Ok(_) => debug!("{name}: lighting handed back"),
                Err(e) => debug!("{name}: handing the lighting back: {e}"),
            }
        }
        self.forget();
    }

    fn paint(&mut self, ch: &mut Channel, dev: u8, name: &str) {
        if self.failed {
            return;
        }
        let Some(wanted) = self.wanted() else {
            self.release(ch, dev, name);
            return;
        };
        let Some((feat, fx)) = self.features(ch, dev, name) else { return };
        // Keys painted before but not wanted now (a smaller layout, the bank
        // indicator alone) go back to the keyboard's own colours: hand the
        // lighting back so it draws its layout again, and claim afresh.
        if self.claimed && self.shown.keys().any(|z| !wanted.iter().any(|(w, _)| w == z)) {
            if let Err(e) = ch.request(dev, fx, 5, &RELEASE) {
                debug!("{name}: handing the lighting back: {e}");
            }
            self.forget();
        }
        // The keyboard drops the first frame after a claim (seen in E7 and
        // again here): a fresh claim gets the whole frame twice.
        let fresh = !self.claimed;
        if !self.claimed {
            match ch.request(dev, fx, 5, &CLAIM) {
                Ok(_) => {
                    debug!("{name}: lighting claimed");
                    self.claimed = true;
                    self.shown.clear();
                }
                Err(e) => {
                    warn!("{name}: could not claim the lighting: {e}");
                    self.failed = matches!(e, HidppError::Error20(_));
                    return;
                }
            }
        }
        let changes: Vec<(u8, Rgb)> =
            wanted.iter().copied().filter(|(z, c)| self.shown.get(z) != Some(c)).collect();
        if changes.is_empty() {
            return;
        }
        let started = Instant::now();
        let requests = perkey::requests(&changes);
        for _ in 0..if fresh { 2 } else { 1 } {
            if let Err(e) = send_frame(ch, dev, feat, &requests, name) {
                warn!("{name}: painting stopped: {e}");
                self.failed = matches!(e, HidppError::Error20(_));
                self.shown.clear();
                return;
            }
        }
        self.shown = wanted.into_iter().collect();
        debug!(
            "{name}: painted {} keys in {} requests, {} ms",
            changes.len(),
            requests.len() + 1,
            started.elapsed().as_millis()
        );
    }
}

/// One frame: the requests, then the frame end (RAM only).
fn send_frame(
    ch: &mut Channel,
    dev: u8,
    feat: u8,
    requests: &[(u8, Vec<u8>)],
    name: &str,
) -> Result<(), HidppError> {
    for (func, params) in requests {
        let r = ch.request(dev, feat, *func, params)?;
        // fn1 echoes its zones, FF for one it did not take.
        if *func == perkey::SET_ZONES {
            for (sent, got) in params.chunks(4).zip(r.chunks(4)) {
                if sent.len() == 4 && got.first() == Some(&0xFF) {
                    debug!("{name}: lighting: zone {:#04x} refused", sent[0]);
                }
            }
        }
    }
    ch.request(dev, feat, perkey::FRAME_END, &perkey::FRAME_END_RAM)?;
    Ok(())
}

/// Registers a keyboard worker for previews, and unregisters it when it
/// ends.
struct PreviewWorker(u64);

impl PreviewWorker {
    fn register(w: Waker) -> Self {
        let mut slot = preview_slot();
        let id = slot.next_id;
        slot.next_id += 1;
        slot.wakers.push((id, w));
        PreviewWorker(id)
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        preview_slot().wakers.retain(|(id, _)| *id != self.0);
    }
}

/// A device as the user sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Keyboard,
    Headset,
    ProX2,
}

impl Device {
    pub const ALL: [Device; 3] = [Device::Keyboard, Device::Headset, Device::ProX2];

    pub fn name(self) -> &'static str {
        match self {
            Device::Keyboard => "G915",
            Device::Headset => "G935",
            Device::ProX2 => "PRO X 2",
        }
    }

    /// A symbol for the kind of device, to tell a keyboard from a headset
    /// at a glance.
    pub fn icon(self) -> &'static str {
        match self {
            Device::Keyboard => "\u{2328}",
            Device::Headset | Device::ProX2 => "\u{1F3A7}",
        }
    }

    /// Where its battery is in [`Device::ALL`], for per-device state.
    pub fn index(self) -> usize {
        self as usize
    }

    /// The name with its symbol in front, where people read it: the symbols
    /// line up when the two are listed.
    pub fn label(self) -> String {
        format!("{} {}", self.icon(), self.name())
    }
}

/// A connection a worker serves. The G915 has two: through its LIGHTSPEED
/// receiver, and on its USB cable (while charging).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    KeyboardReceiver,
    KeyboardCable,
    Headset,
    ProX2,
}

impl Link {
    pub const ALL: [Link; 4] =
        [Link::KeyboardCable, Link::KeyboardReceiver, Link::Headset, Link::ProX2];

    fn label(self) -> &'static str {
        match self {
            Link::KeyboardReceiver => "G915",
            Link::KeyboardCable => "G915 (cable)",
            Link::Headset => "G935",
            Link::ProX2 => "PRO X 2",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// No receiver, cable or dongle.
    Absent,
    /// The receiver or dongle is there; the device is asleep, off or out of range.
    Sleeping,
    Connected,
}

/// What is known about one connection.
#[derive(Debug, Clone)]
pub struct LinkStatus {
    pub state: State,
    /// The last reading, kept while the device sleeps.
    pub battery: Option<Battery>,
    pub details: super::details::Details,
}

impl Default for LinkStatus {
    fn default() -> Self {
        Self { state: State::Absent, battery: None, details: Default::default() }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub keyboard_receiver: LinkStatus,
    pub keyboard_cable: LinkStatus,
    pub headset: LinkStatus,
    pub prox2: LinkStatus,
}

impl Status {
    fn link_mut(&mut self, link: Link) -> &mut LinkStatus {
        match link {
            Link::KeyboardReceiver => &mut self.keyboard_receiver,
            Link::KeyboardCable => &mut self.keyboard_cable,
            Link::Headset => &mut self.headset,
            Link::ProX2 => &mut self.prox2,
        }
    }

    /// The device's status: for the keyboard, the cable wins while it is
    /// plugged in (the radio link is down meanwhile).
    pub fn device(&self, device: Device) -> &LinkStatus {
        match device {
            Device::Keyboard if self.keyboard_cable.state != State::Absent => &self.keyboard_cable,
            Device::Keyboard => &self.keyboard_receiver,
            Device::Headset => &self.headset,
            Device::ProX2 => &self.prox2,
        }
    }

    /// The devices to list: those whose receiver, dongle or cable is
    /// plugged in, or all of them if none is (so it says what it looks for).
    pub fn listed(&self) -> Vec<Device> {
        let p: Vec<Device> =
            Device::ALL.into_iter().filter(|&d| self.device(d).state != State::Absent).collect();
        if p.is_empty() { Device::ALL.to_vec() } else { p }
    }
}

pub type Shared = Arc<Mutex<Status>>;

/// A running worker.
pub struct Worker {
    pub link: Link,
    waker: Waker,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// A keyboard worker's: settings applied while it runs.
    updates: Option<UpdateSlot>,
}

impl Worker {
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }
    pub fn refresh(&self) {
        self.waker.wake(REFRESH);
    }

    /// Hand a keyboard worker new settings, applied in place: it sends the
    /// keyboard only what they change. `false` for a headset worker.
    pub fn update_keyboard(&self, setup: KeyboardSetup) -> bool {
        let Some(slot) = &self.updates else { return false };
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(setup);
        self.waker.wake(UPDATE);
        true
    }
    /// Ask the worker to stop and wait for it (it closes its channel). At
    /// most a few seconds: a request in flight finishes or times out first.
    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.waker.wake(QUIT);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A worker dropped without [`Worker::stop`] (the app torn down some other
/// way) still stops cleanly: the headset's worker hands its buttons back.
impl Drop for Worker {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Context a worker needs to report back.
#[derive(Clone)]
pub struct Reporter {
    pub shared: Shared,
    pub hwnd: isize,
}

impl Reporter {
    fn update(&self, link: Link, f: impl FnOnce(&mut LinkStatus)) {
        {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            f(s.link_mut(link));
        }
        unsafe {
            let _ =
                PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_APP_STATE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Which receiver slot holds the G915.
enum Slot {
    Found(u8),
    /// The pairing table was read and has no G915.
    NotHere,
    /// The pairing table could not be read.
    Unknown,
}

/// The receiver's slot for the G915 (wireless product id 0x407C), from its
/// pairing register. A reply only counts if it echoes the slot asked about:
/// another program may be reading the same register.
fn keyboard_slot(ch: &mut Channel) -> Slot {
    let mut any_read = false;
    for slot in 0..6u8 {
        for _attempt in 0..3 {
            match ch.read_register(RECEIVER, 0xB5, true, [0x20 + slot, 0, 0]) {
                Ok(p) if p.first() == Some(&(0x20 + slot)) => {
                    any_read = true;
                    if p.len() >= 5 && p[3] == 0x40 && p[4] == 0x7C {
                        return Slot::Found(slot + 1);
                    }
                    break;
                }
                // Someone else's reply to the same register: ask again.
                Ok(_) => continue,
                // An empty slot answers with an error; so does nothing else.
                Err(_) => {
                    any_read = true;
                    break;
                }
            }
        }
    }
    if any_read { Slot::NotHere } else { Slot::Unknown }
}

/// Make sure the receiver tells us when a device connects or disconnects.
/// The setting (register 0x00, bit 0x000100) lives in the receiver's RAM and
/// is lost when it is unplugged; G HUB used to turn it on. Only the receiver
/// is involved, never the keyboard.
fn enable_link_notifications(ch: &mut Channel) {
    match ch.read_register(RECEIVER, 0x00, false, [0; 3]) {
        Ok(p) if p.len() >= 3 && p[1] & 0x01 == 0 => {
            match ch.write_register(RECEIVER, 0x00, [p[0], p[1] | 0x01, p[2]]) {
                Ok(()) => info!("receiver: turned on connection notifications"),
                Err(e) => warn!("receiver: could not turn on connection notifications: {e}"),
            }
        }
        Ok(_) => {}
        Err(e) => warn!("receiver: could not read its notification flags: {e}"),
    }
}

/// What the keyboard's worker does besides the battery.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct KeyboardSetup {
    pub gkeys: super::keyboard_gkeys::Setup,
    /// blu-ghub's layout, to keep shown; `None`: the keyboard's own.
    pub layout: Option<Vec<(u8, Rgb)>>,
    pub power: crate::config::KeyboardPower,
}

/// Start a worker for `link` if its hardware is among `all`.
pub fn start(
    link: Link,
    all: &[HidInfo],
    rep: Reporter,
    poll: Duration,
    headset_config: crate::config::Headset,
    keyboard_setup: KeyboardSetup,
    prox2_config: crate::config::ProX2,
) -> Option<Worker> {
    let (pid, label) = match link {
        Link::KeyboardReceiver => (0xC547, "G915 receiver"),
        Link::KeyboardCable => (0xC33E, "G915 cable"),
        Link::Headset => (0x0A87, "G935"),
        Link::ProX2 => return start_prox2(all, rep, poll, prox2_config),
    };
    let groups = hidpp::hidpp_groups(all, pid);
    let only_one = groups.len() == 1;
    let mut chosen = None;
    for cols in groups {
        let path = cols[0].path.clone();
        let mut ch = match Channel::open(&cols, label) {
            Ok(c) => c,
            Err(e) => {
                warn!("{label}: cannot open its HID++ channel: {e:#}");
                continue;
            }
        };
        let dev = match link {
            Link::KeyboardReceiver => match keyboard_slot(&mut ch) {
                Slot::Found(s) => s,
                Slot::Unknown if only_one => 1,
                // Another product's receiver (a mouse's, say): not ours.
                _ => continue,
            },
            _ => RECEIVER,
        };
        chosen = Some((ch, dev, path));
        break;
    }
    let (ch, dev, path) = chosen?;
    let mic = (link == Link::Headset).then(|| MicSetup {
        telephony: hidpp::sibling(all, &path, TELEPHONY_PAGE).cloned(),
        container: crate::audio::container_of_interface(&path)
            .map_err(|e| warn!("{label}: {e:#}"))
            .ok(),
    });
    let waker = ch.waker();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let updates: Option<UpdateSlot> = (link != Link::Headset).then(|| Arc::new(Mutex::new(None)));
    let worker_updates = updates.clone().unwrap_or_default();
    let thread = std::thread::Builder::new()
        .name(format!("worker-{}", link.label()))
        .spawn(move || {
            info!("{}: worker started (device index {dev:#04x})", link.label());
            match link {
                Link::KeyboardReceiver | Link::KeyboardCable => {
                    keyboard(ch, link, dev, &rep, poll, keyboard_setup, worker_updates)
                }
                Link::Headset => headset(ch, &rep, poll, headset_config, mic.unwrap_or_default()),
                Link::ProX2 => unreachable!("started by start_prox2"),
            }
            rep.update(link, |s| s.state = State::Absent);
            info!("{}: worker stopped", link.label());
            done.store(true, Ordering::SeqCst);
        })
        .ok()?;
    Some(Worker { link, waker, finished, thread: Some(thread), updates })
}

/// A HID++ 2.0 event (software id 0) from `dev` on feature index `feat`.
fn event_payload(data: &[u8], dev: u8, feat: u8) -> Option<&[u8]> {
    (data.len() >= 7
        && data[0] == hidpp::LONG
        && data[1] == dev
        && data[2] == feat
        && data[3] & 0x0F == 0)
        .then(|| &data[4..])
}

/// Any unsolicited HID++ 2.0 event from `dev`: not an error, not a reply to
/// anyone's request. Proof the device is awake.
fn is_event_from(data: &[u8], dev: u8) -> bool {
    data.len() >= 7
        && data[0] == hidpp::LONG
        && data[1] == dev
        && data[2] != 0xFF
        && data[2] != 0x8F
        && data[3] & 0x0F == 0
}

/// How long to wait: until the fallback reading is due while the device is
/// awake, for ever while it sleeps.
fn wait_for(awake: bool, due: Option<Instant>, poll: Duration) -> Option<Duration> {
    awake.then(|| due.map(|d| d.saturating_duration_since(Instant::now())).unwrap_or(poll))
}

/// What the keyboard worker keeps besides its channel.
struct KeyboardParts {
    gkeys: super::keyboard_gkeys::Takeover,
    painter: Painter,
    updates: UpdateSlot,
    /// The details that do not change, once read.
    fixed: Option<super::details::Details>,
    power: crate::config::KeyboardPower,
    dimmer: super::dimmer::Dimmer,
}

fn keyboard(
    mut ch: Channel,
    link: Link,
    dev: u8,
    rep: &Reporter,
    poll: Duration,
    setup: KeyboardSetup,
    updates: UpdateSlot,
) {
    let mut parts = KeyboardParts {
        gkeys: super::keyboard_gkeys::Takeover::new(setup.gkeys),
        painter: Painter::new(setup.layout),
        updates,
        fixed: None,
        power: setup.power,
        dimmer: super::dimmer::Dimmer::new(setup.power.dim),
    };
    keyboard_loop(&mut ch, link, dev, rep, poll, &mut parts);
    // However the loop ended: hand the G-keys and the lighting back.
    parts.gkeys.release(&mut ch, dev);
    parts.painter.release(&mut ch, dev, link.label());
}

fn keyboard_loop(
    ch: &mut Channel,
    link: Link,
    dev: u8,
    rep: &Reporter,
    poll: Duration,
    parts: &mut KeyboardParts,
) {
    let KeyboardParts { gkeys, painter, updates, fixed, power, dimmer } = parts;
    // The details were read, and the lighting timers sent, since the
    // keyboard last connected.
    let mut details_read = false;
    let mut timers_set = false;
    let name = link.label();
    // Look at the idle time again, and repaint at the dimmer's level if it
    // changed; with nothing of blu-ghub's shown, the keyboard dims itself.
    let dim = |dimmer: &mut super::dimmer::Dimmer, painter: &mut Painter, ch: &mut Channel| {
        if !painter.shows() {
            dimmer.stop();
            painter.level = 1.0;
            return;
        }
        if let Some(level) = dimmer.tick(super::dimmer::idle_for(), Instant::now()) {
            debug!("{name}: lighting at {:.0} %", level * 100.0);
            painter.level = level;
            painter.paint(ch, dev, name);
        }
    };
    let wireless = link == Link::KeyboardReceiver;
    if wireless {
        enable_link_notifications(ch);
    }
    rep.update(link, |s| s.state = State::Sleeping);
    let _registered = PreviewWorker::register(ch.waker());
    // Feature indices, looked up once the keyboard answers.
    let mut battery_idx: Option<u8> = None;
    let mut status_idx: Option<u8> = None;
    let mut connected = false;
    let mut need_read = true;
    let mut last_ok: Option<Instant> = None;
    let mut due: Option<Instant> = None;

    loop {
        if need_read {
            need_read = false;
            let read = (|| -> Result<Battery, HidppError> {
                let idx = match battery_idx {
                    Some(i) => i,
                    None => {
                        let i = ch
                            .feature_index(dev, feature::BATTERY_VOLTAGE)?
                            .ok_or_else(|| HidppError::Io("no BATTERY_VOLTAGE feature".into()))?
                            .0;
                        status_idx =
                            ch.feature_index(dev, feature::WIRELESS_DEVICE_STATUS)?.map(|f| f.0);
                        battery_idx = Some(i);
                        i
                    }
                };
                let p = ch.request(dev, idx, 0, &[])?;
                battery::from_g915(&p).ok_or_else(|| HidppError::Io("bad battery reply".into()))
            })();
            match read {
                Ok(b) => {
                    debug!("{name}: {} ({} mV)", b.short(), b.millivolts);
                    connected = true;
                    last_ok = Some(Instant::now());
                    due = Some(Instant::now() + poll);
                    rep.update(link, |s| {
                        s.state = State::Connected;
                        s.battery = Some(b);
                    });
                    gkeys.settle(ch, dev);
                    if !timers_set {
                        timers_set = true;
                        super::dimmer::set_timers(ch, dev, power, name);
                    }
                    painter.overlay = gkeys.indicator();
                    painter.paint(ch, dev, name);
                    if dimmer.due().is_none() {
                        dim(dimmer, painter, ch);
                    }
                    if !details_read {
                        details_read = true;
                        let mut d = fixed
                            .get_or_insert_with(|| {
                                super::details::read_keyboard_fixed(ch, dev, wireless)
                            })
                            .clone();
                        super::details::read_keyboard_live(ch, dev, &mut d, gkeys.bank_sector());
                        if let Some(b) = gkeys.bank_label() {
                            d.profile = Some(b);
                        }
                        rep.update(link, |s| s.details = d);
                    }
                }
                // A sleeping keyboard is answered by the receiver: 0x09
                // "resource error", or 0x08 "unknown device" once the link is
                // down (the pairing itself is still there). The receiver
                // announces the link coming back, so just wait for that.
                Err(HidppError::Offline(_))
                | Err(HidppError::Error10(0x08))
                | Err(HidppError::Timeout) => {
                    debug!("{name}: asleep or out of range");
                    connected = false;
                    due = None;
                    rep.update(link, |s| s.state = State::Sleeping);
                }
                Err(HidppError::Io(e)) if e.contains("gone") => return,
                Err(e) => {
                    warn!("{name}: battery read failed: {e}");
                    if connected {
                        due = Some(Instant::now() + poll);
                    }
                }
            }
        }

        let wait = wait_for(connected, due, poll).map(|w| match dimmer.due() {
            Some(d) => w.min(d.saturating_duration_since(Instant::now())),
            None => w,
        });
        match ch.wait_event(wait) {
            Err(e) => {
                info!("{name}: {e}");
                return;
            }
            Ok(None) => {
                let now = Instant::now();
                if connected && dimmer.due().is_some_and(|d| d <= now) {
                    dim(dimmer, painter, ch);
                }
                need_read = connected && due.is_none_or(|d| d <= now);
            }
            Ok(Some(Event::Control(QUIT))) => return,
            Ok(Some(Event::Control(PREVIEW))) => {
                if connected {
                    painter.paint(ch, dev, name);
                } else {
                    painter.forget();
                }
            }
            Ok(Some(Event::Control(UPDATE))) => {
                let new = updates.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(s) = new {
                    debug!("{name}: new settings, applied in place");
                    if gkeys.update(ch, dev, s.gkeys, connected) {
                        // A mode switch wiped the keyboard's lighting.
                        painter.forget();
                    }
                    painter.own = s.layout;
                    painter.overlay = gkeys.indicator();
                    if s.power != *power {
                        *power = s.power;
                        dimmer.set(power.dim);
                        timers_set = false;
                    }
                    if connected {
                        // Changing settings is input: bright, then timed.
                        dimmer.activity(Instant::now());
                        painter.level = 1.0;
                        painter.paint(ch, dev, name);
                        dim(dimmer, painter, ch);
                        if !timers_set {
                            timers_set = true;
                            super::dimmer::set_timers(ch, dev, power, name);
                        }
                    }
                }
            }
            Ok(Some(Event::Control(_))) => {
                gkeys.invalidate();
                need_read = true;
            }
            Ok(Some(Event::Report(r))) => {
                let d = &r.data;
                if let Some(p) = gkeys.event_feature().and_then(|g| event_payload(d, dev, g)) {
                    // Windows does not see a G-key taken by blu-ghub as input.
                    if let Some(level) = dimmer.activity(Instant::now()) {
                        painter.level = level;
                        painter.paint(ch, dev, name);
                    }
                    gkeys.on_keys(ch, dev, p[0]);
                    continue;
                }
                if let Some(p) = gkeys.mkey_feature().and_then(|m| event_payload(d, dev, m)) {
                    if let Some(level) = dimmer.activity(Instant::now()) {
                        painter.level = level;
                        painter.paint(ch, dev, name);
                    }
                    if gkeys.on_mkeys(ch, dev, p[0]) {
                        painter.overlay = gkeys.indicator();
                        painter.paint(ch, dev, name);
                        if let Some(b) = gkeys.bank_label() {
                            rep.update(link, |s| s.details.profile = Some(b));
                        }
                    }
                    continue;
                }
                let just_read =
                    connected && last_ok.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                // HID++ 1.0 "device connection" from the receiver: flag bit 6
                // set means the link is down.
                if wireless && d.len() >= 7 && d[0] == hidpp::SHORT && d[1] == dev && d[2] == 0x41 {
                    if d[4] & 0x40 == 0 {
                        debug!("{name}: link up");
                        need_read = !just_read;
                    } else {
                        debug!("{name}: link down");
                        connected = false;
                        due = None;
                        painter.forget();
                        gkeys.forget();
                        painter.overlay = None;
                        painter.level = 1.0;
                        dimmer.stop();
                        details_read = false;
                        timers_set = false;
                        rep.update(link, |s| s.state = State::Sleeping);
                    }
                } else if let Some(p) = battery_idx.and_then(|i| event_payload(d, dev, i)) {
                    if let Some(b) = battery::from_g915(p) {
                        debug!("{name}: battery event {} ({} mV)", b.short(), b.millivolts);
                        connected = true;
                        last_ok = Some(Instant::now());
                        due = Some(Instant::now() + poll);
                        rep.update(link, |s| {
                            s.state = State::Connected;
                            s.battery = Some(b);
                        });
                    }
                } else if status_idx.is_some_and(|i| event_payload(d, dev, i).is_some()) {
                    // Wireless device status: the keyboard (re)connected. It
                    // usually follows the receiver's link-up within a
                    // millisecond, which already caused a read.
                    need_read = !just_read;
                } else if !connected && is_event_from(d, dev) {
                    // Any event at all from a keyboard we think is asleep
                    // means it is not.
                    need_read = true;
                } else if is_event_from(d, dev) {
                    debug!("{name}: event {}", crate::diag::hex(&d[..d.len().min(8)]));
                }
            }
        }
    }
}

/// The headset's telephony collection (usage page 0x0B): where its mute
/// button and boom report while blu-ghub has its buttons.
const TELEPHONY_PAGE: u16 = 0x000B;
/// That collection's one report: `08 xx`.
const TELEPHONY_REPORT: u8 = 0x08;
/// Its bits. Only the mute button (Phone Mute) is in the descriptor, beside
/// a Hook Switch the G935 has no use for; to Windows the boom's two bits are
/// padding, so it never sees them.
const MUTE_BUTTON: u8 = 0x01;
const BOOM_UP: u8 = 0x10;
const BOOM_DOWN: u8 = 0x20;

/// A failed takeover is tried again this often, a few times: the
/// microphone may not be in Windows' list yet just after the dongle is
/// plugged in.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const RETRIES: u8 = 3;

/// What the headset asks of the microphone while blu-ghub has its buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicRequest {
    /// The mute button.
    Toggle,
    /// The boom raised.
    Mute,
    /// The boom lowered.
    Unmute,
}

fn mic_request(bits: u8) -> Option<MicRequest> {
    if bits & BOOM_UP != 0 {
        Some(MicRequest::Mute)
    } else if bits & BOOM_DOWN != 0 {
        Some(MicRequest::Unmute)
    } else if bits & MUTE_BUTTON != 0 {
        Some(MicRequest::Toggle)
    } else {
        None
    }
}

/// What blu-ghub does to the microphone in Windows for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicAction {
    Toggle,
    /// Mute even if Windows believes it already is ([`Mic::mute_surely`]).
    MuteSurely,
    /// A plain mute, never forced.
    Mute,
    /// Unmute even if Windows believes it already is ([`Mic::unmute`]).
    Unmute,
}

/// `unsure`: no mute has gone through since the takeover, so Windows'
/// state may be stale either way.
fn mic_action(req: MicRequest, unsure: bool) -> MicAction {
    match req {
        MicRequest::Toggle if unsure => MicAction::MuteSurely,
        MicRequest::Toggle => MicAction::Toggle,
        MicRequest::Mute => MicAction::Mute,
        MicRequest::Unmute => MicAction::Unmute,
    }
}

/// What a report from the headset means.
#[derive(Debug, PartialEq)]
enum Route {
    /// Which G-keys are down (bit 0 = G1). Only sent while they are taken.
    Keys(u8),
    /// The mute button or the boom. Only sent while the G-keys are taken.
    Mic(MicRequest),
    Power(HeadsetPower),
    /// Any other event from the headset: proof it is on.
    Wake,
    Ignore,
}

fn route(d: &[u8], dev: u8, gkey: Option<u8>, adc: Option<u8>) -> Route {
    if d.len() == 2 && d[0] == TELEPHONY_REPORT {
        return mic_request(d[1]).map_or(Route::Ignore, Route::Mic);
    }
    if let Some(p) = gkey.and_then(|i| event_payload(d, dev, i)) {
        return Route::Keys(p[0]);
    }
    if let Some(p) = adc.and_then(|i| event_payload(d, dev, i)) {
        return battery::from_g935(p).map_or(Route::Ignore, Route::Power);
    }
    if is_event_from(d, dev) { Route::Wake } else { Route::Ignore }
}

/// What the headset worker needs to reach the microphone: the collection
/// the mute button and boom report on, and the headset's device container,
/// which its recording device in Windows shares.
#[derive(Default)]
pub struct MicSetup {
    pub telephony: Option<HidInfo>,
    pub container: Option<GUID>,
}

/// The headset's long HID++ handle and GKEY feature index while blu-ghub
/// has its buttons, for [`emergency_hand_back`].
static TAKEN: Mutex<Option<(isize, u8)>> = Mutex::new(None);

fn taken() -> std::sync::MutexGuard<'static, Option<(isize, u8)>> {
    TAKEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Empties [`TAKEN`] when the headset worker ends, however it ends, and
/// before its channel closes the handle (a function's locals are dropped
/// before its parameters).
struct ClearTaken;

impl Drop for ClearTaken {
    fn drop(&mut self) {
        *taken() = None;
    }
}

/// For the panic hook: a release build aborts on panic, which would leave
/// the headset's buttons, mute button and boom with nobody to act on them,
/// so the microphone could not be unmuted. One write, no reply awaited.
pub fn emergency_hand_back() {
    let Ok(guard) = TAKEN.try_lock() else { return };
    if let Some((raw, feat)) = *guard {
        // Borrowed: the channel that owns the handle closes it.
        let handle = std::mem::ManuallyDrop::new(crate::hid::OwnedHandle(
            windows::Win32::Foundation::HANDLE(raw as *mut _),
        ));
        let frame = [hidpp::LONG, RECEIVER, feat, 0x20 | hidpp::SW_ID, 0x00];
        let _ = crate::hid::write_report(&handle, &frame, hidpp::LONG_LEN);
    }
}

/// The headset's G-keys and, while blu-ghub has them, its microphone mute.
struct Buttons {
    actions: [ButtonAction; 3],
    /// The telephony collection is being read.
    listening: bool,
    container: Option<GUID>,
    /// Feature index of 0x8010, looked up when first needed.
    feat: Option<u8>,
    /// The microphone in Windows, looked up when first needed.
    mic: Option<Mic>,
    diverted: bool,
    /// A takeover was sent this run: hand back on quit, whatever its reply.
    attempted: bool,
    /// Taking over failed this power-on. Tried again at `retry`, on a
    /// refresh or resume, and at the next power-on.
    failed: bool,
    retry: Option<Instant>,
    retries: u8,
    /// The hand-back that undoes a takeover left by a killed run went
    /// through (needed once a run, while blu-ghub is not taking over), and
    /// whether it has been tried this power-on.
    cleared: bool,
    clear_tried: bool,
    /// Since the takeover no mute has gone through, so Windows' state may
    /// be stale in either direction: the first press of the mute button
    /// mutes, whatever Windows believes.
    unsure: bool,
    /// Which G-keys were down in the last report.
    held: u8,
    /// Windows refused the last key: warn once, not at every press.
    refused: bool,
}

impl Buttons {
    fn new(actions: [ButtonAction; 3], listening: bool, container: Option<GUID>) -> Self {
        Self {
            actions,
            listening,
            container,
            feat: None,
            mic: None,
            diverted: false,
            attempted: false,
            failed: false,
            retry: None,
            retries: 0,
            cleared: false,
            clear_tried: false,
            unsure: false,
            held: 0,
            refused: false,
        }
    }

    /// Something is configured, so the buttons are to be taken over.
    fn wanted(&self) -> bool {
        self.actions.iter().any(|a| *a != ButtonAction::Default)
    }

    /// Reports from the buttons are blu-ghub's to act on: it has them, or
    /// wants them and has not failed to take them (it took the headset for
    /// switched off after a battery read failed, while it stayed on with
    /// its buttons taken). After a failed takeover, reports mean the request
    /// was applied after all, and they are handed back.
    fn ours(&self) -> bool {
        self.diverted || (self.wanted() && !self.failed)
    }

    fn gkey(&mut self, ch: &mut Channel, dev: u8) -> anyhow::Result<u8> {
        if let Some(i) = self.feat {
            return Ok(i);
        }
        let i = ch
            .feature_index(dev, feature::GKEY)?
            .ok_or_else(|| anyhow!("the headset has no GKEY feature"))?
            .0;
        self.feat = Some(i);
        Ok(i)
    }

    fn mic(&mut self) -> anyhow::Result<&Mic> {
        let mic = match self.mic.take() {
            Some(m) => m,
            None => {
                let container =
                    self.container.ok_or_else(|| anyhow!("the headset's device is unknown"))?;
                Mic::find(container)
                    .context("looking for the headset's microphone")?
                    .ok_or_else(|| anyhow!("Windows lists no microphone for the headset"))?
            }
        };
        Ok(self.mic.insert(mic))
    }

    /// Called while the headset is on: take the buttons if that is wanted
    /// and blu-ghub can act on the mute button and boom that come with
    /// them; otherwise make sure the headset has them.
    fn settle(&mut self, ch: &mut Channel, dev: u8) {
        if self.diverted || self.failed {
            return;
        }
        if !self.wanted() && (self.cleared || self.clear_tried) {
            return;
        }
        if crate::platform::ghub_running() {
            // Until the next power-on, refresh or resume.
            info!("G935: G HUB is running; leaving the headset's buttons and mute to it");
            self.failed = true;
            return;
        }
        if self.wanted() {
            match self.take(ch, dev) {
                Ok(()) => return,
                Err(e) => {
                    self.failed = true;
                    // Retrying cannot bring back a collection or a device
                    // container that was not there at the start.
                    let lasting = !self.listening || self.container.is_none();
                    if !lasting && self.retries < RETRIES {
                        self.retries += 1;
                        self.retry = Some(Instant::now() + RETRY_AFTER);
                        warn!("G935: not taking the buttons over: {e:#} (trying again shortly)");
                    } else {
                        warn!("G935: not taking the buttons over: {e:#}");
                    }
                }
            }
        }
        if !self.cleared && !self.clear_tried {
            self.clear_tried = true;
            match self.hand_back(ch, dev) {
                Ok(()) => {
                    self.cleared = true;
                    debug!("G935: the buttons are the headset's");
                }
                Err(e) => warn!("G935: could not make sure the headset has its buttons: {e:#}"),
            }
        }
    }

    fn take(&mut self, ch: &mut Channel, dev: u8) -> anyhow::Result<()> {
        // The mute button and the boom come with the buttons, and the
        // headset no longer mutes by itself: without a way to act on them
        // its microphone could be muted and never unmuted.
        if !self.listening {
            bail!("cannot read the headset's mute button");
        }
        self.mic()?;
        let feat = self.gkey(ch, dev)?;
        self.attempted = true;
        ch.request(dev, feat, 2, &[0x01])?;
        self.diverted = true;
        self.unsure = true;
        self.held = 0;
        *taken() = Some((ch.raw_long_handle(), feat));
        info!(
            "G935: buttons taken over ({:?}); the mute button and boom now mute the microphone \
             in Windows",
            self.actions
        );
        Ok(())
    }

    /// The headset reports its buttons although blu-ghub did not know it had
    /// them (a takeover whose reply timed out, or one it took for lost).
    fn adopt(&mut self, ch: &Channel) {
        if let (false, Some(feat)) = (self.diverted, self.feat) {
            info!("G935: the buttons were taken over after all");
            self.diverted = true;
            self.unsure = true;
            *taken() = Some((ch.raw_long_handle(), feat));
        }
    }

    /// Give the buttons, and the microphone mute, back to the headset.
    fn hand_back(&mut self, ch: &mut Channel, dev: u8) -> anyhow::Result<()> {
        self.diverted = false;
        *taken() = None;
        let feat = self.gkey(ch, dev)?;
        ch.request(dev, feat, 2, &[0x00])?;
        Ok(())
    }

    /// On quit. Not while G HUB runs: it will have taken them itself.
    fn release(&mut self, ch: &mut Channel, dev: u8) {
        let owed = self.attempted || self.diverted || (self.clear_tried && !self.cleared);
        if !owed {
            return;
        }
        if crate::platform::ghub_running() {
            info!("G935: G HUB is running; leaving the buttons to it");
            return;
        }
        match self.hand_back(ch, dev) {
            Ok(()) => info!("G935: buttons handed back"),
            // The dongle's answer while the headset is off, which has
            // already ended the takeover.
            Err(e) if matches!(e.downcast_ref(), Some(HidppError::Error20(0x05))) => {
                debug!("G935: the headset is off; nothing to hand back")
            }
            Err(e) => warn!("G935: could not hand the buttons back: {e:#}"),
        }
    }

    /// The headset switched off, which ends the takeover (verified); it is
    /// taken again at the next power-on.
    fn forget(&mut self) {
        self.diverted = false;
        self.failed = false;
        self.clear_tried = false;
        self.retry = None;
        self.retries = 0;
        self.held = 0;
        *taken() = None;
    }

    /// Take the buttons again even if blu-ghub believes it has them: after
    /// a refresh or resume, or a power-on blu-ghub did not see as such, the
    /// headset may have forgotten. Taking over twice does no harm.
    fn invalidate(&mut self) {
        self.diverted = false;
        self.failed = false;
        self.clear_tried = false;
        self.retry = None;
        self.retries = 0;
    }

    /// A G-key report: the configured actions of the keys that went down.
    fn pressed(&mut self, mask: u8) -> Vec<(usize, ButtonAction)> {
        let down = mask & !self.held;
        self.held = mask;
        (0..self.actions.len())
            .filter(|b| down & (1 << b) != 0)
            .map(|b| (b, self.actions[b]))
            .collect()
    }

    fn run(&mut self, key: usize, action: ButtonAction) {
        debug!("G935: G{} -> {action:?}", key + 1);
        match action.run() {
            Ok(()) => self.refused = false,
            Err(e) if !self.refused => {
                self.refused = true;
                warn!(
                    "G935: Windows refused the key for G{} ({e}); keys cannot reach a window \
                     running as administrator, or a locked PC",
                    key + 1
                );
            }
            Err(_) => {}
        }
    }

    /// The mute button or the boom: mute or unmute the microphone in
    /// Windows. Returns whether it is now muted.
    fn on_mic(&mut self, req: MicRequest) -> anyhow::Result<bool> {
        let muted = match self.apply_mic(req) {
            Ok(muted) => muted,
            // Its endpoint may be stale (the dongle replugged, the device
            // switched off in Windows): look it up again, once.
            Err(_) => {
                self.mic = None;
                self.apply_mic(req)?
            }
        };
        // Windows and the headset now agree.
        self.unsure = false;
        Ok(muted)
    }

    fn apply_mic(&mut self, req: MicRequest) -> anyhow::Result<bool> {
        let action = mic_action(req, self.unsure);
        let mic = self.mic()?;
        match action {
            MicAction::Toggle => mic.toggle(),
            MicAction::MuteSurely => mic.mute_surely().map(|()| true),
            MicAction::Mute => mic.set(true).map(|()| true),
            MicAction::Unmute => mic.unmute().map(|()| false),
        }
    }
}

/// The equaliser Windows plays the headset through: where it is, what it
/// was when found, and what it is now.
struct WinEq {
    endpoint: String,
    freqs: Vec<f32>,
    own: Vec<f32>,
    now: Vec<f32>,
}

impl WinEq {
    fn find(container: Option<GUID>) -> Option<WinEq> {
        match crate::audio_fx::find_eq(container?) {
            Ok(Some((endpoint, eq))) => Some(WinEq {
                endpoint,
                freqs: eq.freqs.to_vec(),
                own: eq.gains.to_vec(),
                now: eq.gains.to_vec(),
            }),
            Ok(None) => {
                debug!("G935: no Logitech equaliser on its playback endpoint");
                None
            }
            Err(e) => {
                debug!("G935: equaliser: {e:#}");
                None
            }
        }
    }

    /// Write `target` unless Windows has it already. `true` if written.
    fn apply(&mut self, target: Option<Vec<f32>>) -> bool {
        let Some(t) = target else { return false };
        if t == self.now {
            return false;
        }
        match crate::audio_fx::set_gains(&self.endpoint, &t) {
            Ok(eq) => {
                debug!("G935: equaliser set to {:?}", eq.gains);
                self.now = eq.gains.to_vec();
                true
            }
            Err(e) => {
                warn!("G935: could not set the equaliser: {e:#}");
                false
            }
        }
    }

    fn bands(&self) -> Vec<(f32, f32)> {
        self.freqs.iter().copied().zip(self.now.iter().copied()).collect()
    }
}

/// The headset's configured lighting, written at every power-on: it
/// cannot store an effect.
struct Lights {
    config: HeadsetLighting,
    feat: Option<u8>,
    /// Written since the headset last switched on, or being retried.
    applied: bool,
    /// A write failed (the headset busy, say, as charging starts): tried
    /// again at `retry`, a few times, then not until the next power-on,
    /// refresh or resume.
    retry: Option<Instant>,
    retries: u8,
}

impl Lights {
    fn settle(&mut self, ch: &mut Channel, dev: u8) {
        if self.applied || !self.config.is_set() {
            return;
        }
        self.applied = true;
        match crate::lighting::apply(ch, dev, &self.config, &mut self.feat) {
            Ok(()) => {
                debug!("G935: lighting set");
                self.retries = 0;
            }
            Err(e) if self.retries < RETRIES => {
                self.retries += 1;
                self.retry = Some(Instant::now() + RETRY_AFTER);
                warn!("G935: could not set the lighting: {e:#}; trying again shortly");
            }
            Err(e) => warn!("G935: could not set the lighting: {e:#}"),
        }
    }

    /// Write it again at the next chance (power-on, refresh, resume).
    fn reset(&mut self) {
        self.applied = false;
        self.retry = None;
        self.retries = 0;
    }
}

fn headset(
    mut ch: Channel,
    rep: &Reporter,
    poll: Duration,
    config: crate::config::Headset,
    setup: MicSetup,
) {
    let actions = config.buttons.as_array();
    let lighting = config.lighting;
    // Details: those that do not change, once read; the rest since the
    // last power-on; and whether blu-ghub handled the mute when last said.
    let mut fixed: Option<super::details::Details> = None;
    let mut details_read = false;
    let mut handled_said: Option<bool> = None;
    eq_slot().waker = Some(ch.waker());
    let _eq = EqWorker(Device::Headset);
    let link = Link::Headset;
    let dev = RECEIVER;
    let _taken = ClearTaken;
    rep.update(link, |s| s.state = State::Sleeping);
    let _com = Com::init().map_err(|e| warn!("G935: COM: {e:#}")).ok();
    // Windows' equaliser for the headset: set to the saved one if it has
    // another, whether the headset is on or not.
    let mut win_eq = WinEq::find(setup.container);
    if let Some(eq) = &mut win_eq {
        eq.apply(eq_slot().wanted.clone().or_else(|| config.equaliser.clone()));
        let bands = eq.bands();
        rep.update(link, |s| s.details.eq = Some(bands));
    }
    let listening = match &setup.telephony {
        Some(t) => {
            ch.listen(t).map_err(|e| warn!("G935: cannot read the mute button: {e:#}")).is_ok()
        }
        None => false,
    };
    let mut buttons = Buttons::new(actions, listening, setup.container);
    let mut lights =
        Lights { config: lighting, feat: None, applied: false, retry: None, retries: 0 };
    if buttons.wanted() {
        for (n, a) in actions.iter().enumerate() {
            if *a == ButtonAction::Default {
                warn!(
                    "G935: G{} = default does nothing while the other buttons are taken over",
                    n + 1
                );
            }
        }
    }
    let mut adc_idx: Option<u8> = None;
    let mut on = false;
    let mut due: Option<Instant> = None;
    let mut need_read = true;

    let apply = |power: HeadsetPower, on: &mut bool, due: &mut Option<Instant>| match power {
        HeadsetPower::On(b) => {
            debug!("G935: {} ({} mV)", b.short(), b.millivolts);
            *on = true;
            *due = Some(Instant::now() + poll);
            rep.update(link, |s| {
                s.state = State::Connected;
                s.battery = Some(b);
            });
        }
        HeadsetPower::Off => {
            debug!("G935: switched off");
            *on = false;
            *due = None;
            rep.update(link, |s| s.state = State::Sleeping);
        }
    };

    loop {
        if need_read {
            need_read = false;
            let read = (|| -> Result<HeadsetPower, HidppError> {
                let idx = match adc_idx {
                    Some(i) => i,
                    None => {
                        let i = ch
                            .feature_index(dev, feature::ADC_MEASUREMENT)?
                            .ok_or_else(|| HidppError::Io("no ADC_MEASUREMENT feature".into()))?
                            .0;
                        adc_idx = Some(i);
                        i
                    }
                };
                let p = ch.request(dev, idx, 0, &[])?;
                battery::from_g935(&p).ok_or_else(|| HidppError::Io("bad battery reply".into()))
            })();
            match read {
                Ok(p) => apply(p, &mut on, &mut due),
                Err(HidppError::Io(e)) if e.contains("gone") => return,
                // Busy means it is on and answering; a failed write is between
                // the PC and the dongle. Neither says the headset is off.
                Err(e @ HidppError::Error20(0x08)) | Err(e @ HidppError::Io(_)) => {
                    warn!("G935: battery read failed: {e}");
                    if on {
                        due = Some(Instant::now() + poll);
                    }
                }
                // A headset that is off answers with an error, or not at all.
                Err(e) => {
                    debug!("G935: no reading ({e}); treating as off");
                    apply(HeadsetPower::Off, &mut on, &mut due);
                }
            }
        }
        if on {
            // Lighting first: the headset shows its own effect until then,
            // and the button takeover takes most of a second.
            lights.settle(&mut ch, dev);
            buttons.settle(&mut ch, dev);
            if !details_read {
                details_read = true;
                if let Some(level) = config.sidetone.map(|s| s.applied()) {
                    match super::details::set_sidetone(&mut ch, dev, level) {
                        Ok(()) => debug!("G935: sidetone {level}"),
                        Err(e) => warn!("G935: could not set the sidetone: {e:#}"),
                    }
                }
                let mut d = fixed
                    .get_or_insert_with(|| super::details::read_headset_fixed(&mut ch, dev))
                    .clone();
                super::details::read_headset_live(&mut ch, dev, &mut d);
                rep.update(link, |s| {
                    // What the buttons have told so far stays, and the
                    // equaliser (Windows', not the headset's).
                    d.mic_handled = s.details.mic_handled;
                    d.mic_muted = s.details.mic_muted;
                    d.boom_up = s.details.boom_up;
                    d.eq = s.details.eq.take();
                    s.details = d;
                });
            }
            // Whether blu-ghub has the mute, and Windows' state of it.
            if handled_said != Some(buttons.diverted) {
                handled_said = Some(buttons.diverted);
                let muted = if buttons.diverted {
                    buttons.mic().ok().and_then(|m| m.muted().ok())
                } else {
                    None
                };
                let handled = buttons.diverted;
                rep.update(link, |s| {
                    s.details.mic_handled = handled;
                    s.details.mic_muted = muted;
                    if !handled {
                        s.details.boom_up = None;
                    }
                });
            }
        } else {
            buttons.forget();
            lights.reset();
            details_read = false;
        }

        let mut timeout = wait_for(on, due, poll);
        for r in [buttons.retry, lights.retry].into_iter().flatten() {
            let left = r.saturating_duration_since(Instant::now());
            timeout = Some(timeout.map_or(left, |t| t.min(left)));
        }
        match ch.wait_event(timeout) {
            Err(e) => {
                info!("G935: {e}");
                return;
            }
            Ok(None) => {
                let now = Instant::now();
                if buttons.retry.is_some_and(|r| r <= now) {
                    buttons.retry = None;
                    buttons.failed = false;
                }
                if lights.retry.is_some_and(|r| r <= now) {
                    lights.retry = None;
                    lights.applied = false;
                }
                need_read = on && due.is_none_or(|d| d <= now);
            }
            Ok(Some(Event::Control(QUIT))) => {
                buttons.release(&mut ch, dev);
                return;
            }
            Ok(Some(Event::Control(EQ_PREVIEW))) => {
                if let Some(eq) = &mut win_eq {
                    let target = eq_slot()
                        .wanted
                        .clone()
                        .or_else(|| config.equaliser.clone())
                        .or_else(|| Some(eq.own.clone()));
                    if eq.apply(target) {
                        let bands = eq.bands();
                        rep.update(link, |s| s.details.eq = Some(bands));
                    }
                }
            }
            Ok(Some(Event::Control(_))) => {
                buttons.invalidate();
                lights.reset();
                need_read = true;
            }
            Ok(Some(Event::Report(r))) => match route(&r.data, dev, buttons.feat, adc_idx) {
                // G HUB took the buttons and answers them itself.
                Route::Keys(_) | Route::Mic(_) if crate::platform::ghub_running() => {
                    debug!("G935: G HUB is running; leaving the report to it");
                    need_read |= !on;
                }
                Route::Keys(mask) => {
                    if buttons.ours() {
                        buttons.adopt(&ch);
                        for (key, action) in buttons.pressed(mask) {
                            buttons.run(key, action);
                        }
                    } else {
                        // Taken by a run that crashed, or after a reply that
                        // timed out, while blu-ghub cannot act on the mute.
                        info!("G935: buttons held by nobody; handing them back");
                        if let Err(e) = buttons.hand_back(&mut ch, dev) {
                            warn!("G935: could not hand the buttons back: {e:#}");
                        }
                    }
                    need_read |= !on;
                }
                Route::Mic(req) => {
                    // Whoever took the buttons, somebody has to answer this.
                    let acted = match buttons.on_mic(req) {
                        Ok(muted) => {
                            info!("G935: microphone {}", if muted { "muted" } else { "on" });
                            let boom = match req {
                                MicRequest::Mute => Some(true),
                                MicRequest::Unmute => Some(false),
                                MicRequest::Toggle => None,
                            };
                            rep.update(link, |s| {
                                s.details.mic_muted = Some(muted);
                                if boom.is_some() {
                                    s.details.boom_up = boom;
                                }
                            });
                            true
                        }
                        Err(e) => {
                            warn!(
                                "G935: could not act on the {req:?} from the headset: {e:#}; \
                                 handing the buttons back so it mutes by itself"
                            );
                            buttons.failed = true;
                            false
                        }
                    };
                    if (!acted || !buttons.ours())
                        && let Err(e) = buttons.hand_back(&mut ch, dev)
                    {
                        warn!("G935: could not hand the buttons back: {e:#}");
                    }
                    need_read |= !on;
                }
                Route::Power(power) => {
                    // On while on: a power-on that never showed as off.
                    if on && matches!(power, HeadsetPower::On(_)) {
                        buttons.invalidate();
                        lights.reset();
                    }
                    apply(power, &mut on, &mut due);
                }
                // Only the headset's own event says it is back; other
                // programs' replies and error reports do not.
                Route::Wake => need_read |= !on,
                Route::Ignore => {}
            },
        }
    }
}

/// The PRO X 2 LIGHTSPEED's dongle.
const PROX2_PID: u16 = 0x0AF7;
/// It tells nobody when its battery changes, so while it is on it is read
/// at least this often.
const PROX2_POLL: Duration = Duration::from_secs(5 * 60);
/// After the headset connects, its features answer only after a moment:
/// the first read is tried this soon, then again every `PROX2_RETRY`.
const PROX2_SETTLE: Duration = Duration::from_millis(300);
const PROX2_RETRY: Duration = Duration::from_millis(500);
/// Reads tried after a connection before giving up until the next one.
const PROX2_TRIES: u8 = 8;

fn start_prox2(
    all: &[HidInfo],
    rep: Reporter,
    poll: Duration,
    config: crate::config::ProX2,
) -> Option<Worker> {
    let info = centurion::collection(all, PROX2_PID)?;
    let ch = match centurion::Channel::open(info) {
        Ok(c) => c,
        Err(e) => {
            warn!("PRO X 2: cannot open its dongle: {e:#}");
            return None;
        }
    };
    let link = Link::ProX2;
    let waker = ch.waker();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let thread = std::thread::Builder::new()
        .name(format!("worker-{}", link.label()))
        .spawn(move || {
            info!("{}: worker started", link.label());
            prox2(ch, &rep, poll.min(PROX2_POLL), config);
            rep.update(link, |s| s.state = State::Absent);
            info!("{}: worker stopped", link.label());
            done.store(true, Ordering::SeqCst);
        })
        .ok()?;
    Some(Worker { link, waker, finished, thread: Some(thread), updates: None })
}

/// The PRO X 2's battery, finding its feature first if need be.
fn prox2_battery(
    ch: &mut centurion::Channel,
    h: Target,
    idx: &mut Option<u8>,
) -> Result<Battery, CentError> {
    let i = match *idx {
        Some(i) => i,
        None => {
            let i = ch
                .feature_index(h, centurion::feature::BATTERY)?
                .ok_or_else(|| CentError::Io("the headset has no battery feature".into()))?;
            *idx = Some(i);
            i
        }
    };
    let p = ch.request(h, i, 0, &[]).inspect_err(|e| {
        // An index that no longer answers is looked up again next time.
        if matches!(e, CentError::Code(_)) {
            *idx = None;
        }
    })?;
    battery::from_prox2(&p).ok_or_else(|| CentError::Io(format!("bad battery reply {p:02X?}")))
}

/// SIDETONE (v1) fn0 reads `[microphones, microphone id, level]`.
fn sidetone_level(p: &[u8]) -> Option<u8> {
    p.get(2).copied()
}

/// SIDETONE (v1) fn1 sets `[microphone id, level]`, for the microphone the
/// read named.
fn sidetone_params(read: &[u8], level: u8) -> Vec<u8> {
    vec![read.get(1).copied().unwrap_or(1), level]
}

/// AUTO_SLEEP fn0 reads `[minutes]`.
fn auto_off_minutes(p: &[u8]) -> Option<u8> {
    p.first().copied()
}

/// AUTO_SLEEP fn1 sets `[minutes]`.
fn auto_off_params(_read: &[u8], minutes: u8) -> Vec<u8> {
    vec![minutes]
}

/// Make one of the PRO X 2's settings `want`: read it (fn0), and only if it
/// holds another value set it (fn1) and read it back. Whether the headset
/// keeps these through a power cycle is not known; reading first means a
/// setting it keeps is written once, not at every connect.
fn prox2_set(
    ch: &mut centurion::Channel,
    h: Target,
    id: u16,
    want: u8,
    value: fn(&[u8]) -> Option<u8>,
    params: fn(&[u8], u8) -> Vec<u8>,
) {
    let name = centurion::feature::name(id);
    let i = match ch.feature_index(h, id) {
        Ok(Some(i)) => i,
        Ok(None) => return warn!("PRO X 2: no {name} feature"),
        Err(e) => return warn!("PRO X 2: {name}: {e}"),
    };
    let now = match ch.request(h, i, 0, &[]) {
        Ok(p) => p,
        Err(e) => return warn!("PRO X 2: reading {name}: {e}"),
    };
    let was = value(&now);
    if was == Some(want) {
        return debug!("PRO X 2: {name} already {want}");
    }
    if let Err(e) = ch.request(h, i, 1, &params(&now, want)) {
        return warn!("PRO X 2: setting {name} to {want}: {e}");
    }
    match ch.request(h, i, 0, &[]).ok().as_deref().and_then(value) {
        Some(v) if v == want => info!("PRO X 2: {name} {} -> {want}", fmt_opt(was)),
        other => warn!("PRO X 2: {name} set to {want}, but reads {}", fmt_opt(other)),
    }
}

fn fmt_opt(v: Option<u8>) -> String {
    v.map_or("?".into(), |v| v.to_string())
}

/// Send the configured settings the headset does not already hold.
fn prox2_settle(ch: &mut centurion::Channel, h: Target, config: &crate::config::ProX2) {
    use centurion::feature;
    if let Some(level) = config.sidetone.map(|s| s.applied()) {
        prox2_set(ch, h, feature::SIDETONE, level, sidetone_level, sidetone_params);
    }
    if let Some(m) = config.auto_off_minutes {
        prox2_set(ch, h, feature::AUTO_SLEEP, m, auto_off_minutes, auto_off_params);
    }
}

/// Have the PRO X 2 play `gains` (whole dB per band), or with `None` the
/// curve it starts with. It goes to the slot that plays, which the headset
/// forgets when switched off: never to the one stored in its flash. What
/// was sent is returned, as (Hz, dB) per band, for the details.
fn prox2_eq(
    ch: &mut centurion::Channel,
    h: Target,
    gains: Option<&[f32]>,
) -> Result<Vec<(f32, f32)>, CentError> {
    let i = ch
        .feature_index(h, centurion::feature::ONBOARD_EQ)?
        .ok_or_else(|| CentError::Io("no onboard equaliser".into()))?;
    let startup = onboard_eq::bands(&ch.request(h, i, 1, &[onboard_eq::READ_STARTUP])?);
    let bands = match gains {
        Some(g) => onboard_eq::with_gains(&startup, &onboard_eq::whole(g)),
        None => startup,
    };
    ch.request(h, i, 2, &onboard_eq::set_params(onboard_eq::SET_PLAYING, &bands))?;
    let shown: Vec<String> = bands.iter().map(|b| format!("{:+}", b.db)).collect();
    info!("PRO X 2: equaliser {} dB", shown.join(" "));
    Ok(bands.iter().map(|b| (f32::from(b.hz), f32::from(b.db))).collect())
}

/// The curve playing, as (Hz, dB) per band, without sending anything.
fn prox2_playing_eq(ch: &mut centurion::Channel, h: Target) -> Option<Vec<(f32, f32)>> {
    let i = ch.feature_index(h, centurion::feature::ONBOARD_EQ).ok().flatten()?;
    let p = ch.request(h, i, 1, &[onboard_eq::READ_PLAYING]).ok()?;
    Some(onboard_eq::bands(&p).iter().map(|b| (f32::from(b.hz), f32::from(b.db))).collect())
}

/// The curve to play: the settings window's while it edits one, else the
/// saved one.
fn prox2_wanted_eq(config: &crate::config::ProX2) -> Option<Vec<f32>> {
    eq_slot_of(Device::ProX2).wanted.clone().or_else(|| config.equaliser.clone())
}

/// What the PRO X 2 says about its settings, read once per connection.
fn prox2_details(ch: &mut centurion::Channel, h: Target) -> super::details::Details {
    use centurion::feature;
    let mut d = super::details::Details::default();
    let read = |ch: &mut centurion::Channel, id: u16| -> Option<Vec<u8>> {
        let i = ch.feature_index(h, id).ok().flatten()?;
        ch.request(h, i, 0, &[]).map_err(|e| debug!("PRO X 2: {}: {e}", feature::name(id))).ok()
    };
    d.sidetone = read(ch, feature::SIDETONE).as_deref().and_then(sidetone_level);
    d.auto_off_minutes = read(ch, feature::AUTO_SLEEP).as_deref().and_then(auto_off_minutes);
    d
}

/// The PRO X 2's worker. The dongle says when the headset connects and
/// goes; the battery is read then, and while it is on every `poll`. While
/// it is off nothing is sent.
fn prox2(mut ch: centurion::Channel, rep: &Reporter, poll: Duration, config: crate::config::ProX2) {
    let link = Link::ProX2;
    let h = match ch.headset() {
        Ok(h) => h,
        Err(e) => {
            warn!("PRO X 2: {e:#}");
            return;
        }
    };
    let Target::Headset(bridge) = h else { return };
    rep.update(link, |s| s.state = State::Sleeping);
    let mut idx: Option<u8> = None;
    let mut on = false;
    // When to read next, and how many more tries a connection gets.
    let mut read_at = Some(Instant::now());
    let mut tries = 1u8;
    let mut details_read = false;
    eq_slot_of(Device::ProX2).waker = Some(ch.waker());
    let _eq = EqWorker(Device::ProX2);
    // Something other than the start-up curve may be playing: a worker just
    // started cannot know what the one before it, or a diagnostic, sent.
    // Cleared when the headset goes (it comes back on its start-up curve).
    let mut eq_sent = true;
    loop {
        if read_at.is_some_and(|t| t <= Instant::now()) {
            read_at = None;
            match prox2_battery(&mut ch, h, &mut idx) {
                Ok(b) => {
                    debug!("PRO X 2: {}", b.short());
                    on = true;
                    tries = 0;
                    read_at = Some(Instant::now() + poll);
                    rep.update(link, |s| {
                        s.state = State::Connected;
                        s.battery = Some(b);
                    });
                    if !details_read {
                        details_read = true;
                        // The equaliser first: it is what is heard.
                        let wanted = prox2_wanted_eq(&config);
                        let eq = if wanted.is_some() || eq_sent {
                            match prox2_eq(&mut ch, h, wanted.as_deref()) {
                                Ok(b) => {
                                    eq_sent = wanted.is_some();
                                    Some(b)
                                }
                                Err(e) => {
                                    warn!("PRO X 2: could not set the equaliser: {e}");
                                    None
                                }
                            }
                        } else {
                            prox2_playing_eq(&mut ch, h)
                        };
                        prox2_settle(&mut ch, h, &config);
                        let mut d = prox2_details(&mut ch, h);
                        d.eq = eq;
                        rep.update(link, |s| s.details = d);
                    }
                }
                Err(CentError::Io(e)) if e.contains("went away") => {
                    info!("PRO X 2: {e}");
                    return;
                }
                Err(e) if tries > 1 => {
                    debug!("PRO X 2: no reading yet ({e}); trying again");
                    tries -= 1;
                    read_at = Some(Instant::now() + PROX2_RETRY);
                }
                Err(CentError::HeadsetOff) => {
                    debug!("PRO X 2: switched off");
                    on = false;
                    tries = 0;
                    rep.update(link, |s| s.state = State::Sleeping);
                }
                Err(e) => {
                    warn!("PRO X 2: battery read failed: {e}");
                    tries = 0;
                    if on {
                        read_at = Some(Instant::now() + poll);
                    }
                }
            }
        }
        let timeout = read_at.map(|t| t.saturating_duration_since(Instant::now()));
        match ch.wait_event(timeout) {
            Err(e) => {
                info!("PRO X 2: {e}");
                return;
            }
            Ok(None) => {}
            Ok(Some(centurion::Event::Control(QUIT))) => return,
            Ok(Some(centurion::Event::Control(EQ_PREVIEW))) => {
                let wanted = prox2_wanted_eq(&config);
                // Nothing to undo if only the start-up curve ever played.
                if on && (wanted.is_some() || eq_sent) {
                    match prox2_eq(&mut ch, h, wanted.as_deref()) {
                        Ok(b) => {
                            eq_sent = wanted.is_some();
                            rep.update(link, |s| s.details.eq = Some(b));
                        }
                        Err(e) => warn!("PRO X 2: could not set the equaliser: {e}"),
                    }
                }
            }
            // "Read batteries now": also when it looks off, in case the
            // connection was missed.
            Ok(Some(centurion::Event::Control(_))) => {
                read_at = Some(Instant::now());
                tries = 1;
            }
            Ok(Some(centurion::Event::Incoming(i))) if i.endpoint == 0 => {
                match centurion::connection_event(&i.data, bridge) {
                    Some(true) => {
                        debug!("PRO X 2: connected");
                        rep.update(link, |s| s.state = State::Connected);
                        read_at = Some(Instant::now() + PROX2_SETTLE);
                        tries = PROX2_TRIES;
                    }
                    Some(false) => {
                        debug!("PRO X 2: gone");
                        on = false;
                        read_at = None;
                        tries = 0;
                        details_read = false;
                        eq_sent = false;
                        rep.update(link, |s| s.state = State::Sleeping);
                    }
                    None => match centurion::headset_event(&i.data, bridge) {
                        // Should it ever say: the battery by itself.
                        Some((f, 0, d)) if Some(f) == idx => {
                            if let Some(b) = battery::from_prox2(d) {
                                debug!("PRO X 2: {} (told)", b.short());
                                on = true;
                                read_at = Some(Instant::now() + poll);
                                rep.update(link, |s| {
                                    s.state = State::Connected;
                                    s.battery = Some(b);
                                });
                            }
                        }
                        Some((f, func, d)) => {
                            debug!("PRO X 2: event from feature {f} function {func}: {d:02X?}")
                        }
                        None => {}
                    },
                }
            }
            Ok(Some(centurion::Event::Incoming(_))) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_events_from_the_right_device_and_feature_carry_a_payload() {
        let ev = [0x11, 0x01, 0x07, 0x00, 0x0F, 0xEE, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(event_payload(&ev, 0x01, 0x07).map(|p| &p[..3]), Some(&[0x0F, 0xEE, 0x00][..]));
        // A reply to someone's request (software id 9) is not an event.
        let reply = [0x11, 0x01, 0x07, 0x09, 0x0F, 0xEE, 0x00];
        assert_eq!(event_payload(&reply, 0x01, 0x07), None);
        // Another feature, another device.
        assert_eq!(event_payload(&ev, 0x01, 0x08), None);
        assert_eq!(event_payload(&ev, 0x02, 0x07), None);
    }

    #[test]
    fn errors_and_other_programs_replies_do_not_count_as_the_device_waking() {
        let event = [0x11, 0xFF, 0x08, 0x00, 0x0F, 0x09, 0x01];
        let reply = [0x11, 0xFF, 0x08, 0x1D, 0x0F, 0x09, 0x01];
        let error20 = [0x11, 0xFF, 0xFF, 0x08, 0x09, 0x05, 0x00];
        let error10 = [0x10, 0xFF, 0x8F, 0x08, 0x09, 0x09, 0x00];
        assert!(is_event_from(&event, 0xFF));
        assert!(!is_event_from(&reply, 0xFF));
        assert!(!is_event_from(&error20, 0xFF));
        assert!(!is_event_from(&error10, 0xFF));
    }

    #[test]
    fn a_sleeping_device_waits_for_ever_and_an_awake_one_until_due() {
        assert_eq!(wait_for(false, None, Duration::from_secs(60)), None);
        let w =
            wait_for(true, Some(Instant::now() + Duration::from_secs(30)), Duration::from_secs(60));
        assert!(w.is_some_and(|d| d <= Duration::from_secs(30) && d > Duration::from_secs(28)));
        // Overdue: no wait at all.
        let past = Instant::now() - Duration::from_secs(5);
        assert_eq!(wait_for(true, Some(past), Duration::from_secs(60)), Some(Duration::ZERO));
    }

    const ACTIONS: [ButtonAction; 3] =
        [ButtonAction::NextTrack, ButtonAction::PlayPause, ButtonAction::Mute];

    #[test]
    fn a_button_acts_once_when_pressed_not_while_held_or_on_release() {
        let mut b = Buttons::new(ACTIONS, true, None);
        assert_eq!(b.pressed(0b010), [(1, ButtonAction::PlayPause)]);
        assert_eq!(b.pressed(0b010), []);
        assert_eq!(b.pressed(0b011), [(0, ButtonAction::NextTrack)]);
        assert_eq!(b.pressed(0b000), []);
        assert_eq!(
            b.pressed(0b111),
            [(0, ButtonAction::NextTrack), (1, ButtonAction::PlayPause), (2, ButtonAction::Mute)]
        );
    }

    #[test]
    fn bits_beyond_the_three_buttons_are_ignored() {
        let mut b = Buttons::new(ACTIONS, true, None);
        assert_eq!(b.pressed(0b1000), []);
    }

    #[test]
    fn buttons_left_to_the_firmware_are_not_taken_over() {
        assert!(!Buttons::new([ButtonAction::Default; 3], true, None).wanted());
        let one = [ButtonAction::Default, ButtonAction::PlayPause, ButtonAction::Default];
        assert!(Buttons::new(one, true, None).wanted());
    }

    #[test]
    fn button_reports_are_ours_only_while_wanted_and_not_failed() {
        let mut b = Buttons::new(ACTIONS, true, None);
        assert!(b.ours());
        b.failed = true;
        assert!(!b.ours());
        b.diverted = true;
        assert!(b.ours());
        assert!(!Buttons::new([ButtonAction::Default; 3], true, None).ours());
    }

    #[test]
    fn the_mute_button_toggles_and_the_boom_sets() {
        assert_eq!(mic_request(MUTE_BUTTON), Some(MicRequest::Toggle));
        assert_eq!(mic_request(BOOM_UP), Some(MicRequest::Mute));
        assert_eq!(mic_request(BOOM_DOWN), Some(MicRequest::Unmute));
        // Hook Switch, which the G935 has no use for.
        assert_eq!(mic_request(0x02), None);
    }

    #[test]
    fn the_first_mute_press_after_a_takeover_mutes_and_the_boom_never_forces_a_mute() {
        assert_eq!(mic_action(MicRequest::Toggle, true), MicAction::MuteSurely);
        assert_eq!(mic_action(MicRequest::Toggle, false), MicAction::Toggle);
        for unsure in [true, false] {
            assert_eq!(mic_action(MicRequest::Mute, unsure), MicAction::Mute);
            assert_eq!(mic_action(MicRequest::Unmute, unsure), MicAction::Unmute);
        }
    }

    fn long(bytes: &[u8]) -> Vec<u8> {
        let mut r = bytes.to_vec();
        r.resize(20, 0);
        r
    }

    #[test]
    fn headset_reports_are_routed_by_collection_and_feature() {
        let (gkey, adc) = (Some(5), Some(8));
        assert_eq!(route(&long(&[0x11, 0xFF, 5, 0x00, 0x04]), 0xFF, gkey, adc), Route::Keys(4));
        assert_eq!(route(&[0x08, 0x20], 0xFF, gkey, adc), Route::Mic(MicRequest::Unmute));
        assert_eq!(
            route(&long(&[0x11, 0xFF, 8, 0x00, 0, 0, 0]), 0xFF, gkey, adc),
            Route::Power(HeadsetPower::Off)
        );
        assert_eq!(route(&long(&[0x11, 0xFF, 4, 0x00, 1]), 0xFF, gkey, adc), Route::Wake);
    }

    #[test]
    fn a_reply_to_a_takeover_is_not_a_key_press() {
        // fn2 | software id 9, echoing 01.
        let r = long(&[0x11, 0xFF, 5, 0x29, 0x01]);
        assert_eq!(route(&r, 0xFF, Some(5), Some(8)), Route::Ignore);
    }

    #[test]
    fn the_cable_wins_over_the_receiver_while_plugged_in() {
        let mut s = Status::default();
        s.keyboard_receiver.state = State::Sleeping;
        assert_eq!(s.device(Device::Keyboard).state, State::Sleeping);
        s.keyboard_cable.state = State::Connected;
        assert_eq!(s.device(Device::Keyboard).state, State::Connected);
    }

    #[test]
    fn only_plugged_in_devices_are_listed_unless_none_is() {
        let mut s = Status::default();
        assert_eq!(s.listed(), Device::ALL);
        s.keyboard_receiver.state = State::Sleeping;
        s.prox2.state = State::Connected;
        assert_eq!(s.listed(), [Device::Keyboard, Device::ProX2]);
    }

    #[test]
    fn the_pro_x_2s_settings_read_and_set_as_the_headset_lays_them_out() {
        // Invented: one microphone, id 1, sidetone 35; auto-off 20 minutes.
        assert_eq!(sidetone_level(&[0x01, 0x01, 0x23]), Some(35));
        assert_eq!(sidetone_params(&[0x01, 0x01, 0x23], 60), [0x01, 60]);
        assert_eq!(sidetone_level(&[0x01]), None);
        assert_eq!(auto_off_minutes(&[0x14]), Some(20));
        assert_eq!(auto_off_params(&[0x14], 45), [45]);
    }

    #[test]
    fn devices_index_their_own_slots() {
        for (n, d) in Device::ALL.into_iter().enumerate() {
            assert_eq!(d.index(), n);
        }
    }
}
