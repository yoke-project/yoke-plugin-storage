# storage

A Yoke Plugin that reads and drives the host's storage through UDisks2: the drives and every block
device on them, the mounts, the free space, the I/O, a drive's health — and mounting, unlocking,
ejecting, powering off, formatting and partitioning, each planned and guarded. On a host with no UDisks2
it reads the same picture from the kernel, and changes nothing.

| | |
| --- | --- |
| questions | `storage.devices` (every drive and block device, with its sequence), `storage.mounts` `{all?}`, `storage.usage` and `storage.io` (the last reading, with its sequence), `storage.health` `{drive?}`, `storage.permissions`, `storage.plan` `{action, device, …}` |
| commands | `storage.mount` `{device, options?}`, `storage.unmount`, `storage.lock`, `storage.eject`, `storage.power-off` `{device}`, `storage.unlock` `{device, passphrase}`, `storage.format` `{device, fstype, label?, plan, confirm}`, `storage.partition.create` `{device, offset?, size?, type?, name?, plan, confirm}` |
| streams | `storage.devices`: every drive and device, whole, at every change UDisks2 signals; `storage.usage`: the free space of every filesystem mounted from a block device, read while it flows; `storage.io`: every device's reads, writes and busy time, read while it flows |
| occurrences | `storage.drive.added`, `storage.mounted`, `storage.unmounted` (10), `storage.drive.removed` (10, or 30 when something on it was still mounted), `storage.space.low` (50), `storage.drive.failing` (70), `storage.job.finished` when a command acknowledged as still running ends |

Every payload is JSON and states `schema`. Every occurrence carries its facts as JSON in its detail —
`line`, and the drive, the device, the mount point, the space — which is what an interface client
receives.

**An interface that attaches late** subscribes to `storage.devices`, then asks it, and drops what the
stream brings at or below the sequence it was answered with. The same holds of `storage.usage` and
`storage.io`, whose readings are counted from the unit's start; asked while its stream does not flow,
each reads at once.

**Nothing is read on a clock where the host can tell**: the devices are read again when UDisks2 signals
a change. The free space and the I/O are readings by nature, taken at the interval the application sets
and only while their stream flows, or when asked. A filesystem is reported low when a reading finds it
below the threshold, once, until a reading finds it above it again; one mounted read-only is never.

## Changes, and what guards them

Reading is never limited. Every change is a command, planned from a fresh reading before it is carried
out:

- **the system's own devices are never changed**: whatever holds `/`, `/boot`, `/usr`, `/var`, `/home`
  and the like, the EFI system partition, a swap, and anything they sit on or that sits on them;
- **the application decides which others may be**, with `--allow <pattern>` and `--protect <pattern>`
  among the unit's arguments, matched against a device's node, `*` matching any run of characters. A
  change is refused when the device, or a device on it the change reaches, is protected; and, where the
  application allows some, when the device is not among them. A fixed disk is formatted or partitioned
  only where the application names it with `--allow`;
- **a format and a partition destroy what is there**, so they are carried out only as planned: ask
  `storage.plan` with the same fields and `"action": "format"` or `"create_partition"`, show the person
  its `text`, and send the command with the plan's `digest` as `plan` and the device's node as
  `confirm`. A plan that changed since — another device mounted, another filesystem asked — refuses it;
- **polkit still decides** what the account may do with UDisks2, apart from what the operator granted:
  `storage.permissions` says it. A unit has no one to authenticate, so what polkit allows only after
  authenticating (`auth`) is refused.

A command still running after 25 s — a format takes its time — is acknowledged as accepted, and
`storage.job.finished` says how it ended.

**A passphrase is handed to UDisks2 and written nowhere**: no log line, acknowledgement or failure's
message carries it, and a payload that does not parse is described by where it fails, not by what it
holds.

The application sets among the unit's arguments `--allow` and `--protect`, as many times as needed,
`--io-interval-ms` (2000), `--usage-interval-ms` (10000) and `--space-low-percent` (10; 0 for never).

`--backend udisks2|kernel` names the backend; unnamed, it is UDisks2 where it answers and the kernel
where it does not.

## A host with no UDisks2

The `kernel` backend reads what the kernel holds, behind the same contract, and changes nothing. The
record of `storage.devices` and the answer of `storage.permissions` name the `backend`, and so does the
unit's health.

- **The devices** come from `/sys/block`, or from `/proc/partitions` where it cannot be read: each disk
  and its partitions, their size, removable and read-only, and the model and serial where sysfs has
  them. They are read again at the kernel's uevent, from its netlink socket, whether udev, BusyBox's
  mdev or nothing manages `/dev`.
- **The mounts** come from `/proc/self/mountinfo`, read again when `poll` says it changed; the space and
  the I/O are read as with UDisks2. A partition's filesystem, label and UUID are given where it is
  mounted or where udev's database holds them (`/run/udev/data`). Elsewhere they are absent: no
  superblock is read and no program is run.
- **The health is what the kernel tells.** `storage.health` gives a device's `state`, an eMMC's
  `life_time` (two estimates, in tenths of its life, `11` past it) and `pre_eol` (`normal`, `warning`,
  `urgent`), a software RAID array it is in that misses a member (`raid`), and a temperature where hwmon
  has one. SMART is not read: `passed` is absent, never guessed. `storage.drive.failing` is reported
  only on what is known: an eMMC whose end of life is urgent, or whose estimated life is used up.
- **Every command, and `storage.plan`, answer `unsupported`.** Mounting, formatting and partitioning are
  UDisks2's, with its guards. An image that must act on its disks carries UDisks2, which meta-oe
  provides.

This is the pool's rule for a host without the service a Plugin acts through: the Plugin reads what the
kernel holds, says which backend it uses, and acts on nothing by its own hands. Where neither UDisks2
nor the kernel's files can be read, every question and command is failed as `unavailable`.

Take it into an application with `yoke-compose add plugin https://github.com/yoke-project/yoke-plugin-storage@<tag>`.
Build it with `yoke-compose build`, and try it from `try/`.

Licensed under the Apache License 2.0.
