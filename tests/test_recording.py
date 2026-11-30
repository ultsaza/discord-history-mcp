import asyncio
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import discord
import pytest

from discord_history_mcp.cli import invite_url
from discord_history_mcp.config import Config, RecordingConfig
from discord_history_mcp.gateway import Gateway
from discord_history_mcp.keys import Store
from discord_history_mcp.recording import (
    RecorderError,
    RecorderProcess,
    Recordings,
    SidecarVoice,
    verify_recorder,
)

ROOT = Path(__file__).resolve().parents[1]
REAL_RECORDER = ROOT / "recorder" / "target" / "debug" / "discord-history-recorder"

# Speaks the sidecar protocol. behaviour.json in the recordings directory selects
# failures; requests.jsonl records every request for assertions.
FAKE_RECORDER = r"""
import json, os, sys
args = sys.argv[1:]
if args == ["--version"]:
    print(json.dumps({"name": "fake", "version": "test", "protocol": PROTOCOL}))
    sys.exit(0)
root = args[1]
path = os.path.join(root, "behaviour.json")
behaviour = json.load(open(path)) if os.path.exists(path) else {}
log = open(os.path.join(root, "requests.jsonl"), "a")
def out(value):
    print(json.dumps(value), flush=True)
out({"event": "ready", "protocol": 1, "version": "test"})
active = {}
for line in sys.stdin:
    request = json.loads(line)
    log.write(line)
    log.flush()
    op, rid, guild = request["op"], request["id"], request.get("guild_id")
    if op == "start":
        if behaviour.get("start") == "fail":
            out({"id": rid, "ok": False, "error": "could not join the voice channel: refused"})
            continue
        active[guild] = guild + "/1700000000000000000"
        out({"id": rid, "ok": True, "recording": {"id": active[guild], "path": "/x"}})
        if behaviour.get("disconnect_after_start"):
            summary = {"id": active.pop(guild), "seconds": 3.0, "speakers": 1, "path": "/x"}
            out({"event": "ended", "guild_id": guild, "reason": "disconnected",
                 "detail": "voice server closed the connection", "summary": summary,
                 "error": None})
    elif op == "update":
        ok = guild in active
        out({"id": rid, "ok": ok, **({} if ok else {"error": "not recording"})})
    elif op == "stop":
        if behaviour.get("stop") == "already_finalised":
            active.pop(guild, None)
        if guild in active:
            summary = {"id": active.pop(guild), "seconds": 75.0, "speakers": 2, "path": "/x"}
            out({"id": rid, "ok": True, "summary": summary})
        else:
            out({"id": rid, "ok": False, "error": "this server is not being recorded",
                 "code": "not_recording"})
for guild, recording in active.items():
    out({"event": "ended", "guild_id": guild, "reason": "shutdown",
         "detail": "the recorder shut down",
         "summary": {"id": recording, "seconds": 1.0, "speakers": 0, "path": "/x"}, "error": None})
"""


def fake_recorder(tmp_path: Path, protocol=1, **behaviour) -> RecordingConfig:
    tmp_path.mkdir(parents=True, exist_ok=True)
    script = tmp_path / "fake-recorder"
    script.write_text(f"#!{sys.executable}\n" + FAKE_RECORDER.replace("PROTOCOL", str(protocol)))
    script.chmod(0o700)
    directory = tmp_path / "recordings"
    directory.mkdir(exist_ok=True)
    (directory / "behaviour.json").write_text(json.dumps(behaviour))
    return RecordingConfig(directory, script, idle_stop_seconds=0)


def requests(config: RecordingConfig) -> list[dict]:
    log = config.directory / "requests.jsonl"
    return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []


class FakeConnection:
    def __init__(self):
        self.voice_clients = {}

    def _remove_voice_client(self, key):
        self.voice_clients.pop(key, None)


