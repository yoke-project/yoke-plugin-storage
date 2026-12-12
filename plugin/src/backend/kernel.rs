//! What the kernel says in its own files: the mount table, the swaps, the I/O counters, a filesystem's
//! space, a drive's temperature, what a device-mapper device is. Read when asked, never watched.

use std::path::Path;

use super::{DiskStat, Kind, MountEntry, Space};

/// Decodes the `\040` escapes the kernel writes in its mount table and its swaps.
pub fn unescape_octal(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push(((b[i + 1] - b'0') << 6) | ((b[i + 2] - b'0') << 3) | (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Filesystems that are not on a block device, whatever their source says.
const PSEUDO: &[&str] = &[
    "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "cgroup", "cgroup2", "securityfs", "debugfs", "tracefs",
    "configfs", "fusectl", "mqueue", "hugetlbfs", "pstore", "bpf", "autofs", "binfmt_misc", "efivarfs", "ramfs",
    "overlay", "nsfs", "rpc_pipefs", "selinuxfs",
];

/// `/proc/self/mountinfo`; a line that does not read is left out.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = vec![];
    for line in text.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        let Some(sep) = parts.iter().position(|p| *p == "-") else { continue };
        if sep < 6 || parts.len() < sep + 3 {
            continue;
        }
        let fstype = parts[sep + 1].to_string();
        let source = unescape_octal(parts[sep + 2]);
        let pseudo = !source.starts_with("/dev/") || PSEUDO.contains(&fstype.as_str()) || fstype.starts_with("fuse");
        let per_mount = parts[5];
        let super_options = parts.get(sep + 3).copied().unwrap_or("");
        out.push(MountEntry {
            source,
            mountpoint: unescape_octal(parts[4]),
            fstype,
            options: format!("{per_mount},{super_options}").trim_end_matches(',').to_string(),
            root: unescape_octal(parts[3]),
            read_only: per_mount.split(',').next() == Some("ro"),
            pseudo,
        });
    }
    out
}

/// `/proc/diskstats`; a kernel too old for 14 columns gives nothing.
pub fn parse_diskstats(text: &str) -> Vec<DiskStat> {
    let mut out = vec![];
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let n = |i: usize| f[i].parse::<u64>().ok();
        let (Some(reads), Some(sectors_read), Some(writes), Some(sectors_written), Some(in_flight), Some(io_ms)) =
            (n(3), n(5), n(7), n(9), n(11), n(12))
        else {
            continue;
        };
        out.push(DiskStat { name: f[2].to_string(), reads, sectors_read, writes, sectors_written, in_flight, io_ms, disk: false });
    }
    out
}

/// The devices `/proc/swaps` lists.
pub fn parse_swaps(text: &str) -> Vec<String> {
    text.lines().skip(1).filter_map(|l| l.split_whitespace().next()).map(unescape_octal).collect()
}

