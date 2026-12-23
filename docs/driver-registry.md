# PCI driver registry

`src/drivers/registry.rs` decides which driver owns which PCI device. Every device
has at most one owner; the registry is the only place that decides it.

## Two kinds of driver

**Registered drivers** implement `registry::Driver`:

```rust
static IDS: [PciMatch; 2] = [
    PciMatch::id(0x10ec, 0x8139),            // exact vendor/device
    PciMatch::class_prog_if(0x0c, 0x03, 0x30), // class, subclass, prog_if
];
struct MyDriver;
impl Driver for MyDriver {
    fn name(&self) -> &'static str { "my-driver" }
    fn pci_ids(&self) -> &'static [PciMatch] { &IDS }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> { /* bring it up */ Ok(()) }
    fn remove(&self, dev: &PciDevice) { /* tear it down */ }
}
static DRIVER: MyDriver = MyDriver;
registry::register_driver(&DRIVER)?;   // binds every matching unowned device now
```

`PciMatch` fields are wildcards (`None` matches anything). When several drivers match
a device, the most specific entry wins (exact ID 8 > class+subclass+prog_if 4 >
class+subclass 2), ties go to the earlier registration, and if the winner returns
`Err(..)` the next candidate is tried. `ProbeError::NotSupported` is silent;
`ProbeError::Failed(why)` is logged. A failed probe never leaves the device owned.

**Self-managed drivers** (all the built-in ones) find their own hardware in `init()`.
They call `registry::claim(address, "name")` (or `claim_bdf(bus, dev, fun, "name")`)
at the point where they commit to a device. They are never probed, but the claim is
what keeps a module from binding the same hardware. `claim` returns false if someone
else owns the device; `release` / `release_all` give devices back.

## Adding a registered driver

Add the file to `src/drivers/`, implement `Driver`, and list its static in
`drivers::init_registered()`. Override `poll()` for periodic work (about once a
second, on the shared `driver-service` thread). Current users: `pvpanic`,
`i6300esb`, `virtio-balloon`, `i801-smbus` and `rtl8168` (registered in
`main.rs`, before DHCP), plus `amd-smbus`. The PC speaker is not a PCI
device and is called directly.

## Rules

* **Exclusive.** Ownership is decided under one lock. A device being probed is marked
  busy first, so two drivers can never be probing the same device, and the lock is
  *not* held while driver code (`probe`, `remove`) runs.
* **Bind on register.** `register_driver` offers the new driver every unowned device
  that matches, so a module loaded after the built-ins still gets whatever is left.
  It never takes a device from its current owner.
* **Unregister / hot removal.** `unregister_driver` calls `remove` on its devices and
  offers them to the remaining drivers. `registry::rescan()` re-walks the bus: devices
  that vanished are removed from their owners, new ones are offered to all drivers.
* **Lazy load.** The device list loads on first use (virtio-gpu initialises before
  `pci::init()`); `registry::init()` re-syncs it after `pci::init()` and keeps claims.

## sysfs

```
/sys/bus/pci/devices/0000:00:03.0/{vendor,device,class,revision,uevent,driver}
/sys/bus/pci/drivers/<name>/0000:00:03.0
```

Same layout as Linux, except there are no symlinks: `driver` is a file containing the
owner's name (it does not exist while the device is unowned), and each entry under
`drivers/<name>/` is a file containing the slot name. Module-owned devices appear under
`module:<name>`.

## Not covered yet

Only PCI. `ahci`, `nvme`, `e1000`, `virtio_gpu` and the USB controller scan still walk
the bus themselves (their own `Location` types) and only report their device to the
registry via `claim`; porting them to `Driver` is the next step.
