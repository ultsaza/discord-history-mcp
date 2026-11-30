import json
import os
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

from .keys import snowflake

LOOPBACK = {"localhost", "127.0.0.1", "::1"}


def validate_redirect(uri: str) -> str:
    parsed = urlsplit(uri)
    loopback = parsed.hostname in LOOPBACK
    if (
        not parsed.hostname
        or (parsed.scheme != "https" and not (parsed.scheme == "http" and loopback))
        or parsed.fragment
        or parsed.username is not None
        or parsed.password is not None
    ):
        raise ValueError(
            "Redirect URIs require HTTPS (or HTTP loopback), without credentials/fragments"
        )
    return uri


def redirect_allowed(uri: str, allowed: frozenset[str]) -> bool:
    """Exact match, or RFC 8252 section 7.3: native apps listen on an ephemeral loopback
    port, so an allowlisted loopback URI without a port accepts any port. Scheme, host,
    path and query must still match exactly; entries with a port stay exact."""
    if uri in allowed:
        return True
    try:
        parsed = urlsplit(uri)
        port = parsed.port
    except ValueError:
        return False
    if parsed.scheme != "http" or parsed.hostname not in LOOPBACK or port is None:
        return False
    if parsed.username is not None or parsed.password is not None or parsed.fragment:
        return False
    host = f"[{parsed.hostname}]" if ":" in parsed.hostname else parsed.hostname
    return urlunsplit(parsed._replace(netloc=host)) in allowed


@dataclass(frozen=True)
class RecordingConfig:
    """Optional voice recording. Absent from the config file means disabled."""

    directory: Path
    recorder: Path
    idle_stop_seconds: int = 300


@dataclass(frozen=True)
class Config:
    base_url: str
    allowed_guilds: set[str]
    state_dir: Path
    token_file: Path
    allowed_redirect_uris: frozenset[str]
    port: int = 19230
    recording: RecordingConfig | None = None
    # Opt-in for servers where the bot cannot avoid Administrator (e.g. @everyone has it).
    allow_administrator_bot: bool = False

    @classmethod
    def load(cls, path: Path | None = None):
        path = (path or Path(os.environ.get("DISCORD_MCP_CONFIG", "config.json"))).expanduser()
        data = json.loads(path.read_text())
        base = data["base_url"].rstrip("/")
        parsed = urlsplit(base)
        if (
            parsed.scheme != "https"
            or not parsed.hostname
            or parsed.path
            or parsed.query
            or parsed.fragment
            or parsed.username is not None
            or parsed.password is not None
        ):
            raise ValueError("base_url must be an HTTPS origin without a path")
        guilds = {snowflake(value) for value in data["allowed_guild_ids"]}
        if not guilds:
            raise ValueError("At least one allowed guild is required")
        redirects = frozenset(validate_redirect(uri) for uri in data["allowed_redirect_uris"])
        if not redirects:
            raise ValueError("At least one exact allowed_redirect_uris entry is required")
        port = data.get("port", 19230)
        if type(port) is not int or not 1024 <= port <= 65535:
            raise ValueError("Invalid listen port")

        def local_path(value):
            result = Path(value).expanduser()
            return result if result.is_absolute() else path.resolve().parent / result

        recording = data.get("recording")
        if recording is not None:
            if not isinstance(recording, dict) or "recorder_executable" not in recording:
                raise ValueError("recording requires an object with recorder_executable")
            idle = recording.get("idle_stop_seconds", 300)
            if type(idle) is not int or not 0 <= idle <= 86400:
                raise ValueError("recording.idle_stop_seconds must be 0–86400")
            recording = RecordingConfig(
                local_path(recording.get("directory", "recordings")),
                local_path(recording["recorder_executable"]),
                idle,
            )

        allow_admin = data.get("allow_administrator_bot", False)
        if type(allow_admin) is not bool:
            raise ValueError("allow_administrator_bot must be true or false")

        return cls(
            base,
            guilds,
            local_path(data.get("state_dir", "state")),
            local_path(data.get("bot_token_file", "secrets/bot-token")),
            redirects,
            port,
            recording,
            allow_admin,
        )

    @property
    def database(self):
        return self.state_dir / "oauth.sqlite3"
