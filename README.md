# app-sample-ipoe-health

A sample app from [cpecontainers](https://github.com/cpecontainers):
IPoE session health checks from the gateway, as
[draft-patterson-intarea-ipoe-health-05](https://datatracker.ietf.org/doc/html/draft-patterson-intarea-ipoe-health-05)
describes them.

PPPoE has LCP echo: when the BNG stops answering, the gateway notices
and reconnects. IPoE has nothing like it. If a BNG restarts, or a
subscriber's session is cleared, the gateway keeps its DHCP lease and
carries on as if nothing happened until the lease runs out, which can
be hours. This app closes that gap from the gateway, without changing
the gateway's DHCP client:

- It sends the draft's probe: a small UDP packet addressed to the
  gateway's own leased address, sent to the upstream router's MAC. The
  BNG routes it back like any packet for that address, without looking
  inside, so the BNG needs no state and no configuration for it.
- It follows the draft's timers and startup rules (sections 3.1 and
  3.2).
- When the session is found dead it can ask the gateway's own DHCP
  client to renew, through the gateway's data model, and the session
  comes back.
- It publishes its state and events as a USP Service, so the ISP sees
  every line's health from its ACS.

It is built from the
[cpecontainers app template](https://github.com/cpecontainers/app-template),
on the [usp](https://github.com/cpecontainers/usp) library.

## Seen working against osvbng

On the RDK-B 2026Q1 reference image, emulated in the
[cpe-labs](https://github.com/ispx-limited/cpe-labs) harness, with its
WAN on a QinQ access circuit of
[osvbng](https://github.com/veesix-networks/osvbng) and the app
installed from its bundle with a 10 second interval, a 2 second retry
interval and renewing on:

| Time | What happened |
|---|---|
| 0 s | The subscriber's session cleared on osvbng: `osvbng clear circuit ac-1` |
| 5 s | The next probe lost. Status `Failing` |
| 9 s | Three lost in a row. Status `Down`, `Failed!` sent, `Device.DHCPv4.Client.1.Renew` set |
| 12 s | osvbng has the session again, with the same address |
| 15 s | Probes come back. `Recovered!` sent, status `Starting` |
| 18 s | Three back in a row. Status `Up` |

Without the app the gateway would have kept a lease osvbng no longer
knew about until the lease ran out. The round trip through osvbng was
1.4 to 2 ms, and osvbng reflected the probes with no change to it.

## Settings

| Variable | Sets | Default |
|---|---|---|
| `IPOE_HEALTH_INTERVAL_SECONDS` | The draft's Interval: time between probes while the session is up | 120 |
| `IPOE_HEALTH_RETRY_SECONDS` | The draft's Retry Interval: time between probes while starting or after a loss | 10 |
| `IPOE_HEALTH_LIMIT` | The draft's Limit: probes in a row that decide up or down | 3 |
| `IPOE_HEALTH_RENEW` | `1` to renew the lease when the session is found dead | off |
| `IPOE_HEALTH_TIMEOUT_MS` | How long a probe is waited for | 1000 |
| `IPOE_HEALTH_PORT` | UDP port of the probe | 3785 |
| `IPOE_HEALTH_INTERFACE` | The WAN interface | the interface of the IPv4 default route |
| `IPOE_HEALTH_CLIENT_SOCKET` | The Broker's socket for clients, to renew | `/var/run/usp/broker_agent_path`, then `/run/usp/broker_agent_path` |
| `IPOE_HEALTH_SERVICE_SOCKET` | The Broker's socket for Services, to publish | `/var/run/usp/broker_controller_path`, then `/run/usp/broker_controller_path` |

The draft lets a client be configured statically (section 3.1), which
is what these are. Its DHCP option, which would let the BNG set them,
is not read.

## The object

`Device.X_CPECONTAINERS-IO_IPoEHealth.`

| Parameter | Type | Access | |
|---|---|---|---|
| `Interval` | unsignedInt | read and write | As the setting, 1 to 86400 |
| `RetryInterval` | unsignedInt | read and write | As the setting, 1 to 3600 |
| `Limit` | unsignedInt | read and write | As the setting, 1 to 255 |
| `Renew` | boolean | read and write | As the setting |
| `Status` | string | read | `Starting`, `Up`, `Failing`, `Down` or `Unusable` |
| `Interface` | string | read | The WAN interface checked |
| `IPAddress` | string | read | The leased address the probes are sent to |
| `Router` | string | read | The upstream router |
| `ConsecutiveFailures` | unsignedInt | read | Probes lost in a row |
| `ProbesSent` | unsignedInt | read | Since start |
| `ProbesReturned` | unsignedInt | read | Since start |
| `LastRoundTrip` | unsignedInt | read | Microseconds, of the last probe that came back |
| `Failures` | unsignedInt | read | Times the session was found dead |
| `Renews` | unsignedInt | read | Renews asked of the gateway's DHCP client |

| Event | Arguments | |
|---|---|---|
| `Failed!` | `IPAddress`, `ConsecutiveFailures` | The session was found dead |
| `Recovered!` | `IPAddress`, `DownSeconds` | A probe came back after a failure |
| `Unusable!` | `IPAddress` | The first `Limit` probes were all lost |

A Set of any setting starts checking again from `Starting`.

## How it decides

Checks start at the retry interval. After `Limit` successes in a row
the session is `Up` and checks slow to the interval. One lost probe
makes it `Failing` and checks go back to the retry interval; `Limit`
lost in a row makes it `Down`, and that is when it renews.

If the very first `Limit` probes are all lost, the upstream router is
taken not to reflect them: the status is `Unusable`, no more are sent,
and nothing is renewed. That stops a BNG that does not reflect from
causing a renew every few seconds. A Set of any setting starts again,
for when the BNG is changed to reflect them.

The draft does not say what happens after a failure has been acted on.
Here checking carries on at the retry interval while the session is
down, the first probe back counts as recovery, and only the first start
can end in `Unusable`: an outage longer than `Limit` probes is never
mistaken for a BNG that does not reflect.

## The renew

On a failure, with renewing on, the app finds the gateway's DHCPv4
client that holds the leased address in `Device.DHCPv4.Client.` and
runs its `Renew()` command. Data models before TR-181 2.12 have
`Renew` as a boolean parameter instead, as RDK-B 2026Q1 does, and then
it sets that to true. The gateway's DHCP client does the rest, and a
renew the BNG refuses ends, as DHCP always does, in a new discovery.

The draft's other recovery, a RELEASE before rediscovering (its Release
flag), is not offered: TR-181 has no standard way to ask for it.

## What the gateway has to give it

- **The gateway's own network** and **a packet socket** on it
  (CAP_NET_RAW). The probe has to leave by the WAN interface with the
  gateway's address, and an ordinary socket cannot send a packet for a
  local address out of an interface, or receive one that comes back
  with a local source: the kernel keeps the first to itself and drops
  the second as a martian.
- **The Broker's sockets**, to publish the object and to renew.

## Install

### On RDK-B

The release's `ipoe-health-rdkb-arm64.tar` and
`ipoe-health-rdkb-armv7.tar` are bundles that share the gateway's
network, grant CAP_NET_RAW and bind in the Broker's sockets. They work
as they are, with the draft's timers and renewing off. To change a
setting, make a bundle around the released binary with
[`rdkb/bundle.sh`](rdkb/bundle.sh), which needs `jq`:

```bash
rdkb/bundle.sh ipoe-health-aarch64-unknown-linux-musl arm64 ipoe-health.tar \
  IPOE_HEALTH_RENEW=1
```

Serve it from a host whose name has a dot in it, then:

```
Device.SoftwareModules.InstallDU(
  URL="http://<host>/ipoe-health.tar",
  UUID="<a UUID>",
  ExecutionEnvRef="default")
```

### On prplOS and OpenWrt

Not yet. Both run apps in a network of their own, behind the gateway,
and a probe from there would test the gateway's routing, not the WAN.
TR-181 2.22's `NetworkConfig.ShareParentNetwork` asks for the gateway's
network at install; neither has run with it here.

## Footprint

| | |
|---|---|
| Binary, armv7 | 458 KB |
| Binary, aarch64 | 446 KB |
| Binary, mips64 | 650 KB |
| Binary, x86_64 and the image | 492 KB |
| Resident memory, running on RDK-B 2026Q1 | 464 KB |
| Threads | 2: the prober and the Broker connection |
| Writes to storage | none |
| On the wire | One 48-byte IPv4 packet each way per probe |

CI fails a binary over 1 MB.

## Releases

Each release publishes static binaries for armv7, aarch64, x86_64 and mips64
with `SHA256SUMS` and a build provenance attestation each, and an image
for the same architectures at
`ghcr.io/cpecontainers/app-sample-ipoe-health:<version>`, signed with
cosign's keyless signing. `image.txt` on the release gives the image by
digest.

Each architecture's image is also tagged by itself, `<version>-amd64`,
`<version>-arm64`, `<version>-armv7` and `<version>-mips64`. `images-by-architecture.txt`
on the release lists them by digest, and each is signed.

Each release also carries `ipoe-health-rdkb-arm64.tar` and
`ipoe-health-rdkb-armv7.tar`, for RDK-B, which pulls no image: OCI
bundles around the same binaries, in the same `SHA256SUMS` and
attestations.

## Limitations

- IPv4 only. The draft also covers DHCPv6 leases.
- The draft's DHCP option is not read; the timers are set here.
- The probe's UDP port is the BFD Echo port, 3785: the draft says the
  probe is "similar in format to a BFD Echo packet" and names no port.
- The draft's Release flag is not offered, as above.
- Run on RDK-B 2026Q1 only, emulated, against osvbng. Not on prplOS,
  OpenWrt or hardware, and not through a reboot, after which RDK-B
  leaves an app stopped until it is set `Active`.
- RDK-B 2026Q1 logs each returning probe as a martian source in the
  kernel log: two lines a probe, so every two minutes at the default
  interval.
- One lease, on one interface. A gateway with several WAN leases needs
  an install for each, with `IPOE_HEALTH_INTERFACE`.
- The armv7 RDK-B bundle has not been run.
