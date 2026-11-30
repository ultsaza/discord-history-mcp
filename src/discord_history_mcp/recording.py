"""Optional voice recording, in the style of distream.

The gateway joins voice and receives the voice-server credentials. A Rust sidecar
(`recorder/`) connects with those credentials, handles Discord's DAVE end-to-end
encryption and writes WAV files. The sidecar never sees the bot token, and this
process never handles audio. Recordings stay on the host; MCP tools do not expose them.
"""

import asyncio
import contextlib
import datetime
import json
import logging
import os
import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

import discord

from .config import RecordingConfig

logger = logging.getLogger(__name__)

PROTOCOL = 1
NO_MENTIONS = discord.AllowedMentions.none()
_MISSING: Any = object()


class RecorderError(RuntimeError):
    """The sidecar refused a request or is unavailable."""

    def __init__(self, message: str, code: str | None = None):
        super().__init__(message)
        self.code = code


def _environment() -> dict[str, str]:
    # The sidecar needs no credentials from the environment.
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin")}
    if "RUST_LOG" in os.environ:
        env["RUST_LOG"] = os.environ["RUST_LOG"]
    return env


async def verify_recorder(config: RecordingConfig) -> dict:
    """Fail fast on a missing or incompatible recorder binary."""
    try:
        process = await asyncio.create_subprocess_exec(
            str(config.recorder),
            "--version",
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
            env=_environment(),
        )
    except OSError as error:
        raise RuntimeError(f"Cannot run the recorder at {config.recorder}") from error
    try:
        async with asyncio.timeout(10):
            output, _ = await process.communicate()
    except TimeoutError:
        process.kill()
        await process.wait()
        raise RuntimeError("The recorder did not answer --version") from None
    try:
        version = json.loads(output)
    except ValueError:
        version = None
    if (
        process.returncode != 0
        or not isinstance(version, dict)
        or version.get("protocol") != PROTOCOL
    ):
        raise RuntimeError("The recorder binary is not compatible with this service")
    config.directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    return {"recorder_version": version.get("version"), "directory": str(config.directory)}


class RecorderProcess:
    """JSON-lines client for the sidecar. One process serves every guild."""

    def __init__(self, config: RecordingConfig, on_event: Callable[[dict], None]):
        self.config, self.on_event = config, on_event
        self.process: asyncio.subprocess.Process | None = None
        self.reader: asyncio.Task | None = None
        self.pending: dict[int, asyncio.Future] = {}
        self.next_id = 0
        self.lock = asyncio.Lock()

    def running(self) -> bool:
        return bool(
            self.process
            and self.process.returncode is None
            and self.reader
            and not self.reader.done()
        )

    async def ensure(self):
        async with self.lock:
            if self.running():
                return
            self.config.directory.mkdir(parents=True, exist_ok=True, mode=0o700)
            try:
                process = await asyncio.create_subprocess_exec(
                    str(self.config.recorder),
                    "--recordings-dir",
                    str(self.config.directory),
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    env=_environment(),
                )
            except OSError as error:
                raise RecorderError("The recorder could not be started") from error
            try:
                async with asyncio.timeout(10):
                    hello = json.loads(await process.stdout.readline())
                if not isinstance(hello, dict) or hello.get("event") != "ready":
                    raise ValueError("unexpected handshake")
                if hello.get("protocol") != PROTOCOL:
                    raise ValueError("incompatible protocol")
            except (TimeoutError, ValueError) as error:
                with contextlib.suppress(ProcessLookupError):
                    process.kill()
                await process.wait()
                raise RecorderError("The recorder failed to start") from error
            self.process = process
            self.reader = asyncio.create_task(self._read(process), name="recorder-output")

    async def _read(self, process: asyncio.subprocess.Process):
        try:
            while line := await process.stdout.readline():
                try:
                    message = json.loads(line)
                except ValueError:
                    logger.warning("Ignoring malformed recorder output")
                    continue
                if not isinstance(message, dict):
                    continue
                if "id" in message:
                    future = self.pending.pop(message["id"], None)
                    if future is not None and not future.done():
                        future.set_result(message)
                elif "event" in message:
                    self.on_event(message)
        except (ConnectionError, ValueError) as error:
            logger.error("Recorder output failed: %s", error)
        finally:
            failure = RecorderError("The recorder stopped")
            for future in self.pending.values():
                if not future.done():
                    future.set_exception(failure)
            self.pending.clear()
            with contextlib.suppress(ProcessLookupError):
                if process.returncode is None:
                    process.kill()
            await process.wait()
            if process is self.process:
                logger.error("Recorder exited unexpectedly (status %s)", process.returncode)
                self.on_event({"event": "exited"})

    async def call(self, op: str, *, timeout: float, **fields) -> dict:
        await self.ensure()
        process = self.process
        self.next_id += 1
        request_id = self.next_id
        future = asyncio.get_running_loop().create_future()
        self.pending[request_id] = future
        try:
            process.stdin.write(json.dumps({"id": request_id, "op": op, **fields}).encode() + b"\n")
            await process.stdin.drain()
            async with asyncio.timeout(timeout):
                reply = await future
        except ConnectionError:
            raise RecorderError("The recorder is unavailable") from None
        except TimeoutError:
            raise RecorderError("The recorder did not respond in time") from None
        finally:
            self.pending.pop(request_id, None)
        if not reply.get("ok"):
            message = str(reply.get("error") or "The recorder rejected the request")[:300]
            raise RecorderError(message, reply.get("code"))
        return reply

    async def close(self, timeout: float = 30):
        process, self.process = self.process, None
        if process is None:
            return
        if process.returncode is None:
            with contextlib.suppress(Exception):
                process.stdin.close()  # EOF: finalise every recording, then exit.
            try:
                async with asyncio.timeout(timeout):
                    await process.wait()
            except TimeoutError:
                logger.error("Recorder did not exit in time; killing it")
                with contextlib.suppress(ProcessLookupError):
                    process.kill()
                await process.wait()
        if self.reader:
            await asyncio.gather(self.reader, return_exceptions=True)


