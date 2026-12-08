import asyncio
import json
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest
from starlette.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from app import sensors, sources, main, db
from app.settings import settings


def event(**values):
    return sensors.PREFIX + json.dumps(values)


def test_field_freshness_invalid_values_and_restart():
    now = [0]
    s = sensors.SensorStore(lambda: now[0])
    s.consume(1, event(temperature=22, humidity=45))
    now[0] = 20
    s.consume(1, event(temperature=23))
    now[0] = 31
    assert s.snapshot(1)["temperature"]["value"] == 23
    assert not s.snapshot(1)["humidity"]["available"]
    s.consume(1, event(temperature=255, humidity=0))
    assert s.snapshot(1)["temperature"]["value"] is None
    assert s.snapshot(1)["humidity"]["value"] == 0
    s.consume(1, event(humidity=True))
    assert not s.snapshot(1)["humidity"]["available"]
    s.reset(1)
    assert all(v["age_seconds"] is None for v in s.snapshot(1).values())


@pytest.mark.parametrize("line", ["owlet-sensor {", "owlet-sensor []", "owlet-sensor " + "x" * 300])
def test_malformed_records_cannot_refresh_readings(line):
    s = sensors.SensorStore()
    assert s.consume(1, line)
    assert all(not v["available"] for v in s.snapshot(1).values())
    assert not s.consume(1, "ordinary diagnostic")


CAM = {"id": 1, "dsn": "SYNTHETIC-CAMERA", "name": "Example Camera", "enabled": True,
       "password": "do-not-export", "auth_key": "do-not-export", "tutk_uid": "SYNTHETICUID000000001"}


class Client:
    connected = True
    def __init__(self): self.messages = []
    def is_connected(self): return self.connected
    def publish(self, topic, payload, qos, retain):
        self.messages.append((topic, payload, qos, retain))
        return SimpleNamespace(rc=0)


def test_mqtt_discovery_expiry_reannounce_disable_and_remove(monkeypatch):
    s = sensors.SensorStore()
    monkeypatch.setattr(sensors, "store", s)
    p = sensors.Publisher(); p.client = Client()
    s.consume(1, event(temperature=22, humidity=45))
    p.tick([CAM])
    configs = [json.loads(v) for t,v,_,_ in p.client.messages if t.endswith("/config")]
    assert len(configs) == 2
    assert configs[0]["default_entity_id"] == "sensor.example_camera_temperature"
    assert all(c["expire_after"] == 30 and c["availability_mode"] == "all" for c in configs)
    assert "do-not-export" not in str(p.client.messages)
    assert all(not retained for t,_,_,retained in p.client.messages if t.endswith("/state"))
    p.client.messages.clear(); p.refresh.set(); p.tick([CAM])
    assert sum(t.endswith("/config") for t,_,_,_ in p.client.messages) == 2
    p.client.messages.clear(); p.tick([{**CAM, "enabled": False}])
    assert not any(t.endswith("/state") for t,_,_,_ in p.client.messages)
    assert all(v == "offline" for t,v,_,_ in p.client.messages if t.endswith("/available"))
    p.client.messages.clear(); p.tick([])
    assert sum(t.endswith("/config") and v == "" for t,v,_,_ in p.client.messages) == 2
    p.client.connected = False; p.client.messages.clear(); p.tick([CAM])
    assert not p.client.messages


def test_sensor_api_is_authenticated_and_secret_free(monkeypatch):
    monkeypatch.setattr(db, "list_cameras", lambda: [CAM])
    monkeypatch.setattr(db, "has_session", lambda token: token == "test-session")
    c = TestClient(main.app)
    assert c.get("/api/sensors").status_code == 401
    c.cookies.set(settings.session_cookie, "test-session")
    response = c.get("/api/sensors")
    assert response.status_code == 200
    assert set(response.json()["cameras"][0]) == {"id", "name", "sensors", "recovery"}
    assert "do-not-export" not in response.text


def test_native_feeder_keeps_telemetry_out_of_video_and_resets(monkeypatch):
    async def run():
        real_spawn = asyncio.create_subprocess_exec
        seen = {}
        async def fake_spawn(*command, **kwargs):
            seen["command"] = command
            assert kwargs["env"]["OWLET_TUTK_PASSWORD"] == "do-not-export"
            return await real_spawn(sys.executable, "-c",
                'import sys,time; print(\'owlet-sensor {"temperature":22,"humidity":45}\', file=sys.stderr, flush=True); time.sleep(.1); sys.stdout.buffer.write(b"\\x00\\x00\\x01\\x65payload")', **kwargs)
        monkeypatch.setattr(sources.asyncio, "create_subprocess_exec", fake_spawn)
        monkeypatch.setattr(sources.shutil, "which", lambda _: sys.executable)
        monkeypatch.setattr(settings, "sensors_enabled", True)
        class Writer:
            data = b""
            def write(self, b): self.data += b
            async def drain(self):
                assert sensors.store.snapshot(1)["humidity"]["value"] == 45
        writer = Writer()
        plan = sources.native_plan({**CAM, "lan_ip": "127.0.0.1"})
        with pytest.raises(sources.SourceUnavailable):
            await plan.feeder(writer, asyncio.Event())
        assert writer.data == b"\x00\x00\x01\x65payload"
        assert "--sensors" in seen["command"]
        assert seen["command"][seen["command"].index("--sensor-timeout")+1] == str(settings.sensor_timeout)
        assert "do-not-export" not in str(seen["command"])
        assert sensors.store.snapshot(1)["temperature"]["value"] is None
    asyncio.run(run())


def test_recovery_diagnostics_survive_value_reset_and_reject_arbitrary_errors():
    now = [10]
    s = sensors.SensorStore(lambda: now[0])
    failure = "owlet-tutk: sensor response timeout: requests=4, retries=0, ack_timeouts=0, reply_timeouts=3, control_gaps=2"
    s.record_failure(1, failure)
    s.reset(1)
    now[0] = 15
    assert s.diagnostics(1) == {"count": 1, "reason": "sensor_response_timeout", "requests": 4, "retries": 0, "ack_timeouts": 0, "reply_timeouts": 3, "control_gaps": 2, "age_seconds": 5}
    for detail in ("rtsp://private:password@example/stream", failure + " secret", "bad password"):
        s.record_failure(1, detail)
    assert s.diagnostics(1)["count"] == 1
    s.record_failure(1, failure)
    assert s.diagnostics(1)["count"] == 2
