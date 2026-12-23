//! PCI driver registry: who may drive which device, and who currently does.
//!
//! Two kinds of driver take part:
//!
//! * **Registered drivers** implement [`Driver`]: they publish a match table
//!   ([`PciMatch`]) and the registry calls their `probe` for devices that match
//!   and have no owner. [`register_driver`] binds on the spot, so a driver that
//!   shows up late (a module loaded after the built-ins) still gets every device
//!   nobody has claimed, and [`rescan`] offers newly appeared devices to all
//!   drivers.
//! * **Self-managed drivers** (the built-in ones, which find their own hardware
//!   in `init()`) call [`claim`] when they take control of a device. They are not
//!   probed by the registry, but the claim is what stops a second driver from
//!   binding the same device.
//!
//! Every device has at most one owner. Ownership is exclusive: it is decided
//! under a lock, and a device being probed is marked busy first, so the lock is
//! never held while driver code runs (a probe may take a long time and may call
//! back into the PCI layer or the registry).
//!
//! When several registered drivers match a device, the most specific match wins
//! (vendor+device beats class+subclass+prog_if beats class+subclass), and ties go
//! to whoever registered first. If the winner declines or fails, the next
//! candidate is tried. A newly registered driver is only offered devices that
//! have no owner: it never takes a device away from a driver that already has it.
//!
//! The device list is loaded lazily from the PCI layer, because some drivers
//! initialise before `pci::init()` has run; [`init`] re-synchronises it
//! afterwards without losing any claim already made.
#![allow(dead_code)]

use crate::drivers::pci::{self, PciAddress, PciDevice};
use crate::sync::{IrqMutex, IrqMutexGuard};
use alloc::{boxed::Box, format, string::String, vec::Vec};

// ---------------------------------------------------------------------------
// Match table
// ---------------------------------------------------------------------------

/// One entry of a driver's match table. A `None` field matches anything, so
/// `PciMatch::id(v, d)` is an exact ID match and `PciMatch::class(c, s)` is a
/// class match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciMatch {
    pub vendor: Option<u16>,
    pub device: Option<u16>,
    pub class: Option<u8>,
    pub subclass: Option<u8>,
    pub prog_if: Option<u8>,
}

impl PciMatch {
    /// Matches every device. Only useful as a last-resort fallback.
    pub const fn any() -> Self {
        Self {
            vendor: None,
            device: None,
            class: None,
            subclass: None,
            prog_if: None,
        }
    }
    /// Exact vendor and device ID.
    pub const fn id(vendor: u16, device: u16) -> Self {
        Self {
            vendor: Some(vendor),
            device: Some(device),
            ..Self::any()
        }
    }
    /// Class code and subclass, any programming interface.
    pub const fn class(class: u8, subclass: u8) -> Self {
        Self {
            class: Some(class),
            subclass: Some(subclass),
            ..Self::any()
        }
    }
    /// Class code, subclass and programming interface (e.g. xHCI is 0c/03/30).
    pub const fn class_prog_if(class: u8, subclass: u8, prog_if: u8) -> Self {
        Self {
            class: Some(class),
            subclass: Some(subclass),
            prog_if: Some(prog_if),
            ..Self::any()
        }
    }

    pub fn matches(&self, d: &PciDevice) -> bool {
        self.vendor.map_or(true, |v| v == d.vendor_id)
            && self.device.map_or(true, |v| v == d.device_id)
            && self.class.map_or(true, |v| v == d.class)
            && self.subclass.map_or(true, |v| v == d.subclass)
            && self.prog_if.map_or(true, |v| v == d.prog_if)
    }

    /// How specific the entry is; a higher score wins when several drivers match
    /// the same device. Exact ID (8) > class+subclass+prog_if (4) > class+subclass (2).
    pub fn score(&self) -> u8 {
        let mut s = 0;
        if self.vendor.is_some() {
            s += 4;
        }
        if self.device.is_some() {
            s += 4;
        }
        if self.class.is_some() {
            s += 1;
        }
        if self.subclass.is_some() {
            s += 1;
        }
        if self.prog_if.is_some() {
            s += 2;
        }
        s
    }
}

// ---------------------------------------------------------------------------
// Driver trait
// ---------------------------------------------------------------------------

