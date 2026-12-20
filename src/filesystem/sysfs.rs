//! Small read-only sysfs view for common Linux discovery paths.
use alloc::string::String;
use alloc::vec::Vec;

pub enum Node { Dir, File(String) }
fn fb_present()->bool{crate::framebuffer::FRAMEBUFFER.lock().is_some()}
fn fb_file(leaf:&str)->Option<String>{let name=crate::framebuffer::display_name();let guard=crate::framebuffer::FRAMEBUFFER.lock();let fb=guard.as_ref()?;match leaf{"name"=>Some(alloc::format!("{}\n",name.as_deref().unwrap_or("boot-framebuffer"))),"virtual_size"=>Some(alloc::format!("{},{}\n",fb.width,fb.height)),"bits_per_pixel"=>Some(alloc::format!("{}\n",fb.bpp)),"stride"=>Some(alloc::format!("{}\n",fb.pitch)),_=>None}}
fn interfaces()->Vec<&'static str>{if crate::drivers::net::info().is_ok(){alloc::vec!["eth0","lo"]}else{alloc::vec!["lo"]}}
fn interface_file(name:&str,leaf:&str)->Option<String>{if name=="lo"{return match leaf{"address"=>Some(String::from("00:00:00:00:00:00\n")),"operstate"=>Some(String::from("unknown\n")),"mtu"=>Some(String::from("65536\n")),"type"=>Some(String::from("772\n")),"flags"=>Some(String::from("0x8\n")),"carrier"=>Some(String::from("1\n")),"statistics/rx_bytes"|"statistics/tx_bytes"|"statistics/rx_packets"|"statistics/tx_packets"=>Some(String::from("0\n")),_=>None}}let info=crate::drivers::net::info().ok()?;match leaf{"address"=>Some(alloc::format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n",info.mac[0],info.mac[1],info.mac[2],info.mac[3],info.mac[4],info.mac[5])),"operstate"=>Some(String::from(if info.link_up!=0{"up\n"}else{"down\n"})),"mtu"=>Some(String::from("1500\n")),"type"=>Some(String::from("1\n")),"flags"=>Some(String::from(if info.link_up!=0{"0x1003\n"}else{"0x1002\n"})),"carrier"=>Some(alloc::format!("{}\n",(info.link_up!=0)as u8)),"statistics/rx_packets"=>Some(alloc::format!("{}\n",info.received)),"statistics/tx_packets"=>Some(alloc::format!("{}\n",info.transmitted)),"statistics/rx_bytes"|"statistics/tx_bytes"=>Some(String::from("0\n")),_=>None}}
pub fn lookup(path:&str)->Option<Node>{let p=path.trim_matches('/');match p{""|"kernel"|"kernel/mm"|"devices"|"devices/system"|"devices/system/cpu"|"devices/system/cpu/cpu0"|"class"|"class/net"|"class/graphics"=>Some(Node::Dir),"class/graphics/fb0"=>fb_present().then_some(Node::Dir),"class/graphics/fb0/name"|"class/graphics/fb0/virtual_size"|"class/graphics/fb0/bits_per_pixel"|"class/graphics/fb0/stride"=>fb_file(p.rsplit('/').next()?).map(Node::File),"kernel/ostype"=>Some(Node::File(String::from("Linux\n"))),"kernel/osrelease"=>Some(Node::File(alloc::format!("{}-astro\n",env!("CARGO_PKG_VERSION")))),"kernel/version"=>Some(Node::File(String::from("AstroOS compatibility kernel\n"))),"kernel/uevent_seqnum"=>Some(Node::File(String::from("0\n"))),"kernel/mm/hugepages/hugepages-2048kB/nr_hugepages"=>Some(Node::File(String::from("0\n"))),"devices/system/cpu/online"|"devices/system/cpu/possible"|"devices/system/cpu/present"=>Some(Node::File(String::from("0\n"))),"devices/system/cpu/cpu0/online"=>Some(Node::File(String::from("1\n"))),_=>{let rest=p.strip_prefix("class/net/")?;let Some((name,leaf))=rest.split_once('/') else {return interfaces().contains(&rest).then_some(Node::Dir)};if !interfaces().contains(&name){return None}if leaf=="statistics"{return Some(Node::Dir)}if let Some(value)=interface_file(name,leaf){Some(Node::File(value))}else{None}}}}
pub fn list(path:&str)->Option<Vec<(String,bool)>>{match path.trim_matches('/') {""=>Some(alloc::vec![(String::from("class"),true),(String::from("devices"),true),(String::from("kernel"),true)]),"kernel"=>Some(alloc::vec![(String::from("mm"),true),(String::from("ostype"),false),(String::from("osrelease"),false),(String::from("uevent_seqnum"),false),(String::from("version"),false)]),"kernel/mm"=>Some(alloc::vec![(String::from("hugepages"),true)]),"kernel/mm/hugepages"=>Some(alloc::vec![(String::from("hugepages-2048kB"),true)]),"kernel/mm/hugepages/hugepages-2048kB"=>Some(alloc::vec![(String::from("nr_hugepages"),false)]),"devices"=>Some(alloc::vec![(String::from("system"),true)]),"devices/system"=>Some(alloc::vec![(String::from("cpu"),true)]),"devices/system/cpu"=>Some(alloc::vec![(String::from("cpu0"),true),(String::from("online"),false),(String::from("possible"),false),(String::from("present"),false)]),"devices/system/cpu/cpu0"=>Some(alloc::vec![(String::from("online"),false)]),"class"=>Some(alloc::vec![(String::from("graphics"),true),(String::from("net"),true)]),"class/graphics"=>Some(if fb_present(){alloc::vec![(String::from("fb0"),true)]}else{Vec::new()}),"class/graphics/fb0"=>fb_present().then(||alloc::vec![(String::from("bits_per_pixel"),false),(String::from("name"),false),(String::from("stride"),false),(String::from("virtual_size"),false)]),"class/net"=>Some(interfaces().into_iter().map(|n|(String::from(n),true)).collect()),_=>{let rest=path.trim_matches('/').strip_prefix("class/net/")?;let Some((name,leaf))=rest.split_once('/') else {return interfaces().contains(&rest).then(||alloc::vec![(String::from("statistics"),true),(String::from("address"),false),(String::from("carrier"),false),(String::from("flags"),false),(String::from("mtu"),false),(String::from("operstate"),false),(String::from("type"),false)])};if !interfaces().contains(&name){return None}if leaf.is_empty(){Some(alloc::vec![(String::from("statistics"),true),(String::from("address"),false),(String::from("carrier"),false),(String::from("flags"),false),(String::from("mtu"),false),(String::from("operstate"),false),(String::from("type"),false)])}else if leaf=="statistics"{Some(alloc::vec![(String::from("rx_bytes"),false),(String::from("rx_packets"),false),(String::from("tx_bytes"),false),(String::from("tx_packets"),false)])}else{None}}}}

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
    let statfs_ok = crate::vfs::statfs("/sys")
        .map(|s| {
            s.kind == crate::vfs::FsKind::Sysfs
                && s.read_only
                && crate::syscall::statfs_magic(s.kind) == 0x6265_6572
        })
        .unwrap_or(false);

    if ostype_ok && cpu_ok && lo_ok && listing_ok && stat_ok && missing_ok && eth0_ok && fb0_ok && statfs_ok {
        crate::log_ok!("Sysfs", "SelfTest", "/sys lookups, reads, listing, class/net/eth0, class/graphics/fb0 and statfs (SYSFS_MAGIC 0x62656572, read-only) verified");
    } else {
        crate::log_fail!(
            "Sysfs",
            "SelfTest",
            "ostype={} cpu={} lo={} listing={} stat={} missing={} eth0={} fb0={} statfs={}",
            ostype_ok, cpu_ok, lo_ok, listing_ok, stat_ok, missing_ok, eth0_ok, fb0_ok, statfs_ok
        );
    }
}