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
| **Expected** | the instance comes up; the question is answered with a sequence where UDisks2 runs, and failed as `unavailable` where none does; no disk of the runner is changed |