/// Why a probe did not result in a binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// The driver looked at the device and does not handle it (wrong revision,
    /// missing feature, ...). Not logged; the next candidate is tried.
    NotSupported,
    /// The driver wanted the device but bring-up failed. Logged; the device stays
    /// unowned and the next candidate is tried.
    Failed(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// A driver with this name is already registered or has claimed a device.
    DuplicateName,
}

pub trait Driver: Sync {
    /// Unique, short name; shows up in `/sys/bus/pci/drivers/<name>`. It must not
    /// contain `/`.
    fn name(&self) -> &'static str;
    /// Devices this driver can handle.
    fn pci_ids(&self) -> &'static [PciMatch];
    /// Called for a matching device that has no owner. Return `Ok(())` to take
    /// ownership. Runs without any registry lock held.
    fn probe(&self, device: &PciDevice) -> Result<(), ProbeError>;
    /// Called when a bound device disappears or the driver is unregistered.
    fn remove(&self, _device: &PciDevice) {}
    /// Periodic work, run about once a second by the `driver-service` thread
    /// while the driver owns at least one device. No registry lock is held, but
    /// all drivers share the thread, so do not block for long.
    fn poll(&self) {}
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    Unbound,
    /// A probe (or a remove) is running for this driver id; nobody else may take
    /// the device meanwhile.
    Probing(u32),
    Bound(u32),
}

struct Slot {
    dev: PciDevice,
    binding: Binding,
}

struct DriverEntry {
    id: u32,
    name: String,
    /// `None` for self-managed drivers, which only ever `claim`.
    ops: Option<&'static dyn Driver>,
}

struct State {
    loaded: bool,
    next_id: u32,
    devices: Vec<Slot>,
    drivers: Vec<DriverEntry>,
}

impl State {
    const fn new() -> Self {
        Self {
            loaded: false,
            next_id: 1,
            devices: Vec::new(),
            drivers: Vec::new(),
        }
    }
}

static STATE: IrqMutex<State> = IrqMutex::new(State::new());

/// Set while the self-test deliberately provokes failures (a failing probe, a
/// refused claim). Those outcomes are the point of the test, so they are logged
/// as expected instead of as FAIL; real failures elsewhere still log FAIL.
static EXPECTING_FAILURES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn expecting_failures() -> bool {
    EXPECTING_FAILURES.load(core::sync::atomic::Ordering::Relaxed)
}

/// Locks the state, loading the device list from the PCI layer first if that has
/// not happened yet. The (possibly slow) bus walk happens without the lock held.
fn lock_state() -> IrqMutexGuard<'static, State> {
    {
        let guard = STATE.lock();
        if guard.loaded {
            return guard;
        }
    }
    let devices = pci::enumerate();
    let mut guard = STATE.lock();
    if !guard.loaded {
        guard.devices = devices
            .into_iter()
            .map(|dev| Slot {
                dev,
                binding: Binding::Unbound,
            })
            .collect();
        guard.loaded = true;
    }
    guard
}

fn slot_index(s: &State, address: PciAddress) -> Option<usize> {
    s.devices.iter().position(|x| x.dev.address == address)
}

fn owner_name(s: &State, binding: Binding) -> Option<String> {
    match binding {
        Binding::Bound(id) => s.drivers.iter().find(|d| d.id == id).map(|d| d.name.clone()),
        _ => None,
    }
}

fn same_device(a: &PciDevice, b: &PciDevice) -> bool {
    a.address == b.address && a.vendor_id == b.vendor_id && a.device_id == b.device_id
}

/// Drops self-managed driver entries that no longer own anything.
fn prune(s: &mut State) {
    let devices = &s.devices;
    s.drivers.retain(|d| {
        d.ops.is_some()
            || devices.iter().any(|x| match x.binding {
                Binding::Bound(id) | Binding::Probing(id) => id == d.id,
                Binding::Unbound => false,
            })
    });
}

