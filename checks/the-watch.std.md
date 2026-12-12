# The watch

| | |
| --- | --- |
| **Feature** | this Plugin against what Yoke last published |
| **Planning item** | yoke-project/yoke-plugin-storage#1 |

## yoke-plugin-storage:the-watch.01 — built and taken by the newest release of Yoke, the Plugin runs under its Core and answers its devices

| Field | Value |
| --- | --- |
| **Cites** | specs/95.40 |
| **Level** | L3 |
| **Method** | check |
| **Not applicable in** | — |
| **Label** | blocking |
| **Precondition** | the newest published programs of Yoke; UDisks2 or not |
| **Action** | build the Plugin, take it into `try/`, run it, grant `storage.devices` and ask it |
| **Expected** | the instance comes up; the question is answered with a sequence, by UDisks2 where it runs and by the kernel where it does not; no disk of the runner is changed |

## yoke-plugin-storage:the-watch.02 — with `--backend kernel`, the Plugin reads the runner's devices and mounts from the kernel and plans no change

| Field | Value |
| --- | --- |
| **Cites** | specs/95.40 |
| **Level** | L3 |
| **Method** | check |
| **Not applicable in** | — |
| **Label** | blocking |
| **Precondition** | the newest published programs of Yoke; the Plugin as `.01` took it |
| **Action** | run it with `--backend kernel`; grant `storage.devices`, `storage.mounts` and `storage.plan`; ask the devices, the mounts, and the plan of a format |
| **Expected** | the record names the `kernel` backend and holds a disk; the mounts hold the root; the format's plan is failed as `unsupported`; no disk of the runner is changed |

## yoke-plugin-storage:the-watch.03 — with a history asked for, the Plugin answers its disks' recent I/O, a disk whole and never a partition

| Field | Value |
| --- | --- |
| **Cites** | specs/95.40 |
| **Level** | L3 |
| **Method** | check |
| **Not applicable in** | — |
| **Label** | blocking |
| **Precondition** | the instance of `.02`, running, its unit given `--history-seconds 3600 --history-step-ms 1000` beside `--backend kernel` |
| **Action** | grant `storage.history`, restart the unit, let it read for a few seconds, and ask the history |
| **Expected** | the answer states `stream` `storage.io`, a sequence above zero and `step_ms` 1000, and holds a disk's `<disk>.read_bps`; no series is a partition's |
