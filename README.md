# RustAdmin Server Program

[![build](https://github.com/rustadministrator/rustadmin-server/actions/workflows/build.yaml/badge.svg)](https://github.com/rustadministrator/rustadmin-server/actions/workflows/build.yaml)

[**Download**](https://github.com/rustadministrator/rustadmin-server/releases)

[**Upstream Manual**](https://rustdesk.com/docs/en/self-host/)

[**Upstream FAQ**](https://github.com/rustdesk/rustdesk/wiki/FAQ)

[**Upstream OSS to Pro migration guide**](https://rustdesk.com/docs/en/self-host/rustdesk-server-pro/installscript/#convert-from-open-source)

Self-host your own RustAdmin server, it is free and open source.

## How to build manually

The server depends on a sibling checkout of `hbb_common` at the pinned
revision below. Its manifest requires `hbb_common` `=2.0.5`. From a workspace
parent, create this layout before building:

```bash
git clone https://github.com/RustAdministrator/rustadmin-server.git rustadmin-server
git clone https://github.com/RustAdministrator/hbb_common.git hbb_common
git -C hbb_common checkout --detach 260ee26c30be4fdd0d8158cb31516511e54641ec
cd rustadmin-server
cargo build --locked --release
```

Three executables will be generated in target/release.

- hbbs - RustAdmin ID/Rendezvous server
- hbbr - RustAdmin relay server
- rustadmin-utils - RustAdmin CLI utilities

You can find updated binaries on the [Releases](https://github.com/rustadministrator/rustadmin-server/releases) page.

For upstream Pro features, [RustDesk Server Pro](https://rustdesk.com/pricing.html) might suit you better.

If you want to develop your own upstream-compatible server, [rustdesk-server-demo](https://github.com/rustdesk/rustdesk-server-demo) might be a better and simpler start for you than this repo.

## LAN deployment

Run both `hbbs` (the ID/Rendezvous server) and `hbbr` (the relay server) with
the same persistent data directory. With `-k _`, each service loads or creates
the shared `id_ed25519` server key. Keep `id_ed25519` and `id_ed25519.pub` in
that directory and back them up; starting either service with a different data
directory creates a different server identity.

For a source-build test, start `hbbs` first, then `hbbr` in a second terminal,
with both terminals in that data directory:

```bash
/path/to/hbbs -r 192.168.1.50:21117 -k _
/path/to/hbbr -k _
```

Replace the paths with your built binaries and the address with your server's
LAN address. The Compose example below uses a published image; it does not
build the binaries from this checkout.

The Docker Compose example requires `RELAY_SERVER`. Set it to a hostname or IP
address that both clients can reach, for example in `.env`:

```dotenv
RELAY_SERVER=192.168.1.50
# Optional: ALWAYS_USE_RELAY=Y
```

Then start both services:

```bash
docker compose up -d
```

Compose starts `hbbs` before `hbbr`, and both services use the shared persisted
key in `./data` with `-k _`.

`RELAY_SERVER` is advertised to clients by `hbbs`; use the client-reachable
address, not the internal Docker service name `hbbr`. The optional
`ALWAYS_USE_RELAY=Y` setting makes the server force relay routing, including
when both endpoints are on the same LAN. If it is unset, the default is `N`.

On each RustAdmin client, open the network settings, enable **Use ID/Relay
Server**, and enter the ID server as `RELAY_SERVER:21116`, the relay server as
`RELAY_SERVER:21117` (replace `RELAY_SERVER` with its configured value), and
the exact contents of `id_ed25519.pub` as the server key. Connect to the other
device by ID. For a forced-relay LAN check, the viewer should enable
**Always connect via relay** for the saved peer and choose **Auto** or **TCP**
as the transport; the host does not need a saved reverse connection. QUIC-only
is not supported by this server's TCP relay path.

## Installation

Please follow the upstream [self-hosting doc](https://rustdesk.com/docs/en/self-host/rustdesk-server-oss/)