/// Registered drivers that can handle `dev`, best first: higher match score wins,
/// ties go to the driver that registered earlier.
fn candidates(s: &State, dev: &PciDevice) -> Vec<(u32, &'static dyn Driver)> {
    let mut found: Vec<(u8, u32, &'static dyn Driver)> = Vec::new();
    for d in &s.drivers {
        let Some(ops) = d.ops else { continue };
        let best = ops
            .pci_ids()
            .iter()
            .filter(|m| m.matches(dev))
            .map(|m| m.score())
            .max();
        if let Some(score) = best {
            found.push((score, d.id, ops));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    found.into_iter().map(|(_, id, ops)| (id, ops)).collect()
}

// ---------------------------------------------------------------------------
// Binding
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq)]
enum Attempt {
    Bound,
    /// The driver said no, or failed; the device is unowned again.
    Declined,
    /// The device was already owned, busy or gone; the driver was not called.
    Skipped,
}

/// Offers one device to one driver: reserves the device, runs the probe with no
/// lock held, then records the outcome.
fn try_probe(address: PciAddress, id: u32, ops: &'static dyn Driver) -> Attempt {
    let dev = {
        let mut s = lock_state();
        let Some(i) = slot_index(&s, address) else {
            return Attempt::Skipped;
        };
        if s.devices[i].binding != Binding::Unbound {
            return Attempt::Skipped;
        }
        s.devices[i].binding = Binding::Probing(id);
        s.devices[i].dev
    };

    let result = ops.probe(&dev);

    let mut orphaned = false;
    let attempt = {
        let mut s = lock_state();
        let index = slot_index(&s, address).filter(|&i| s.devices[i].binding == Binding::Probing(id));
        match (&result, index) {
            (Ok(()), Some(i)) => {
                s.devices[i].binding = Binding::Bound(id);
                Attempt::Bound
            }
            (Ok(()), None) => {
                // The device disappeared while the driver was taking it.
                orphaned = true;
                Attempt::Declined
            }
            (Err(_), Some(i)) => {
                s.devices[i].binding = Binding::Unbound;
                Attempt::Declined
            }
            (Err(_), None) => Attempt::Declined,
        }
    };

    if orphaned {
        ops.remove(&dev);
    }
    match (&attempt, &result) {
        (Attempt::Bound, _) => {
            crate::log_ok!("Registry", "Bind", "{} -> {}", format_slot(address), ops.name());
        }
        (_, Err(ProbeError::Failed(why))) if expecting_failures() => {
            crate::log_ok!(
                "Registry",
                "Probe",
                "{} failed to bind {}: {} (expected, self-test)",
                ops.name(),
                format_slot(address),
                why
            );
        }
        (_, Err(ProbeError::Failed(why))) => {
            crate::log_fail!(
                "Registry",
                "Probe",
                "{} failed to bind {}: {}",
                ops.name(),
                format_slot(address),
                why
            );
        }
        _ => {}
    }
    attempt
}

/// Offers an unowned device to every driver that matches it, best candidate
/// first, until one takes it. Returns true if the device ended up owned.
fn offer_device(address: PciAddress) -> bool {
    let list = {
        let s = lock_state();
        match slot_index(&s, address) {
            Some(i) if s.devices[i].binding == Binding::Unbound => candidates(&s, &s.devices[i].dev),
            _ => return false,
        }
    };
    for (id, ops) in list {
        if try_probe(address, id, ops) == Attempt::Bound {
            return true;
        }
    }
    false
}

/// Registers `ops` and immediately offers it every unowned device it matches.
/// Returns how many devices it bound.
pub fn register_driver(ops: &'static dyn Driver) -> Result<usize, RegisterError> {
    let (id, targets) = {
        let mut s = lock_state();
        if s.drivers.iter().any(|d| d.name == ops.name()) {
            return Err(RegisterError::DuplicateName);
        }
        let id = s.next_id;
        s.next_id += 1;
        s.drivers.push(DriverEntry {
            id,
            name: String::from(ops.name()),
            ops: Some(ops),
        });
        let targets: Vec<PciAddress> = s
            .devices
            .iter()
            .filter(|x| {
                x.binding == Binding::Unbound && ops.pci_ids().iter().any(|m| m.matches(&x.dev))
            })
            .map(|x| x.dev.address)
            .collect();
        (id, targets)
    };
    let mut bound = 0;
    for address in targets {
        if try_probe(address, id, ops) == Attempt::Bound {
            bound += 1;
        }
    }
    crate::log_ok!(
        "Registry",
        "Driver",
        "{} registered, {} device(s) bound",
        ops.name(),
        bound
    );
    Ok(bound)
}

/// Removes a registered driver: its devices get `remove` and become unowned, and
/// are then offered to the remaining drivers. Returns false if no registered
/// driver has that name. (Self-managed drivers cannot be unregistered; they
/// [`release`] their devices.)
///
/// A probe of this driver that is still running when it is unregistered will
/// finish and record its binding; that cannot happen today because nothing
/// unloads modules concurrently with a registration.
pub fn unregister_driver(name: &str) -> bool {
    let (ops, victims) = {
        let mut s = lock_state();
        let Some(pos) = s
            .drivers
            .iter()
            .position(|d| d.name == name && d.ops.is_some())
        else {
            return false;
        };
        let entry = s.drivers.remove(pos);
        let ops = entry.ops.unwrap();
        let mut victims: Vec<PciDevice> = Vec::new();
        for slot in s.devices.iter_mut() {
            if slot.binding == Binding::Bound(entry.id) {
                // Busy, not free: nobody else may take it until `remove` is done.
                slot.binding = Binding::Probing(entry.id);
                victims.push(slot.dev);
            }
        }
        (ops, (entry.id, victims))
    };
    let (id, victims) = victims;
    for dev in &victims {
        ops.remove(dev);
    }
    {
        let mut s = lock_state();
        for dev in &victims {
            if let Some(i) = slot_index(&s, dev.address) {
                if s.devices[i].binding == Binding::Probing(id) {
                    s.devices[i].binding = Binding::Unbound;
                }
            }
        }
    }
    crate::log_ok!(
        "Registry",
        "Driver",
        "{} unregistered, {} device(s) released",
        name,
        victims.len()
    );
    for dev in &victims {
        offer_device(dev.address);
    }
    true
}

/// Calls [`Driver::poll`] on every registered driver that owns a device.
pub fn poll_all() {
    let active: Vec<&'static dyn Driver> = {
        let s = lock_state();
        s.drivers
            .iter()
            .filter(|d| s.devices.iter().any(|x| x.binding == Binding::Bound(d.id)))
            .filter_map(|d| d.ops)
            .collect()
    };
    for ops in active {
        ops.poll();
    }
}

