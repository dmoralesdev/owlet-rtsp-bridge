"""Optional local telemetry. Never expose camera credentials or retain stale values."""
from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import re
import threading
import time
from typing import Callable

from .settings import settings

log = logging.getLogger(__name__)
FIELDS = {"temperature": (-20, 60, "°C"), "humidity": (0, 100, "%")}
TTL = 30
PREFIX = "owlet-sensor "


class SensorStore:
    def __init__(self, clock: Callable = time.monotonic):
        self.clock = clock
        self.values: dict[int, dict] = {}
        self.recoveries: dict[int, dict] = {}

    def record_failure(self, camera_id: int, detail: str) -> None:
        # Parse ONLY the native client's fixed numeric diagnostic, never arbitrary
        # stderr that could contain camera credentials or stream URLs.
        match = re.fullmatch(r"owlet-tutk: sensor response timeout: requests=(\d+), retries=(\d+), ack_timeouts=(\d+), reply_timeouts=(\d+), control_gaps=(\d+)", detail)
        if not match:
            return
        previous = self.recoveries.get(camera_id, {})
        self.recoveries[camera_id] = {
            "count": previous.get("count", 0) + 1,
            "reason": "sensor_response_timeout",
            "at": self.clock(),
            **dict(zip(("requests", "retries", "ack_timeouts", "reply_timeouts", "control_gaps"), map(int, match.groups()))),
        }

    def diagnostics(self, camera_id: int) -> dict:
        result = dict(self.recoveries.get(camera_id, {"count": 0}))
        at = result.pop("at", None)
        if at is not None:
            result["age_seconds"] = round(max(0, self.clock() - at), 1)
        return result

    def reset(self, camera_id: int) -> None:
        self.values.pop(camera_id, None)

    def consume(self, camera_id: int, line: str) -> bool:
        if not line.startswith(PREFIX):
            return False
        # Recognized records never become UI error text, even when malformed.
        if len(line) > 256:
            return True
        try:
            data = json.loads(line[len(PREFIX):])
        except (ValueError, TypeError):
            return True
        if not isinstance(data, dict):
            return True
        now = self.clock()
        fields = self.values.setdefault(camera_id, {})
        for key, (low, high, _) in FIELDS.items():
            if key not in data:
                continue
            value = data[key]
            # bool is not a numeric measurement. No guessing temperature scale.
            valid = type(value) in (int, float) and low <= value <= high
            fields[key] = (value if valid else None, now)
        return True

    def snapshot(self, camera_id: int) -> dict:
        now = self.clock()
        result = {}
        for key in FIELDS:
            value, observed = self.values.get(camera_id, {}).get(key, (None, None))
            age = max(0, now - observed) if observed is not None else None
            available = value is not None and age is not None and age < TTL
            result[key] = {"value": value if available else None,
                           "available": available, "age_seconds": round(age, 1) if age is not None else None}
        return result


store = SensorStore()


def identity(camera: dict) -> str:
    return hashlib.sha256(str(camera["dsn"]).encode()).hexdigest()[:16]


def discovery(camera: dict, key: str, bridge: str) -> tuple[str, dict]:
    node = identity(camera)
    uid = f"owlet_{node}_{key}"
    base = f"{settings.mqtt_prefix}/{node}/{key}"
    name = camera.get("name") or "Owlet camera"
    slug = re.sub(r"[^a-z0-9]+", "_", name.lower()).strip("_") or "owlet_camera"
    return f"{settings.mqtt_discovery_prefix}/sensor/{uid}/config", {
        "name": key.capitalize(), "unique_id": uid,
        "default_entity_id": f"sensor.{slug}_{key}",
        "device_class": key, "state_class": "measurement",
        "unit_of_measurement": FIELDS[key][2], "expire_after": TTL,
        "state_topic": f"{base}/state",
        "availability_mode": "all",
        "availability": [{"topic": bridge}, {"topic": f"{base}/available"}],
        "device": {"identifiers": [f"owlet_{node}"], "name": name,
                   "manufacturer": "Owlet", "model": "Cam local sensors"},
    }


