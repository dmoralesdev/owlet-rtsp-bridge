# Owlet RTSP Bridge

This self-hosted portal publishes Owlet camera video on your LAN. Sign in with your Owlet account to find your cameras. The portal gets camera credentials from Owlet. The Rust client connects to each camera over UDP. MediaMTX serves the video through RTSP, HLS, and WebRTC.

## Quick start

1. Use a host that can reach the camera on your LAN.
2. Install Docker with the Compose plugin.
3. Set `PUBLIC_HOST` in a root `.env` file to the LAN address or DNS name of the Docker host. For example, use `PUBLIC_HOST=192.0.2.10` with your own host address.
4. Set `RTSP_USER` and `RTSP_PASS` in the same file to protect the streams.
5. Start the portal from the repository root.

   ```sh
   docker compose up
   ```

6. Open `http://<docker-host>:8000` in your browser.
7. Sign in with your Owlet email and password.
8. Enter the **camera's LAN IP** on its card.
9. Select **Save IP**.
10. Set a DHCP reservation for the camera in your router.

Leave the LAN port blank to let the client find it. The first start can take 1 to 3 minutes while the client finds the camera port. The portal remembers the port, and later starts take a few seconds. Use **Edit** to set a known UDP port, rename the camera, or change its publish setting. Use **Sync** to fetch cameras and credentials again. Sync preserves your local settings.

## Watch video

Select the play button on a live camera card to start the WebRTC preview. Use a copy button to get the RTSP, HLS, or WebRTC URL. Use RTSP over TCP in your player.

```text
rtsp://<host>:8554/cam-<lowercase-dsn>
rtsp://<user>:<password>@<host>:8554/cam-<lowercase-dsn>
```

For example, the stream path for `OCC0000000000000` is `cam-occ0000000000000`. HLS and WebRTC players use the same read credentials when you enable stream authentication.

## Configuration

Compose reads the root `.env` file. Run `docker compose up -d` after you change it.

| Variable | Default | Use |
| --- | --- | --- |
| `PUBLIC_HOST` | `localhost` | Host name or IP for viewer URLs and WebRTC. Omit the scheme and port. |
| `RTSP_USER` | Empty | Stream reader name. Set it with the password. |
| `RTSP_PASS` | Empty | Stream reader password. |
| `API_PORT` | `8000` | Portal HTTP port. |
| `RTSP_PORT` | `8554` | RTSP TCP port. |
| `HLS_PORT` | `8888` | HLS HTTP port. |
| `WEBRTC_PORT` | `8889` | WebRTC HTTP port. Media uses UDP port 8189. |
| `DATA_DIR` | `/data` in Docker | Database and logs. Compose mounts the persistent volume here. The local script uses `owlet-rtsp/data/`. |
| `MEDIAMTX_BIN` | `/usr/local/bin/mediamtx` in Docker | MediaMTX executable. Local runs use `mediamtx` on PATH. |
| `MEDIAMTX_API` | `127.0.0.1:9997` | Internal MediaMTX API address. |
| `OWLET_TUTK_BIN` | `owlet-tutk` | Native client executable. |
| `OWLET_API_KEY` | Built-in Firebase client key | Public client key for Owlet sign-in. |
| `OWLET_ACCOUNTS_BASE` | `https://accounts.owletdata.com` | Owlet account service. |
| `OWLET_KMS_BASE` | `https://camera-kms.owletdata.com` | Camera credential service. |
| `OWLET_PACKAGE` | `com.owletcare.sleep` | Android package for Firebase requests. |
| `OWLET_CERT` | Built-in Owlet signing certificate fingerprint | Certificate fingerprint for Firebase requests. |

## Optional local temperature and humidity

Set `OWLET_SENSORS=1` in `.env` and rebuild with `docker compose up -d --build`.
Polling is disabled by default. When enabled, the native client requests realtime
telemetry over the existing camera session; it does not open a second media
connection. The session-authenticated `GET /api/sensors` endpoint returns each
camera's ID/name and per-field value, availability and age in seconds. It omits
camera credentials and stream URLs. Temperature is Celsius and humidity is
percent RH. Unsupported or stale readings have a null value and are unavailable.

To discover the sensors in Home Assistant, configure its MQTT integration and
set these optional bridge variables in `.env`:

| Variable | Default | Use |
| --- | --- | --- |
| `OWLET_SENSORS` | `0` | Set `1` to enable local telemetry. |
| `OWLET_SENSOR_TIMEOUT` | `120` | Reconnect after this many seconds without a well-formed reply; `0` disables the watchdog. |
| `OWLET_MQTT_HOST` | Empty | MQTT broker hostname; empty disables publishing. |
| `OWLET_MQTT_PORT` | `1883` | Broker port; set explicitly for TLS. |
| `OWLET_MQTT_USERNAME` | Empty | Broker login, if required. |
| `OWLET_MQTT_PASSWORD` | Empty | Broker password; keep `.env` private. |
| `OWLET_MQTT_TLS` | `0` | Set `1` for TLS with system certificate validation. |
| `OWLET_MQTT_PREFIX` | `owlet_native` | Unique topic namespace per bridge instance. |
| `OWLET_MQTT_DISCOVERY_PREFIX` | `homeassistant` | HA discovery prefix. |
| `OWLET_MQTT_BIRTH_TOPIC` | `homeassistant/status` | HA online announcement topic. |