// ---------------------------------------------------------------------------
// Self-managed drivers
// ---------------------------------------------------------------------------

/// Records that `driver` has taken control of the device at `address`. Built-in
/// drivers call this where they commit to a device. Returns false if the device
/// is unknown or already owned by a different driver (the loser must not touch
/// it). Claiming a device you already own is fine.
pub fn claim(address: PciAddress, driver: &str) -> bool {
    let (ok, owner) = {
        let mut s = lock_state();
        let Some(i) = slot_index(&s, address) else {
            return false;
        };
        let id = match s.drivers.iter().find(|d| d.name == driver) {
            Some(d) => d.id,
            None => {
                let id = s.next_id;
                s.next_id += 1;
                s.drivers.push(DriverEntry {
                    id,
                    name: String::from(driver),
                    ops: None,
                });
                id
            }
        };
        let binding = s.devices[i].binding;
        let ok = match binding {
            Binding::Unbound => {
                s.devices[i].binding = Binding::Bound(id);
                true
            }
            Binding::Bound(owner) => owner == id,
            Binding::Probing(_) => false,
        };
        let owner = if ok { None } else { owner_name(&s, binding) };
        if !ok {
            prune(&mut s);
        }
        (ok, owner)
    };
    if !ok {
        let why = match owner {
            Some(name) => format!("{} already owns it", name),
            None => String::from("it is busy"),
        };
        if expecting_failures() {
            crate::log_ok!(
                "Registry",
                "Claim",
                "{} wants {} but {} (expected, self-test)",
                driver,
                format_slot(address),
                why
            );
        } else {
            crate::log_fail!("Registry", "Claim", "{} wants {} but {}", driver, format_slot(address), why);
        }
    }
    ok
}

/// [`claim`] for drivers that keep their own bus/device/function numbers.
pub fn claim_bdf(bus: u8, device: u8, function: u8, driver: &str) -> bool {
    claim(
        PciAddress {
            bus,
            device,
            function,
        },
        driver,
    )
}

