# Architecture

One Python service runs an MCP HTTP server, an OAuth authorization server, and a Discord Gateway client for slash-command approval. History reads use a separate HTTP client restricted to Discord REST GET requests. Gateway operations register the dedicated app’s `/mcp` command and send private interaction replies. When [voice recording](#voice-recording) is enabled, the Gateway also registers `/record` and hands voice connections to a recorder sidecar.

```mermaid
sequenceDiagram
    participant C as MCP client
    participant S as Discord History MCP
    participant U as Member in Discord
    participant D as Discord API
    C->>S: Discover resource and OAuth metadata
    C->>S: Register allowlisted callback and start PKCE authorization
    S-->>C: Browser approval page with temporary code
    U->>S: /mcp code:CODE and click Allow
    Note over S,U: Discord interaction supplies the real user and guild IDs
    C->>S: Browser polls and receives authorization code + issuer
    C->>S: Exchange code with PKCE verifier
    S-->>C: Access token and rotating refresh token
    C->>S: Call a read-only tool
    S->>D: Fetch current guild, caller, bot and channel permissions
    S->>D: Read history only after both permission checks pass
    S-->>C: Messages and source links
```

## Authorization boundaries

- The client cannot choose `user_id` or `guild_id` in an MCP call. They come from a grant established by the Discord interaction.
- A 256-bit browser flow ID and 48-bit temporary approval code are distinct from the OAuth authorization code. The temporary code alone does not authorize access; a member must approve it in Discord.
- Consent buttons verify both the caller and guild, even when called outside the normal UI dispatcher. Consent is one-time; simultaneous approvals cannot overwrite each other.
- OAuth codes are one-use, expire after two minutes and are bound to client, callback, PKCE challenge, resource and approved identity. Issuer identification follows RFC 9207, including authorization error redirects.
- Access tokens expire after one hour. Rotating refresh tokens share a grant’s fixed 30-day expiry; refreshing does not extend it. Grants belong to one guild. Revocation deletes associated tokens, unexchanged codes and approved pending requests.
- Membership, guild roles and channel overrides are refreshed on each read. Unknown or inconsistent data fails closed. No message cache or local history mirror exists.
- Permission checks and a subsequent Discord API read are separate requests. A role change during an in-flight request can race that read; the next call rechecks current state. Data already delivered cannot be recalled.

## Storage and availability

SQLite stores client registration metadata (including client secrets), grants, token hashes and temporary authorization state. The database is mode 600 inside a mode-700 directory. Back it up as a secret. Losing it revokes all existing connections.

Unused registrations expire after 24 hours; the oldest unused registration can be evicted when the 1,000-client cap is reached. A registration referenced by a pending flow, code or active grant is protected. Expired flow/token state is pruned during registration and client lookup. Sustained hostile traffic can still deny service.

This is a single-process deployment. SQLite, Discord command ownership and in-memory quotas are not designed for multiple replicas. Do not run several instances with the same bot token or shared state directory.

## Voice recording

Recording is optional and off unless the configuration has a `recording` block. It follows distream's behaviour but splits the work so that the Discord credentials stay in one process:

```mermaid
sequenceDiagram
    participant U as Member in a voice channel
    participant G as Python service (Gateway)
    participant R as Recorder sidecar (Rust)
    participant V as Discord voice server
    U->>G: /record start
    G->>G: Check the member's channel and the bot's View Channel / Connect
    G-->>U: Public "thinking" reply
    G->>G: Voice state update (op 4), self-muted
    Note over G: VOICE_STATE_UPDATE gives the session ID, VOICE_SERVER_UPDATE the token and endpoint
    G->>R: start {guild, channel, bot user, session, token, endpoint} on stdin
    R->>V: Voice WebSocket, UDP, DAVE handshake (Songbird driver)
    R-->>G: ok {recording id}
    G-->>U: "Recording #channel, started by @member"
    V-->>R: Encrypted audio from every speaker
    R->>R: Decrypt, decode, mix and stream WAV files to disk
    U->>G: /record stop
    G->>R: stop {guild, reason}
    R-->>G: ok {duration, speaker tracks}
    G->>G: Leave voice (op 4 with no channel)
    G-->>U: "Saved 12m 34s with 3 speaker track(s)"
```

- **Process boundary.** The Python service owns the Gateway session, slash commands and the bot's voice state. The sidecar owns the voice WebSocket/UDP connection and audio. They speak newline-delimited JSON over the sidecar's stdin/stdout; every request has an `id` and exactly one reply, and unsolicited `ended` events report recordings the sidecar had to finish on its own (voice connection lost, disk error, shutdown). The sidecar is started on the first `/record start` and serves every guild.
- **Credentials.** The sidecar receives the per-call voice session ID, token and endpoint only. When Discord moves the call to another voice server or session, the gateway forwards the new values (`update`); identical values are not resent. The bot token, OAuth state and history never reach the sidecar.
- **Lifecycle.** One recording per guild. A recording ends on `/record stop`, when only bots remain for `idle_stop_seconds`, when the bot is moved or disconnected (it never follows a move), when the voice connection fails, or when the service stops. Songbird resumes transient voice drops itself. When Discord closes the connection to move the call to another voice server (close code 4014), the recorder keeps the files open for up to 15 seconds and continues if the gateway delivers the new server in that window; the timeline has no gap filler for that pause. Closing the sidecar's stdin, SIGINT and SIGTERM all finalise every recording before it exits. If the sidecar crashes, the service leaves voice and reports the end; files written up to the last checkpoint stay playable.
- **Notifications.** Starting and stopping reply through the interaction, so the bot needs no Send Messages permission. Automatic endings are posted as an interaction follow-up while its 15-minute token is valid, and are logged either way.
- **Files.** The recording format is distream's: a mixed track plus aligned per-stream tracks, 48 kHz 16-bit mono WAV, headers checkpointed every second, hourly segments and a `manifest.json` with the Discord user ID of each stream, the status (`recording`, `completed`, `failed`) and the end reason.
