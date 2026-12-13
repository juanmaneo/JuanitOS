<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Sharing files and running commands between qubes

QubesOS has qrexec, a host-mediated channel between qubes, with `qvm-copy-to-vm` on top. JuanitOS works the same way with two channels per qube:

- **A share:** a folder on the host, mounted in every FreeBSD or Linux qube over virtio-9p. Files and requests travel through it. The host is the broker that applies the policy.
- **A serial port with an agent:** a small daemon in the qube lets the host run commands there (`jos run`), and gives the qube a doorbell to ring when it has a request.

No qube ever sees another qube's storage.

## The share

Each qube gets a folder on the host, `/var/db/juanitos/share/<qube>/`. Inside the qube it is mounted at `/mnt/jos`:

```text
/mnt/jos/
├── name        the qube's name, written by the host at every boot
├── in/         files delivered to this qube
│   ├── dom0/   from `jos copy /path <qube>`
│   └── <other-qube>/   from `jos copy <other-qube>:/path <qube>`
├── out/        files this qube offers to send
└── req/        requests from this qube (`jos-copy`)
```

A qube only sees its own folder. Files move between two shares only when the host moves them, at the administrator's request or on a request the policy allows. The share lives on the host, not in the qube's disk, so the inbox survives a qube being recreated. `jos remove` deletes it.

## The guest agent

Every template ships an agent. At boot it mounts the share, and sets the qube's host name from `name`. The agent also runs `jos-agentd`, which is what `jos run` talks to.

## Running commands: `jos run`

```sh
jos run work -- docker ps -a
jos run web --user root -- apt-get update
jos run work --console -- id      # force the serial console instead
```

`jos run` sends the command to the qube, and prints its output and exit status. It runs as the `user` account unless you pass `--user NAME`, so `--user root` runs it as root. The command starts in that user's home directory. The host checks that the agent answers within 3 seconds. If it does not (an old clone, or a template booted elsewhere), `jos run` types into the serial console instead. Redox qubes always use the console.

One command runs at a time per qube.

## Copying files: `jos copy`

```sh
jos copy work:/home/user/report.pdf jail   # qube to qube
jos copy /root/notes.txt work              # host to qube
jos copy work:/tmp/proj gpu                # folders too
```

For `work:/tmp/proj` to `gpu`, the host:

1. prepares the inbox in `gpu` for items from `work`;
2. runs a copy inside `work` that places `/tmp/proj` in its outbox (symbolic links are followed);
3. moves the item into `gpu`'s inbox.

The file then appears in `gpu` at `/mnt/jos/in/work/proj`. `jos copy` prints both paths. The source qube must be running. The destination does not need to be running: the file waits in its inbox.

## Asking from inside a qube: `jos-copy`

Inside any qube, a user can ask the host to send a file:

```sh
user@work:~ $ jos-copy ~/report.pdf personal
jos-copy: asked dom0 to copy report.pdf to personal (request 1760450000-812)
jos-copy: ok /mnt/jos/in/work/report.pdf
```

The host decides the request with the policy. Rules live in `/usr/local/etc/juanitos/policy`:

```sh
jos policy add work personal allow     # copy SRC DST allow|deny|ask
jos policy add '*' vault deny          # '*' matches any qube
jos policy show
```

The first matching rule wins. With no matching rule, the answer is `ask`.

| Verdict | What happens                                | What the qube sees             |
|---------|---------------------------------------------|--------------------------------|
| `allow` | The file moves to the destination's inbox   | `ok /mnt/jos/in/work/<item>`   |
| `deny`  | Nothing                                     | `denied: policy`               |
| `ask`   | The request waits for you                   | waits, until you decide        |

Pending requests are decided by hand:

```sh
jos requests                               # the queue
jos requests approve work 1760450000-812
jos requests deny work 1760450000-812
```

A manual deny tells the qube `denied: operator`, so the user can tell a rule from a person.

`jos-copy` does not delete anything. Guest users cannot remove files on the share, so the host cleans up the outbox and the replies a minute later. That is why a file can linger for a moment after it is sent.

## What a qube cannot do

- Name a path outside its own outbox. A request carries only a file name, and the host checks that it is a single name.
- Reach another qube's share, or any path on the host.
- Learn anything about other qubes, beyond the answer to its own request.
- Send anything other than a copy. `copy` is the only service today. The request format leaves room for others, each with its own policy rule.

## Limits

- `jos copy` runs the copy inside the source qube, so the source must be running, and a long copy is limited by `--timeout` (600 seconds by default). `jos-copy` does not need the source to have a console.
- The share is copied through 9p, so it suits documents and source code, not disk images.
- A request is answered in about 0.4 seconds from the qube's point of view.
- The host checks the queue when a request rings the doorbell, or every 2 seconds otherwise. A qube without the doorbell still gets served.
