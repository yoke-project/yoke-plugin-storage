//! A host with no UDisks2: the picture the kernel holds, read-only.
//!
//! - **The devices** from `/sys/block`: each disk and its partitions, with their size, whether they are
//!   removable or read-only, and the model and serial where sysfs has them. `/proc/partitions` names them
//!   where `/sys/block` cannot be read. They are read again at the kernel's uevent, taken from its netlink
//!   socket whether udev, BusyBox's mdev or nothing manages `/dev`.
//! - **The mounts** from `/proc/self/mountinfo`, read again when `poll` says it changed. A partition's
//!   filesystem, label and UUID come from where it is mounted or from udev's database
//!   (`/run/udev/data/b<major>:<minor>`, a file); elsewhere they are absent. No superblock is read and no
//!   program is run.
//! - **The health the kernel tells, and no more**: a device's `state`, an eMMC's `life_time` and
//!   `pre_eol_info`, a degraded software RAID from `/proc/mdstat`, a temperature where hwmon has one.
//!   SMART is declared absent. A drive is said to be failing only on what is known: an eMMC whose end of
//!   life is urgent, or whose estimated life is used up.
//! - **Read-only.** Every command answers `unsupported`: acting on a disk is UDisks2's.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::broadcast;

use super::kernel::{disks_named, dm_uuid, hwmon_temperature, kind_of, parse_diskstats, parse_mountinfo, parse_swaps};
use super::{
    BlockDevice, DiskStat, Drive, FormatRequest, Health, Kind, MountEntry, PartitionRequest, Permission, Secret, Snapshot,
    Space, StorageBackend, StorageError,
};

/// Where the kernel's files are: the host's, or a tree of a test's.
#[derive(Debug, Clone)]
pub struct Roots {
    pub sys: PathBuf,
    pub proc: PathBuf,
    pub udev: PathBuf,
}

impl Default for Roots {
    fn default() -> Self {
        Roots { sys: "/sys".into(), proc: "/proc".into(), udev: "/run/udev/data".into() }
    }
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn number(p: impl AsRef<Path>) -> Option<u64> {
    read(p)?.parse().ok()
}

/// udev's database for one device: its `E:` properties.
pub fn udev_properties(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.strip_prefix("E:"))
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `/proc/mdstat`: each array and, where it misses a member, its status, as `[2/1] [U_]`.
pub fn parse_mdstat(text: &str) -> Vec<(String, Vec<String>, Option<String>)> {
    let mut out = vec![];
    let lines: Vec<&str> = text.lines().collect();
    for (i, l) in lines.iter().enumerate() {
        let Some((name, rest)) = l.split_once(" : ") else { continue };
        if !name.starts_with("md") {
            continue;
        }
        let members: Vec<String> =
            rest.split_whitespace().filter_map(|w| w.split_once('[').map(|(d, _)| d.to_string())).filter(|d| !d.is_empty()).collect();
        let status = lines.get(i + 1).and_then(|n| {
            let s = n.rsplit_once('[').map(|(_, s)| s.trim_end_matches(']'))?;
            let counts = n.split_whitespace().find(|w| w.starts_with('[') && w.contains('/'))?;
            s.contains('_').then(|| format!("{counts} [{s}]"))
        });
        out.push((name.trim().to_string(), members, status));
    }
    out
}

/// An eMMC's wear: `life_time` is two estimates in tenths of its life used, `0x0B` past it; `pre_eol_info`
/// is `0x01` normal, `0x02` warning, `0x03` urgent.
pub fn emmc_wear(life_time: Option<&str>, pre_eol: Option<&str>) -> (Option<Vec<u8>>, Option<String>, bool) {
    let hex = |s: &str| u8::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let life: Option<Vec<u8>> = life_time.map(|l| l.split_whitespace().filter_map(hex).collect()).filter(|v: &Vec<u8>| !v.is_empty());
    let eol = pre_eol.and_then(hex).map(|n| match n {
        1 => "normal".to_string(),
        2 => "warning".to_string(),
        3 => "urgent".to_string(),
        n => format!("unknown ({n:#04x})"),
    });
    let failing = eol.as_deref() == Some("urgent") || life.as_ref().is_some_and(|l| l.iter().any(|v| *v >= 0x0B));
    (life, eol, failing)
}

/// What the kernel says a disk is, on which bus.
fn bus_of(device_link: &Path) -> Option<String> {
    let real = std::fs::canonicalize(device_link).ok()?.to_string_lossy().into_owned();
    Some(
        if real.contains("/usb") {
            "usb"
        } else if real.contains("/mmc") {
            "sdio"
        } else if real.contains("/nvme") {
            "nvme"
        } else if real.contains("/virtio") {
            "virtio"
        } else if real.contains("/ata") {
            "ata"
        } else {
            return None;
        }
        .into(),
    )
}

pub struct Kernel {
    roots: Roots,
    changed: broadcast::Sender<()>,
}

impl Kernel {
    /// The host's kernel, followed by its uevents and by `poll` on the mount table.
    pub fn connect() -> Result<std::sync::Arc<Kernel>, StorageError> {
        let k = Kernel::at(Roots::default())?;
        k.follow();
        Ok(k)
    }