/// What a device is, from its kernel name and its device-mapper identity.
pub fn kind_of(name: &str, dm_uuid: Option<&str>) -> Kind {
    if name.starts_with("loop") {
        Kind::Loop
    } else if name.starts_with("sr") {
        Kind::Rom
    } else if name.starts_with("md") {
        Kind::Raid
    } else if name.starts_with("dm-") {
        match dm_uuid {
            Some(u) if u.starts_with("CRYPT-") => Kind::Crypt,
            Some(u) if u.starts_with("LVM-") => Kind::Lvm,
            _ => Kind::Other,
        }
    } else {
        Kind::Disk
    }
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

pub fn read_mounts() -> Option<Vec<MountEntry>> {
    read("/proc/self/mountinfo").map(|t| parse_mountinfo(&t))
}

/// The swaps, each as its kernel name under `/dev`, so that `/dev/mapper/x` is found as `/dev/dm-0`.
pub fn read_swaps() -> Vec<String> {
    let listed = read("/proc/swaps").map(|t| parse_swaps(&t)).unwrap_or_default();
    listed
        .into_iter()
        .map(|s| match std::fs::canonicalize(&s) {
            Ok(real) => real.to_string_lossy().into_owned(),
            Err(_) => s,
        })
        .collect()
}

pub fn read_diskstats() -> Option<Vec<DiskStat>> {
    read("/proc/diskstats").map(|t| disks_named(parse_diskstats(&t), Path::new("/sys")))
}

/// The counters, each told whether it is a disk whole: one with a device of its own under `<sys>/block`.
pub fn disks_named(mut stats: Vec<DiskStat>, sys: &Path) -> Vec<DiskStat> {
    for s in &mut stats {
        s.disk = sys.join("block").join(&s.name).join("device").exists();
    }
    stats
}

/// The device-mapper identity of `dm-N`, which says whether it is an unlocked volume or a logical one.
pub fn dm_uuid(name: &str) -> Option<String> {
    read(format!("/sys/class/block/{name}/dm/uuid")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// A filesystem's space; nothing where it cannot be read.
pub fn space_of(path: &str) -> Option<Space> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: a zeroed statvfs is a valid place for the call to write, and the path ends with its NUL.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let block = s.f_frsize as u64;
    let total = s.f_blocks as u64 * block;
    Some(Space { total, used: total.saturating_sub(s.f_bfree as u64 * block), free: s.f_bavail as u64 * block })
}

/// A drive's temperature in °C from the sensor the kernel exposes for it, an NVMe's or a disk's
/// `drivetemp`.
pub fn hwmon_temperature(name: &str) -> Option<f64> {
    fn first(dir: &Path) -> Option<String> {
        let mut found: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
        found.sort();
        found.iter().find_map(|p| {
            let n = p.file_name()?.to_string_lossy().into_owned();
            if n == "hwmon" {
                first(p)
            } else if n.starts_with("hwmon") {
                read(p.join("temp1_input")).map(|s| s.trim().to_string())
            } else {
                None
            }
        })
    }
    let on_device = first(&Path::new("/sys/class/block").join(name).join("device"));
    let on_controller = || {
        let controller = name.strip_prefix("nvme")?.split('n').next()?;
        first(&Path::new("/sys/class/nvme").join(format!("nvme{controller}")))
    };
    on_device.or_else(on_controller)?.parse::<f64>().ok().map(|m| m / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
67 1 0:32 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p5 rw,compress=zstd:3,subvol=/@
36 67 0:6 / /dev rw,nosuid shared:2 - devtmpfs devtmpfs rw,size=16000484k
120 67 259:1 / /boot rw,relatime shared:60 - vfat /dev/nvme0n1p1 rw,fmask=0022
130 67 8:17 / /run/media/u/My\\040Disk rw,nosuid,nodev,relatime - exfat /dev/sdb1 rw,iocharset=utf8
131 67 7:3 / /snap/core/1 ro,nodev,relatime shared:9 - squashfs /dev/loop3 ro
bogus line
";

    #[test]
    fn the_mount_table_is_read_with_its_escapes() {
        let m = parse_mountinfo(MOUNTINFO);
        assert_eq!(m.len(), 5);
        assert_eq!((m[0].source.as_str(), m[0].root.as_str(), m[0].pseudo), ("/dev/nvme0n1p5", "/@", false));
        assert!(m[1].pseudo);
        assert_eq!(m[3].mountpoint, "/run/media/u/My Disk");
        assert!(m[4].read_only && !m[3].read_only);
    }

    #[test]
    fn the_counters_the_swaps_and_the_kinds() {
        let t = " 259 0 nvme0n1 306761 18085 24587622 172237 1775859 15925 72695218 6666833 0 390747 6906851 26212 0\n 8 0 short 1 2 3\n";
        let s = parse_diskstats(t);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].sectors_read, s[0].sectors_written, s[0].io_ms), (24587622, 72695218, 390747));
        assert_eq!(parse_swaps("Filename Type Size Used Priority\n/dev/zram0 partition 1 0 100\n"), ["/dev/zram0"]);
        assert_eq!(kind_of("dm-0", Some("CRYPT-LUKS2-abc")), Kind::Crypt);
        assert_eq!(kind_of("dm-1", Some("LVM-xyz")), Kind::Lvm);
        assert_eq!(kind_of("loop3", None), Kind::Loop);
        assert_eq!(kind_of("sda", None), Kind::Disk);
    }

    #[test]
    fn the_space_of_the_root_is_read() {
        let s = space_of("/").unwrap();
        assert!(s.total > 0 && s.used <= s.total);
        assert!(space_of("/not/a/path/at/all").is_none());
    }
}