class SidecarVoice(discord.VoiceProtocol):
    """Holds the bot's voice state; the recorder sidecar owns the actual connection."""

    def __init__(self, client: discord.Client, channel):
        super().__init__(client, channel)
        self.session_id: str | None = None
        self.token: str | None = None
        self.endpoint: str | None = None
        self.ready = asyncio.Event()
        self.lost: str | None = None
        self.on_update: Callable[[dict], object] | None = None
        self.on_lost: Callable[[str], object] | None = None

    def credentials(self) -> dict:
        return {
            "guild_id": str(self.channel.guild.id),
            "channel_id": str(self.channel.id),
            "user_id": str(self.client.user.id),
            "session_id": self.session_id,
            "endpoint": self.endpoint,
            "token": self.token,
        }

    async def on_voice_state_update(self, data, /):
        channel_id = data.get("channel_id")
        if channel_id is None or int(channel_id) != self.channel.id:
            # Members in another channel did not see a recording start: never follow a move.
            if self.ready.is_set() and self.lost is None:
                self.lost = (
                    "the bot was moved to another channel"
                    if channel_id
                    else "the bot was disconnected from voice"
                )
                if self.on_lost:
                    self.on_lost(self.lost)
            return
        self._apply(session_id=data["session_id"])

    async def on_voice_server_update(self, data, /):
        # The endpoint is null while Discord allocates a new voice server.
        if data.get("endpoint"):
            self._apply(token=data["token"], endpoint=data["endpoint"])

    def _apply(self, **values):
        changed = any(getattr(self, key) != value for key, value in values.items())
        for key, value in values.items():
            setattr(self, key, value)
        if not (self.session_id and self.token and self.endpoint):
            return
        if not self.ready.is_set():
            self.ready.set()
        elif changed and self.on_update:
            self.on_update(self.credentials())

    async def connect(self, *, timeout: float, reconnect: bool, self_deaf=False, self_mute=False):
        await self.channel.guild.change_voice_state(
            channel=self.channel, self_mute=self_mute, self_deaf=self_deaf
        )
        async with asyncio.timeout(timeout):
            await self.ready.wait()

    async def disconnect(self, *, force: bool = False):
        try:
            await self.channel.guild.change_voice_state(channel=None)
        finally:
            self.cleanup()


@dataclass(eq=False)
class Session:
    guild_id: int
    channel_id: int
    started_by: int
    started_at: float
    voice: SidecarVoice
    interaction: discord.Interaction | None = None
    recording_id: str = ""
    idle: asyncio.Task | None = None
    ending: bool = False


def duration(seconds: float | None) -> str:
    total = int(seconds or 0)
    hours, rest = divmod(total, 3600)
    minutes, seconds = divmod(rest, 60)
    if hours:
        return f"{hours}h {minutes:02d}m {seconds:02d}s"
    return f"{minutes}m {seconds:02d}s" if minutes else f"{seconds}s"


async def _private(interaction: discord.Interaction, text: str):
    await interaction.response.send_message(text, ephemeral=True, allowed_mentions=NO_MENTIONS)