class FakeGuild:
    """Answers op 4 the way Discord does: a voice state then a voice server update."""

    def __init__(self, client, guild_id=1):
        self.id, self.client = guild_id, client
        self.me = SimpleNamespace(id=999)
        self.channels, self.members, self.voice_changes = {}, {}, []
        self.server = {"token": "voice-token", "endpoint": "voice.test:443"}

    @property
    def voice_client(self):
        return self.client._connection.voice_clients.get(self.id)

    def get_channel(self, channel_id):
        return self.channels.get(channel_id)

    def get_member(self, user_id):
        return self.members.get(user_id)

    async def change_voice_state(self, *, channel, self_mute=False, self_deaf=False):
        self.voice_changes.append((channel and channel.id, self_mute, self_deaf))
        voice = self.voice_client
        if voice is not None and channel is not None:
            await voice.on_voice_state_update(
                {
                    "guild_id": str(self.id),
                    "user_id": "999",
                    "channel_id": str(channel.id),
                    "session_id": "session-1",
                }
            )
            await voice.on_voice_server_update({"guild_id": str(self.id), **self.server})


class FakeChannel:
    def __init__(self, guild, channel_id=10, *, connect=True, user_limit=0):
        self.guild, self.id, self.user_limit = guild, channel_id, user_limit
        self.voice_states = {}
        self.permissions = SimpleNamespace(view_channel=True, connect=connect, move_members=False)
        guild.channels[channel_id] = self

    def permissions_for(self, _member):
        return self.permissions

    def _get_voice_client_key(self):
        return self.guild.id, "guild_id"

    async def connect(self, *, cls, timeout=30.0, reconnect=True, self_deaf=False, self_mute=False):
        # Mirrors discord.abc.Connectable.connect.
        voice = cls(self.guild.client, self)
        self.guild.client._connection.voice_clients[self.guild.id] = voice
        try:
            await voice.connect(
                timeout=timeout, reconnect=reconnect, self_deaf=self_deaf, self_mute=self_mute
            )
        except TimeoutError:
            await voice.disconnect(force=True)
            raise
        return voice


def world():
    client = SimpleNamespace(user=SimpleNamespace(id=999), _connection=FakeConnection())
    guild = FakeGuild(client)
    return client, guild, FakeChannel(guild)


def interaction(guild, channel=None, user_id=2):
    voice = SimpleNamespace(channel=channel) if channel else None
    return SimpleNamespace(
        guild=guild,
        guild_id=guild.id,
        user=SimpleNamespace(id=user_id, voice=voice),
        response=SimpleNamespace(defer=AsyncMock(), send_message=AsyncMock()),
        edit_original_response=AsyncMock(),
        followup=SimpleNamespace(send=AsyncMock()),
        created_at=discord.utils.utcnow(),
    )


def private_text(event) -> str:
    event.response.send_message.assert_awaited_once()
    assert event.response.send_message.await_args.kwargs["ephemeral"] is True
    return event.response.send_message.await_args.args[0]


def edited_text(event) -> str:
    return event.edit_original_response.await_args.kwargs["content"]


async def settle():
    for _ in range(20):
        await asyncio.sleep(0.01)


async def test_start_and_stop_record_the_members_own_channel(tmp_path):
    client, guild, channel = world()
    config = fake_recorder(tmp_path)
    recordings = Recordings(client, config)
    try:
        start = interaction(guild, channel)
        await recordings.start(start)
        # Public, so everyone in the channel sees that a recording began.
        start.response.defer.assert_awaited_once_with(thinking=True)
        assert "🔴 Recording <#10>, started by <@2>" in edited_text(start)
        assert "Recording ID: `1/1700000000000000000`" in edited_text(start)
        assert guild.voice_changes == [(10, True, False)]  # self-muted, never deafened
        assert requests(config)[0] == {
            "id": 1,
            "op": "start",
            "guild_id": "1",
            "channel_id": "10",
            "user_id": "999",
            "session_id": "session-1",
            "endpoint": "voice.test:443",
            "token": "voice-token",
        }
        status = interaction(guild)
        await recordings.status(status)
        assert "Recording <#10> since" in private_text(status)

        duplicate = interaction(guild, channel, user_id=3)
        await recordings.start(duplicate)
        assert private_text(duplicate).startswith("Already recording <#10>")

        stop = interaction(guild, user_id=4)
        await recordings.stop(stop)
        stop.response.defer.assert_awaited_once_with(thinking=True)
        assert "ended (stopped by <@4>). Saved 1m 15s with 2 speaker track(s)" in edited_text(stop)
        assert requests(config)[-1]["reason"] == "stopped by Discord user 4"
        assert guild.voice_changes[-1] == (None, False, False)
        assert guild.voice_client is None and not recordings.sessions

        again = interaction(guild, user_id=4)
        await recordings.stop(again)
        assert private_text(again) == "Nothing is being recorded in this server."
    finally:
        await recordings.close()