/// Gives up a device claimed by `driver`. Returns false if `driver` does not
/// own it.
pub fn release(address: PciAddress, driver: &str) -> bool {
    let mut s = lock_state();
    let Some(i) = slot_index(&s, address) else {
        return false;
    };
    let owned = match s.devices[i].binding {
        Binding::Bound(id) => s
            .drivers
            .iter()
            .any(|d| d.id == id && d.name == driver && d.ops.is_none()),
        _ => false,
    };
    if owned {
        s.devices[i].binding = Binding::Unbound;
        prune(&mut s);
    }
    owned
}

/// Gives up every device claimed by the self-managed driver `driver` and forgets
/// it. The module loader uses this when a module fails to initialise. Returns how
/// many devices were released.
pub fn release_all(driver: &str) -> usize {
    let mut s = lock_state();
    let Some(id) = s
        .drivers
        .iter()
        .find(|d| d.name == driver && d.ops.is_none())
        .map(|d| d.id)
    else {
        return 0;
    };
    let mut released = 0;
    for slot in s.devices.iter_mut() {
        if slot.binding == Binding::Bound(id) {
            slot.binding = Binding::Unbound;
            released += 1;
        }
    }
    prune(&mut s);
    released
}

// ---------------------------------------------------------------------------
// Device list maintenance
// ---------------------------------------------------------------------------