    /// A tree of the kernel's files, read when asked and never followed.
    pub fn at(roots: Roots) -> Result<std::sync::Arc<Kernel>, StorageError> {
        if !roots.sys.join("block").is_dir() && read(roots.proc.join("partitions")).is_none() {
            return Err(StorageError::Unavailable(format!(
                "neither {}/block nor {}/partitions can be read",
                roots.sys.display(),
                roots.proc.display()
            )));
        }
        Ok(std::sync::Arc::new(Kernel { roots, changed: broadcast::channel(16).0 }))
    }

    fn follow(&self) {
        let tx = self.changed.clone();
        match uevents() {
            Ok(fd) => {
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; 8192];
                    loop {
                        // SAFETY: recv into a buffer of ours, on a socket we own.
                        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                        if n < 0 {
                            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            eprintln!("storage: the kernel's uevents can no longer be read");
                            return;
                        }
                        if buf[..n as usize].split(|b| *b == 0).any(|f| f == b"SUBSYSTEM=block") {
                            let _ = tx.send(());
                        }
                    }
                });
            }
            Err(e) => eprintln!("storage: the kernel's uevents cannot be read: {e}"),
        }
        for file in ["self/mountinfo", "mdstat"] {
            let path = self.roots.proc.join(file);
            let tx = self.changed.clone();
            let Ok(f) = std::fs::File::open(&path) else { continue };
            std::thread::spawn(move || {
                use std::io::{Read, Seek};
                let mut f = f;
                let mut sink = Vec::new();
                loop {
                    // The kernel says a change by POLLPRI and POLLERR; the file is read to its end to arm it.
                    sink.clear();
                    let _ = f.rewind().and_then(|_| f.read_to_end(&mut sink));
                    let mut p = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
                    // SAFETY: poll on one descriptor of ours.
                    let r = unsafe { libc::poll(&mut p, 1, -1) };
                    if r < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        return;
                    }
                    if r > 0 && p.revents & (libc::POLLPRI | libc::POLLERR) != 0 {
                        let _ = tx.send(());
                    }
                }
            });
        }
    }

    fn block(&self) -> PathBuf {
        self.roots.sys.join("block")
    }

    /// The names of the whole disks, from `/sys/block`, else from `/proc/partitions`.
    fn disks(&self) -> Vec<String> {
        let mut names: Vec<String> = match std::fs::read_dir(self.block()) {
            Ok(dir) => dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
            Err(_) => read(self.roots.proc.join("partitions"))
                .unwrap_or_default()
                .lines()
                .skip(1)
                .filter_map(|l| l.split_whitespace().nth(3).map(str::to_string))
                .collect(),
        };
        names.retain(|n| !n.starts_with("ram"));
        names.sort();
        names
    }

    fn udev(&self, dev: &str) -> HashMap<String, String> {
        read(self.roots.udev.join(format!("b{dev}"))).map(|t| udev_properties(&t)).unwrap_or_default()
    }

    fn mdstat(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        read(self.roots.proc.join("mdstat")).map(|t| parse_mdstat(&t)).unwrap_or_default()
    }

    /// The mount table's devices, by `major:minor` and by their node: where each is mounted, and as what.
    /// A btrfs filesystem's mounts name an anonymous `0:N`, so its node is looked at too.
    fn mounted(&self) -> HashMap<String, (Vec<String>, String)> {
        let mut out: HashMap<String, (Vec<String>, String)> = HashMap::new();
        for l in read(self.roots.proc.join("self/mountinfo")).unwrap_or_default().lines() {
            let Some(dev) = l.split(' ').nth(2) else { continue };
            let Some(m) = parse_mountinfo(l).into_iter().next() else { continue };
            for key in [dev.to_string(), m.source.clone()] {
                let e = out.entry(key).or_insert_with(|| (vec![], m.fstype.clone()));
                if !e.0.contains(&m.mountpoint) {
                    e.0.push(m.mountpoint.clone());
                }
            }
        }
        out
    }

    fn drive(&self, name: &str, dir: &Path) -> Drive {
        let dev = dir.join("device");
        let props = read(dir.join("dev")).map(|d| self.udev(&d)).unwrap_or_default();
        let model = read(dev.join("model")).or_else(|| read(dev.join("name"))).or_else(|| props.get("ID_MODEL").cloned()).unwrap_or_default();
        let vendor = read(dev.join("vendor")).or_else(|| props.get("ID_VENDOR").cloned()).unwrap_or_default();
        let serial = read(dev.join("serial")).or_else(|| props.get("ID_SERIAL_SHORT").cloned());
        let removable = number(dir.join("removable")) == Some(1);
        let size = number(dir.join("size")).unwrap_or(0) * 512;
        let media = match read(dev.join("type")).as_deref() {
            Some("SD") => Some("flash_sd".to_string()),
            Some("MMC") => Some("flash_mmc".to_string()),
            _ => None,
        };
        let (_, _, failing) = emmc_wear(read(dev.join("life_time")).as_deref(), read(dev.join("pre_eol_info")).as_deref());
        let wear_known = dev.join("life_time").exists() || dev.join("pre_eol_info").exists();
        let id = [vendor.as_str(), model.as_str(), serial.as_deref().unwrap_or("")]
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.replace(' ', "_"))
            .collect::<Vec<_>>()
            .join("_");
        Drive {
            id: if id.is_empty() { name.to_string() } else { format!("{id}-{name}") },
            vendor,
            model,
            serial,
            size,
            rotational: number(dir.join("queue/rotational")).map(|r| r == 1),
            removable,
            media_available: size > 0,
            media,
            bus: bus_of(&dev),
            ejectable: false,
            can_power_off: false,
            device: Some(format!("/dev/{name}")),
            failing: wear_known.then_some(failing),
        }
    }

    fn device(&self, name: &str, dir: &Path, kind: Kind, parent: Option<&str>, drive: Option<&str>, mounted: &HashMap<String, (Vec<String>, String)>) -> BlockDevice {
        let mut d = BlockDevice::new(&format!("/dev/{name}"), kind);
        d.size = number(dir.join("size")).unwrap_or(0) * 512;
        d.read_only = number(dir.join("ro")) == Some(1);
        d.parent = parent.map(|p| format!("/dev/{p}"));
        d.drive = drive.map(str::to_string);
        let props = read(dir.join("dev")).map(|n| self.udev(&n)).unwrap_or_default();
        let by_number = read(dir.join("dev")).and_then(|n| mounted.get(&n));
        if let Some((places, fstype)) = by_number.or_else(|| mounted.get(&d.path)) {
            d.mountpoints = places.clone();
            d.fstype = Some(fstype.clone());
        }
        d.fstype = d.fstype.or_else(|| props.get("ID_FS_TYPE").cloned());
        d.label = props.get("ID_FS_LABEL").cloned();
        d.uuid = props.get("ID_FS_UUID").cloned();
        d.usage = props.get("ID_FS_USAGE").cloned().or_else(|| d.fstype.as_ref().map(|_| "filesystem".to_string()));
        d.partition_table = props.get("ID_PART_TABLE_TYPE").cloned();
        d.partition_type = props.get("ID_PART_ENTRY_TYPE").cloned();
        d.backing_file = read(dir.join("loop/backing_file"));
        d
    }
}