async def test_start_requires_a_voice_channel_permissions_and_space(tmp_path):
    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path))
    nowhere = interaction(guild)
    await recordings.start(nowhere)
    assert private_text(nowhere).startswith("Join a voice channel")
    locked = FakeChannel(guild, 11, connect=False)
    denied = interaction(guild, locked)
    await recordings.start(denied)
    assert "View Channel and Connect" in private_text(denied)
    full = FakeChannel(guild, 12, user_limit=1)
    full.voice_states = {5: object()}
    crowded = interaction(guild, full)
    await recordings.start(crowded)
    assert "is full" in private_text(crowded)
    assert guild.voice_changes == [] and recordings.process.process is None


async def test_recorder_failures_are_reported_and_release_voice(tmp_path):
    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path, start="fail"))
    try:
        event = interaction(guild, channel)
        await recordings.start(event)
        assert edited_text(event) == (
            "Could not start recording: could not join the voice channel: refused."
        )
        assert guild.voice_changes == [(10, True, False), (None, False, False)]
        assert not recordings.sessions and guild.voice_client is None
    finally:
        await recordings.close()


async def test_voice_join_timeout_is_reported(tmp_path, monkeypatch):
    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path))

    async def silent(*, channel, self_mute=False, self_deaf=False):
        guild.voice_changes.append((channel and channel.id, self_mute, self_deaf))

    monkeypatch.setattr(guild, "change_voice_state", silent)
    original = channel.connect

    async def quick(**kwargs):
        return await original(**{**kwargs, "timeout": 0.05})

    monkeypatch.setattr(channel, "connect", quick)
    event = interaction(guild, channel)
    await recordings.start(event)
    assert "did not assign a voice server in time" in edited_text(event)
    assert guild.voice_changes[-1] == (None, False, False)
    assert requests(recordings.config) == []


async def test_new_voice_servers_are_forwarded_and_moves_end_the_recording(tmp_path):
    client, guild, channel = world()
    config = fake_recorder(tmp_path)
    recordings = Recordings(client, config)
    try:
        start = interaction(guild, channel)
        await recordings.start(start)
        voice = guild.voice_client
        await voice.on_voice_server_update(
            {"guild_id": "1", "token": "voice-token", "endpoint": None}
        )
        await voice.on_voice_server_update(
            {"guild_id": "1", "token": "voice-token-2", "endpoint": "voice2.test:443"}
        )
        await settle()
        update = requests(config)[-1]
        assert update["op"] == "update"
        assert (update["endpoint"], update["token"]) == ("voice2.test:443", "voice-token-2")
        # Identical credentials are not resent.
        await voice.on_voice_server_update(
            {"guild_id": "1", "token": "voice-token-2", "endpoint": "voice2.test:443"}
        )
        await voice.on_voice_state_update({"channel_id": "77", "session_id": "session-1"})
        await settle()
        assert [r["op"] for r in requests(config)] == ["start", "update", "stop"]
        assert requests(config)[-1]["reason"] == "the bot was moved to another channel"
        assert not recordings.sessions
        notice = start.followup.send.await_args.args[0]
        assert notice.startswith("⏹️ Recording of <#10> ended (the bot was moved")
    finally:
        await recordings.close()


async def test_recording_stops_once_only_bots_remain(tmp_path):
    client, guild, channel = world()
    config = fake_recorder(tmp_path)
    recordings = Recordings(client, RecordingConfig(config.directory, config.recorder, 0.05))
    try:
        channel.voice_states = {2: object(), 999: object()}
        await recordings.start(interaction(guild, channel))
        await asyncio.sleep(0.1)
        assert recordings.sessions  # a member is still listening
        guild.members[50] = SimpleNamespace(bot=True)
        channel.voice_states = {50: object(), 999: object()}
        recordings.observe(guild)
        channel.voice_states = {2: object(), 50: object(), 999: object()}
        recordings.observe(guild)  # the member came back before the timeout
        await asyncio.sleep(0.1)
        assert recordings.sessions
        channel.voice_states = {50: object(), 999: object()}
        recordings.observe(guild)
        await asyncio.sleep(0.1)
        await settle()
        assert not recordings.sessions
        assert requests(config)[-1]["reason"] == "everyone left the voice channel"
    finally:
        await recordings.close()