class Publisher:
    """MQTT network work is separate from media. No retained measurement values."""
    def __init__(self):
        self.client = None
        self.task = None
        self.refresh = threading.Event()
        self.announced: dict[str, str] = {}
        self.bridge = f"{settings.mqtt_prefix}/bridge/availability"

    def start(self, cameras: Callable) -> None:
        if not settings.sensors_enabled or not settings.mqtt_host:
            return
        try:
            import paho.mqtt.client as mqtt
            client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2)
            # A slow/disconnected broker cannot accumulate unbounded data.
            client.max_queued_messages_set(100)
            if settings.mqtt_username:
                client.username_pw_set(settings.mqtt_username, settings.mqtt_password)
            if settings.mqtt_tls:
                client.tls_set()  # system trust, certificate validation enabled
            client.will_set(self.bridge, "offline", qos=1, retain=True)
            client.reconnect_delay_set(1, 60)
            client.on_connect = self._connected
            client.on_message = self._message
            client.connect_async(settings.mqtt_host, settings.mqtt_port, keepalive=15)
            client.loop_start()
            self.client = client
            self.task = asyncio.create_task(self._run(cameras))
        except Exception:
            log.warning("Sensor MQTT could not start; video remains enabled")

    def _connected(self, client, userdata, flags, reason, properties):
        if not reason.is_failure:
            client.subscribe(settings.mqtt_birth_topic)
            self.refresh.set()

    def _message(self, client, userdata, message):
        if message.topic == settings.mqtt_birth_topic and message.payload == b"online":
            self.refresh.set()

    def tick(self, cameras: list[dict]) -> None:
        if not self.client or not self.client.is_connected():
            return
        if self.refresh.is_set():
            self.refresh.clear()
            self.announced.clear()
        wanted = set()
        for camera in cameras:
            node = identity(camera)
            readings = store.snapshot(camera["id"])
            for key in FIELDS:
                topic, config = discovery(camera, key, self.bridge)
                wanted.add(topic)
                encoded = json.dumps(config, sort_keys=True)
                if self.announced.get(topic) != encoded:
                    # Publish metadata only when QoS0 was accepted by the client.
                    if self.client.publish(topic, encoded, qos=0, retain=True).rc == 0:
                        self.announced[topic] = encoded
                base = f"{settings.mqtt_prefix}/{node}/{key}"
                reading = readings[key]
                available = bool(camera.get("enabled")) and reading["available"]
                if available:
                    self.client.publish(f"{base}/state", json.dumps(reading["value"]), qos=0, retain=False)
                self.client.publish(f"{base}/available", "online" if available else "offline", qos=0, retain=True)
        for topic in set(self.announced) - wanted:
            if self.client.publish(topic, "", qos=0, retain=True).rc == 0:
                del self.announced[topic]
        # Advertise online only after fresh per-field availability has been sent.
        self.client.publish(self.bridge, "online", qos=0, retain=True)

    async def _run(self, cameras: Callable):
        while True:
            try:
                self.tick(cameras())
            except Exception:
                log.warning("Sensor MQTT update failed; retrying independently of video")
            await asyncio.sleep(2)

    async def stop(self):
        if self.task:
            self.task.cancel()
            try:
                await self.task
            except asyncio.CancelledError:
                pass
        if self.client:
            client = self.client
            def close():
                try:
                    if client.is_connected():
                        info = client.publish(self.bridge, "offline", qos=1, retain=True)
                        info.wait_for_publish(timeout=2)
                    client.disconnect()
                except Exception:
                    log.warning("Sensor MQTT shutdown failed; last-will/expiry cover availability")
                finally:
                    client.loop_stop()
            await asyncio.to_thread(close)
            self.client = None


publisher = Publisher()