/// The kernel's uevent socket: every uevent, as the kernel sends it.
fn uevents() -> std::io::Result<OwnedFd> {
    // SAFETY: a socket of our own, bound once to the kernel's multicast group.
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = 1;
        if libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_nl).cast(), std::mem::size_of::<libc::sockaddr_nl>() as u32) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }
}

fn read_only() -> StorageError {
    StorageError::Unsupported(
        "the kernel backend only reads: mounting, formatting and partitioning are UDisks2's, which this host does not run".into(),
    )
}

#[async_trait]
impl StorageBackend for Kernel {
    fn name(&self) -> &'static str {
        "kernel"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn snapshot(&self) -> Result<Snapshot, StorageError> {
        let mounted = self.mounted();
        let mut snap = Snapshot::default();
        for name in self.disks() {
            let dir = self.block().join(&name);
            let virtual_ = ["loop", "dm-", "md", "zram", "nbd"].iter().any(|p| name.starts_with(p));
            let drive = (!virtual_ && dir.join("device").exists()).then(|| self.drive(&name, &dir));
            let kind = kind_of(&name, dm_uuid(&name).as_deref());
            // A device-mapper or RAID device sits on its first slave.
            let parent = std::fs::read_dir(dir.join("slaves")).ok().and_then(|d| d.flatten().next()).map(|e| e.file_name().to_string_lossy().into_owned());
            let mut disk = self.device(&name, &dir, kind, parent.as_deref(), drive.as_ref().map(|d| d.id.as_str()), &mounted);
            disk.removable = number(dir.join("removable")) == Some(1);
            disk.hint_system = !disk.removable;
            if kind == Kind::Loop && disk.size == 0 {
                continue;
            }
            let mut parts = vec![];
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.join("partition").is_file() {
                        let pname = e.file_name().to_string_lossy().into_owned();
                        let mut part = self.device(&pname, &p, Kind::Partition, Some(&name), drive.as_ref().map(|d| d.id.as_str()), &mounted);
                        part.removable = disk.removable;
                        part.hint_system = disk.hint_system;
                        part.read_only |= disk.read_only;
                        parts.push(part);
                    }
                }
            }
            parts.sort_by(|a, b| a.path.cmp(&b.path));
            snap.devices.push(disk);
            snap.devices.extend(parts);
            snap.drives.extend(drive);
        }
        Ok(snap)
    }

    async fn health(&self, drive: &str) -> Result<Health, StorageError> {
        let snap = self.snapshot().await?;
        let d = snap.drive(drive).ok_or_else(|| StorageError::NotFound(format!("no drive {drive}")))?;
        let name = d.device.as_deref().and_then(|p| p.strip_prefix("/dev/")).unwrap_or("").to_string();
        let dev = self.block().join(&name).join("device");
        let (life_time, pre_eol, failing) = emmc_wear(read(dev.join("life_time")).as_deref(), read(dev.join("pre_eol_info")).as_deref());
        let raid: Vec<String> = self
            .mdstat()
            .into_iter()
            .filter(|(_, members, status)| status.is_some() && members.iter().any(|m| m.starts_with(&name)))
            .map(|(md, _, status)| format!("{md} is degraded: {}", status.unwrap_or_default()))
            .collect();
        let state = read(dev.join("state"));
        let temperature_c = if self.roots.sys == Path::new("/sys") { hwmon_temperature(&name) } else { None };
        let known = life_time.is_some() || pre_eol.is_some() || state.is_some() || !raid.is_empty() || temperature_c.is_some();
        Ok(Health {
            drive: drive.into(),
            available: known,
            reason: "SMART is not read without UDisks2: only what the kernel tells is given".into(),
            source: "kernel".into(),
            passed: failing.then_some(false),
            temperature_c,
            power_on_hours: None,
            bad_sectors: None,
            state,
            life_time,
            pre_eol,
            raid: (!raid.is_empty()).then(|| raid.join("; ")),
        })
    }

    async fn permissions(&self) -> Result<Vec<Permission>, StorageError> {
        Ok(vec![
            Permission { action: "read the devices, the mounts, the space and the I/O from the kernel".into(), result: "yes".into() },
            Permission { action: "mount, unmount, unlock, lock, eject, power off, format, partition: UDisks2's, not run here".into(), result: "no".into() },
        ])
    }

    fn mounts(&self) -> Result<Vec<MountEntry>, StorageError> {
        read(self.roots.proc.join("self/mountinfo"))
            .map(|t| parse_mountinfo(&t))
            .ok_or_else(|| StorageError::Unavailable("the mount table cannot be read".into()))
    }

    fn swaps(&self) -> Vec<String> {
        read(self.roots.proc.join("swaps")).map(|t| parse_swaps(&t)).unwrap_or_default()
    }

    fn diskstats(&self) -> Result<Vec<DiskStat>, StorageError> {
        read(self.roots.proc.join("diskstats"))
            .map(|t| disks_named(parse_diskstats(&t), &self.roots.sys))
            .ok_or_else(|| StorageError::Unavailable("the I/O counters cannot be read".into()))
    }

    fn space(&self, mountpoint: &str) -> Option<Space> {
        super::kernel::space_of(mountpoint)
    }

    async fn mount(&self, _: &str, _: Option<&str>) -> Result<String, StorageError> {
        Err(read_only())
    }
    async fn unmount(&self, _: &str) -> Result<(), StorageError> {
        Err(read_only())
    }
    async fn unlock(&self, _: &str, _: &Secret) -> Result<String, StorageError> {
        Err(read_only())
    }
    async fn lock(&self, _: &str) -> Result<(), StorageError> {
        Err(read_only())
    }
    async fn eject(&self, _: &str) -> Result<(), StorageError> {
        Err(read_only())
    }
    async fn power_off(&self, _: &str) -> Result<(), StorageError> {
        Err(read_only())
    }
    async fn format(&self, _: &FormatRequest) -> Result<(), StorageError> {
        Err(read_only())
    }
    async fn create_partition(&self, _: &PartitionRequest) -> Result<String, StorageError> {
        Err(read_only())
    }

    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// An eMMC with two partitions, one mounted; a USB stick known to udev; an array missing a member.
    fn tree() -> (tempfile::TempDir, Roots) {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        put(r, "sys/block/mmcblk0/size", "30535680\n");
        put(r, "sys/block/mmcblk0/removable", "0\n");
        put(r, "sys/block/mmcblk0/ro", "0\n");
        put(r, "sys/block/mmcblk0/dev", "179:0\n");
        put(r, "sys/block/mmcblk0/device/name", "DG4016\n");
        put(r, "sys/block/mmcblk0/device/serial", "0x1a2b3c4d\n");
        put(r, "sys/block/mmcblk0/device/type", "MMC\n");
        put(r, "sys/block/mmcblk0/device/life_time", "0x02 0x0b\n");
        put(r, "sys/block/mmcblk0/device/pre_eol_info", "0x01\n");
        for (n, dev, size) in [("mmcblk0p1", "179:1", "131072"), ("mmcblk0p2", "179:2", "30000000")] {
            put(r, &format!("sys/block/mmcblk0/{n}/partition"), "1\n");
            put(r, &format!("sys/block/mmcblk0/{n}/size"), size);
            put(r, &format!("sys/block/mmcblk0/{n}/dev"), dev);
        }
        put(r, "sys/block/sda/size", "62521344\n");
        put(r, "sys/block/sda/removable", "1\n");
        put(r, "sys/block/sda/dev", "8:0\n");
        put(r, "sys/block/sda/device/vendor", "SanDisk\n");
        put(r, "sys/block/sda/device/model", "Ultra\n");
        put(r, "sys/block/sda/device/state", "running\n");
        put(r, "sys/block/sda/sda1/partition", "1\n");
        put(r, "sys/block/sda/sda1/size", "62519296\n");
        put(r, "sys/block/sda/sda1/dev", "8:1\n");
        put(r, "sys/block/loop0/size", "0\n");
        put(r, "run/udev/data/b8:1", "S:disk/by-label/BACKUP\nE:ID_FS_TYPE=exfat\nE:ID_FS_LABEL=BACKUP\nE:ID_FS_UUID=1234-ABCD\nE:ID_FS_USAGE=filesystem\n");
        put(r, "proc/self/mountinfo", "22 1 179:2 / / rw,relatime - ext4 /dev/mmcblk0p2 rw\n23 22 0:5 / /proc rw - proc proc rw\n");
        put(r, "proc/partitions", "major minor  #blocks  name\n\n 179 0 15267840 mmcblk0\n");
        put(r, "proc/mdstat", "Personalities : [raid1]\nmd0 : active raid1 sda1[1] mmcblk0p1[0]\n      65472 blocks [2/1] [U_]\n\nunused devices: <none>\n");
        put(r, "proc/diskstats", " 179 0 mmcblk0 10 0 80 5 20 0 160 9 0 14 14 0 0\n 179 2 mmcblk0p2 10 0 80 5 20 0 160 9 0 14 14 0 0\n");
        let roots = Roots { sys: r.join("sys"), proc: r.join("proc"), udev: r.join("run/udev/data") };
        (t, roots)
    }

    #[tokio::test]
    async fn the_devices_are_the_kernels_with_what_udev_and_the_mounts_add() {
        let (_t, roots) = tree();
        let k = Kernel::at(roots).unwrap();
        let s = k.snapshot().await.unwrap();
        assert_eq!(s.drives.len(), 2, "loop devices are no drives, and an empty one is left out");
        let emmc = s.drives.iter().find(|d| d.device.as_deref() == Some("/dev/mmcblk0")).unwrap();
        assert_eq!((emmc.model.as_str(), emmc.serial.as_deref(), emmc.media.as_deref()), ("DG4016", Some("0x1a2b3c4d"), Some("flash_mmc")));
        assert_eq!(emmc.failing, Some(true), "one estimate of its life is used up");
        assert_eq!(emmc.size, 30535680 * 512);
        let stick = s.drives.iter().find(|d| d.vendor == "SanDisk").unwrap();
        assert_eq!((stick.removable, stick.failing), (true, None));
        let root = s.device("/dev/mmcblk0p2").unwrap();
        assert_eq!((root.mountpoints.clone(), root.fstype.as_deref(), root.parent.as_deref()), (vec!["/".to_string()], Some("ext4"), Some("/dev/mmcblk0")));
        assert!(root.hint_system);
        let backup = s.device("/dev/sda1").unwrap();
        assert_eq!((backup.fstype.as_deref(), backup.label.as_deref(), backup.uuid.as_deref()), (Some("exfat"), Some("BACKUP"), Some("1234-ABCD")));
        assert!(backup.mountpoints.is_empty() && backup.removable && !backup.hint_system);
        let p1 = s.device("/dev/mmcblk0p1").unwrap();
        assert_eq!((p1.fstype.clone(), p1.label.clone()), (None, None), "neither mounted nor known to udev: absent, never guessed");
        assert!(s.device("/dev/loop0").is_none());
    }

    #[tokio::test]
    async fn the_health_is_what_the_kernel_tells_and_smart_is_absent() {
        let (_t, roots) = tree();
        let k = Kernel::at(roots).unwrap();
        let s = k.snapshot().await.unwrap();
        let emmc = s.drives.iter().find(|d| d.model == "DG4016").unwrap();
        let h = k.health(&emmc.id).await.unwrap();
        assert_eq!((h.life_time.clone(), h.pre_eol.as_deref(), h.passed), (Some(vec![2, 11]), Some("normal"), Some(false)));
        assert_eq!(h.raid.as_deref(), Some("md0 is degraded: [2/1] [U_]"));
        assert!(h.reason.contains("SMART"));
        assert_eq!((h.power_on_hours, h.bad_sectors), (None, None));
        let stick = s.drives.iter().find(|d| d.vendor == "SanDisk").unwrap();
        let h = k.health(&stick.id).await.unwrap();
        assert_eq!((h.state.as_deref(), h.passed, h.life_time.clone()), (Some("running"), None, None));
        assert!(matches!(k.health("nope").await, Err(StorageError::NotFound(_))));
    }

    #[tokio::test]
    async fn every_command_is_unsupported_and_the_readings_are_read() {
        let (_t, roots) = tree();
        let k = Kernel::at(roots).unwrap();
        assert!(matches!(k.mount("/dev/sda1", None).await, Err(StorageError::Unsupported(_))));
        assert!(matches!(k.format(&FormatRequest { device: "/dev/sda1".into(), fstype: "ext4".into(), label: None }).await, Err(StorageError::Unsupported(_))));
        let stats = k.diskstats().unwrap();
        assert_eq!((stats[0].name.as_str(), stats[0].disk), ("mmcblk0", true));
        assert_eq!((stats[1].name.as_str(), stats[1].disk), ("mmcblk0p2", false), "a partition is no disk whole");
        assert_eq!(k.mounts().unwrap().iter().filter(|m| !m.pseudo).count(), 1);
        assert!(k.read_only());
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(Kernel::at(Roots { sys: empty.path().into(), proc: empty.path().into(), udev: empty.path().into() }), Err(StorageError::Unavailable(_))));
    }

    #[test]
    fn wear_and_arrays_are_read() {
        assert_eq!(emmc_wear(Some("0x01 0x01"), Some("0x03")), (Some(vec![1, 1]), Some("urgent".into()), true));
        assert_eq!(emmc_wear(Some("0x01 0x02"), Some("0x02")), (Some(vec![1, 2]), Some("warning".into()), false));
        assert_eq!(emmc_wear(None, None), (None, None, false));
        let md = parse_mdstat("md1 : active raid1 sdb1[1] sda1[0]\n      100 blocks [2/2] [UU]\n");
        assert_eq!(md, [("md1".to_string(), vec!["sdb1".to_string(), "sda1".to_string()], None)]);
    }

    #[test]
    fn the_hosts_own_kernel_is_read() {
        let Ok(k) = Kernel::at(Roots::default()) else { return };
        let s = tokio::runtime::Runtime::new().unwrap().block_on(k.snapshot()).unwrap();
        assert!(s.devices.iter().any(|d| d.mountpoints.iter().any(|m| m == "/")) || s.devices.is_empty());
    }
}
