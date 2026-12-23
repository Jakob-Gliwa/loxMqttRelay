# MQTT Relay for Loxone

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
![Docker Pulls](https://img.shields.io/docker/pulls/acidcliff/loxmqttrelay)
![GitHub Actions Workflow Status](https://img.shields.io/github/actions/workflow/status/jakob-gliwa/loxMqttRelay/ci.yml?branch=main)
[![Static Badge](https://img.shields.io/badge/get_it-on_Docker_Hub-blue)](https://hub.docker.com/r/acidcliff/loxmqttrelay)

This MQTT Relay enables seamless communication between your MQTT devices/services and Loxone Miniserver.
It is heavily inspired and based upon the extraordinary work of [Loxberry](https://github.com/mschlenstedt/Loxberry) - especially the MQTT Gateway.

The MQTT Relay has been created with several goals in mind:
- Follow best practices established by the Loxberry community
- Providing isolated MQTT bridging capabilities for scenarios, where a full Loxberry installation is not necessary
- Enabling provisioning over Docker
- Optimizing for low power scenarios

To achieve these goals the MQTT Relay for Loxone uses more opinionated and minimalist approach:
1. Inbound communication with the MQTT Relay is done exclusively via UDP, with a reduced featureset compared to Loxberry
2. Outbound communication with the Miniserver is done exclusively via Websocket (no UDP capability)
3. Interaction with the MQTT Relay is done primarily via MQTT, and configuration is done exclusively via the `config.toml` file. There is no integrated functionality like the MQTT Finder or the Incoming Message Overview
4. Except for boolean mapping and JSON flattening, no transformers
5. No provisioning of an integrated packaged MQTT broker

The general mindset is to use MQTT Relay for Loxone in conjunction with other tools:
- Using MQTT Monitoring tools like MQTT Explorer to find MQTT-Topics and get information about the processed and forwarded topics from the MQTT Relay
- Using middleware like Node-Red, Homeassistant for transformation of topics
- Using an external MQTT Broker of your choice

> ⚠️ **Disclaimer**: This project is not affiliated with, endorsed by, or connected to Loxone Electronics GmbH in any way. Loxone and Miniserver are trademarks of Loxone Electronics GmbH.

## Quick Start

### Run with docker (recommended)
```bash
# Create a configuration directory and copy the default config
mkdir -p config
curl -o config/config.toml https://raw.githubusercontent.com/Jakob-Gliwa/loxMqttRelay/main/config/default_config.toml

# Edit the config file with your settings
# nano config/config.toml

# Run the container
docker run -d \
  --name loxmqttrelay \
  --restart unless-stopped \
  -v $(pwd)/config:/app/config \
  -p 11884:11884/udp \
  acidcliff/loxmqttrelay:latest
```

Optionally add `-e LOG_LEVEL=DEBUG` for more detailed logging.

### Image tags

`latest` and the version tags come from a published release; the development
branches have their own channel, so a merge never reaches anyone running
`latest`:

| Tag | What it is |
| --- | --- |
| `latest` | the newest stable release - what you want unless you have a reason |
| `0.3.0` | that exact release, never moved again |
| `0.3` | the newest patch release of that minor version |
| `0.4.0-rc1` | a prerelease; published under its own name only, it moves neither `latest` nor `0.4` |
| `experimental` | the current state of `main`. Not released, may break |
| `experimental-<branch>` | a branch built on request, to try it before it lands on `main` |
| `experimental-<sha>` | one specific commit, so you can pin an experimental image and go back to it |

Pin a version tag if an update should be a decision rather than a restart -
`latest` moves under you the next time the container is recreated.

### Local installation

1. Clone the repository:

   ```bash
   git clone https://github.com/Jakob-Gliwa/loxMqttRelay.git
   cd loxMqttRelay
   ```

2. Copy the default configuration:

   ```bash
   cp config/default_config.toml config/config.toml
   ```

3. Edit `config/config.toml` with your settings:

   ```toml
   [broker]
   host = "your-mqtt-broker"
   port = 1883

   [miniserver]
   miniserver_ip = "your-miniserver-ip"
   miniserver_user = "your-user"
   miniserver_pass = "your-password"
   ```

4. Build and run:

   ```bash
   cargo build --release --bin loxmqttrelay-relay
   ./target/release/loxmqttrelay-relay --config config/config.toml
   ```

The relay is a single static binary with no runtime dependencies. A Rust
toolchain is all that is needed to build it; there is nothing to install
afterwards.

`--config` (or the `CONFIG_PATH` environment variable) defaults to
`config/config.toml`, and `--log-level` overrides the level in the file.
`LOG_LEVEL` in the environment sits between the two.

## Architecture

#### MQTT Subscribe
```mermaid
graph LR
    MQTT[MQTT Broker] --> |MQTT|Relay[MQTT Relay]
    Relay -->|Websocket| Loxone[Loxone Miniserver]
```
#### MQTT Publish
```mermaid
graph LR
    Relay[MQTT Relay] --> |MQTT| MQTT[MQTT Broker]
    UDP[UDP Client] --> |UDP Message| Relay[MQTT Relay]
    Loxone[Loxone Miniserver] -->|UDP Message| UDP[UDP Client]
```

#### Where the work happens

The relay is one Rust binary. It splits internally by temperature rather than
by feature: a hot path that a message travels, and a cold path that runs at
startup or when something changes.

```mermaid
graph LR
    subgraph hot [Hot - per message]
        A[MQTT ingress] --> B[flatten and filter]
        B --> C[Miniserver websocket]
        D[UDP listener] --> E[MQTT publish]
    end
    subgraph cold [Cold - startup and config]
        F[config.toml] --> G[whitelist sync]
        G --> H[restart on config change]
    end
```

A forwarded value stays on the hot path from end to end: the MQTT client, the
JSON flattening, the filters and the encrypted websocket write all run on one
tokio runtime, and nothing along it allocates a configuration or takes a lock it
did not need. The cold path handles the relay's own control topics
(`config/get`, `config/set`, the restart triggers), reading `config.toml`, and
the [whitelist sync](#automatic-configuration-sync), which downloads and parses
the Miniserver's configuration.

## Features

- Bidirectional communication between MQTT and Loxone
- Dynamic topic filtering and whitelisting
- JSON payload expansion for complex data structures
- Automatic boolean value conversion
- Live configuration updates via MQTT
- Automatic synchronization of whitelisted topics using the Miniserver configuration
- Robust XML scanning that salvages what it can from malformed Loxone configurations
- Configuration via `config.toml`

## UDP Communication

The Relay accepts UDP messages on the configured port (default: 11884). Messages should be space-separated in one of these formats:

```
publish topic message    # Explicitly publish a message
retain topic message    # Publish a retained message
topic message          # Defaults to publish
```

Examples:
```
publish home/livingroom/light on
retain home/temperature 22.5
home/kitchen/light off    # Will be published without retain
```

A datagram is forwarded at QoS 0 and is dropped (with a log entry naming the
sender and the reason) when the broker is not reachable - see
[Delivery Guarantees](#delivery-guarantees).

### Accepted senders

By default UDP datagrams are only accepted from the Miniserver configured as `miniserver_ip`; everything else is dropped and logged. Additional senders can be listed in `udp_allowed_sources`, and the whole check can be switched off with `udp_source_filter_enabled = false`:

```toml
[udp]
udp_source_filter_enabled = true
udp_allowed_sources = []          # e.g. ["192.168.1.50", "test-host.local"]
```

Entries may be IP addresses or hostnames and are resolved once at startup. Use the **local** address of your Miniserver here - a DynDNS entry such as Loxone Cloud DNS resolves to the public address of your internet connection, while the Miniserver sends its datagrams from its local address. The relay warns at startup when an allowed sender turns out to be a public address.

If no address can be resolved at all, the filter has nothing to compare against and **every** datagram is dropped - a filter you asked for is never turned off behind your back. The relay logs an error and retries the lookup every five minutes; as soon as one name resolves it logs the addresses it accepts and starts forwarding. To accept every sender on purpose, set `udp_source_filter_enabled = false`.

Docker bridge networking usually preserves the sender address, so the filter works as expected. If datagrams instead arrive from the container gateway (for example `172.17.0.1` with Docker's userland proxy or Docker Desktop), the real sender is hidden by Docker and cannot be checked. Those datagrams are accepted and a warning is logged once - restrict the UDP port on the host firewall or run the container with `network_mode: host` in that case.

A datagram may not publish to the relay's own topics - its control topics (`{base_topic}config/set` and the rest), `{base_topic}config/response` and `{base_topic}status` - nor to a topic with an MQTT wildcard (`+`, `#`) in it. Those datagrams are dropped and logged: the relay publishes with its own broker credentials, so a datagram on `config/set` would otherwise be a configuration change that bypasses your broker ACLs.

Since anything that can publish to MQTT can control connected devices, restrict the UDP port on your firewall and use broker ACLs (for example in Mosquitto) as a second layer.

## Basic Setup

1. Copy the provided `default_config.toml` as your starting point:
   ```bash
   cp config/default_config.toml config/config.toml
   ```
2. Configure your MQTT broker settings and other preferences in `config.toml`
3. Set up your Miniserver connection details
4. Start the MQTT Relay

## Running the MQTT Relay

Start the MQTT Relay:
```bash
loxmqttrelay-relay
```

The configuration file defaults to `config/config.toml`; `--config` points it
elsewhere, and so does the `CONFIG_PATH` environment variable (the flag wins if
both are given). The logging level comes from `--log-level`, then the
`LOG_LEVEL` environment variable, then `general.log_level` in the file:
```bash
loxmqttrelay-relay --config /etc/loxmqttrelay.toml --log-level INFO
```

In the image the entry point is `loxmqttrelay`, a small launcher that picks the
build this CPU can run and execs it. Set `LOXMQTTRELAY_BUILD=generic` to force
the baseline build - which is also how you compare the two.

## Docker Deployment

You can run the MQTT Relay using Docker, with configurable logging levels.

### Basic Docker Run

```bash
docker run -d \
  -v /path/to/your/config:/app/config \
  -e LOG_LEVEL=INFO \
  -p 11884:11884/udp \
  acidcliff/loxmqttrelay:latest
```

### Configuration

- **Volume Mapping**: Mount your configuration directory to `/app/config` in the container. This directory should contain your `config.toml` file:
  ```bash
  -v /path/to/your/config:/app/config
  ```
  The relay writes this file whenever the configuration is changed over MQTT, so
  it has to be writable for the user the container runs as. If it is not, the
  change is logged as lost - together with the two user ids involved and the
  `chown` that reconciles them - and the relay carries on with the values it
  already has. It will not widen the file's permissions to get the write
  through: your broker and Miniserver passwords are in there.

- **Logging Level**: Control the verbosity of logging:
  - Set `LOG_LEVEL` to one of: DEBUG, INFO, WARNING, ERROR, CRITICAL
  - The image sets `LOG_LEVEL=INFO` itself, so INFO applies if you pass nothing,
    and `general.log_level` in `config.toml` is ignored unless `LOG_LEVEL` is
    unset or overridden (see [Logging Configuration](#logging-configuration))
  - Example: `-e LOG_LEVEL=DEBUG` for detailed logging

- **Ports**:
  - UDP port (default 11884) for receiving UDP messages
  - TCP port (default 9109) for [health and metrics](#health-and-metrics); only
    needed to read them from outside the container

- **Health check**: The image has one built in. `docker ps` shows the container
  as `unhealthy` while no value can reach the Miniserver

### Example docker-compose.yml

```yaml
services:
  mqttrelay:
    image: acidcliff/loxmqttrelay:latest
    volumes:
      - ./config:/app/config
    environment:
      - LOG_LEVEL=INFO
    ports:
      - "11884:11884/udp"
      # - "9109:9109" # health and metrics, no login
    restart: unless-stopped
    stop_grace_period: 10s
```

### Stopping the container

`docker stop` sends SIGTERM, which the relay turns into an orderly shutdown: it
closes the UDP socket, publishes `<base_topic>status` = `Disconnecting` and
sends a proper MQTT DISCONNECT before exiting. That normally takes well under a
second; `stop_grace_period` only matters if the broker has become unreachable,
in which case the connection teardown waits for its own timeout. Without the
signal the broker would keep the last `Connected` status until the keep-alive
expires, roughly a minute.

There is no MQTT Last Will behind this, so a relay that is killed rather than
stopped, or one whose network goes away, leaves its last status standing until
someone overwrites it. mqtt-glide can set a Last Will on CONNECT, but the relay
does not configure one yet, so the only way to close that gap for now is to
watch the status topic's age from outside.

Miniserver requests still in flight are cancelled rather than awaited - see
[Delivery Guarantees](#delivery-guarantees).

## Configuration

The MQTT Relay is configured through a `config.toml` file. A default configuration file (`default_config.toml`) is provided as a starting point with sensible defaults.

The file is checked before anything else happens. Types, port ranges, the log
level and the regular expressions in `subscription_filters` and
`do_not_forward` all have to make sense; if they do not, the relay names **every**
problem it found and exits with status 1 without opening a single connection:

```
Invalid configuration: [broker] 'port' expects int, got str
Invalid configuration: [topics] 'subscription_filters' has an invalid pattern 'device.*(data': missing )
Refusing to start: config/config.toml has 2 unusable value(s). Nothing was connected, nothing was changed.
```

An empty pattern counts as unusable, in the file and over the config topics
alike. An empty expression matches every topic, so a stray `""` next to real
patterns would not filter one more thing - it would filter everything.

Quoting a boolean or a number is an error rather than a surprise: `port =
"1883"` is refused here rather than at the point the MQTT client tries to use
it, and `udp_source_filter_enabled = "false"` - a string, not a boolean - cannot
leave the source filter switched on while appearing to disable it.

Fields the relay does not know are only warned about, not rejected, so a
setting that disappears in an upgrade cannot lock you out of your own relay.

That applies to `use_websocket`, `miniserver_max_parallel_connections` and the
whole `[debug]` section, which went away with the HTTP path to the Miniserver.
An older `config.toml` still starts; those entries are logged as unknown and
ignored, and you can delete them at your convenience.

### Logging Configuration

The logging level can be set in three ways, with the following priority (highest to lowest):

1. Command-line argument:
   ```bash
   loxmqttrelay-relay --log-level DEBUG
   ```

2. Environment variable `LOG_LEVEL`:
   ```bash
   docker run -e LOG_LEVEL=DEBUG ...
   ```
   The Docker image sets `LOG_LEVEL=INFO` (an `ENV` in the Dockerfile). Because the
   environment variable outranks the file, `general.log_level` in `config.toml`
   only applies in Docker if `LOG_LEVEL` is unset in the container, which the
   stock image never does. Pass the level you want as `-e LOG_LEVEL=...`
   instead.

3. Configuration file (config.toml):
   ```toml
   [general]
   log_level = "INFO"
   ```

Available log levels: DEBUG, INFO, WARNING, ERROR, CRITICAL
- DEBUG: Detailed information for debugging
- INFO: General operational information
- WARNING: Warning messages for potential issues
- ERROR: Error messages for serious problems
- CRITICAL: Critical issues that may prevent operation

An invalid level in the config file is refused at startup, and so is an invalid
`--log-level` (the command line parser rejects it). Only an invalid `LOG_LEVEL`
falls back to INFO, with a warning, rather than to DEBUG, which is the one level
that also logs message payloads.

`RUST_LOG` still overrides all of it, per module, if you want to turn a single
part of the relay up without the rest (for example
`RUST_LOG=loxmqttrelay::udp=debug`).

### MQTT Broker Settings
```toml
[broker]
host = "test.mosquitto.org"
port = 1884
user = ""
password = ""
client_id = "loxmqttrelay"
ack_timeout = 5
tls = false
tls_ca_file = ""
tls_server_name = ""
tls_client_cert = ""
tls_client_key = ""
```

`client_id` is used as a prefix; the relay appends a random suffix so that
reconnects and restarts never collide with a stale session on the broker.

`ack_timeout` is how many seconds (1-300) the relay waits for the broker to
acknowledge a `SUBSCRIBE` or the QoS 1 status publish. Leave it at 5 unless the
log shows `Subscribe failed: subscribe acknowledgement timed out after 5s`. Some
brokers, NanoMQ among them, answer slowly right after a connect. Messages then
already flow while the acknowledgement is still missing, and the relay keeps
retrying the subscription. A larger value, e.g. `30`, gives such a broker the
time it needs.

#### TLS

Without `tls = true` the connection to the broker is plaintext, and that includes
`user` and `password`. To encrypt it, switch TLS on and point `port` at the
broker's TLS listener, usually 8883:

```toml
[broker]
host = "broker.lan"
port = 8883
tls = true
```

The broker certificate is then checked against the system's root
certificates, which the image ships. For a broker with a self-signed or
private-CA certificate, mount the CA and name it:

| Setting | Purpose |
|---|---|
| `tls_ca_file` | PEM file with the CA(s) to trust instead of the system roots, e.g. `/app/config/ca.pem` |
| `tls_server_name` | The name to check the certificate against when `host` is an address the certificate does not name, usually a bare IP |
| `tls_client_cert`, `tls_client_key` | PEM certificate chain and private key, for a broker that asks for a client certificate (both or neither) |

The files are read on every connect, so a renewed certificate is picked up at
the next reconnect. A `tls_*` setting with `tls = false` stops the relay from
starting instead of being ignored: whoever set it meant the connection to be
encrypted. None of these settings can be changed over MQTT.

#### MQTT Protocol Version

The relay speaks MQTT 5 exclusively; there is no MQTT 3.1.x fallback. The client
is built on [mqtt-glide](https://crates.io/crates/mqtt-glide), and MQTT 5 user
properties are therefore always available (see
[MQTT5 User Properties](#mqtt5-user-properties)).

#### Delivery Guarantees

**There are none while the broker is unreachable.** The relay subscribes and
publishes at QoS 0 and keeps no outbox: a message that cannot be handed to the
broker at that moment is dropped, not queued and not retried. This applies to
everything the relay relays - UDP messages coming from the Miniserver and the
`config/response` payload alike.

`<base_topic>status` is the one exception: it goes out retained and at QoS 1,
because it is a state rather than an event. Retained so that a subscriber
connecting later learns where the relay stands instead of waiting for the next
change, and acknowledged so that a status is not lost in the very reconnect it
describes - which would leave `Connected` standing while the relay is anything
but.

That is a deliberate choice for a home automation relay. A buffered `.../set`
command that is delivered minutes later, after the broker comes back, switches a
light or a blind at a time nobody asked for. A command that is lost is at least
lost visibly - so instead of guarantees, the relay gives you a record of what it
lost:

- Every dropped publish is logged at WARNING, in one line: the sender where
  there is one, the payload size, the reason - either `broker not connected` or
  `publish failed` with the transport error - and the topic and payload
  themselves. For a UDP message that means the datagram's origin and content
  are in the same line as the reason it is gone. While a reconnect is running
  the message is refused straight away rather than parked until an
  acknowledgement times out: at QoS 0 there is nothing to gain from the wait,
  and a late report under the wrong reason is worse than a prompt one.
- An inbound message the relay fails to process is logged at ERROR with the
  topic it arrived on. It is not retried either.
- A subscription the broker rejects (`SUBACK` failure, typically an ACL) is
  logged at ERROR, and the relay reports `Degraded` instead of `Connected`. It
  stays up, but it will not receive anything on that filter and a retry would
  not change an ACL decision - so this is worth an alert.
- Disconnects are logged with the reason reported by the broker or transport.

Topics and payloads in these lines come from outside, so control characters are
escaped and long values are cut at 256 bytes with the original length appended.
A payload cannot forge a log line of its own.

Reconnects back off quickly and stay short: the first retry comes within a
second, each failure in a row doubles the wait up to 15 seconds (with jitter,
so several clients do not redial in lockstep), and a session that had been up
for 15 seconds or more is redialled within a second when it drops. Once the
broker has refused the login ten times in a row the relay waits 5 minutes
between attempts, so wrong credentials do not hit an account lockout every few
seconds. After every reconnect the relay
resubscribes. A `SUBSCRIBE` that does not reach the broker at all is retried on
the spot, backing off from 2 to 60 seconds, because the connection is up and
nothing else would ask again - until it succeeds the relay receives nothing.

The other direction is no different. A value on its way to the Miniserver is
not queued either: it is written to the websocket and never acknowledged. If the
Miniserver cannot be reached, the values of that message are dropped with a log
line naming the topic and how many were lost, while the client reconnects on its
own - see [Websocket Communication](#websocket-communication).

If a command must not be lost, do not rely on the relay for it: the Miniserver
should observe the resulting state (e.g. the device's own status topic) and
repeat the command if the state does not follow.

#### Status

`<base_topic>status` is published after every reconnect to the broker and
whenever the state changes, within about a second:

| status | meaning |
|---|---|
| `Connected` | every subscription is in place, the Miniserver websocket is up, and the last whitelist sync succeeded (if the sync is on) |
| `Degraded` | one of these is not the case; the log says which |
| `Disconnecting` | the relay is shutting down |

A sync counts as failed when the configuration could not be loaded or named no
virtual input. The whitelist from `config.toml` then stays in use, so values may
still arrive while new inputs are missing. `Degraded` clears with the next
successful sync, after a reconnect to the Miniserver or a
[manual one](#trigger-manual-sync).

The same verdict, with the reason, is available over HTTP: see
[Health and metrics](#health-and-metrics).

A Miniserver that cannot be reached **at startup** is not reported this way: the
relay exits before it connects to the broker, and the last status stays
retained.

### Topic Management

#### Topic Subscriptions
Configure which MQTT topics to subscribe to:
```toml
[topics]
subscriptions = ["device/#","sensors/#",]
subscription_filters = ["^device/.*/(debug|internal)$"]
topic_whitelist = []
do_not_forward = []
```
Subscriptions define to which topics the MQTT Relay will subscribe. Subscriptions follow the MQTT subscription syntax.
Subscription filters drop matching topics from further processing - a topic that
matches is not looked at again. They are regular expressions, matched by the
Rust regex engine, which does not support lookahead or backreferences. A pattern
that does not compile stops the relay at startup rather than being skipped, so a
typo cannot quietly let through what it was meant to hold back.
If you just wish to stop topics from being sent to the miniserver use the `do_not_forward` option

#### Topic Normalization
When forwarding topics to Loxone, the MQTT Relay automatically normalizes topic names:
- Forward slashes (/) are replaced with underscores (_)
- Percent signs (%) are replaced with underscores (_)

For example:
- `device/status` becomes `device_status`
- `sensor%temp` becomes `sensor_temp`
- `home/living%room/temp` becomes `home_living_room_temp`

This ensures compatibility with Loxone's naming restrictions while maintaining topic readability.

Values are not rewritten, so a value containing `/` is **not** forwarded: the
Miniserver command is `jdev/sps/io/{input}/{value}`, and a slash in the value
would add path segments that turn it into a different command. Such a value is
dropped with an error in the log; the other values of the same message are still
sent. The one exception is a binary payload, which is forwarded as
`[base64:...]` - Base64 uses `/` as a digit, and that wrapper cannot spell a
command.

#### Topic Whitelist
Alternatively to (or in combination with subscription filters) a topic whitelist can be defined. Only topics contained in the whitelist will be forwarded to the Miniserver. The topic whitelist is applied to the processed topics (so with boolean mapping and json flattening applied if so selected) and with the normalization to send it to the Miniserver (so "device/status" becomes "device_status"):
```toml
[topics]
topic_whitelist = ["device_status","sensor_data"]
```

An empty whitelist means different things depending on sync:
- `sync_with_miniserver = false`: no whitelist filter (everything not held back by the other filters is forwarded).
- `sync_with_miniserver = true`: fail-closed — nothing is forwarded until the sync fills the list. Startup syncs **before** MQTT connects for that reason.

#### Topics to Ignore
Specify topics that should not be forwarded to the miniserver:
```toml
[topics]
do_not_forward = ["internal/topic","private/data"]
```
These are regular expressions and are applied to the processed topic (after JSON
flattening), so a single pattern can also drop individual values out of an
expanded payload. They stay in effect alongside the whitelist: a topic that is
whitelisted but matches `do_not_forward` is still dropped, and a whitelist synced
from the Miniserver does not disable them. An invalid pattern aborts startup with
an error naming the offending expression instead of being silently skipped.

### Data Processing Options
```toml
[processing]
expand_json = false        # Expand JSON payloads into individual values
convert_booleans = false   # Map boolean-like strings to 1 / 0
```

With `convert_booleans = true`, values such as `true`, `yes`, `on`, `enabled`,
`enable`, `check`, `checked`, `select` and `selected` are forwarded as `1`, and
`false`, `no`, `off`, `disabled` and `disable` as `0` (case-insensitive,
surrounding whitespace ignored). JSON `true`/`false` are mapped the same way.

With `convert_booleans = false`, values are forwarded exactly as received - which
is what you want for payloads like the Zigbee2MQTT `action` field, where `on` and
`off` are commands rather than states.

### Communication Protocols

#### Websocket Communication

Every value the relay forwards reaches the Miniserver over a single websocket
connection. There is no second path - the plain HTTP option has been removed.

```toml
[miniserver]
miniserver_ip = "192.168.X.X"
miniserver_port = 443
miniserver_tls = "loxonecloud"
miniserver_serial = ""          # learned on the first connection, then enforced
miniserver_cert_sha256 = ""     # the pin for "pinned"; otherwise written by the relay
miniserver_user = "your-user"
miniserver_pass = "your-password"
```

`miniserver_tls` decides how the connection is secured:

| mode | for | what is checked |
|---|---|---|
| `loxonecloud` | a Generation 2 Miniserver reached by IP - the usual case | the public chain, and the name `*.<serial>.dyndns.loxonecloud.com` against `miniserver_serial` |
| `loxonecloud-offline` | a Generation 2 Miniserver kept without internet access | as `loxonecloud`, and an expired certificate passes with the one key in `miniserver_cert_sha256` |
| `webpki` | a certificate uploaded in Loxone Config that a public CA issued | the public chain, and the name against `miniserver_ip`, which then has to be that name |
| `pinned` | a certificate you uploaded in Loxone Config that no public CA vouches for | only the public key, against `miniserver_cert_sha256`; issuer and expiry do not matter |
| `off` | a Generation 1 Miniserver without TLS | nothing - plain `ws://`/`http://` |
| `auto` | configurations from before TLS; the default when the field is missing | `loxonecloud`, always on port 443; another `miniserver_port` is ignored with a warning |

**`loxonecloud`.** A Miniserver presents a public Let's Encrypt certificate for
`*.<serial>.dyndns.loxonecloud.com`, so the relay checks the chain against the
public roots and the name against the Miniserver's **serial number** rather
than the address it dialled. That survives the renewal every few months, and no
certificate other than the one issued for that Miniserver passes. Leave
`miniserver_serial` empty and it is learned on the first connection and written
to `config.toml` at once, with a warning in the log that names it - compare it
with the serial on the device or in Loxone Config. Until then the relay accepts
any valid Loxone Cloud certificate, so on an untrusted network enter it
yourself (twelve hex digits; `:` and `-` are ignored). The Miniserver renews its
certificate through `ca.loxonecloud.com`; without internet access it expires,
and the relay refuses to connect and says so. The host running the relay needs a
correct clock.

Each time a certificate passes, the relay writes the fingerprint of its key to
`miniserver_cert_sha256`. Nothing checks against it while the certificate is
valid; it is there for the day it is not.

**`loxonecloud-offline`.** A Miniserver without internet access cannot renew,
so after at most 90 days its certificate is expired for good. This mode checks
everything `loxonecloud` does and then accepts the expired certificate anyway -
but only if its key is the one in `miniserver_cert_sha256`, the key of the last
certificate that passed in full. An expired certificate with any other key is
refused, and each acceptance is logged as a warning.

If the relay never saw the certificate while it was valid, the field is empty.
Then the first expired certificate with the right chain and serial is accepted
once and its key written down; from there on only that key passes. That first
contact needs `miniserver_serial`, from the device or Loxone Config: without a
serial or a key on file the mode refuses to start, since the first expired
certificate of any Loxone Miniserver would otherwise be taken.

What this gives up is the expiry date: a key that was copied off the Miniserver
stays good for as long as this mode is set. Use it only for a Miniserver that is
offline on purpose, and go back to `loxonecloud` when it is not. If the relay
refuses an expired certificate in this mode, the key is not the one on file -
which is what an attack looks like. Clear `miniserver_cert_sha256` only if you
know why the key changed, for instance after the Miniserver was replaced or
reset.

**`pinned`.** For a certificate of your own that no public CA issued, pin its
key. Take the fingerprint from the certificate file you uploaded in Loxone
Config (the Miniserver's own certificate has to be the first one in it):

```bash
openssl x509 -in miniserver-cert.pem -pubkey -noout \
  | openssl pkey -pubin -outform der \
  | openssl dgst -sha256
```

and put the 64 hex digits into `miniserver_cert_sha256` (colons are fine). The
pin holds as long as the Miniserver keeps its key; if it is ever given a new
certificate, the relay refuses it until the fingerprint is updated.

Do not read the fingerprint off the connection instead (`openssl s_client`),
and least of all after the relay has refused a certificate: a pin trusts
whatever key it names, without a chain or an expiry date behind it, so a
fingerprint taken through someone sitting in between pins them for good. The
file is the one source they cannot have touched.

**`off`.** Without TLS nothing proves that the Miniserver is the one
answering. Commands, values and the configuration file cross the network
readable, and the login is no safer: it is encrypted with an RSA key the
Miniserver sends, and someone who can redirect the traffic (ARP or DNS spoofing
on the LAN) sends their own instead, decrypts the login, passes it on and keeps
a token that is valid for weeks. Use `off` only for a Generation 1 Miniserver,
which has no TLS, and only on a network you trust.

**`auto`.** The default when `miniserver_tls` is missing, so it is what every
configuration from before TLS runs on. It always connects with `loxonecloud`
on port 443 and ignores `miniserver_port`, with a warning when that says
something else - such a file usually says 80, which used to mean plain http.
It never falls back to http: if 443 does not answer, the relay stops and says
which mode to set, because a fallback would let anyone who can block 443 force
plain http. A Generation 1 Miniserver needs `miniserver_tls = "off"` with its
port; a Miniserver serving TLS on another port needs an explicit mode such as
`loxonecloud`, which uses `miniserver_port` as given.

Settings that contradict each other - `pinned` without a fingerprint,
`loxonecloud-offline` without a serial or key, a fingerprint under `webpki` or
`off`, a TLS mode on port 80 - stop the relay at
startup with what to change.

The connection is opened during startup, and its loss is what triggers the
[whitelist resync](#automatic-resync-after-a-miniserver-restart).

The connection provides:
- Encrypted communication using AES and RSA
- Token-based authentication, with the token refreshed before it expires
- Automatic reconnection, retried for as long as it takes
- A keepalive, so a dead connection is noticed without traffic
- TLS, verified against the Miniserver's serial (or a pinned key); plain ws:// for Miniservers without it

What it does not provide is a confirmation per value. A command is written to
the socket and that is the end of it - the Miniserver does not answer it, and
the relay only learns that something is wrong when the connection itself
breaks. If the socket is down when a message arrives, the values from that
message are dropped and logged, naming how many were lost and which topic they
came from. Reconnecting is the client's own business and does not cost a
handshake per message. See [Delivery Guarantees](#delivery-guarantees).

The Miniserver's own configuration file, for the
[whitelist sync](#automatic-configuration-sync), comes over HTTP because those
endpoints are not served over the websocket. The request rides on the websocket
session all the same: it uses the session's TLS settings and serial check,
and is authenticated with a one-time hash of the session token, so the password
never crosses the network. The Miniserver takes each hash once. Under `off`,
though, someone who can hold the request back can use its hash for a request of
their own.

The relay appears in the Miniserver's token list as `loxmqttrelay`. Its client
UUID is derived per installation rather than shared with every other
installation, so each installation holds a token of its own.

#### UDP Communication
```toml
[udp]
udp_in_port = 11884
udp_source_filter_enabled = true
udp_allowed_sources = []
```
Attention: Do not change `udp_in_port` if you run MQTT Relay from within Docker - use docker port mapping if you need another port

`udp_source_filter_enabled` restricts incoming UDP to the Miniserver address plus any sender in `udp_allowed_sources`. See [Accepted senders](#accepted-senders) for details.

The socket, the message parser and the sender filter all live in Rust, and a
datagram is parsed and turned into an MQTT publish entirely on the hot path.

### Health and metrics

The relay answers three paths over plain HTTP:

```toml
[monitoring]
enabled = true
listen = "0.0.0.0:9109"
```

| path | answer |
|---|---|
| `/health` | whether values reach the Miniserver, and if not, why: `200` for `ok` and `degraded`, `503` for `down` |
| `/live` | `200` as long as the process runs, also while it is still starting |
| `/metrics` | counters and states in the Prometheus text format |

There is **no login**. The answers name no topics, inputs, addresses or error
texts, only counts and fixed reason codes, but the port still belongs in your
own network only. Both settings can be changed in `config.toml` only, not over
MQTT. If the port is taken, the relay logs an error and runs without the
endpoint.

`/health` looks like this when the whitelist sync is refused but the last known
whitelist is still in use:

```json
{
  "status": "degraded",
  "forwarding": true,
  "checks": {
    "broker": { "ok": true },
    "subscriptions": { "ok": true },
    "miniserver": { "ok": true },
    "whitelist_sync": {
      "ok": false,
      "since": "2026-12-23T16:02:11Z",
      "reason": "access_denied",
      "hint": "The Miniserver user needs admin rights for the whitelist sync",
      "enabled": true,
      "entries_in_use": 161
    }
  }
}
```

| situation | HTTP | `status` | [status topic](#status) |
|---|---|---|---|
| all is well | 200 | `ok` | `Connected` |
| the sync failed, values use the last known whitelist | 200 | `degraded` | `Degraded` |
| the broker refused some subscriptions | 200 | `degraded` | `Degraded` |
| the broker refused every data subscription | 503 | `down` | `Degraded` |
| the Miniserver is gone | 503 | `down` | `Degraded` |
| the sync is on and the whitelist is empty | 503 | `down` | `Degraded` |
| the broker is gone | 503 | `down` | cannot be published |

#### Container health check

The image runs `loxmqttrelay --healthcheck` every 30 seconds, which asks
`/health` inside the container; the port does not have to be published for it.
It fails when the endpoint is switched off, so with `enabled = false` turn the
check off as well (`healthcheck: { disable: true }` in docker-compose).

Docker itself only reports the state. If something restarts unhealthy
containers for you, keep in mind that `/health` also fails while the Miniserver
or the broker is away, which a restart does not cure. The relay reconnects on
its own.

#### Metrics

All names start with `loxmqttrelay_`.

| metric | meaning |
|---|---|
| `broker_connected`, `subscriptions_complete`, `miniserver_connected` | state, 0 or 1 |
| `whitelist_sync_ok` | whether the last sync succeeded; absent with the sync off |
| `whitelist_last_sync_timestamp_seconds` | the last successful sync; absent until there is one |
| `whitelist_entries` | inputs on the whitelist in use |
| `mqtt_messages_received_total` | MQTT messages received |
| `mqtt_messages_dropped_total{reason}` | messages lost whole or in part: `miniserver_not_connected`, `whitelist_empty`, `timeout` |
| `miniserver_values_sent_total` | values handed to the websocket |
| `values_filtered_total{reason}` | values held back by configuration: `whitelist`, `subscription_filter`, `do_not_forward` |
| `values_dropped_total{reason}` | values lost while sending: `miniserver_not_connected`, `send_failed`, `not_sendable` |
| `mqtt_publishes_dropped_total{reason}` | publishes that never reached the broker: `broker_not_connected`, `send_failed` |
| `udp_datagrams_received_total` | UDP datagrams received |
| `udp_datagrams_rejected_total{reason}` | datagrams not published: `sender`, `format`, `topic`, `backlog` |
| `mqtt_reconnects_total`, `miniserver_reconnects_total` | sessions after the first |
| `whitelist_sync_failures_total` | failed syncs |
| `miniserver_command_timeouts_total` | commands the Miniserver did not answer in time |
| `miniserver_keepalive_rtt_seconds` | round trip of the last keepalive; absent until measured |
| `uptime_seconds`, `build_info{version}` | the process |

`miniserver_values_sent_total` counts what was sent, not what was accepted: the
relay does not evaluate the Miniserver's answer to a value. A message that
arrives while the Miniserver is away is dropped before it is unpacked, so it
counts as one message rather than as its values. Every counter starts at zero
when the relay restarts, which includes a configuration change over MQTT.

## Dynamic Configuration Updates

You can update the relay's configuration on the fly using MQTT messages. All topics are prefixed with your configured `base_topic`, which ends in `/` (for example `myrelay/`), so the set topic is `myrelay/config/set`.

### What can be changed remotely

An update is applied in full or not at all. Every field is checked before
anything is written, and a rejected update is logged and leaves both the running
configuration and `config.toml` untouched - no restart is triggered either.

Four things are refused:

- **Wrong types and out-of-range values.** `{"ack_timeout": "many"}` is rejected
  instead of being written to the file, and so is an `ack_timeout` above 300.
  Since an update restarts the relay, an unusable value would otherwise leave it
  unable to start.
- **Endpoints and credentials.** `host`, `port`, `user`, `password`, the
  broker TLS settings (`tls` and `tls_*`), `miniserver_ip`, `miniserver_port`,
  `miniserver_tls`, `miniserver_serial`, `miniserver_cert_sha256`,
  `miniserver_user` and `miniserver_pass` cannot be set over MQTT. Their values are valid, so no type check would catch
  them - but pointing the relay at another host would make it authenticate
  there with your Miniserver credentials. Change these in `config.toml` and
  restart.
- **Access control.** `topic_whitelist`, `sync_with_miniserver`,
  `udp_source_filter_enabled` and `udp_allowed_sources` decide who may reach
  your Miniserver at all. Loosening them over MQTT would let anyone who can
  publish to the control topic widen their own access to every input the
  Miniserver user can reach, so they are changed in `config.toml` only.
- **The monitoring endpoint.** `enabled` and `listen` decide where the relay
  answers without a login, so they are changed in `config.toml` only as well.

Everything else - subscriptions, `subscription_filters`, `do_not_forward` and
the processing options - can be changed remotely. The filters can only narrow
what the whitelist already allows. Note that anyone able to publish to
`{base_topic}config/#` can do so, so restrict that prefix in your broker ACL
separately from your data topics.

Control messages must be sent **without** the retain flag. A retained command
would run again on every start - a retained `config/restart` would restart the
relay forever - so the relay ignores retained messages on its control topics
and logs a warning instead.

### List Management

#### Set Complete Lists
Topic: `{base_topic}config/set`

Set will completely overwrite the current settings with the given keys.

```json
{
    "subscriptions": ["new/topic1", "new/topic2"],
    "do_not_forward": [".*/debug$"]
}
```

#### Add to Lists
Topic: `{base_topic}config/add`

Add is just available for lists and will add the given elements to the list of the given keys.

```json
{
    "subscriptions": ["additional/topic"]
}
```

#### Remove from Lists
Topic: `{base_topic}config/remove`

Remove is just available for lists and will remove the given elements to the list of the given keys.

```json
{
    "subscriptions": ["topic/to/remove"]
}
```

### Get Current Configuration
Topic: `{base_topic}config/get`

Publish any message to this topic to receive the current configuration. The relay will respond on `{base_topic}config/response` with the current configuration in JSON format. Note that sensitive information (login credentials) will be removed from the response.

Example response on `{base_topic}config/response`:
```json
{
    "general": {
        "log_level": "INFO",
        "base_topic": "myrelay/"
    },
    "broker": {
        "host": "192.168.X.X",
        "port": 1883,
        "client_id": "loxmqttrelay",
        "ack_timeout": 5,
        "tls": false,
        "tls_ca_file": null,
        "tls_server_name": null,
        "tls_client_cert": null,
        "tls_client_key": null
    },
    "miniserver": {
        "miniserver_ip": "192.168.X.X",
        "miniserver_port": 443,
        "miniserver_tls": "loxonecloud",
        "miniserver_serial": null,
        "miniserver_cert_sha256": null,
        "sync_with_miniserver": true
    },
    "topics": {
        "subscriptions": ["device/#", "sensor/#"],
        "subscription_filters": [],
        "topic_whitelist": ["device_status", "sensor_data"],
        "do_not_forward": []
    },
    "processing": {
        "expand_json": true,
        "convert_booleans": true
    },
    "udp": {
        "udp_in_port": 11884,
        "udp_source_filter_enabled": true,
        "udp_allowed_sources": []
    },
    "monitoring": {
        "enabled": true,
        "listen": "0.0.0.0:9109"
    }
}
```

The relay publishes it as one compact line; it is shown indented here. The
broker `user` and `password` and the `miniserver_user` and `miniserver_pass` are
left out of it entirely.

### Control Commands

All control topics are plain topics under `base_topic`, without a retain flag:

- `{base_topic}config/get`: Publish the current configuration (credentials removed) on `{base_topic}config/response`
- `{base_topic}config/set`, `{base_topic}config/add`, `{base_topic}config/remove`: Change the configuration as described above; each applies the update and restarts the relay
- `{base_topic}config/update`: Reload configuration from file (restarts the relay)
- `{base_topic}config/restart`: Restart the MQTT Relay application
- `{base_topic}miniserverevent/startup`: Trigger a whitelist resync (see [Trigger Manual Sync](#trigger-manual-sync))

## Miniserver Integration

### Automatic Configuration Sync

Enable automatic synchronization with your Miniserver's configuration:
```toml
[miniserver]
sync_with_miniserver = true
```

When enabled, the relay will:
- Automatically load Miniserver configuration on startup (**before** subscribing to MQTT)
- Update the topic whitelist based on Miniserver inputs
- Treat that whitelist as mandatory: an empty list forwards nothing
- Resync when Miniserver configuration changes

**The Miniserver user needs admin rights for this.** The configuration holds
everything about the installation, and current firmware (17.3.12.11, possibly
earlier) hands it only to a login with the right to Loxone Config. With
`sync_with_miniserver = true` the relay asks for that right when it logs in;
with `false` it does not, and a user without admin rights is enough.

If the user does not have the right, the relay says so in the log and logs in
without it. Values are still forwarded, by the whitelist already in
`config.toml`, but on such firmware the sync fails with HTTP status 403 and new
virtual inputs are not picked up. With an empty whitelist nothing is forwarded.
Either give the user admin rights in Loxone Config and restart the relay, or
turn the sync off and maintain `topic_whitelist` yourself.

Caution: This function will assume that every Virtual Input is a possible target for forwarding mqtt messages.

### Automatic Resync After a Miniserver Restart

When the websocket connection to the Miniserver is lost and later re-established, the relay resyncs the whitelist automatically. A restart is the usual consequence of uploading a new configuration, so this keeps the whitelist in step without any extra setup.

Only a reconnect does this. The first connect does not, because startup already syncs.

### Trigger Manual Sync

Configure your Miniserver to publish any message to `{base_topic}miniserverevent/startup` on startup to trigger an automatic resync with the Miniserver configuration.

## Testing Setup

The relay is Rust and so are its tests, all in-module.

```bash
cargo nextest run
```

They cover the UDP datagram parser with its greedy topic rule, the sender
filter, the MQTT and Miniserver clients' drop accounting, the configuration
file, the whitelist sync, the control topics and the startup and shutdown
sequence.

The flattener is tested differentially: it has a fast route that learns a
topic's JSON layout once and afterwards only reads values with a byte scanner,
and a slow route that builds a DOM and stays in the binary as the fallback.
Every message in the corpus goes through both, and they have to agree exactly -
same values, same order, including which value wins when two JSON paths
normalize onto the same Miniserver input. The shape-cache counters are asserted
alongside, because a fast path that silently stopped engaging would otherwise
compare the slow route against itself and pass.

The corpus - anonymized real device payloads, handcrafted oddities and seeded
synthetics - lives in `src/process/corpus/`. It is checked in rather than
generated: it was always fully determined by its seed, so freezing it costs
nothing.

### The configuration file, specified by example

`golden/config/` is the specification for `src/config`: a set of documents and
control-topic updates, each paired with exactly what the relay does with it -
every validation message in file order, the file that gets written, and the
exact bytes of a `config/get` response. `src/config/tests.rs` asserts all of it.

It is data rather than assertions because what is being pinned is a few hundred
error strings, their order and two byte-exact output formats, and those are
easier to read and extend as files. See the README in that directory for how to
add a case.

### Real Miniserver output

One test reads an actual Miniserver configuration off the machine it runs on
and skips when it is not there - `config/sps0.LoxCC` is gitignored, because it
names somebody's rooms and devices. It unpacks the file with loxwebsocket's
`config::unpack_config`, the same function the sync uses, and checks the input
names come out of it. The container formats themselves are tested in
loxwebsocket.

## Releasing

Two workflows, and only one of them can publish a version:

- `ci.yml` runs on every pull request (build only, nothing is pushed) and on
  pushes to `main`, where it publishes the `experimental` channel. Started by
  hand on another branch, it publishes `experimental-<branch>`. It can never
  move `latest`.
- `release.yml` runs when a GitHub Release is published and is the only source of
  the version tags and `latest`.

To cut a release:

1. Bump the version in `Cargo.toml`. It is the only place the version is stated:
   the binary reports it from `CARGO_PKG_VERSION`, and the release workflow
   checks the git tag against it.

2. Refresh the lockfile so it records the new version, and commit it with the
   bump. It is tracked so a release can be rebuilt from its tag:

```bash
cargo metadata --format-version 1 >/dev/null
```

3. Publish a GitHub Release with the tag `v<version>`, e.g. `v0.3.1`. The image
   tags are derived from it: `0.3.1`, `0.3` and `latest`. Mark it as a prerelease
   to get only `0.4.0-rc1` and leave `latest` where it is.

The release is gated on the same tests as `main`, plus a check that the git tag
matches `Cargo.toml` - so a tag without the matching bump fails instead of
shipping an image that misreports itself.

Both workflows also run `cargo audit` against the advisory database as it is on
the day, so a new advisory fails the next run even if nothing in the tree
changed. An advisory that does not apply is accepted in `.cargo/audit.toml`,
together with the reason it does not. Since GitHub publishes the release
before any of that runs, a failing gate turns the release back into a draft.

## Note

- The relay automatically restarts after configuration changes to apply new settings
- Regular backups of your configuration file are recommended
- Test configuration changes in a development environment first

## UDP Message Format Details

The MQTT Relay accepts simple text messages via UDP that tell it what to publish to MQTT. Here's how to format your messages:

### Basic Usage

1. **Simple Messages** (automatically published):
```
kitchen/light on
bedroom/fan off
living/temperature 22.5
```

2. **Messages with Retain Flag** (stays on MQTT broker after disconnect):
```
retain kitchen/light on
retain living/temperature 22.5
```

3. **Explicit Publish** (same as simple messages):
```
publish kitchen/light on
```

### Working with Complex Topics

1. **Topics with Spaces**:
Although it's a discouraged MQTT practice, you can use spaces in your topics naturally:
```
zigbee2mqtt/Living Room Light/set on
zigbee2mqtt/Kitchen Counter/brightness 80
```

Spaces however are only allowed between tokens, not at end of a topic.

```
zigbee2mqtt/Living Room Light/set status on -> topic: zigbee2mqtt/Living Room Light/set, payload: status on
zigbee2mqtt/Kitchen Counter/brightness 80 -> topic: zigbee2mqtt/Kitchen Counter/brightness, payload: 80
```

2. **JSON Messages**:
For devices that need JSON data, just include the JSON part at the end:
```
home/lights {"state": "on", "brightness": 100}
zigbee2mqtt/Living Room Light/set {"state": "ON", "brightness": 255}
```

The JSON payload will be sent as-is with no validation or quoting of the JSON string.
Everything before the first `{` is considered the topic.

### MQTT5 User Properties

You can attach MQTT 5 user properties to a message coming from Loxone. Add an optional block in square brackets right after the (optional) command and before the topic:

```
[publish|retain] [key1=value1;key2=value2] topic payload
```

Rules:
- The block is optional. It is only treated as user properties if it starts with `[`, has a closing `]`, and contains **at least one real `key=value` pair** (non-empty key, `=` present). Otherwise the `[...]` is treated as a normal part of the topic.
- Pairs are separated by `;`, key and value by the first `=`. Values may contain spaces and additional `=` characters because the block is delimited by `]`.
- Empty values are allowed (e.g. `[flag=]`). Multiple pairs, including duplicate keys, are allowed (MQTT 5 permits repeated user property keys).
- Malformed segments (e.g. without `=` or with an empty key) are skipped with a warning.

Examples:
```
publish [source=loxone;room=kitchen] home/light on
[unit=celsius] home/temp 22.5
retain [origin=ms1] home/status online
```

Note:
- Limitation: a topic must not start with a valid `[key=value;...]` block, since that prefix is interpreted as user properties.

### Common Examples

Here are some typical use cases:

```
# Basic light control
kitchen/light on
living/light off

# Setting values
bedroom/temperature 21.5
kitchen/humidity 45

# Device control with JSON
home/thermostat {"mode": "heat", "target": 22}

# Retained status messages
retain home/system/status online
retain home/sensor/battery 80
```

## Credits and Inspiration

This project was inspired by and builds upon the work of several other projects:

- [The folks at Loxberry](https://github.com/mschlenstedt/Loxberry): For the original idea and implementation, their relentless work for the Loxone Community and sheer masterful work on Loxberry and its main plugins
- [JoDehli (PyLoxone, pyloxone-api)](https://github.com/JoDehli/PyLoxone): For the Loxone Miniserver communication protocol implementation I adapted the websocket listener from
- [Alladdin](https://github.com/Alladdin): For his Loxone related reference implementation and research
- [Node-Red-Contrib-Loxone](https://github.com/codmpm/node-red-contrib-loxone): For the Node-Red Loxone plugin, which made testing much easier and provided valuable insights in handling the websocket communication
- [Loxone](https://www.loxone.com/enen/kb/api/): For building such a great home automation ecosystem and providing the openness to build upon it

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request. For major changes, please open an issue first to discuss what you would like to change.

## License

This project is licensed under the MIT License.

