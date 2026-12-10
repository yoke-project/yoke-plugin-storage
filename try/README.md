# Trying storage

This directory is an application project that uses the Plugin in `..`: `yoke-compose init` made it and
`add plugin .. --yes` took the Plugin into it. Nothing here is the Plugin, and taking the Plugin into
another application never takes this directory.

| Path | What it is |
| --- | --- |
| `yoke.yaml` | the application: the unit `storage` and the channel `panel`, a local socket for one client |
| `ui/` | the panel: an interface client written with Slint and the Rust interface library. It shows every drive and the devices on it, where each is mounted, how full and how busy it is, and offers the commands; a format or a partition is planned first, shown, and carried out only once the device's node is typed. It reaches the Plugin through the contract alone and links none of its code |
| `follow/` | an interface client: it asks every question, follows every stream and every event of the unit, and prints each as one line |
| `run.sh` | runs the application on a local Core, grants what the Plugin declares, and opens the panel, or follows the unit with `--follow` |

```sh
./run.sh                        # the panel; closing it stops everything
./run.sh --read-only            # no command granted: the panel reads, and the Core refuses every button
./run.sh --follow --seconds 10  # one line per answer, frame and event, in place of the panel
```

Plug a stick in while it runs to see `storage.devices` move and `storage.drive.added` and
`storage.mounted` reported. The commands change real disks: the system's own are never touched, and the
unit's `--protect` and `--allow` arguments narrow the rest:

    yoke-compose set units.storage.args '["--protect", "/dev/sda*", "--allow", "/dev/sd*"]'

With `--follow`, a command goes from another terminal, as `run.sh` says:

    echo '{"device":"/dev/sdb1"}' | YOKE_INSTANCE=<instance> yoke unit command storage storage.mount --input -

To try the Plugin as it is on a host with no UDisks2, give the unit `args: ["--backend", "kernel"]` in
`yoke.yaml`: the panel then reads what the kernel holds, and every button is answered `unsupported`.

What UDisks2 lets the account do is polkit's, apart from what the operator granted:
`storage.permissions` says it.

After a change to the Plugin, `run.sh` carries it again. To take it by hand:

    yoke-compose remove units.storage
    rm components/plugins/storage manifests/com.yoke.storage.yaml
    yoke-compose add plugin ..