async def test_recorder_disconnects_and_crashes_end_sessions(tmp_path):
    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path, disconnect_after_start=True))
    try:
        event = interaction(guild, channel)
        await recordings.start(event)
        await settle()
        assert not recordings.sessions and guild.voice_client is None
        notice = event.followup.send.await_args.args[0]
        assert "ended (voice server closed the connection). Saved 3s" in notice
    finally:
        await recordings.close()

    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path / "second"))
    try:
        event = interaction(guild, channel)
        await recordings.start(event)
        recordings.process.process.kill()
        await settle()
        assert not recordings.sessions and guild.voice_changes[-1] == (None, False, False)
        assert "the recorder process exited" in event.followup.send.await_args.args[0]
        # A later start launches a fresh recorder.
        restart = interaction(guild, channel)
        await recordings.start(restart)
        assert "🔴 Recording" in edited_text(restart)
    finally:
        await recordings.close()


async def test_close_finalises_recordings_and_stops_the_recorder(tmp_path):
    client, guild, channel = world()
    config = fake_recorder(tmp_path)
    recordings = Recordings(client, config)
    await recordings.start(interaction(guild, channel))
    process = recordings.process.process
    await recordings.close()
    assert requests(config)[-1]["reason"] == "the service is shutting down"
    assert process.returncode == 0 and guild.voice_client is None
    late = interaction(guild, channel)
    await recordings.start(late)
    assert "busy" in private_text(late)


async def test_recorder_requests_fail_fast_when_the_process_is_gone(tmp_path):
    config = fake_recorder(tmp_path)
    events = []
    process = RecorderProcess(config, events.append)
    await process.ensure()
    with pytest.raises(RecorderError, match="not being recorded"):
        await process.call("stop", timeout=5, guild_id="1")
    process.process.kill()
    await settle()
    assert events == [{"event": "exited"}]
    with pytest.raises(RecorderError, match="not being recorded"):
        await process.call("stop", timeout=5, guild_id="1")  # restarted on demand
    await process.close()


async def test_verify_recorder_rejects_missing_or_incompatible_binaries(tmp_path):
    good = fake_recorder(tmp_path)
    assert (await verify_recorder(good))["recorder_version"] == "test"
    newer = fake_recorder(tmp_path / "newer", protocol=2)
    with pytest.raises(RuntimeError, match="not compatible"):
        await verify_recorder(newer)
    with pytest.raises(RuntimeError, match="Cannot run"):
        await verify_recorder(RecordingConfig(tmp_path, tmp_path / "missing"))


@pytest.mark.skipif(not REAL_RECORDER.exists(), reason="build recorder/ with cargo first")
async def test_the_real_recorder_speaks_this_protocol(tmp_path):
    config = RecordingConfig(tmp_path / "recordings", REAL_RECORDER)
    assert (await verify_recorder(config))["recorder_version"]
    process = RecorderProcess(config, lambda _event: None)
    try:
        with pytest.raises(RecorderError, match="not being recorded"):
            await process.call("stop", timeout=5, guild_id="1")
        with pytest.raises(RecorderError, match="does not match|not being recorded"):
            await process.call(
                "update",
                timeout=5,
                guild_id="1",
                channel_id="2",
                user_id="3",
                session_id="s",
                endpoint="e",
                token="t",
            )
    finally:
        await process.close()


def config_with(tmp_path, recording=None):
    return Config(
        "https://mcp.test",
        {"1"},
        tmp_path / "state",
        tmp_path / "token",
        frozenset({"https://client.test/callback"}),
        recording=recording,
    )