/// Replaces the device list with `fresh`, keeping the owner of every device that
/// is still there (same address and IDs), calling `remove` on drivers whose
/// device vanished, and offering every unowned device to the registered drivers.
fn sync_with(fresh: Vec<PciDevice>) {
    let mut gone: Vec<(&'static dyn Driver, PciDevice)> = Vec::new();
    let mut unowned: Vec<PciAddress> = Vec::new();
    {
        let mut s = STATE.lock();
        let old = core::mem::take(&mut s.devices);
        let mut slots: Vec<Slot> = Vec::with_capacity(fresh.len());
        for dev in fresh {
            let binding = old
                .iter()
                .find(|o| same_device(&o.dev, &dev))
                .map_or(Binding::Unbound, |o| o.binding);
            if binding == Binding::Unbound {
                unowned.push(dev.address);
            }
            slots.push(Slot { dev, binding });
        }
        for o in &old {
            if slots.iter().any(|n| same_device(&n.dev, &o.dev)) {
                continue;
            }
            if let Binding::Bound(id) = o.binding {
                if let Some(ops) = s.drivers.iter().find(|d| d.id == id).and_then(|d| d.ops) {
                    gone.push((ops, o.dev));
                }
            }
        }
        s.devices = slots;
        s.loaded = true;
        prune(&mut s);
    }
    for (ops, dev) in &gone {
        ops.remove(dev);
        crate::log_ok!(
            "Registry",
            "Remove",
            "{} left the bus, {} released it",
            format_slot(dev.address),
            ops.name()
        );
    }
    for address in unowned {
        offer_device(address);
    }
}

/// Synchronises the registry with the PCI layer's device list. Called once after
/// `pci::init()`; claims made earlier (virtio-gpu initialises first) are kept.
pub fn init() {
    sync_with(pci::enumerate());
    let devices = devices();
    let owned = devices.iter().filter(|d| d.driver.is_some()).count();
    crate::log_ok!(
        "Registry",
        "Init",
        "{} PCI device(s) tracked, {} already owned",
        devices.len(),
        owned
    );
}

/// Walks the PCI bus again and brings the registry up to date: new devices are
/// offered to the registered drivers, vanished ones are released.
pub fn rescan() {
    sync_with(pci::rescan());
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub dev: PciDevice,
    /// Name of the owning driver; `None` while unowned (or being probed).
    pub driver: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DriverInfo {
    pub name: String,
    /// True for drivers that manage their own hardware and only `claim` it.
    pub self_managed: bool,
    pub devices: Vec<PciAddress>,
}

pub fn devices() -> Vec<DeviceInfo> {
    let s = lock_state();
    s.devices
        .iter()
        .map(|x| DeviceInfo {
            dev: x.dev,
            driver: owner_name(&s, x.binding),
        })
        .collect()
}

pub fn device(address: PciAddress) -> Option<DeviceInfo> {
    let s = lock_state();
    let i = slot_index(&s, address)?;
    Some(DeviceInfo {
        dev: s.devices[i].dev,
        driver: owner_name(&s, s.devices[i].binding),
    })
}

pub fn owner(address: PciAddress) -> Option<String> {
    device(address)?.driver
}

pub fn drivers() -> Vec<DriverInfo> {
    let s = lock_state();
    s.drivers
        .iter()
        .map(|d| DriverInfo {
            name: d.name.clone(),
            self_managed: d.ops.is_none(),
            devices: s
                .devices
                .iter()
                .filter(|x| x.binding == Binding::Bound(d.id))
                .map(|x| x.dev.address)
                .collect(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Slot names ("0000:00:03.0", the form Linux uses under /sys/bus/pci)
// ---------------------------------------------------------------------------

pub fn format_slot(a: PciAddress) -> String {
    format!("0000:{:02x}:{:02x}.{}", a.bus, a.device, a.function)
}

/// Parses the canonical (lowercase, zero-padded) form produced by [`format_slot`].
pub fn parse_slot(text: &str) -> Option<PciAddress> {
    let rest = text.strip_prefix("0000:")?;
    let (bus, rest) = rest.split_once(':')?;
    let (device, function) = rest.split_once('.')?;
    let hex = |s: &str, len: usize| {
        (s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            .then(|| u8::from_str_radix(s, 16).ok())
            .flatten()
    };
    let (bus, device, function) = (hex(bus, 2)?, hex(device, 2)?, hex(function, 1)?);
    (device < 32 && function < 8).then_some(PciAddress {
        bus,
        device,
        function,
    })
}

// ---------------------------------------------------------------------------
// Self-test
// ---------------------------------------------------------------------------

use core::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy)]
enum Verdict {
    Accept,
    Decline,
    Fail,
}

struct TestDriver {
    name: &'static str,
    ids: &'static [PciMatch],
    verdict: Verdict,
    probes: AtomicU32,
    removes: AtomicU32,
}

impl Driver for TestDriver {
    fn name(&self) -> &'static str {
        self.name
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        self.ids
    }
    fn probe(&self, _device: &PciDevice) -> Result<(), ProbeError> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        match self.verdict {
            Verdict::Accept => Ok(()),
            Verdict::Decline => Err(ProbeError::NotSupported),
            Verdict::Fail => Err(ProbeError::Failed("self-test failure")),
        }
    }
    fn remove(&self, _device: &PciDevice) {
        self.removes.fetch_add(1, Ordering::Relaxed);
    }
}

fn test_driver(name: &'static str, vendor: u16, device: u16, verdict: Verdict) -> &'static TestDriver {
    let ids: &'static [PciMatch] = Box::leak(Box::new([PciMatch::id(vendor, device)]));
    Box::leak(Box::new(TestDriver {
        name,
        ids,
        verdict,
        probes: AtomicU32::new(0),
        removes: AtomicU32::new(0),
    }))
}

/// Boot-time check of matching, ownership, bind-on-register and release. The live
/// part borrows one real unowned device, exercises it with throwaway drivers and
/// leaves every binding exactly as it found it.
pub fn self_test() {
    let mut failed: Option<&'static str> = None;
    macro_rules! check {
        ($label:expr, $cond:expr) => {
            if failed.is_none() && !($cond) {
                failed = Some($label);
            }
        };
    }

    // Pure matching rules.
    let sample = PciDevice {
        address: PciAddress {
            bus: 0,
            device: 3,
            function: 0,
        },
        vendor_id: 0x8086,
        device_id: 0x100e,
        class: 0x02,
        subclass: 0x00,
        prog_if: 0x00,
        revision: 3,
        header_type: 0,
    };
    let by_id = PciMatch::id(0x8086, 0x100e);
    let by_class = PciMatch::class(0x02, 0x00);
    let by_prog_if = PciMatch::class_prog_if(0x02, 0x00, 0x00);
    check!("id matches", by_id.matches(&sample));
    check!("wrong id rejected", !PciMatch::id(0x8086, 0x100f).matches(&sample));
    check!("class matches", by_class.matches(&sample));
    check!("prog_if matches", by_prog_if.matches(&sample));
    check!(
        "wrong prog_if rejected",
        !PciMatch::class_prog_if(0x02, 0x00, 0x01).matches(&sample)
    );
    check!("any matches", PciMatch::any().matches(&sample));
    check!(
        "specificity order",
        by_id.score() > by_prog_if.score() && by_prog_if.score() > by_class.score()
    );
    check!(
        "slot round trip",
        parse_slot(&format_slot(sample.address)) == Some(sample.address)
    );
    check!(
        "slot rejects junk",
        parse_slot("0000:0:03.0").is_none()
            && parse_slot("0000:00:20.0").is_none()
            && parse_slot("0000:00:03.8").is_none()
            && parse_slot("0000:00:0A.0").is_none()
            && parse_slot("0000:+1:03.0").is_none()
    );

    // Live ownership behaviour on one real, unowned device.
    let target = devices().into_iter().find(|d| d.driver.is_none());
    let live = if let Some(target) = target {
        let (v, d) = (target.dev.vendor_id, target.dev.device_id);
        let address = target.dev.address;
        let n = devices()
            .iter()
            .filter(|x| x.driver.is_none() && x.dev.vendor_id == v && x.dev.device_id == d)
            .count();
        let owner_is = |name: &str| owner(address).as_deref() == Some(name);

        let f = test_driver("selftest-f", v, d, Verdict::Fail);
        let a = test_driver("selftest-a", v, d, Verdict::Accept);
        let b = test_driver("selftest-b", v, d, Verdict::Accept);
        let z = test_driver("selftest-z", v, d, Verdict::Decline);

        EXPECTING_FAILURES.store(true, Ordering::Relaxed);
        check!("failing probe binds nothing", register_driver(f) == Ok(0));
        check!("failing probe was tried", f.probes.load(Ordering::Relaxed) as usize == n);
        check!("failed probe leaves device unowned", owner(address).is_none());
        check!("declining probe binds nothing", register_driver(z) == Ok(0));
        check!("bind on register", register_driver(a) == Ok(n));
        check!("owner recorded", owner_is("selftest-a"));
        check!("owned device not re-probed", register_driver(b) == Ok(0) && b.probes.load(Ordering::Relaxed) == 0);
        check!("duplicate name rejected", register_driver(a) == Err(RegisterError::DuplicateName));
        check!("claim of owned device refused", !claim(address, "selftest-legacy"));
        check!("refused claim leaves no driver behind", drivers().iter().all(|x| x.name != "selftest-legacy"));
        check!("unregister unknown driver", !unregister_driver("selftest-nonexistent"));
        check!("unregister", unregister_driver("selftest-a"));
        check!("remove called per device", a.removes.load(Ordering::Relaxed) as usize == n);
        check!("freed device re-offered, next candidate wins", owner_is("selftest-b"));
        check!("failed candidate tried first", f.probes.load(Ordering::Relaxed) as usize == 2 * n);
        check!("declining candidate tried", z.probes.load(Ordering::Relaxed) as usize == 2 * n);
        check!("unregister b", unregister_driver("selftest-b"));
        check!("unowned again", owner(address).is_none());
        check!("claim of free device", claim(address, "selftest-legacy"));
        check!("claim is idempotent", claim(address, "selftest-legacy"));
        check!("second claimant refused", !claim(address, "selftest-other"));
        // Only the claimed device is off limits; identical unowned ones are still offered.
        check!("claimed device not offered", register_driver(b) == Ok(n - 1) && owner_is("selftest-legacy"));
        check!("release by non-owner refused", !release(address, "selftest-other"));
        check!("release", release(address, "selftest-legacy"));
        check!("self-managed entry pruned", drivers().iter().all(|x| x.name != "selftest-legacy"));
        // Clean up the throwaway registered drivers.
        let _ = unregister_driver("selftest-b");
        let _ = unregister_driver("selftest-f");
        let _ = unregister_driver("selftest-z");
        EXPECTING_FAILURES.store(false, Ordering::Relaxed);
        check!("clean finish", owner(address).is_none() && drivers().iter().all(|x| !x.name.starts_with("selftest-")));
        true
    } else {
        false
    };

    match failed {
        None if live => crate::log_ok!(
            "Registry",
            "SelfTest",
            "matching, exclusive ownership, bind-on-register, fallback to the next candidate and release verified"
        ),
        None => crate::log_ok!(
            "Registry",
            "SelfTest",
            "matching rules verified (no unowned PCI device available for the live ownership test)"
        ),
        Some(label) => crate::log_fail!("Registry", "SelfTest", "failed: {}", label),
    }
}