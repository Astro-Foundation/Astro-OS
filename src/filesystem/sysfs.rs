//! Small read-only sysfs view for common Linux discovery paths.
use alloc::string::String;
use alloc::vec::Vec;

pub enum Node { Dir, File(String) }
fn fb_present()->bool{crate::framebuffer::FRAMEBUFFER.lock().is_some()}
fn fb_file(leaf:&str)->Option<String>{let name=crate::framebuffer::display_name();let guard=crate::framebuffer::FRAMEBUFFER.lock();let fb=guard.as_ref()?;match leaf{"name"=>Some(alloc::format!("{}\n",name.as_deref().unwrap_or("boot-framebuffer"))),"virtual_size"=>Some(alloc::format!("{},{}\n",fb.width,fb.height)),"bits_per_pixel"=>Some(alloc::format!("{}\n",fb.bpp)),"stride"=>Some(alloc::format!("{}\n",fb.pitch)),_=>None}}
fn interfaces()->Vec<&'static str>{if crate::drivers::net::info().is_ok(){alloc::vec!["eth0","lo"]}else{alloc::vec!["lo"]}}
fn interface_file(name:&str,leaf:&str)->Option<String>{if name=="lo"{return match leaf{"address"=>Some(String::from("00:00:00:00:00:00\n")),"operstate"=>Some(String::from("unknown\n")),"mtu"=>Some(String::from("65536\n")),"type"=>Some(String::from("772\n")),"flags"=>Some(String::from("0x8\n")),"carrier"=>Some(String::from("1\n")),"statistics/rx_bytes"|"statistics/tx_bytes"|"statistics/rx_packets"|"statistics/tx_packets"=>Some(String::from("0\n")),_=>None}}let info=crate::drivers::net::info().ok()?;match leaf{"address"=>Some(alloc::format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",info.mac[0],info.mac[1],info.mac[2],info.mac[3],info.mac[4],info.mac[5])),"operstate"=>Some(String::from(if info.link_up!=0{"up\n"}else{"down\n"})),"mtu"=>Some(String::from("1500\n")),"type"=>Some(String::from("1\n")),"flags"=>Some(String::from(if info.link_up!=0{"0x1003\n"}else{"0x1002\n"})),"carrier"=>Some(alloc::format!("{}\n",(info.link_up!=0)as u8)),"statistics/rx_packets"=>Some(alloc::format!("{}\n",info.received)),"statistics/tx_packets"=>Some(alloc::format!("{}\n",info.transmitted)),"statistics/rx_bytes"|"statistics/tx_bytes"=>Some(String::from("0\n")),_=>None}}
pub fn lookup(path:&str)->Option<Node>{let p=path.trim_matches('/');if p=="bus"||p.starts_with("bus/"){return bus_lookup(p)}match p{""|"kernel"|"kernel/mm"|"devices"|"devices/system"|"devices/system/cpu"|"devices/system/cpu/cpu0"|"class"|"class/net"|"class/graphics"=>Some(Node::Dir),"class/graphics/fb0"=>fb_present().then_some(Node::Dir),"class/graphics/fb0/name"|"class/graphics/fb0/virtual_size"|"class/graphics/fb0/bits_per_pixel"|"class/graphics/fb0/stride"=>fb_file(p.rsplit('/').next()?).map(Node::File),"kernel/ostype"=>Some(Node::File(String::from("Linux\n"))),"kernel/osrelease"=>Some(Node::File(alloc::format!("{}-astro\n",env!("CARGO_PKG_VERSION")))),"kernel/version"=>Some(Node::File(String::from("AstroOS compatibility kernel\n"))),"kernel/uevent_seqnum"=>Some(Node::File(String::from("0\n"))),"kernel/mm/hugepages/hugepages-2048kB/nr_hugepages"=>Some(Node::File(String::from("0\n"))),"devices/system/cpu/online"|"devices/system/cpu/possible"|"devices/system/cpu/present"=>Some(Node::File(String::from("0\n"))),"devices/system/cpu/cpu0/online"=>Some(Node::File(String::from("1\n"))),_=>{let rest=p.strip_prefix("class/net/")?;let Some((name,leaf))=rest.split_once('/') else {return interfaces().contains(&rest).then_some(Node::Dir)};if !interfaces().contains(&name){return None}if leaf=="statistics"{return Some(Node::Dir)}if let Some(value)=interface_file(name,leaf){Some(Node::File(value))}else{None}}}}
pub fn list(path:&str)->Option<Vec<(String,bool)>>{{let p=path.trim_matches('/');if p=="bus"||p.starts_with("bus/"){return bus_list(p)}}match path.trim_matches('/') {""=>Some(alloc::vec![(String::from("bus"),true),(String::from("class"),true),(String::from("devices"),true),(String::from("kernel"),true)]),"kernel"=>Some(alloc::vec![(String::from("mm"),true),(String::from("ostype"),false),(String::from("osrelease"),false),(String::from("uevent_seqnum"),false),(String::from("version"),false)]),"kernel/mm"=>Some(alloc::vec![(String::from("hugepages"),true)]),"kernel/mm/hugepages"=>Some(alloc::vec![(String::from("hugepages-2048kB"),true)]),"kernel/mm/hugepages/hugepages-2048kB"=>Some(alloc::vec![(String::from("nr_hugepages"),false)]),"devices"=>Some(alloc::vec![(String::from("system"),true)]),"devices/system"=>Some(alloc::vec![(String::from("cpu"),true)]),"devices/system/cpu"=>Some(alloc::vec![(String::from("cpu0"),true),(String::from("online"),false),(String::from("possible"),false),(String::from("present"),false)]),"devices/system/cpu/cpu0"=>Some(alloc::vec![(String::from("online"),false)]),"class"=>Some(alloc::vec![(String::from("graphics"),true),(String::from("net"),true)]),"class/graphics"=>Some(if fb_present(){alloc::vec![(String::from("fb0"),true)]}else{Vec::new()}),"class/graphics/fb0"=>fb_present().then(||alloc::vec![(String::from("bits_per_pixel"),false),(String::from("name"),false),(String::from("stride"),false),(String::from("virtual_size"),false)]),"class/net"=>Some(interfaces().into_iter().map(|n|(String::from(n),true)).collect()),_=>{let rest=path.trim_matches('/').strip_prefix("class/net/")?;let Some((name,leaf))=rest.split_once('/') else {return interfaces().contains(&rest).then(||alloc::vec![(String::from("statistics"),true),(String::from("address"),false),(String::from("carrier"),false),(String::from("flags"),false),(String::from("mtu"),false),(String::from("operstate"),false),(String::from("type"),false)])};if !interfaces().contains(&name){return None}if leaf.is_empty(){Some(alloc::vec![(String::from("statistics"),true),(String::from("address"),false),(String::from("carrier"),false),(String::from("flags"),false),(String::from("mtu"),false),(String::from("operstate"),false),(String::from("type"),false)])}else if leaf=="statistics"{Some(alloc::vec![(String::from("rx_bytes"),false),(String::from("rx_packets"),false),(String::from("tx_bytes"),false),(String::from("tx_packets"),false)])}else{None}}}}

// ---------------------------------------------------------------------------
// /sys/bus/pci: which driver owns which PCI device
//
//   bus/pci/devices/<0000:bb:dd.f>/{vendor,device,class,revision,uevent,driver}
//   bus/pci/drivers/<name>/<0000:bb:dd.f>
//
// Like Linux, but this sysfs has no symlinks: `driver` is a file holding the
// owning driver's name (absent while the device is unowned), and each entry under
// drivers/<name>/ is a file holding the slot name of a device that driver owns.
// ---------------------------------------------------------------------------

fn pci_device_file(info: &crate::drivers::registry::DeviceInfo, leaf: &str) -> Option<String> {
    let d = &info.dev;
    let class = (d.class as u32) << 16 | (d.subclass as u32) << 8 | d.prog_if as u32;
    match leaf {
        "vendor" => Some(alloc::format!("0x{:04x}\n", d.vendor_id)),
        "device" => Some(alloc::format!("0x{:04x}\n", d.device_id)),
        "class" => Some(alloc::format!("0x{:06x}\n", class)),
        "revision" => Some(alloc::format!("0x{:02x}\n", d.revision)),
        "driver" => info.driver.as_ref().map(|name| alloc::format!("{}\n", name)),
        "uevent" => {
            let mut text = String::new();
            if let Some(name) = &info.driver {
                text.push_str(&alloc::format!("DRIVER={}\n", name));
            }
            text.push_str(&alloc::format!(
                "PCI_CLASS={:X}\nPCI_ID={:04X}:{:04X}\nPCI_SLOT_NAME={}\n",
                class,
                d.vendor_id,
                d.device_id,
                crate::drivers::registry::format_slot(d.address)
            ));
            Some(text)
        }
        _ => None,
    }
}

fn pci_device_leaves(info: &crate::drivers::registry::DeviceInfo) -> Vec<(String, bool)> {
    let mut leaves = alloc::vec![
        (String::from("class"), false),
        (String::from("device"), false),
    ];
    if info.driver.is_some() {
        leaves.push((String::from("driver"), false));
    }
    leaves.push((String::from("revision"), false));
    leaves.push((String::from("uevent"), false));
    leaves.push((String::from("vendor"), false));
    leaves
}

fn bus_lookup(p: &str) -> Option<Node> {
    use crate::drivers::registry as reg;
    let parts: Vec<&str> = p.split('/').collect();
    match parts.as_slice() {
        ["bus"] | ["bus", "pci"] | ["bus", "pci", "devices"] | ["bus", "pci", "drivers"] => Some(Node::Dir),
        ["bus", "pci", "devices", slot] => reg::device(reg::parse_slot(slot)?).map(|_| Node::Dir),
        ["bus", "pci", "devices", slot, leaf] => {
            pci_device_file(&reg::device(reg::parse_slot(slot)?)?, leaf).map(Node::File)
        }
        ["bus", "pci", "drivers", name] => reg::drivers().iter().any(|d| d.name == *name).then_some(Node::Dir),
        ["bus", "pci", "drivers", name, slot] => {
            let address = reg::parse_slot(slot)?;
            let driver = reg::drivers().into_iter().find(|d| d.name == *name)?;
            driver
                .devices
                .contains(&address)
                .then(|| Node::File(alloc::format!("{}\n", slot)))
        }
        _ => None,
    }
}

fn bus_list(p: &str) -> Option<Vec<(String, bool)>> {
    use crate::drivers::registry as reg;
    let parts: Vec<&str> = p.split('/').collect();
    match parts.as_slice() {
        ["bus"] => Some(alloc::vec![(String::from("pci"), true)]),
        ["bus", "pci"] => Some(alloc::vec![(String::from("devices"), true), (String::from("drivers"), true)]),
        ["bus", "pci", "devices"] => Some(
            reg::devices()
                .iter()
                .map(|d| (reg::format_slot(d.dev.address), true))
                .collect(),
        ),
        ["bus", "pci", "devices", slot] => Some(pci_device_leaves(&reg::device(reg::parse_slot(slot)?)?)),
        ["bus", "pci", "drivers"] => Some(reg::drivers().into_iter().map(|d| (d.name, true)).collect()),
        ["bus", "pci", "drivers", name] => {
            let driver = reg::drivers().into_iter().find(|d| d.name == *name)?;
            Some(driver.devices.iter().map(|a| (reg::format_slot(*a), false)).collect())
        }
        _ => None,
    }
}

/// Reads a sysfs file through the VFS into a `String` (empty on any error).
fn read_string(path: &str) -> String {
    let mut buffer = [0u8; 128];
    match crate::vfs::read_at(path, 0, &mut buffer) {
        Ok(n) => String::from_utf8_lossy(&buffer[..n]).into_owned(),
        Err(_) => String::new(),
    }
}

/// `/sys/class/net/eth0` must exist exactly when the NIC driver reports a
/// device, and its files must agree with what the driver says.
fn eth0_check() -> bool {
    let listed = crate::vfs::list("/sys/class/net")
        .map(|entries| entries.iter().any(|e| e.name == "eth0" && e.is_dir))
        .unwrap_or(false);
    let Ok(info) = crate::drivers::net::info() else {
        // No NIC: eth0 must be absent, lo must still be there.
        return !listed
            && crate::vfs::stat("/sys/class/net/eth0").is_err()
            && crate::vfs::stat("/sys/class/net/lo").is_ok();
    };
    let counter_ok = |path: &str| {
        let text = read_string(path);
        text.ends_with('\n') && text.trim_end().parse::<u64>().is_ok()
    };
    let mac = alloc::format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",
        info.mac[0], info.mac[1], info.mac[2], info.mac[3], info.mac[4], info.mac[5]
    );
    let link_up = info.link_up != 0;
    let files_listed = crate::vfs::list("/sys/class/net/eth0")
        .map(|entries| {
            ["address", "carrier", "flags", "mtu", "operstate", "type"]
                .iter()
                .all(|want| entries.iter().any(|e| e.name == *want && !e.is_dir))
                && entries.iter().any(|e| e.name == "statistics" && e.is_dir)
        })
        .unwrap_or(false);
    let stats_listed = crate::vfs::list("/sys/class/net/eth0/statistics")
        .map(|entries| {
            ["rx_bytes", "rx_packets", "tx_bytes", "tx_packets"]
                .iter()
                .all(|want| entries.iter().any(|e| e.name == *want && !e.is_dir))
        })
        .unwrap_or(false);

    listed
        && files_listed
        && stats_listed
        && crate::vfs::stat("/sys/class/net/eth0").map(|s| s.is_dir).unwrap_or(false)
        && read_string("/sys/class/net/eth0/address") == mac
        && read_string("/sys/class/net/eth0/mtu") == "1500\n"
        && read_string("/sys/class/net/eth0/type") == "1\n"
        && read_string("/sys/class/net/eth0/operstate") == if link_up { "up\n" } else { "down\n" }
        && read_string("/sys/class/net/eth0/carrier") == if link_up { "1\n" } else { "0\n" }
        && read_string("/sys/class/net/eth0/flags") == if link_up { "0x1003\n" } else { "0x1002\n" }
        && counter_ok("/sys/class/net/eth0/statistics/rx_packets")
        && counter_ok("/sys/class/net/eth0/statistics/tx_packets")
        && counter_ok("/sys/class/net/eth0/statistics/rx_bytes")
        && counter_ok("/sys/class/net/eth0/statistics/tx_bytes")
        && crate::vfs::stat("/sys/class/net/eth0/nonexistent").is_err()
}

/// `/sys/class/graphics/fb0` must mirror the framebuffer the kernel draws on.
fn fb0_check() -> bool {
    let Some(mode) = crate::framebuffer::current_mode() else {
        return crate::vfs::stat("/sys/class/graphics/fb0").is_err();
    };
    let name = crate::framebuffer::display_name();
    crate::vfs::stat("/sys/class/graphics/fb0").map(|s| s.is_dir).unwrap_or(false)
        && read_string("/sys/class/graphics/fb0/virtual_size") == alloc::format!("{},{}\n", mode.width, mode.height)
        && read_string("/sys/class/graphics/fb0/stride") == alloc::format!("{}\n", mode.pitch)
        && read_string("/sys/class/graphics/fb0/bits_per_pixel") == alloc::format!("{}\n", mode.bpp)
        && read_string("/sys/class/graphics/fb0/name") == alloc::format!("{}\n", name.as_deref().unwrap_or("boot-framebuffer"))
        && crate::vfs::list("/sys/class")
            .map(|entries| entries.iter().any(|e| e.name == "graphics" && e.is_dir))
            .unwrap_or(false)
}

/// `/sys/bus/pci` must mirror the driver registry: every tracked device is
/// listed with its IDs, the `driver` file names the owner (and is absent when
/// there is none), and each owner's directory lists the device back.
fn pci_bus_check() -> bool {
    use crate::drivers::registry as reg;
    let devices = reg::devices();
    let listed = crate::vfs::list("/sys/bus/pci/devices").map(|e| e.len()).unwrap_or(usize::MAX);
    if listed != devices.len()
        || !crate::vfs::stat("/sys/bus").map(|s| s.is_dir).unwrap_or(false)
        || !crate::vfs::stat("/sys/bus/pci/drivers").map(|s| s.is_dir).unwrap_or(false)
        || crate::vfs::stat("/sys/bus/pci/devices/nonexistent").is_ok()
        || crate::vfs::stat("/sys/bus/pci/devices/0000:00:00.0/nonexistent").is_ok()
    {
        return false;
    }
    for info in &devices {
        let slot = reg::format_slot(info.dev.address);
        let base = alloc::format!("/sys/bus/pci/devices/{}", slot);
        let ids_ok = read_string(&alloc::format!("{}/vendor", base)) == alloc::format!("0x{:04x}\n", info.dev.vendor_id)
            && read_string(&alloc::format!("{}/device", base)) == alloc::format!("0x{:04x}\n", info.dev.device_id)
            && read_string(&alloc::format!("{}/class", base))
                == alloc::format!(
                    "0x{:06x}\n",
                    (info.dev.class as u32) << 16 | (info.dev.subclass as u32) << 8 | info.dev.prog_if as u32
                );
        let driver_path = alloc::format!("{}/driver", base);
        let owner_ok = match &info.driver {
            Some(name) => {
                read_string(&driver_path) == alloc::format!("{}\n", name)
                    && read_string(&alloc::format!("/sys/bus/pci/drivers/{}/{}", name, slot)) == alloc::format!("{}\n", slot)
                    && read_string(&alloc::format!("{}/uevent", base)).contains(&alloc::format!("DRIVER={}\n", name))
            }
            None => crate::vfs::stat(&driver_path).is_err(),
        };
        if !ids_ok || !owner_ok {
            return false;
        }
    }
    true
}

/// Boot-time check of the `/sys` view through the VFS, plus its `statfs`
/// identity (kind, read-only flag and the Linux SYSFS_MAGIC value).
pub fn self_test() {
    let mut buffer = [0u8; 128];

    let ostype_ok = crate::vfs::read_at("/sys/kernel/ostype", 0, &mut buffer)
        .map(|n| &buffer[..n] == b"Linux\n")
        .unwrap_or(false);
    let cpu_ok = crate::vfs::read_at("/sys/devices/system/cpu/online", 0, &mut buffer)
        .map(|n| &buffer[..n] == b"0\n")
        .unwrap_or(false);
    let lo_ok = crate::vfs::read_at("/sys/class/net/lo/mtu", 0, &mut buffer)
        .map(|n| &buffer[..n] == b"65536\n")
        .unwrap_or(false);
    let listing_ok = crate::vfs::list("/sys")
        .map(|entries| {
            ["class", "devices", "kernel"]
                .iter()
                .all(|want| entries.iter().any(|e| e.name == *want && e.is_dir))
        })
        .unwrap_or(false);
    let stat_ok = crate::vfs::stat("/sys/class/net").map(|s| s.is_dir).unwrap_or(false)
        && crate::vfs::stat("/sys/kernel/ostype").map(|s| !s.is_dir).unwrap_or(false);
    let missing_ok = crate::vfs::stat("/sys/does/not/exist").is_err();
    let eth0_ok = eth0_check();
    let fb0_ok = fb0_check();
    let pci_ok = pci_bus_check();
    let statfs_ok = crate::vfs::statfs("/sys")
        .map(|s| {
            s.kind == crate::vfs::FsKind::Sysfs
                && s.read_only
                && crate::syscall::statfs_magic(s.kind) == 0x6265_6572
        })
        .unwrap_or(false);

    if ostype_ok && cpu_ok && lo_ok && listing_ok && stat_ok && missing_ok && eth0_ok && fb0_ok && pci_ok && statfs_ok {
        crate::log_ok!("Sysfs", "SelfTest", "/sys lookups, reads, listing, class/net/eth0, class/graphics/fb0, bus/pci ownership and statfs (SYSFS_MAGIC 0x62656572, read-only) verified");
    } else {
        crate::log_fail!(
            "Sysfs",
            "SelfTest",
            "ostype={} cpu={} lo={} listing={} stat={} missing={} eth0={} fb0={} pci={} statfs={}",
            ostype_ok, cpu_ok, lo_ok, listing_ok, stat_ok, missing_ok, eth0_ok, fb0_ok, pci_ok, statfs_ok
        );
    }
}