The bridge publishes two measurement sensors per camera using stable hashed
camera identifiers. HA can convert temperature to the configured display unit;
entity names, IDs and room assignments remain editable in HA. Measurements are
not retained. Retained discovery and availability, a bridge last-will and a
30-second expiry prevent old readings from appearing current. Each field has its
own freshness timestamp, cleared when its producer starts or stops. Discovery
is reannounced when the broker reconnects or HA announces it is online.

The native CLI also accepts `stream --sensors`, emitting bounded `owlet-sensor`
JSON lines on stderr while stdout remains H.264. Consumers must drain stderr.
`fake-camera --sensors` returns synthetic readings for tests.

Realtime request `0x3c0` carries four zero bytes; user response `0x3c1` contains
signed little-endian 32-bit temperature and humidity at offsets 0 and 4 in a
minimum 16-byte payload. Polling allows one pending request, retries its IO
sequence on missing ACKs and backs off on missing replies. An unacknowledged
request is retained and retried with 10–60 second capped backoff so temporary
packet loss cannot permanently disable polling. Late ACKs close sequence gaps
without refreshing measurements. Valid ranges are -20..60 °C and
0..100% RH; sentinel/invalid fields become unavailable independently. MQTT work
runs separately from media processing.

Application replies have a ten-second acceptance window, independent of the
two-second delivery-ACK deadline. If no well-formed reply arrives within
`OWLET_SENSOR_TIMEOUT` seconds, the native client closes the session and the
portal worker reconnects automatically. Video can continue while an ordered
control reply is missing, so neither video progress nor transport ACKs reset
this watchdog. Reconnecting briefly interrupts video. Unsupported field values
in a valid reply keep the session alive while those fields stay unavailable.
For cameras that never support replies, disable polling or set the timeout to
zero. The CLI equivalent is `--sensor-timeout N`.

`GET /api/sensors` also includes a `recovery` object per camera: process-lifetime
count, last timeout age and numeric request/retry/ACK-timeout/reply-timeout/
control-gap counters. It does not retain arbitrary native stderr. These
diagnostics distinguish a working video path from stalled telemetry without
exposing stream URLs or credentials.

Temperature/humidity were verified on an Owlet Cam running firmware 4.2.11,
matching the official app while video remained available. Other firmware may
return unsupported fields. No sensor support is claimed for every camera model.

Protocol references: [realtime telemetry notes](https://github.com/btoth525/Owlet-To-Rtsp/blob/74aae9eb0b4f39b1fb43b4c4d90e78b232a43dd4/native-bridge/docs/owlet-cam-sensors.md)
and [independent helper](https://github.com/ohlsont/ha-owlet-cam/blob/8f38afd431d04e8fecc0c873feb7527074e5f0d1/helper/src/frame_probe.c).

## Tests

```sh
cargo test --locked --features dtls --manifest-path owlet-tutk/Cargo.toml
python -m pip install -r owlet-rtsp/requirements.txt pytest==8.3.4
python -m pytest -q owlet-rtsp/tests/test_units.py owlet-rtsp/tests/test_login_flow.py owlet-rtsp/tests/test_sensors.py
# With ffmpeg and ffprobe installed:
cargo build --locked --release --features dtls --manifest-path owlet-tutk/Cargo.toml
python -m pytest -q owlet-rtsp/tests/test_native_e2e.py
```

The tests use synthetic data and cover decoding, retries, response timeouts,
user/inner dispatch, plain/DTLS loopback and packet-loss video equality, API
authentication, per-field freshness, feeder separation and MQTT payloads.
The native worker test deliberately withholds sensor replies while video runs,
requires a watchdog restart, then restores replies and verifies fresh telemetry
and decoded H.264 video through the worker and FFmpeg.
They do not require a camera, cloud account or MQTT broker. Live broker/network
outage and camera power-cycle behavior have not been validated by these tests.

## Security

Keep the portal and the media ports on a trusted LAN. The default portal uses HTTP. Set both stream read credentials. Anyone who can reach a stream can read it when these fields are empty.

The portal stores account tokens and camera secrets in its data directory. Protect `data/`, its backups, and the root `.env` file. In Docker, the `owlet-data` volume holds the contents of `/data`. The portal exchanges the account password for a token during sign-in.

For a local deployment that uses an existing MediaMTX instance, configure read access on that instance.

**Sign out** ends the browser session. Cameras continue to publish. **Unlink account** stops the streams and removes the account, saved cameras, and portal sessions. **Delete** removes one camera from the portal. A later sync can import it again.

## Limits

The client supports video and optional local temperature/humidity telemetry; audio is not implemented. It connects on the LAN only. The camera must be reachable by UDP. Sign-in and camera sync require internet access. Original video hardware testing covered model E96LM72 with firmware 4.2.146; sensor validation on firmware 4.2.11 is described above.

See the protocol notes in [owlet-tutk/spec/](owlet-tutk/spec/).

This project is not affiliated with Owlet or ThroughTek.

## Licence

AGPL-3.0. See [LICENSE](LICENSE).
