//! Network device selection shared by the IP stack and socket syscalls.
use super::{e1000, rtl8139, rtl8168, virtio_net};
pub use e1000::{Error, NetworkInfo};
fn virtio() -> bool {
    virtio_net::present()
}
fn realtek() -> bool {
    rtl8139::present()
}
pub fn info() -> Result<NetworkInfo, Error> {
    if virtio() {
        virtio_net::info()
    } else if realtek() {
        rtl8139::info()
    } else if rtl8168::present() {
        rtl8168::info()
    } else {
        e1000::info()
    }
}
pub fn transmit(frame: &[u8]) -> Result<(), Error> {
    if virtio() {
        virtio_net::transmit(frame)
    } else if realtek() {
        rtl8139::transmit(frame)
    } else if rtl8168::present() {
        rtl8168::transmit(frame)
    } else {
        e1000::transmit(frame)
    }
}
pub fn receive(frame: &mut [u8]) -> Result<Option<usize>, Error> {
    if virtio() {
        virtio_net::receive(frame)
    } else if realtek() {
        rtl8139::receive(frame)
    } else if rtl8168::present() {
        rtl8168::receive(frame)
    } else {
        e1000::receive(frame)
    }
}