class Recordings:
    """One recording per server, started by a member from their own voice channel."""

    def __init__(self, client: discord.Client, config: RecordingConfig):
        self.client, self.config = client, config
        self.process = RecorderProcess(config, self._event)
        self.sessions: dict[int, Session] = {}
        self.starting: set[int] = set()
        self.tasks: set[asyncio.Task] = set()
        self.closing = False

    def _spawn(self, coro) -> asyncio.Task:
        task = asyncio.get_running_loop().create_task(coro)
        self.tasks.add(task)
        task.add_done_callback(self._finished)
        return task

    def _finished(self, task: asyncio.Task):
        self.tasks.discard(task)
        if not task.cancelled() and (error := task.exception()) is not None:
            logger.error("Recording task failed", exc_info=error)

    async def start(self, interaction: discord.Interaction):
        guild = interaction.guild
        state = getattr(interaction.user, "voice", None)
        channel = state.channel if state else None
        if guild is None or channel is None or channel.guild.id != guild.id:
            await _private(
                interaction, "Join a voice channel in this server first, then run `/record start`."
            )
            return
        if session := self.sessions.get(guild.id):
            await _private(
                interaction,
                f"Already recording <#{session.channel_id}> (started by <@{session.started_by}> "
                f"<t:{int(session.started_at)}:R>). Use `/record stop` to stop it.",
            )
            return
        if guild.id in self.starting or self.closing:
            await _private(interaction, "Recording is busy in this server. Try again in a moment.")
            return
        permissions = channel.permissions_for(guild.me)
        if not (permissions.view_channel and permissions.connect):
            await _private(
                interaction,
                f"I need the View Channel and Connect permissions in <#{channel.id}> to record it.",
            )
            return
        if (
            channel.user_limit
            and len(channel.voice_states) >= channel.user_limit
            and not permissions.move_members
        ):
            await _private(interaction, f"<#{channel.id}> is full, so I cannot join it.")
            return
        self.starting.add(guild.id)
        try:
            # Public on purpose: everyone in the channel should see that recording began.
            await interaction.response.defer(thinking=True)
            try:
                session = await self._open(guild, channel, interaction)
            except Exception as error:
                logger.warning("Could not start recording in guild %s: %r", guild.id, error)
                if isinstance(error, (RecorderError, discord.ClientException)):
                    reason = str(error)
                elif isinstance(error, TimeoutError):
                    reason = "Discord did not assign a voice server in time"
                else:
                    reason = "an unexpected error occurred; see the service log"
                await interaction.edit_original_response(
                    content=f"Could not start recording: {reason}.", allowed_mentions=NO_MENTIONS
                )
                return
        finally:
            self.starting.discard(guild.id)
        await interaction.edit_original_response(
            content=(
                f"🔴 Recording <#{channel.id}>, started by <@{interaction.user.id}>.\n"
                "Everyone speaking in this voice channel is being recorded. "
                "Run `/record stop` to stop and save.\n"
                f"Recording ID: `{session.recording_id}`"
            ),
            allowed_mentions=NO_MENTIONS,
        )
        self.observe(guild)

    async def _open(self, guild: discord.Guild, channel, interaction) -> Session:
        if (stale := guild.voice_client) is not None:
            await stale.disconnect(force=True)
        voice = await channel.connect(cls=SidecarVoice, timeout=20, self_mute=True)
        session = Session(
            guild.id, channel.id, interaction.user.id, time.time(), voice, interaction
        )
        voice.on_update = lambda credentials: self._spawn(self._update(session, credentials))
        voice.on_lost = lambda reason: self._spawn(self._lost(session, reason))
        try:
            reply = await self.process.call("start", timeout=40, **voice.credentials())
        except BaseException:
            with contextlib.suppress(Exception):
                await voice.disconnect(force=True)
            raise
        session.recording_id = str(reply.get("recording", {}).get("id", ""))
        self.sessions[guild.id] = session
        logger.info(
            "Recording guild %s channel %s as %s", guild.id, channel.id, session.recording_id
        )
        if voice.lost is not None or self.closing:
            # Moved or disconnected during the handshake, or shutting down.
            self._spawn(self._lost(session, voice.lost or "the service is shutting down"))
        return session

    async def _lost(self, session: Session, reason: str):
        # Late events from an older voice connection must not end a newer recording.
        if self.sessions.get(session.guild_id) is session:
            await self.end(session.guild_id, reason, notify=True)

    async def _update(self, session: Session, credentials: dict):
        if self.sessions.get(session.guild_id) is not session and (
            session.guild_id not in self.starting
        ):
            return
        try:
            await self.process.call("update", timeout=10, **credentials)
        except RecorderError as error:
            logger.warning("Voice update failed for guild %s: %s", session.guild_id, error)

    async def stop(self, interaction: discord.Interaction):
        session = self.sessions.get(interaction.guild_id)
        if session is None or session.ending:
            text = "This recording is already stopping." if session else None
            await _private(interaction, text or "Nothing is being recorded in this server.")
            return
        await interaction.response.defer(thinking=True)
        result = await self.end(session.guild_id, f"stopped by Discord user {interaction.user.id}")
        if result is None:
            text = "The recording had already ended."
        else:
            text = self._ended_text(session, f"stopped by <@{interaction.user.id}>", **result)
        await interaction.edit_original_response(content=text, allowed_mentions=NO_MENTIONS)

    async def status(self, interaction: discord.Interaction):
        session = self.sessions.get(interaction.guild_id)
        if session is None:
            text = "Nothing is being recorded in this server."
            if interaction.guild_id in self.starting:
                text = "A recording is starting in this server."
        else:
            text = (
                f"Recording <#{session.channel_id}> since <t:{int(session.started_at)}:R>, "
                f"started by <@{session.started_by}>. Recording ID: `{session.recording_id}`"
            )
        await _private(interaction, text)

    async def end(
        self, guild_id: int, reason: str, *, notify=False, summary=_MISSING, error=None
    ) -> dict | None:
        session = self.sessions.get(guild_id)
        if session is None or session.ending:
            return None
        session.ending = True
        if session.idle is not None:
            session.idle.cancel()
        try:
            if summary is _MISSING:
                try:
                    reply = await self.process.call(
                        "stop", timeout=60, guild_id=str(guild_id), reason=reason
                    )
                    summary = reply.get("summary")
                except RecorderError as failure:
                    summary = None
                    # not_recording: the recorder already finalised it (a simultaneous
                    # disconnect); the files are complete, only the summary is unknown.
                    if failure.code != "not_recording":
                        error = str(failure)
        finally:
            with contextlib.suppress(Exception):
                await session.voice.disconnect(force=True)
            if self.sessions.get(guild_id) is session:
                del self.sessions[guild_id]
        logger.info("Recording %s ended: %s", session.recording_id, reason)
        if notify:
            await self._notify(session, self._ended_text(session, reason, summary, error))
        return {"summary": summary, "error": error}

    def _ended_text(self, session: Session, reason: str, summary, error) -> str:
        channel = f"<#{session.channel_id}>"
        if error:
            return (
                f"⚠️ Recording of {channel} ended ({reason}), but saving reported a problem: "
                f"{error}. Files written so far were kept as `{session.recording_id}`."
            )
        if not isinstance(summary, dict):
            return f"⏹️ Recording of {channel} ended ({reason}). Saved as `{session.recording_id}`."
        return (
            f"⏹️ Recording of {channel} ended ({reason}). Saved {duration(summary.get('seconds'))}"
            f" with {summary.get('speakers', 0)} speaker track(s) as `{summary.get('id')}`."
        )

    async def _notify(self, session: Session, text: str):
        interaction = session.interaction
        # Interaction followups expire after 15 minutes; later endings are only logged.
        if interaction is None or discord.utils.utcnow() - interaction.created_at > (
            datetime.timedelta(minutes=14)
        ):
            return
        with contextlib.suppress(discord.HTTPException):
            await interaction.followup.send(text, allowed_mentions=NO_MENTIONS)

    def _event(self, message: dict):
        if message.get("event") == "ended":
            try:
                guild_id = int(message["guild_id"])
            except (KeyError, TypeError, ValueError):
                return
            reason = str(message.get("detail") or "the voice connection ended")[:200]
            summary, error = message.get("summary"), message.get("error")
            self._spawn(self.end(guild_id, reason, notify=True, summary=summary, error=error))
        elif message.get("event") == "exited" and not self.closing:
            for guild_id in list(self.sessions):
                self._spawn(
                    self.end(
                        guild_id,
                        "the recorder stopped",
                        notify=True,
                        summary=None,
                        error="the recorder process exited",
                    )
                )

    def observe(self, guild: discord.Guild):
        """Stop automatically once only bots remain in the recorded channel."""
        session = self.sessions.get(guild.id)
        if session is None or session.ending or not self.config.idle_stop_seconds:
            return
        channel = guild.get_channel(session.channel_id)
        listeners = [
            user_id
            for user_id in (channel.voice_states if channel else {})
            if user_id != self.client.user.id and not getattr(guild.get_member(user_id), "bot", 0)
        ]
        if listeners:
            if session.idle is not None:
                session.idle.cancel()
                session.idle = None
        elif session.idle is None:
            session.idle = self._spawn(self._idle(session))

    async def _idle(self, session: Session):
        await asyncio.sleep(self.config.idle_stop_seconds)
        if self.sessions.get(session.guild_id) is session:
            session.idle = None
            await self.end(session.guild_id, "everyone left the voice channel", notify=True)

    async def close(self):
        if self.closing:
            return
        self.closing = True
        await asyncio.gather(
            *(
                self.end(guild_id, "the service is shutting down", notify=True)
                for guild_id in list(self.sessions)
            ),
            return_exceptions=True,
        )
        await self.process.close()
        pending = [task for task in self.tasks if not task.done()]
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