async def test_gateway_adds_record_commands_and_voice_intent_only_when_enabled(tmp_path):
    plain = Gateway(config_with(tmp_path), Store(tmp_path / "a.sqlite3"))
    recorder = fake_recorder(tmp_path)
    enabled = Gateway(config_with(tmp_path, recorder), Store(tmp_path / "b.sqlite3"))
    try:
        guild = discord.Object(id=1)
        assert [c.name for c in plain.tree.get_commands(guild=guild)] == ["mcp"]
        assert plain.recordings is None and not plain.intents.voice_states
        names = sorted(c.name for c in enabled.tree.get_commands(guild=guild))
        assert names == ["mcp", "record"]
        record = enabled.tree.get_command("record", guild=guild)
        assert sorted(c.name for c in record.commands) == ["start", "status", "stop"]
        assert enabled.intents.voice_states and enabled.intents.message_content
        assert not enabled.intents.members and not enabled.intents.guild_messages
        stranger = SimpleNamespace(guild_id=55, response=SimpleNamespace(send_message=AsyncMock()))
        await enabled.record(stranger, "start")
        assert stranger.response.send_message.await_args.args[0] == "This server is not enabled."
    finally:
        await plain.close()
        await enabled.close()


def test_recording_configuration_is_optional_and_validated(tmp_path):
    base = {
        "base_url": "https://mcp.test",
        "allowed_guild_ids": ["1"],
        "allowed_redirect_uris": ["https://client.test/callback"],
    }
    path = tmp_path / "config.json"
    path.write_text(json.dumps(base))
    assert Config.load(path).recording is None
    path.write_text(json.dumps({**base, "recording": {"recorder_executable": "bin/recorder"}}))
    recording = Config.load(path).recording
    assert recording.recorder == tmp_path / "bin" / "recorder"
    assert recording.directory == tmp_path / "recordings"
    assert recording.idle_stop_seconds == 300
    for bad in [{}, {"recorder_executable": "r", "idle_stop_seconds": -1}, []]:
        path.write_text(json.dumps({**base, "recording": bad}))
        with pytest.raises(ValueError):
            Config.load(path)


def test_administrator_opt_in_must_be_a_boolean(tmp_path):
    base = {
        "base_url": "https://mcp.test",
        "allowed_guild_ids": ["1"],
        "allowed_redirect_uris": ["https://client.test/callback"],
    }
    path = tmp_path / "config.json"
    path.write_text(json.dumps(base))
    assert Config.load(path).allow_administrator_bot is False
    path.write_text(json.dumps({**base, "allow_administrator_bot": True}))
    assert Config.load(path).allow_administrator_bot is True
    path.write_text(json.dumps({**base, "allow_administrator_bot": "yes"}))
    with pytest.raises(ValueError, match="true or false"):
        Config.load(path)


def test_invite_url_adds_connect_only_for_recording(tmp_path):
    assert "permissions=66560&" in invite_url(config_with(tmp_path), "9")
    recording = config_with(tmp_path, RecordingConfig(tmp_path, tmp_path / "r"))
    assert "permissions=1115136&" in invite_url(recording, "9")


async def test_sidecar_voice_waits_for_both_voice_events(tmp_path):
    client, guild, channel = world()
    voice = SidecarVoice(client, channel)
    await voice.on_voice_state_update({"channel_id": "10", "session_id": "s"})
    assert not voice.ready.is_set()
    await voice.on_voice_server_update({"token": "t", "endpoint": None})
    assert not voice.ready.is_set()
    await voice.on_voice_server_update({"token": "t", "endpoint": "e"})
    assert voice.ready.is_set()
    assert voice.credentials()["session_id"] == "s"
    lost = []
    voice.on_lost = lost.append
    await voice.on_voice_state_update({"channel_id": None, "session_id": "s"})
    await voice.on_voice_state_update({"channel_id": "11", "session_id": "s"})
    assert lost == ["the bot was disconnected from voice"]


async def test_a_stop_racing_a_disconnect_is_reported_as_saved(tmp_path):
    client, guild, channel = world()
    recordings = Recordings(client, fake_recorder(tmp_path, stop="already_finalised"))
    try:
        await recordings.start(interaction(guild, channel))
        stop = interaction(guild)
        await recordings.stop(stop)
        assert edited_text(stop) == (
            "⏹️ Recording of <#10> ended (stopped by <@2>). Saved as `1/1700000000000000000`."
        )
        assert not recordings.sessions and guild.voice_client is None
    finally:
        await recordings.close()
